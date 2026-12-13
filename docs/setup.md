# Setup

A Rust CLI and local MCP daemon. Configure upstream servers and authenticate once
in the relay. Point agents and SDKs at `http://127.0.0.1:7811/mcp`.

There is no dashboard, database service, or hosted control plane. The official
[`rmcp`](https://github.com/modelcontextprotocol/rust-sdk) crate owns protocol
negotiation, transport, OAuth, and cancellation. The application targets MCP
`2026-07-28` and negotiates older supported revisions.

## Native setup

```sh
curl -fsSL https://raw.githubusercontent.com/rhighs/mcp-relay/main/install.sh | sh
```

The installer downloads the release binary for macOS or Linux on ARM64 or
x86_64, verifies it against the release's SHA-256 checksums, and installs it into
`~/.local/bin`. On macOS it then runs `init` and `service install`. Set
`MCP_RELAY_NO_PROMPT=1` to install the binary only, `MCP_RELAY_VERSION` to pin a
release, or `MCP_RELAY_INSTALL_DIR` to choose another directory. To build from a
checkout instead:

```sh
cargo install --path . --locked
mcp-relay init
mcp-relay add vercel --url https://mcp.vercel.com --auth oauth
mcp-relay auth login vercel
mcp-relay service install
mcp-relay doctor
```

On macOS the service uses launchd: it starts when you log in after a reboot and
restarts after a crash. The vault master key is stored in macOS Keychain. It does
not run before login or while the Mac is asleep.

Linux uses a systemd user service and requires a separate master-key file. To run
before login, enable user lingering using your system's administrator workflow.

```sh
mcp-relay keygen --out /private/location/relay.key
export MCP_RELAY_VAULT_KEY_FILE=/private/location/relay.key
mcp-relay init
mcp-relay service install
```

`serve` runs in the foreground. `service restart` applies configuration and login
changes. `service uninstall` removes the service and retains configuration and
credentials. Restart only when clients are idle; interrupted calls are not replayed.

## Manage servers

```sh
mcp-relay add namecheap --url https://mcp.namecheap.com/mcp --auth oauth
mcp-relay auth login namecheap
mcp-relay add github --url https://api.githubcopilot.com/mcp/ --auth bearer
mcp-relay auth set github
mcp-relay add local --command /absolute/path/to/mcp-server -- --some-argument
mcp-relay auth set local --env PROVIDER_API_KEY
mcp-relay list
mcp-relay remove local
```

Secret entry is masked. For automation, use `auth set NAME --stdin` to read from
a pipe or secret manager. Secrets are not accepted as command arguments. Stdio
servers inherit only `PATH`, `HOME`, `TMPDIR`, and `LANG`, plus their own encrypted
environment entries. Their runtime must be installed on the machine or in a
derived container image. Use absolute executable paths for background services.

OAuth supports provider discovery, dynamic client registration, PKCE, state and
issuer validation, encrypted persistence, and automatic refresh through rmcp.
Use `--client-id` for a provider with pre-registration and `--scope` to specify
scopes. Provider grants belong to the relay; existing harness logins are separate.
`auth logout NAME` deletes local credentials, not the provider's authorization.
Revoke the provider grant in its account settings when necessary.

## Connect clients and SDKs

Run `mcp-relay client-config` for a Codex configuration entry. It uses an
`http_headers_helper` that obtains the local bearer from the vault; no token is
embedded in the harness config. Keep the binary at the displayed absolute path.
The helper includes the selected home and optional master-key-file path.

Any MCP SDK with Streamable HTTP can use `/mcp` and an `Authorization: Bearer …`
header. Trusted client bootstrap code can run `mcp-relay credential-header` and
parse its JSON in memory. That command deliberately emits a credential: do not
log its output or put it in source control. Clients without HTTP support need a
transport adapter; the daemon itself exposes HTTP only.

Tools and prompts are namespaced: `vercel__list_teams`, `github__list_issues`.
Resources receive reversible `mcp-relay://SERVER/?uri=…` identifiers. Each client
retains its own approval policy. Possession of the local bearer grants access to
all configured upstreams; this is a single-user gateway, not a tenant boundary.

## Use tools from a shell

`mcp-relay run` turns MCP operations into shell commands, for scripts and for
agents without MCP support. It is an MCP client of the running daemon, not a
second gateway: it reads the local bearer from the vault and never takes it from
arguments or the environment. It starts no server; when the daemon is down it
exits 6.

```text
mcp-relay run [--json] [--timeout SECS] [SERVER [OP [TARGET] [BODY] [--PROP VALUE]...]]
```

```sh
mcp-relay run
mcp-relay run github
mcp-relay run github tools
mcp-relay run github call search_issues --help
mcp-relay run github call search_issues --query bug --limit 5
mcp-relay run github call create_issue '{"title":"x"}' --repo demo
mcp-relay run github prompt summarize --topic release
mcp-relay run --json github read 'file:///notes.md'
mcp-relay run github complete 'repo://{owner}/{name}' owner rh
```

With no server, `run` lists the configured servers without a network call. With
a server and no op, it prints that server's tools, prompts and resources. Ops are
`tools [TOOL]`, `call TOOL`, `prompts`, `prompt NAME`, `resources`, `templates`,
`read URI` and `complete PROMPT|TEMPLATE ARGUMENT [PREFIX]`; each also accepts
its MCP method name, such as `tools/call`. `read` takes the upstream's own URI or
an `mcp-relay://` URI for the same server. `complete` treats a reference that
contains `://` as a resource template and anything else as a prompt.

`call TOOL --help` and `prompt NAME --help` build flags from the live schema.
Flag values may start with `-`, such as `--offset -5`. A body is an inline JSON
object, or `-` to read one object from stdin; flags override its top-level keys,
and the merged arguments must leave room for the request envelope within the
relay's 1 MiB limit. Every call and prompt, including one with no arguments or
only a stdin body, is looked up and its required keys are checked after the
merge; the upstream validates the rest.

`--json` and `--timeout` go before SERVER. Everything after SERVER reaches the
op, so a tool's own `--json` or `--timeout` flag passes through, and a server
named like an op, such as `call`, still works: `mcp-relay run call tools`.
`--timeout` takes 1 to 86400 seconds. Text output strips the server prefix and
prints native URIs; `--json` prints one compact line of the MCP result type,
and every error, including usage and config failures, as one JSON line on
stderr.

Secrets never go in arguments. A property marked `writeOnly` or
`format: password` is refused as a flag and in an inline body; pass it only in a
body read from stdin, for example from a secret manager:

```sh
pass show demo/token | jq -R '{token: .}' | mcp-relay run demo call login -
```

Argument values never appear in errors or logs, which name keys only.

| exit | meaning |
| --- | --- |
| 0 | success |
| 1 | internal or local failure, such as config or vault I/O |
| 2 | usage: unknown server, tool, prompt or flag, bad value, missing argument, secret in argv |
| 3 | the tool returned `isError: true`; the result is still printed |
| 4 | rejected by the relay or upstream; not retryable as is |
| 5 | transient: busy, timeout, cancelled, unavailable or connection lost after the session started; the call may have run |
| 6 | relay unreachable or unauthorised before a session started |
| 7 | unsupported: task or `input_required` results |
| 130 | interrupted |

The codes are a stable contract. Nothing is retried automatically: after exit 5
a call with side effects may already have taken effect. `run` declares no
sampling, elicitation or roots capability, so a tool that needs input exits 7.

## Encrypted vault

Default state: `~/.config/mcp-relay`, overridable with `--home` or
`MCP_RELAY_HOME`. Config contains server addresses, authentication mode, and
process arguments. Never put credentials in URLs or process arguments.

Vault entries use RustCrypto XChaCha20-Poly1305 with fresh cryptographically
random nonces. Authenticated associated data binds credentials to the upstream
name and address or command. Files are replaced atomically with owner-only
permissions. Cross-process locks coordinate configuration changes and OAuth
refresh. The local relay bearer is encrypted too.

macOS stores the 256-bit master key separately in Keychain. Containers and Linux
read a 32-byte owner-only key file selected by `--vault-key-file` or
`MCP_RELAY_VAULT_KEY_FILE`. Keep that key outside the data directory and backups
of the ciphertext. Losing the key requires reauthorizing servers. This protects
stored credentials; it does not isolate secrets from an already compromised
user account, process memory inspection, or an authorized upstream server.

## Container setup

Build locally and initialize the two separate Docker volumes:

```sh
docker build -t mcp-relay:local .
docker compose run --rm init
docker compose up -d
docker compose exec relay status
```

The one-shot init container creates the master key only when absent, initializes
state, and assigns both volumes to UID 1000. The daemon then runs as that
unprivileged user with a read-only root filesystem, dropped capabilities, and a
read-only key volume separate from its data volume. This avoids host UID mapping
differences on Docker Desktop and Colima. The key volume contains a plaintext
owner-only master key; it is not an encrypted external secret manager. Back it
up separately from data, and treat access to the Docker daemon as privileged.

The host publishes the port only on loopback. `unless-stopped` restarts the
container with Docker; Docker itself must start after reboot. On macOS, native
launchd mode avoids depending on a container VM. Choose one deployment mode for
the default port, or set `MCP_RELAY_PORT` for a different container host port.

Bearer and stdio credentials can be configured through `docker compose run --rm
relay auth set …`. Browser OAuth is intended to run natively: container loopback
callbacks do not reach the host browser. For container browser credentials,
prepare state with the native CLI using an explicit key file, then copy that
state and key into their separate volumes. Do not share one state directory
between simultaneously running daemons. Container root and anyone with Docker
administration access can access the mounted key and runtime credentials.

## Supported protocol surface

HTTP and stdio upstreams; tools/list and tools/call; prompts/list and prompts/get;
resources/list, resources/templates/list and resources/read; completion/complete
for prompt arguments and resource templates; progress notifications for calls in
flight. Catalogues query upstreams concurrently, each bounded by 15 seconds or
the operation timeout, whichever is shorter. A connection still starting when
that budget ends keeps starting in the background, for up to 15 seconds, so a
later request can use it. Upstream pagination is collected
with item and page bounds. An unavailable upstream, or an item whose relay name
exceeds 128 characters, is omitted from catalogues, with diagnostics in the log;
direct calls surface an error. Set the `_meta` key `dev.mcp-relay/upstream` on a
list request to list one upstream; that request fails rather than returning an
empty list when the upstream is unavailable. Calls are never automatically
retried by the relay.

Resources are addressed as `mcp-relay://<upstream>/?uri=<uri>`, including
resource links in tool results and prompt messages. Resource templates are
addressed as `mcp-relay://<upstream>/raw/<template>`; everything after `raw/`
reaches the upstream verbatim, so expanded templates route correctly.

Upstream JSON-RPC errors keep their code. Their message loses control
characters and is capped at 512 characters. Their `data` is dropped, except
`data.elicitations` on -32042 and `data.uri` on -32002, which is rewritten to
the relay resource URI. Upstream -32022, -32021 and -32020 errors concern the
relay's own connection and come back as `unsupported` or `unavailable` relay
errors.
Relay errors carry `data.relay`: `busy`, `timeout`, `cancelled`, `unavailable`,
`unsupported` or `unknown_upstream`.

Progress notifications from an upstream reach the downstream under the
downstream's own progress token; updates that do not increase are dropped. Multi
round-trip requests pass through statelessly: elicitation, sampling and roots
reach clients only as 2026-07-28 `input_required` results, and only when the
request `_meta` declares the matching client capability. The relay mirrors those
capabilities upstream and no others, and the client's retry with
`inputResponses` and `requestState` is forwarded unchanged. Forwarded requests
drop the downstream's lifecycle and identity `_meta`.

Not exposed, and why:

- Tasks: task lifetimes outlast relay deadlines and restarts, and every task ID
  would need rewriting. A task result is reported as `unsupported`.
- Subscriptions and list-changed notifications: each listener needs a
  long-lived, bounded fan-out to every upstream with cleanup on both sides.
- Legacy 2025-11-25 server-to-client requests: one upstream connection is shared
  by all clients, so a request could reach the wrong client.
- Logging: the level is shared global state and log text is untrusted.
- Upstream instructions: untrusted upstream text would enter agent context.
- Relay-side pagination: each aggregate catalogue is returned in one page.

Use direct connections for servers that require those features. This is a
tested protocol subset, not a claim of implementing every optional MCP feature.

Requests require the relay bearer. Origin-bearing requests and unexpected Host
headers are rejected. Browser SDK access is intentionally unsupported. The
default limits are 32 active operations, 60 seconds per operation, a 1 MiB HTTP
request body, 64 upstreams, and bounded catalogue sizes. These are reliability
limits, not measured throughput claims.

## Verify

```sh
cargo install cargo-deny --version 0.20.2 --locked
cargo install rumdl --version 0.1.42 --locked
cargo install ast-grep --version 0.51.3 --locked
go install github.com/rhysd/actionlint/cmd/actionlint@v1.7.12
export PATH="$(go env GOPATH)/bin:$PATH"
scripts/check
docker build -t mcp-relay:local .
scripts/container-check
```

The gate rejects code comments with ast-grep, then checks formatting, Clippy,
default/minimal feature builds, real HTTP/stdio acceptance, property tests,
structural guards, documentation, licences, and dependency advisories. CI uses
the same gate on Linux and macOS and a separate container smoke lane. See
[validation](validation.md) for tested and unverified platform behaviour.
