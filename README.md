<h1 align="center">mcp-relay</h1>

<p align="center">
  <b>A local MCP server aggregator for all your agents.</b><br>
  Log in to your MCP servers once. Every harness, SDK, and shell script on your machine then uses
  them through one endpoint, with credentials kept in an encrypted vault.
</p>

<p align="center">
  <a href="https://github.com/rhighs/mcp-relay/actions/workflows/check.yaml"><img alt="Check" src="https://github.com/rhighs/mcp-relay/actions/workflows/check.yaml/badge.svg"></a>
  <a href="https://github.com/rhighs/mcp-relay/releases/latest"><img alt="Release" src="https://img.shields.io/github/v/release/rhighs/mcp-relay"></a>
  <a href="LICENSE"><img alt="License: MIT" src="https://img.shields.io/badge/license-MIT-blue"></a>
  <img alt="Rust 1.93+" src="https://img.shields.io/badge/rust-1.93%2B-orange">
  <img alt="macOS, Linux and Windows" src="https://img.shields.io/badge/platform-macOS%20%7C%20Linux%20%7C%20Windows-lightgrey">
</p>

<p align="center">
  <a href="#install">Install</a> ·
  <a href="#add-servers">Add servers</a> ·
  <a href="#connect-agents">Connect agents</a> ·
  <a href="#call-tools-from-a-shell">Shell</a> ·
  <a href="#security">Security</a> ·
  <a href="#protocol-support">Protocol</a>
</p>

## Install

```sh
curl -fsSL https://raw.githubusercontent.com/rhighs/mcp-relay/main/install.sh | sh
```

On Windows, in PowerShell:

```powershell
irm https://raw.githubusercontent.com/rhighs/mcp-relay/main/install.ps1 | iex
```

The installer downloads the release binary for your platform, checks its SHA-256 checksum, and
installs it to `~/.local/bin` (`%LOCALAPPDATA%\Programs\mcp-relay` on Windows, added to your user
`PATH`). On macOS and Windows it also creates the vault and starts the background service. Update
with `mcp-relay update`.

> [!NOTE]
> Linux keeps the vault key in a separate file. Create it before setup:
>
> ```sh
> mcp-relay keygen --out ~/.config/mcp-relay.key
> export MCP_RELAY_VAULT_KEY_FILE=~/.config/mcp-relay.key
> mcp-relay init && mcp-relay service install
> ```

<details>
<summary>Installer options, building from source, and Docker</summary>

| Variable | Effect |
| --- | --- |
| `MCP_RELAY_NO_PROMPT=1` | install the binary only, skip setup |
| `MCP_RELAY_VERSION=v0.3.0` | install a specific release |
| `MCP_RELAY_INSTALL_DIR=DIR` | install somewhere other than the default directory |
| `MCP_RELAY_NO_MODIFY_PATH=1` | Windows only: leave the user `PATH` unchanged |

In PowerShell, set them first, for example `$env:MCP_RELAY_NO_PROMPT = '1'`.

From a checkout:

```sh
cargo install --path . --locked
mcp-relay init
mcp-relay service install
```

With Docker, using separate volumes for the key and the data:

```sh
docker build -t mcp-relay:local .
docker compose run --rm init
docker compose up -d
docker compose exec relay status
```

The container runs as an unprivileged user on a read-only filesystem and publishes the port on
loopback only. Browser OAuth logins need the native CLI, because the container cannot receive the
browser callback.

On Windows, the background service is a per-user Task Scheduler task named `mcp-relay` that starts
at logon and restarts within a minute after a crash; it needs no administrator rights. Its log is
`service.log` in the relay home, `%LOCALAPPDATA%\mcp-relay`. If you use `--vault-key-file`, keep the
key file inside your user profile.

</details>

### Agent setup prompt

Paste this into any coding agent:

```text
Install mcp-relay with `curl -fsSL https://raw.githubusercontent.com/rhighs/mcp-relay/main/install.sh | sh`, add the MCP servers I name with `mcp-relay add`, and tell me which `mcp-relay auth` commands to run myself. Never ask me for a secret. Then run `mcp-relay service restart` and `mcp-relay doctor`, and connect my harness.
```

## Add servers

```sh
mcp-relay add vercel --url https://mcp.vercel.com --auth oauth
mcp-relay auth login vercel

mcp-relay add github --url https://api.githubcopilot.com/mcp/ --auth bearer
mcp-relay auth set github

mcp-relay add files --command /opt/homebrew/bin/npx -- -y @modelcontextprotocol/server-filesystem /Users/me/notes

mcp-relay service restart
mcp-relay doctor
```

HTTP servers use OAuth or a bearer token. Local servers run as a command, with secrets passed as
environment variables via `auth set NAME --env VAR`. On Windows, a bare command is looked up
through `PATH` and `PATHEXT`, so `.cmd` shims work:

```powershell
mcp-relay add files --command npx -- -y @modelcontextprotocol/server-filesystem C:\Users\me\notes
```

Use `mcp-relay list` and `mcp-relay remove NAME` to manage servers.

> [!TIP]
> Secret prompts are masked. In scripts, pipe the secret in with `auth set NAME --stdin`.
> Secrets are never accepted as arguments.

## Connect agents

```sh
mcp-relay client-config >> ~/.codex/config.toml

claude mcp add --transport http relay http://127.0.0.1:7811/mcp \
  --header "Authorization: $(mcp-relay credential-header | jq -r .Authorization)"
```

On Windows, append the `client-config` output to `%USERPROFILE%\.codex\config.toml`.

Any other MCP client or SDK connects to `http://127.0.0.1:7811/mcp` with the header printed by
`mcp-relay credential-header`. Tools are prefixed with their server name, for example
`github__list_issues` and `files__list_directory`.

