<p align="center">
  <img alt="mcp-relay: one MCP connection for every agent." src="assets/banner.png" width="100%">
</p>

<p align="center">
  <b>One local MCP connection for every agent.</b><br>
  mcp-relay connects your MCP servers once and serves them to every harness and SDK through a single
endpoint on your machine. Log in to Vercel, Cloudflare, or your own servers one time, and Claude
Code, Codex, and your custom agents all reach them with the same tools. Built in Rust on the
official MCP SDK, with credentials in an encrypted vault.
</p>

<p align="center">
  <a href="docs/setup.md">Setup</a> |
  <a href="docs/setup.md#connect-clients-and-sdks">Clients &amp; SDKs</a> |
  <a href="docs/setup.md#container-setup">Containers</a> |
  <a href="docs/architecture.md">Architecture</a> |
  <a href="docs/validation.md">Validation</a>
</p>

<p align="center">
  <sub>Works with Codex, Claude Code, Cursor, and any Streamable HTTP MCP client or SDK. MCP 2026-07-28 with negotiated support for older revisions.</sub>
</p>

## Install

macOS and Linux:

```sh
curl -fsSL https://raw.githubusercontent.com/rhighs/mcp-relay/main/install.sh | sh
```

On macOS the installer also creates the vault (master key in Keychain) and starts the background
service. For a binary-only install:

```sh
curl -fsSL https://raw.githubusercontent.com/rhighs/mcp-relay/main/install.sh | MCP_RELAY_NO_PROMPT=1 sh
export PATH="$HOME/.local/bin:$PATH"
mcp-relay init && mcp-relay service install
```

Update anytime with `mcp-relay update` (pass `--check` to compare versions without changing
anything). Linux keeps the vault key in a separate file; see [docs/setup.md](docs/setup.md). To
build from source, run `cargo install --path . --locked`.

## Agent setup prompt

Paste this into any agent with a shell (Claude Code, Codex, Cursor, OpenCode, Gemini CLI, etc.):

```text
Install and set up mcp-relay as my single local MCP endpoint:

1. Run `curl -fsSL https://raw.githubusercontent.com/rhighs/mcp-relay/main/install.sh | sh` and make sure `~/.local/bin` is on `PATH`.
2. Use `mcp-relay --help` (and subcommand `--help`) to add the MCP servers I name with `mcp-relay add`, then tell me which `mcp-relay auth login NAME` or `mcp-relay auth set NAME` commands to run myself. Never ask me to paste a secret into the chat or a command argument.
3. Run `mcp-relay service restart` and verify with `mcp-relay doctor`, then connect my harness: `mcp-relay client-config` for Codex, or `http://127.0.0.1:7811/mcp` with the bearer from `mcp-relay credential-header` for other clients. Report what was configured and whether a harness needs a restart.
```

## Features

- **One endpoint, every server:** HTTP and stdio MCP servers aggregate behind
  `http://127.0.0.1:7811/mcp`. Tools and prompts are namespaced by server (`vercel__list_teams`),
  and resources get reversible `mcp-relay://SERVER/?uri=…` identifiers.
- **Log in once:** OAuth with discovery, dynamic client registration, PKCE, and automatic refresh,
  plus masked bearer and environment-secret entry. Secrets are never accepted as command arguments.
- **Encrypted vault:** XChaCha20-Poly1305 with fresh nonces, each credential bound to its server.
  The master key lives in macOS Keychain or a separate key file, never next to the ciphertext.
- **Always running:** A launchd or systemd user service starts at login and restarts after a crash.
  `mcp-relay doctor` checks every upstream with read-only requests.
- **Safe by default:** Loopback only, constant-time bearer checks, browser origins rejected, client
  authorization never forwarded upstream, mutations never retried, and bounded concurrency,
  deadlines, and request sizes.
- **Native or container:** One Rust binary with verified self-updates, or a non-root, read-only
  container with separate data and key volumes (`docker compose`).

## Quickstart

```bash
mcp-relay add vercel --url https://mcp.vercel.com --auth oauth
mcp-relay auth login vercel

mcp-relay add github --url https://api.githubcopilot.com/mcp/ --auth bearer
mcp-relay auth set github

mcp-relay add local --command /absolute/path/to/mcp-server -- --some-argument
mcp-relay auth set local --env PROVIDER_API_KEY

mcp-relay service restart
mcp-relay list
mcp-relay doctor
```

## Connect clients

### Codex

`mcp-relay client-config` prints a ready entry for `~/.codex/config.toml`. Codex fetches the bearer
from the vault on demand, so no token is written into its config:

```toml
[mcp_servers.relay]
url = "http://127.0.0.1:7811/mcp"
http_headers_helper = "'/Users/you/.local/bin/mcp-relay' --home '/Users/you/.config/mcp-relay' credential-header"
```

### Any Streamable HTTP client or SDK

Point the client at `http://127.0.0.1:7811/mcp` and send the header that `mcp-relay
credential-header` prints as JSON. Read it in memory; do not log it or commit it.

```ts
import { execFileSync } from "node:child_process";
import { Client } from "@modelcontextprotocol/sdk/client/index.js";
import { StreamableHTTPClientTransport } from "@modelcontextprotocol/sdk/client/streamableHttp.js";

const headers = JSON.parse(execFileSync("mcp-relay", ["credential-header"], { encoding: "utf8" }));
const transport = new StreamableHTTPClientTransport(new URL("http://127.0.0.1:7811/mcp"), {
  requestInit: { headers },
});

const client = new Client({ name: "my-agent", version: "1.0.0" });
await client.connect(transport);
console.log((await client.listTools()).tools.map((tool) => tool.name));
```

## Documentation

- [docs/setup.md](docs/setup.md): Installation, managing servers, OAuth, clients and SDKs, the
  vault, containers, and the supported protocol surface.
- [docs/architecture.md](docs/architecture.md): Runtime roles, request handling, credential storage,
  and dependency boundaries.
- [docs/validation.md](docs/validation.md): What the automated and live checks cover, and known
  platform limits.

Contributions are welcome; run `scripts/check` before opening a pull request. No telemetry.
Apache-2.0 licensed; see [LICENSE](LICENSE).
