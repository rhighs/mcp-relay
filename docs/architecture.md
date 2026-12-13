# Runtime boundaries

The binary has three roles: CLI, long-running daemon, and credential-header
helper. They share configuration and vault code. There is no unauthenticated
management HTTP API. Configuration changes require local account access and an
explicit service restart.

`server` mounts rmcp's Streamable HTTP service in Axum. Middleware validates Host,
rejects browser origins, and compares bearer credentials in constant time.
`gateway` applies request cancellation, deadlines, and immediate overload
rejection before selecting an upstream, and fans catalogue requests out to
upstreams concurrently. `catalogue` bounds pagination and detects
cursor cycles. `upstream` owns each SDK running service and child process.
SDK response caching is disabled on shared upstream connections so cached
catalogues cannot conceal upstream failures or authorization changes. Provider
error strings are treated as untrusted data: they are never logged, and only
the requesting client receives the upstream's error code with a sanitised,
capped message.

Upstream connections are shared by one local identity. This is why callbacks,
sampling, roots, subscriptions, and task state are not multiplexed. Those
features need a deliberate client/session ownership design before being exposed.
Multi round-trip input requests are stateless, so they pass through as
`input_required` results. Forwarded requests drop the downstream's lifecycle
and identity `_meta`; upstreams see the relay's own client identity.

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