> [!IMPORTANT]
> The Codex entry reads the token from the vault on each start. The Claude Code entry stores the
> token in Claude's config, so keep that file private.

## Call tools from a shell

`mcp-relay run` turns every MCP tool into a command, for scripts and for agents without MCP
support. Flags come from each tool's input schema.

```sh
mcp-relay run                                     # list configured servers
mcp-relay run github tools                        # list a server's tools and their arguments
mcp-relay run github call list_issues --help      # show one tool's flags
mcp-relay run github call list_issues --owner rhighs --repo mcp-relay
mcp-relay run --json github call get_me           # print the raw MCP result as JSON
```

Pass arguments as flags, as a JSON object, or as a JSON object on stdin. Flags override keys in
the JSON:

```sh
mcp-relay run github call list_issues '{"owner":"rhighs"}' --repo mcp-relay
pass show github/token | jq -R '{token: .}' | mcp-relay run demo call login -
```

> [!WARNING]
> Arguments marked as secrets in a tool's schema are refused as flags and inline JSON. Send them
> on stdin, as in the second example.

Other operations: `prompts`, `prompt NAME`, `resources`, `templates`, `read URI`, and
`complete REF ARG [PREFIX]`. `--json` and `--timeout SECS` go before the server name.

Each failure has its own exit code, so scripts can react without parsing output:

| Exit | Meaning |
| --- | --- |
| `0` | success |
| `1` | local failure, such as reading the config or vault |
| `2` | bad usage: unknown server, tool or flag, or a missing argument |
| `3` | the tool ran and reported an error; its output is still printed |
| `4` | the server rejected the call; retrying won't help |
| `5` | timeout or dropped connection; the call may have run |
| `6` | the relay isn't running; start it with `mcp-relay service install` |
| `7` | the tool needs interactive input, which `run` cannot provide |
| `130` | interrupted |

## Security

- **Loopback only.** The relay listens on `127.0.0.1:7811`, requires its bearer token, and rejects
  browser requests.
- **Encrypted vault.** Credentials are stored with XChaCha20-Poly1305 under `~/.config/mcp-relay`
  (`%LOCALAPPDATA%\mcp-relay` on Windows). On macOS the key lives in the Keychain, on Windows in
  Credential Manager; on Linux and in containers it is a separate key file.
- **Nothing forwarded.** Your clients' credentials never reach upstream servers, and local servers
  only see `PATH`, `HOME`, `TMPDIR`, `LANG`, and their own secrets. On Windows they see `PATH`,
  `PATHEXT`, `SYSTEMROOT`, `WINDIR`, `COMSPEC`, `USERPROFILE`, `APPDATA`, `LOCALAPPDATA`, `TEMP`,
  and `TMP` instead.
- **Single user.** Anyone with the relay token can use every configured server. It is a personal
  gateway, not a multi-tenant one.

## Protocol support

mcp-relay exposes MCP `2026-07-28` on the official
[`rmcp`](https://github.com/modelcontextprotocol/rust-sdk) SDK and maps every upstream revision
(`2024-11-05` through `2026-07-28`) onto it, while still negotiating older downstream clients.

| Supported | Not supported |
| --- | --- |
| Streamable HTTP and stdio servers | legacy HTTP+SSE transport (`2024-11-05`) |
| tools, prompts, resources, and resource templates | tasks |
| structured output, titles, icons, and annotations | subscriptions and list-changed notices |
| completion and progress notifications | legacy sampling and roots requests |
| `input_required` and legacy elicitation / `-32042` | logging |
| OAuth (discovery, DCR, PKCE, and refresh) | server instructions |

<details>
<summary>How requests are routed</summary>

- Catalogues query every server in parallel without SDK response caching, so lists are always live.
  A slow or broken server is left out and logged, and the others still answer.
- Resources are addressed as `mcp-relay://SERVER/?uri=URI` and templates as
  `mcp-relay://SERVER/raw/TEMPLATE`. Resource links and embedded resources are rewritten; URIs
  inside tool `structuredContent` are opaque JSON and stay unchanged.
- Server errors keep their JSON-RPC code (`RESOURCE_NOT_FOUND` maps to `INVALID_PARAMS` for
  `2026-07-28` clients). Messages are cleaned and capped at 512 characters.
- Legacy `elicitation/create` requests are parked in memory and returned as `input_required`. They
  can only be attributed when one call is in flight on that server (concurrent calls receive
  `cancel`), stop forwarding progress after the first park, and expire on restart or after the
  operation timeout. Legacy `-32042` URL elicitation errors map statelessly when the client
  declares `elicitation.url`.
- Servers that speak only the `2024-11-05` HTTP+SSE transport are not supported directly; wrap them
  as a stdio server (for example `npx mcp-remote`).
- A server that crashes reconnects on the next request (25 s connect timeout). Calls are never
  retried automatically.
- Default limits: 32 concurrent operations, 32 parked legacy elicitations, 60 seconds per
  operation, 1 MiB per request, and 64 servers.

</details>

## Development

```sh
scripts/check
```

The check runs the comment ban, formatting, Clippy, the unit, property, and acceptance tests,
Markdown and workflow linting, and `cargo deny`. CI runs it on Linux, macOS, and Windows, plus a
container smoke test. It needs [cargo-deny](https://github.com/EmbarkStudios/cargo-deny),
[rumdl](https://github.com/rvben/rumdl), [ast-grep](https://ast-grep.github.io), and
[actionlint](https://github.com/rhysd/actionlint).

---

<p align="center"><sub>MIT licensed. No telemetry.</sub></p>
