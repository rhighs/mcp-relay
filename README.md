<p align="center">
  <img src="assets/banner.png" alt="Flowing connections through a sculptural gateway" width="100%">
</p>

<h1 align="center">One MCP connection for every agent.</h1>

Connect your services once. Every harness and SDK reaches them through one local
endpoint. Credentials stay in an encrypted vault, with the master key in macOS
Keychain or a separate container key volume.

One Rust binary. Runs quietly in the background. Starts when you log in and
recovers after a crash. No telemetry. Apache-2.0.

## Install

This repository is private for now. Sign in with `gh auth login`, then:

```sh
gh api repos/superaligned-to/mcp-relay/contents/install.sh -H 'Accept: application/vnd.github.raw+json' | bash
```

The authenticated curl equivalent keeps your token out of command arguments:

```sh
gh auth token | sed 's/^/Authorization: Bearer /' | curl -fsSL -H @- -H 'Accept: application/vnd.github.raw+json' https://api.github.com/repos/superaligned-to/mcp-relay/contents/install.sh | bash
```

```sh
mcp-relay init
mcp-relay add vercel --url https://mcp.vercel.com --auth oauth
mcp-relay auth login vercel
mcp-relay service install
```

Update with `mcp-relay update`. Check connections with `mcp-relay doctor`.
The installer and updater verify release binaries against SHA-256 checksums.

## Use it everywhere

Run `mcp-relay client-config` for Codex. Other HTTP MCP clients connect to
`http://127.0.0.1:7811/mcp` with the local bearer. Tools are namespaced by server.

Uses the latest stable MCP specification, **2026-07-28**, through the official
Rust SDK. Optional features that are not forwarded are documented explicitly.

[Setup and containers](docs/setup.md) · [Architecture](docs/architecture.md) ·
[Validation and limits](docs/validation.md)
