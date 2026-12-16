# mcp-relay

A local MCP server aggregator for macOS, Linux, and Windows. Log in to your MCP servers once, and
let every coding agent, SDK, and shell script on your machine reach them through one loopback
endpoint.

## Install

```sh
curl -fsSL https://raw.githubusercontent.com/rhighs/mcp-relay/main/install.sh | sh
```

On Windows, in PowerShell:

```powershell
irm https://raw.githubusercontent.com/rhighs/mcp-relay/main/install.ps1 | iex
```

The installer downloads the release binary for your platform, verifies its SHA-256 checksum, and
installs it to `~/.local/bin` (`%LOCALAPPDATA%\Programs\mcp-relay` on Windows, added to your user
`PATH`). By default it initializes credential storage as an owner-only JSON file
(`~/.config/mcp-relay/credentials.json`, mode `0600`) with no OS keychain prompts and starts the
background service. Update with `mcp-relay update`.

To use the encrypted vault backed by macOS Keychain, Windows Credential Manager, or a Linux key
file instead, pass `--vault` (or set `MCP_RELAY_VAULT=1`):

```sh
curl -fsSL https://raw.githubusercontent.com/rhighs/mcp-relay/main/install.sh | sh -s -- --vault
```

You can also opt into the encrypted vault with `mcp-relay init --vault` or
`mcp-relay service install --vault`.

> [!NOTE]
> With `--vault` on Linux, keep the vault key in a separate file before setup:
>
> ```sh
> mcp-relay keygen --out ~/.config/mcp-relay.key
> export MCP_RELAY_VAULT_KEY_FILE=~/.config/mcp-relay.key
> mcp-relay init --vault && mcp-relay service install
> ```

<details>
<summary>Installer options, building from source, and Docker</summary>

| Variable | Effect |
| --- | --- |
| `MCP_RELAY_NO_PROMPT=1` | install the binary only, skip setup |
| `MCP_RELAY_VAULT=1` | encrypt credentials in a vault backed by the OS keychain or key file |
| `MCP_RELAY_VERSION=v0.3.0` | install a specific release |
| `MCP_RELAY_INSTALL_DIR=DIR` | install somewhere other than the default directory |
| `MCP_RELAY_NO_MODIFY_PATH=1` | Windows only: leave the user `PATH` unchanged |

In PowerShell, set them first, for example `$env:MCP_RELAY_NO_PROMPT = '1'`.

From a local checkout:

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
docker compose exec relay mcp-relay status
```

The container runs as an unprivileged user on a read-only filesystem and publishes the port on
loopback only. Browser OAuth logins need the native CLI, because the container cannot receive the
browser callback.

On Windows, the background service is a per-user Task Scheduler task named `mcp-relay` that starts
at logon and restarts within a minute after a crash; it needs no administrator rights. Its log is
`service.log` in the relay home, `%LOCALAPPDATA%\mcp-relay`. If you use `--vault-key-file`, keep the
key file inside your user profile.

</details>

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

Use `mcp-relay list`, `mcp-relay auth status`, and `mcp-relay remove NAME` to manage servers and
credentials. Pass `--redirect-port PORT` to `mcp-relay auth login` when an OAuth provider requires a
fixed loopback callback port.

> [!TIP]
> Secret prompts are masked. In scripts, pipe the secret in with `auth set NAME --stdin`.
> Secrets are never accepted as arguments.

## Connect agents

```sh
mcp-relay client-config >> ~/.codex/config.toml
mcp-relay client-config --client claude
mcp-relay client-config --client claude-desktop
mcp-relay client-config --client agy
mcp-relay client-config --client opencode
```

On Windows, append the default `client-config` output to `%USERPROFILE%\.codex\config.toml`.

Claude Desktop and other stdio-only MCP clients can connect without embedded tokens by running the
stdio bridge (`mcp-relay stdio`), which reads the local relay access token from configured storage
automatically. Pass `--server NAME` (`mcp-relay stdio --server NAME`) to expose one configured
upstream directly without `NAME__` tool prefixes or `mcp-relay://` resource wrappers.

Any other MCP client or SDK connects to `http://127.0.0.1:7811/mcp` with the header printed by
`mcp-relay credential-header`. In flat mode (default), tools are prefixed with their server name,
for example `github__list_issues` and `files__list_directory`.

> [!IMPORTANT]
> The Codex and Claude Desktop entries read the token on each start. Clients that store static
> headers keep the token in their own config file, so keep those files private.

## Profiles

A profile names the servers, and optionally the tools, that one kind of job needs. Any agent that
connects through a profile sees only that slice of the relay, so an SRE agent can get logs and DNS
tools while an analytics agent gets product analytics.

```toml
[profiles]
sre = ["signoz", "cloudflare:dns_*"]
analytics = ["posthog"]
```

An entry is either a server name, which exposes all of that server's tools, or `server:glob`,
which exposes only the tools whose names match the glob. Globs support only the `*` wildcard.
Profile names use lowercase letters, digits, and hyphens; `health` is reserved and `+` is not
allowed.

Agents choose a profile in the URL:

| URL | Exposes |
| --- | --- |
| `http://127.0.0.1:7811/mcp` | every server |
| `http://127.0.0.1:7811/mcp/sre` | the `sre` profile |
| `http://127.0.0.1:7811/mcp/sre+analytics` | the union of `sre` and `analytics` |

The filter applies to tool listing and calls, prompts, resources, and progressive discovery alike.
Manage profiles from the CLI, and pass `--profile` to connect as one:

