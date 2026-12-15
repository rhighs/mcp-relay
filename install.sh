#!/bin/sh
set -eu

REPO_URL="https://github.com/rhighs/mcp-relay"
VERSION="${MCP_RELAY_VERSION:-latest}"
INSTALL_DIR="${MCP_RELAY_INSTALL_DIR:-${HOME}/.local/bin}"
RELEASE_BASE_URL="${MCP_RELAY_RELEASE_BASE_URL:-}"
NO_PROMPT="${MCP_RELAY_NO_PROMPT:-}"
USE_VAULT="${MCP_RELAY_VAULT:-}"

while [ "$#" -gt 0 ]; do
  case "$1" in
    --vault)
      USE_VAULT="1"
      ;;
    *)
      echo "Unknown option: $1. Usage: install.sh [--vault]" >&2
      exit 1
      ;;
  esac
  shift
done

case "${USE_VAULT}" in
  1|[Tt][Rr][Uu][Ee])
    vault_enabled="1"
    ;;
  *)
    vault_enabled="0"
    ;;
esac

if [ -n "${RELEASE_BASE_URL}" ]; then
  BASE_URL="${RELEASE_BASE_URL%/}"
elif [ "${VERSION}" = "latest" ]; then
  BASE_URL="${REPO_URL}/releases/latest/download"
else
  BASE_URL="${REPO_URL}/releases/download/v${VERSION#v}"
fi

os_name="$(uname -s)"
arch_name="$(uname -m)"
case "${os_name}/${arch_name}" in
  Darwin/arm64)
    target="darwin-arm64"
    ;;
  Darwin/x86_64)
    if [ "$(sysctl -n sysctl.proc_translated 2>/dev/null || true)" = "1" ]; then
      target="darwin-arm64"
    else
      target="darwin-x86_64"
    fi
    ;;
  Linux/x86_64|Linux/amd64)
    target="linux-x86_64"
    ;;
  Linux/aarch64|Linux/arm64)
    target="linux-arm64"
    ;;
  *)
    echo "Unsupported platform: ${os_name} ${arch_name}. Supported targets: darwin-arm64, darwin-x86_64, linux-x86_64, and linux-arm64." >&2
    echo "On Windows, run in PowerShell: irm https://raw.githubusercontent.com/rhighs/mcp-relay/main/install.ps1 | iex" >&2
    echo "Build from source instead: cargo install --git ${REPO_URL} --locked" >&2
    exit 1
    ;;
esac

if command -v sha256sum >/dev/null 2>&1; then
  sha256_of() { sha256sum "$1" | cut -d ' ' -f 1; }
elif command -v shasum >/dev/null 2>&1; then
  sha256_of() { shasum -a 256 "$1" | cut -d ' ' -f 1; }
else
  echo "Neither sha256sum nor shasum was found on PATH; install one to verify downloads and rerun the installer." >&2
  exit 1
fi

if ! command -v curl >/dev/null 2>&1; then
  echo "curl was not found on PATH; install curl and rerun the installer." >&2
  exit 1
fi

asset="mcp-relay-${target}"
tmp="$(mktemp -d "${TMPDIR:-/tmp}/mcp-relay-install.XXXXXX")"
trap 'rm -rf "${tmp}"' EXIT

curl -fsSL "${BASE_URL}/${asset}" -o "${tmp}/${asset}"
curl -fsSL "${BASE_URL}/checksums.txt" -o "${tmp}/checksums.txt"

expected="$(awk -v f="${asset}" '{ sub(/\r$/, "") } $2 == f || $2 == "*" f { n++; h = tolower($1) } END { if (n == 1) print h }' "${tmp}/checksums.txt")"
if [ -z "${expected}" ]; then
  echo "checksums.txt must contain exactly one entry for ${asset}; refusing to install." >&2
  exit 1
fi

actual="$(sha256_of "${tmp}/${asset}" | tr 'A-F' 'a-f')"
if [ "${actual}" != "${expected}" ]; then
  echo "Checksum mismatch for ${asset}: expected ${expected}, got ${actual}; refusing to install." >&2
  exit 1
fi

mkdir -p "${INSTALL_DIR}"
stage="${INSTALL_DIR}/.mcp-relay.tmp.$$"
if ! { cp "${tmp}/${asset}" "${stage}" && chmod 0755 "${stage}" && mv -f "${stage}" "${INSTALL_DIR}/mcp-relay"; }; then
  rm -f "${stage}"
  echo "Could not write ${INSTALL_DIR}/mcp-relay; the previous binary was kept." >&2
  exit 1
fi

echo "Installed ${INSTALL_DIR}/mcp-relay"
case ":${PATH}:" in
  *":${INSTALL_DIR}:"*)
    ;;
  *)
    echo "Add ${INSTALL_DIR} to PATH to run mcp-relay from a shell." >&2
    ;;
esac

case "${NO_PROMPT}" in
  1|[Tt][Rr][Uu][Ee])
    if [ "${vault_enabled}" = "1" ] && [ "${os_name}" != "Darwin" ] && [ -z "${MCP_RELAY_VAULT_KEY_FILE:-}" ]; then
      echo "Skipping setup (MCP_RELAY_NO_PROMPT=${NO_PROMPT}). Linux keeps the vault key in a separate file. Finish setup with:"
      echo "  mcp-relay keygen --out ~/.config/mcp-relay.key"
      echo "  export MCP_RELAY_VAULT_KEY_FILE=~/.config/mcp-relay.key"
      echo "  mcp-relay init --vault && mcp-relay service install"
    elif [ "${vault_enabled}" = "1" ]; then
      echo "Skipping setup (MCP_RELAY_NO_PROMPT=${NO_PROMPT}); run: mcp-relay init --vault && mcp-relay service install"
    else
      echo "Skipping setup (MCP_RELAY_NO_PROMPT=${NO_PROMPT}); run: mcp-relay init && mcp-relay service install"
    fi
    exit 0
    ;;
esac

if [ "${vault_enabled}" = "1" ] && [ "${os_name}" != "Darwin" ] && [ -z "${MCP_RELAY_VAULT_KEY_FILE:-}" ]; then
  echo "Linux keeps the vault key in a separate file. Finish setup with:"
  echo "  mcp-relay keygen --out ~/.config/mcp-relay.key"
  echo "  export MCP_RELAY_VAULT_KEY_FILE=~/.config/mcp-relay.key"
  echo "  mcp-relay init --vault && mcp-relay service install"
  exit 0
fi

if [ "${vault_enabled}" = "1" ]; then
  "${INSTALL_DIR}/mcp-relay" init --vault
else
  "${INSTALL_DIR}/mcp-relay" init
fi
rm -rf "${tmp}"
trap - EXIT
exec "${INSTALL_DIR}/mcp-relay" service install
