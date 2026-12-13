# Validation record

Last run on 2026-12-13 on an Apple Silicon Mac with Rust 1.93.1 and rmcp 3.13.0
from Cargo.lock. No throughput or production-readiness benchmark claim is made.

## Automated checks

`scripts/check` runs 122 tests: 75 unit and property tests, 38 acceptance tests,
six structural guard tests, and three installer tests. Property tests generate
arbitrary URI and ciphertext inputs, credential round trips, and arbitrary
schemas and argument vectors for `run`.

The acceptance suite uses real local rmcp HTTP servers, child stdio processes,
the CLI, the daemon, and filesystem persistence. Its local OAuth provider models
the external authorization boundary; it exercises the real SDK OAuth client.

Covered behaviours:

- MCP 2026-07-28 discovery and 2025-11-25 initialization.
- HTTP/stdio aggregation, colliding names, multi-page upstream catalogues, tool
  errors, prompts, namespaced resource reads, resource links, resource
  templates, completion, progress, `input_required` pass-through, scoped
  catalogues, and forwarded upstream error codes.
- Concurrent catalogues past hanging upstreams and over-long names, scoped
  catalogues that report their upstream's failure, sanitised upstream error
  messages and relay error kinds, removal of downstream lifecycle `_meta`, and
  reconnection after a stdio upstream exits.
- `mcp-relay run`: server listing, scoped catalogues, calls from flags, inline
  bodies and stdin, flags generated from tool and prompt schemas, secret
  properties refused outside stdin, suggestions for unknown names, prompts,
  completion for prompts and templates, native and wrapped resource URIs, JSON
  output parsed back into rmcp types, and the exit-code contract for tool
  errors, usage errors, timeouts and a stopped relay.
- Bearer authentication, Origin and Host rejection, body-size enforcement,
  overload rejection, deadlines, cancellation, and upstream failure isolation.
- Shutdown draining in-flight requests, and service reinstall and uninstall
  against a stubbed service manager.
- OAuth registration, PKCE, invalid-state rejection, encrypted token persistence,
  expiry/refresh, and daemon restart with refreshed credentials.
- Provider error messages and stdio stderr cannot leak credential-shaped text
  into daemon logs.
- Secret stdin handling, encrypted stdio environment injection, absence of
  unrelated ambient credentials, idempotent setup, and reserved names.
- Vault confidentiality, changed-binding rejection, tamper detection, incorrect
  keys, permissions, removal, and durable reopening.
- Installer checksum verification against a local release directory, rejection
  of mismatched and ambiguous checksums, and preservation of the previous binary.
- Module/dependency ceilings, comment-free TOML, guard boundary cases, missing
  gate steps, and the comment ban reaching the extensionless gate scripts.

Formatting, Clippy with warnings as errors, default/minimal feature checks,
Rustdoc, Markdown, workflow and shell syntax, and cargo-deny advisories,
licences, sources and build-script allowlist pass. The one ignored advisory,
RUSTSEC-2026-0543, marks chrono as unmaintained; it arrives only through rmcp's
OAuth dependency. Dependency duplication warnings are retained for review.

CI runs the same gate on Linux and macOS, plus a container lane that validates
`compose.yaml`, builds the image, and runs `scripts/container-check`.

## Live native checks

On 2026-12-13 the launchd service was installed with a fresh Keychain-backed
vault and reported healthy. A Streamable HTTP client authenticated with the local
bearer listed the namespaced context7 tools through the relay.

On 2026-10-27, browser OAuth completed for Vercel and Namecheap and a bearer was
imported for Endurance. A read-only catalogue through the relay contained 164
Endurance, 12 Namecheap, and 238 Vercel tools; Vercel `list_teams` and Namecheap
`domains_list` succeeded. After the daemon was killed, launchd brought a new
process to health in 1.53 seconds. No deployment or DNS change was performed.

## Platform limits

macOS login startup is configured; physical reboot and login behaviour remains
unexercised. Sleep suspends the daemon. The Linux systemd user-service definition
is supplied but has not been installed on a real systemd user session.

The container runs as a non-root daemon with separate data and key volumes, a
read-only key mount, authenticated health, restart persistence, and an
`unless-stopped` restart policy. Docker itself must start on boot. Browser OAuth
callbacks are a native-mode workflow.

Tasks, subscriptions, legacy server-to-client requests, list-changed
notifications, logging, and upstream instructions are excluded and not
advertised. This is not
an independent MCP conformance certification or security audit.