```sh
mcp-relay profile add sre signoz 'cloudflare:dns_*'
mcp-relay profile list
mcp-relay profile rm sre
mcp-relay client-config --profile sre
mcp-relay client-config --client claude-desktop --profile sre+analytics
mcp-relay stdio --profile sre
mcp-relay run --profile sre signoz tools
```

`mcp-relay remove NAME` also removes the server from every profile. `mcp-relay doctor` warns
about `server:glob` entries that match no tool on a connected server.

> [!NOTE]
> Profiles are an organizational filter, not a security boundary. Every profile shares the same
> relay access token and upstream logins, so any client holding the token can connect to any
> profile, or to `/mcp`.

## Progressive disclosure mode

When you connect many MCP servers, flat mode sends every upstream tool schema to every agent on
connect. Progressive disclosure mode replaces the flat `tools/list` catalogue with two main
meta-tools so agents discover servers and load full JSON schemas only for the tools they need:

- `search_tools` — list configured servers, search tools with compact parameter signatures, or
  inspect full JSON schemas on demand (`tool`, `tools`, or `include_schema: true`).
- `execute_tool` — execute any upstream tool (`server` + `tool`, or `server__tool`) through the
  relay's full forwarding pipeline.

Everything is configurable and toggleable in `config.toml` or via `mcp-relay config set`:

```sh
mcp-relay config set disclosure progressive
mcp-relay config set progressive.search_tool search_tools
mcp-relay config set progressive.execute_tool execute_tool
mcp-relay config set progressive.expose_list_servers true
mcp-relay config set progressive.expose_describe_tool true
mcp-relay config set progressive.allow_direct_calls false
mcp-relay config set progressive.pinned_tools endurance__ticket_get
mcp-relay config set upstreams.endurance.disclosure flat
mcp-relay config set upstreams.vercel.enabled false
mcp-relay config show
mcp-relay service restart
```

You can also toggle it via `mcp-relay init --disclosure progressive` (or `flat`), or override it
for a single foreground run with `mcp-relay serve --disclosure progressive`. Scoped list requests
(`dev.mcp-relay/upstream`) and `mcp-relay run` continue to work in all modes.

## Call tools from a shell

`mcp-relay run` turns every MCP tool into a command, for scripts and for agents without MCP
support. Flags come from each tool's input schema. Run with no arguments to list configured
servers, pass `SERVER tools` to list tools, pass `--help` after a tool name to inspect its flags,
or put `--json` before the server name to print raw MCP JSON:

```sh
mcp-relay run
mcp-relay run github tools
mcp-relay run github call list_issues --help
mcp-relay run github call list_issues --owner rhighs --repo mcp-relay
mcp-relay run --json github call get_me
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

Each failure has its own exit code, so scripts can react without parsing output (see
`mcp-relay run --help` for full syntax):

| Exit | Meaning |
| --- | --- |
| `0` | success |
| `1` | local or internal failure, such as reading the config or vault |
| `2` | bad usage: unknown server, tool, or flag, or a missing argument |
| `3` | the tool ran and returned `isError`; its output is still printed |
| `4` | rejected by the relay or upstream server; not retryable as is |
| `5` | timeout, dropped connection, or transient failure; the call may have run |
| `6` | relay unreachable or unauthorized; start the service or run `mcp-relay init` |
| `7` | unsupported by `run` or the relay (for example `input_required` or tasks) |
| `130` | interrupted |

## Security

- **Loopback only.** The relay listens on `127.0.0.1:7811`, requires its bearer token, and rejects
  browser requests.
- **Credential storage.** By default (`credentials = "file"` in `config.toml`), credentials live in
  an owner-only JSON file at `~/.config/mcp-relay/credentials.json` (`%LOCALAPPDATA%\mcp-relay` on
  Windows, mode `0600`), with no keychain prompts. With `--vault` (`credentials = "vault"`),
  credentials are encrypted with XChaCha20-Poly1305 using macOS Keychain, Windows Credential
  Manager, or a separate key file on Linux and containers.
- **Nothing forwarded.** Your clients' credentials never reach upstream servers, and local servers
  only see `PATH`, `HOME`, `TMPDIR`, `LANG`, and their own secrets. On Windows they see `PATH`,
  `PATHEXT`, `SYSTEMROOT`, `WINDIR`, `COMSPEC`, `USERPROFILE`, `APPDATA`, `LOCALAPPDATA`, `TEMP`,
  and `TMP` instead.
- **Outbound traffic.** mcp-relay contacts only configured upstream servers and, when you run
  `mcp-relay update`, the GitHub Releases API.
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

## Uninstall

Stop and remove the background service (this retains configuration and the encrypted vault):

```sh
mcp-relay service uninstall
```

To remove all remaining state:

- Delete the binary: `~/.local/bin/mcp-relay` on macOS and Linux, or
  `%LOCALAPPDATA%\Programs\mcp-relay` on Windows (and remove it from your user `PATH` if added).
- Delete the configuration and vault directory: `~/.config/mcp-relay` on macOS and Linux, or
  `%LOCALAPPDATA%\mcp-relay` on Windows.
- Delete the vault key: `to.superaligned.mcp-relay.vault` in macOS Keychain or Windows Credential
  Manager, or your key file on Linux (for example `~/.config/mcp-relay.key`).

## Development

```sh
scripts/check
```

See [AGENTS.md](AGENTS.md) for contributor conventions.

## License

Licensed under the [MIT License](LICENSE). Report issues or ask for help on
[GitHub Issues](https://github.com/rhighs/mcp-relay/issues).
