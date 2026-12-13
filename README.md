# mcp-relay

One local MCP endpoint for all your agents. Log in to your MCP servers once, and every harness and
SDK on your machine can use them.

[Setup](docs/setup.md) · [Architecture](docs/architecture.md) · [Validation](docs/validation.md)

## Install

```sh
curl -fsSL https://raw.githubusercontent.com/rhighs/mcp-relay/main/install.sh | sh
```

macOS and Linux. On macOS this also creates the vault and starts the background service; Linux
needs a key file first, see [setup](docs/setup.md). Update with `mcp-relay update`.

## Agent setup prompt

```text
Install mcp-relay with `curl -fsSL https://raw.githubusercontent.com/rhighs/mcp-relay/main/install.sh | sh`, add the MCP servers I name with `mcp-relay add`, and tell me which `mcp-relay auth` commands to run myself. Never ask me for a secret. Then run `mcp-relay service restart` and `mcp-relay doctor`, and connect my harness.
```

## Features

- One endpoint for HTTP and stdio servers, with tools namespaced by server.
- OAuth, bearer, and environment secrets, stored in an encrypted vault.
- A background service that starts at login and restarts after a crash.
- Loopback only; your clients' credentials are never forwarded upstream.
- `mcp-relay run` calls any tool from a shell, with flags built from its schema.

## Quickstart

```sh
mcp-relay add vercel --url https://mcp.vercel.com --auth oauth
mcp-relay auth login vercel
mcp-relay service restart
mcp-relay doctor
```

Connect Codex with the entry from `mcp-relay client-config`. Other clients use
`http://127.0.0.1:7811/mcp` with the header from `mcp-relay credential-header`.

Use tools from a shell, or from agents without MCP support:

```sh
mcp-relay run vercel tools
mcp-relay run vercel call list_teams --help
mcp-relay run --json vercel call list_teams
```

Exit codes and secret handling are in [setup](docs/setup.md#use-tools-from-a-shell).

Apache-2.0 licensed. No telemetry.
