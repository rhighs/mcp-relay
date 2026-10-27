#!/usr/bin/env bash
set -euo pipefail

repository=superaligned-to/mcp-relay
install_dir=${MCP_RELAY_INSTALL_DIR:-${HOME:?HOME must be set}/.local/bin}
version=${MCP_RELAY_VERSION:-latest}

case "$(uname -s)" in
  Darwin) platform=darwin ;;
  Linux) platform=linux ;;
  *) printf 'mcp-relay supports macOS and Linux.\n' >&2; exit 1 ;;
esac
case "$(uname -m)" in
  arm64|aarch64) architecture=arm64 ;;
  x86_64|amd64) architecture=x86_64 ;;
  *) printf 'mcp-relay supports ARM64 and x86_64.\n' >&2; exit 1 ;;
esac

asset="mcp-relay-$platform-$architecture"
command -v gh >/dev/null || { printf 'Private releases require GitHub CLI: install gh and run gh auth login.\n' >&2; exit 1; }
if [ "$version" = latest ]; then
  release_path="repos/$repository/releases/latest"
else
  [[ "$version" =~ ^v?[0-9]+\.[0-9]+\.[0-9]+([.+-][0-9A-Za-z.-]+)?$ ]] || { printf 'Invalid MCP_RELAY_VERSION.\n' >&2; exit 1; }
  version="v${version#v}"
  release_path="repos/$repository/releases/tags/$version"
fi

work=$(mktemp -d)
staged=
trap 'rm -rf "$work"; if [ -n "$staged" ]; then rm -f "$staged"; fi' EXIT

gh api "$release_path" --jq ". as \$release | [\$release.tag_name, ([.assets[] | select(.name == \"checksums.txt\") | .id] | if length == 1 then .[0] else error(\"checksums missing or ambiguous\") end), ([.assets[] | select(.name == \"$asset\") | .id] | if length == 1 then .[0] else error(\"binary missing or ambiguous\") end)] | @tsv" > "$work/release"
IFS=$'\t' read -r version checksum_id binary_id < "$work/release"
[[ "$checksum_id" =~ ^[0-9]+$ && "$binary_id" =~ ^[0-9]+$ ]] || { printf 'Invalid release metadata.\n' >&2; exit 1; }
gh api "repos/$repository/releases/assets/$checksum_id" -H 'Accept: application/octet-stream' > "$work/checksums.txt"
gh api "repos/$repository/releases/assets/$binary_id" -H 'Accept: application/octet-stream' > "$work/$asset"

expected=$(awk -v asset="$asset" '$2 == asset || $2 == "*" asset { print $1 }' "$work/checksums.txt")
[[ "$expected" =~ ^[0-9a-fA-F]{64}$ ]] || { printf 'Release checksum missing or ambiguous.\n' >&2; exit 1; }
if command -v sha256sum >/dev/null; then
  actual=$(sha256sum "$work/$asset" | awk '{ print $1 }')
else
  actual=$(shasum -a 256 "$work/$asset" | awk '{ print $1 }')
fi
[ "$actual" = "$expected" ] || { printf 'Checksum mismatch; existing installation was preserved.\n' >&2; exit 1; }

mkdir -p "$install_dir"
staged=$(mktemp "$install_dir/.mcp-relay-install.XXXXXX")
cp "$work/$asset" "$staged"
chmod 755 "$staged"
mv -f "$staged" "$install_dir/mcp-relay"
staged=
printf 'Installed mcp-relay %s in %s\n' "$version" "$install_dir"
case ":$PATH:" in
  *":$install_dir:"*) ;;
  *) printf 'Add this directory to PATH: %s\n' "$install_dir" ;;
esac
printf 'Next: mcp-relay init\nUpdate: mcp-relay update\n'
