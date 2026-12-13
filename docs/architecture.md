# Runtime boundaries

The binary has three roles: CLI, long-running daemon, and credential-header
helper. They share configuration and vault code. There is no unauthenticated
management HTTP API. Configuration changes require local account access and an
explicit service restart.

`server` mounts rmcp's Streamable HTTP service in Axum. Middleware validates Host,
rejects browser origins, and compares bearer credentials in constant time.
`gateway` applies request cancellation, deadlines, and immediate overload
rejection before selecting an upstream. It fans catalogue requests out to all
upstreams concurrently, each with its own 15-second bound, so one hanging
upstream or one over-long name drops only its own items. A list request whose
`_meta` carries `dev.mcp-relay/upstream` is scoped to that upstream and fails
instead of returning an empty list. `catalogue` bounds pagination and detects
cursor cycles. `naming` owns the reversible relay names and URIs. `upstream`
owns each SDK running service and child process. SDK response caching is
disabled on shared upstream connections so cached catalogues cannot conceal
upstream failures or authorization changes.

Provider error strings are treated as untrusted data. They are never logged:
only the requesting client receives the upstream's JSON-RPC code with a message
stripped of control characters and capped at 512 characters. `data` is dropped
except where the specification makes it normative: `elicitations` on -32042 and
`uri` on -32002, rewritten to the relay resource URI. Hop-level codes -32022,
-32021 and -32020 become relay errors. Relay-originated errors carry a
`data.relay` kind instead, so clients can tell a rejected request from an
outage.

Resources are wrapped as `mcp-relay://<upstream>/?uri=<uri>`. Templates use a
raw form, `mcp-relay://<upstream>/raw/<template>`, because RFC 6570 expansion
inside a percent-encoded query would break: everything after `raw/` reaches the
upstream verbatim, so a client can expand the template and still route by
upstream.

`run` is an rmcp Streamable HTTP client of the running daemon, not a second
gateway. Routing, permits, deadlines, URI wrapping and error sanitising stay in
the daemon, and no stdio child or OAuth refresher is started per invocation. It
sends the scope key on every list, maps relay error kinds to stable exit codes,
and reads the relay bearer from the vault straight into its auth header.

Upstream connections are shared by one local identity. This is why legacy
callbacks, subscriptions, list-changed notifications, logging levels and task
state are not multiplexed. Those features need a deliberate client/session
ownership design before being exposed. Multi round-trip input requests are
stateless, so they pass through as `input_required` results when the request
declares the matching capability. Forwarded requests drop the downstream's
lifecycle, identity, relay and progress-token `_meta`; upstreams see the relay's
own client identity, and progress is re-addressed to the downstream's token.
Upstream instructions are not merged into the relay's, because they would
place untrusted text in agent context.

`credentials` handles masked or explicitly requested stdin input. `login` stages
OAuth credentials in memory and commits them to the vault only after successful
authorization, so a failed login cannot replace a valid credential. SDK refresh
uses the encrypted CredentialStore and a cross-process refresh guard.

`vault` uses a standard authenticated-encryption implementation, never custom
cryptographic primitives. Credential plaintext is zeroized where application
buffers allow it. SDK token types and process environments necessarily retain
some plaintext while in use. `storage` owns atomic owner-only writes and file
locks. `service` owns platform-specific lifecycle definitions.

Dependencies serve explicit boundaries: rmcp for MCP/OAuth; Tokio and tokio-util
for async ownership; Axum and reqwest for inbound/outbound HTTP; clap for CLI;
serde, serde_json, toml and url for typed boundaries; RustCrypto, getrandom,
subtle and zeroize for secret handling; keyring for Keychain; fs2 for OS-backed
locking; rpassword for terminal input; tracing for diagnostics; anyhow for
application errors. Runtime dependencies and module sizes have tested ceilings.

The product assumes a trusted local account, configured upstream executables,
and a private loopback interface. It is not an executable sandbox or a shared
team credential broker. API permissions and client approval prompts remain
separate from gateway authentication.
