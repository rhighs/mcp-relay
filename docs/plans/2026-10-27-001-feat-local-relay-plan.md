# Local MCP relay

Build a Rust CLI and daemon for a single local user. Each harness or SDK connects
once to the relay; upstream configuration and credentials belong to the relay.

1. R1: Use official rmcp transports and protocol models, including the current
   stable MCP revision and negotiated backward compatibility. Advertise only
   implemented capabilities. No custom JSON-RPC implementation.
2. R2: Aggregate tools and prompts with upstream namespaces. Route static resources
   through reversible namespaced URIs. Preserve annotations and tool errors.
3. R3: Support HTTP and spawned stdio upstreams. Never send inbound authentication
   to upstreams. Bound concurrency and operation time; do not retry mutations.
4. R4: Store credentials with authenticated encryption, a fresh random nonce per
   write, and a master key outside the ciphertext directory. Bind each entry to
   its upstream identity. Use macOS Keychain or a separately mounted container
   key. Fail closed for corrupt entries, unavailable keys, and wrong permissions.
5. R5: Use the SDK for OAuth discovery, registration, PKCE, state and issuer
   validation, refresh, and secure credential persistence. CLI secret entry is
   masked and never accepted on the command line.
6. R6: Provide a foreground daemon, native launchd/systemd user service, and a
   container with durable storage and restart policy. Prove restart persistence
   without rebooting the user's machine.
7. R7: Keep a CLI with discoverable help, server CRUD, login, diagnostics, and
   service lifecycle commands. No dashboard or external control plane.
8. R8: Provide one local/CI gate with unit, property, protocol, acceptance,
   structural, documentation, licence, and advisory checks. Exercise real local
   upstream processes, HTTP servers, and encrypted storage. Treat unrun checks
   as unverified.

The applicable standards are the accepted general/code-style,
general/engineering-practices, and general/rust standards in
superaligned-to/guidelines. No benchmark claim is made without oha measurements.

The initial supported protocol surface excludes sampling, elicitation,
subscriptions, tasks, resource templates, completion, and notification fan-out.
Each upstream is connected as an independent client without those capabilities.
Clients requiring them must use a direct connection. This avoids pretending a
shared upstream session has one downstream client's identity or callbacks.
