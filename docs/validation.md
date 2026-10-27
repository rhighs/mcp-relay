# Validation record

Run on 2026-10-27 on an Apple Silicon Mac, Rust 1.93.1. The application uses rmcp
3.8.0 from Cargo.lock. The reviewed guidelines revision is
`33e124f207fe78437192901feca771baae147dcd`, matching the remote main branch at
verification. No throughput or production-readiness benchmark claim is
made.

## Automated application checks

The native suite contains 34 passing tests: 16 unit/property tests, 12 acceptance
tests, four structural guard tests, and two installer tests. Property tests generate arbitrary URI
and ciphertext inputs as well as credential round trips.

The acceptance suite uses real local rmcp HTTP servers, child stdio processes,
the CLI, the daemon, and filesystem persistence. Its local OAuth provider models
the external authorization boundary; it exercises the real SDK OAuth client.

Covered behaviours:

- MCP 2026-07-28 discovery and 2025-11-25 initialization.
- HTTP/stdio aggregation, colliding names, multi-page upstream catalogues, tool
  errors, prompts, and namespaced static resource reads.
- Bearer authentication, Origin and Host rejection, body-size enforcement,
  overload rejection, deadlines, cancellation, and upstream failure isolation.
- OAuth registration, PKCE, invalid-state rejection, encrypted token persistence,
  expiry/refresh, and daemon restart with refreshed credentials.
- Provider error messages cannot leak credential-shaped text into daemon logs.
- Secret stdin handling, encrypted stdio environment injection, absence of
  unrelated ambient credentials, idempotent setup, and reserved names.
- Vault confidentiality, changed-binding rejection, tamper detection, incorrect
  keys, permissions, removal, and durable reopening.
- Module/dependency ceilings, guard boundary cases, and missing gate steps.
- Upstream catalogue failures despite a provider-advertised cache TTL; the
  regression failed before disabling the SDK's upstream response cache.

Formatting, Clippy with warnings as errors, default/minimal feature checks,
Rustdoc, and cargo-deny advisories/licences/sources/build-script allowlist pass.
Dependency duplication warnings are retained for review rather than hidden.
Markdown, workflow, shell syntax, and Compose validation are in the same gate.

## Live native checks

The vault was initialized using macOS Keychain. Browser OAuth completed for
Vercel and Namecheap. The approved Endurance bearer was imported directly into
the encrypted vault without displaying it.

A read-only catalogue through the local relay contained 164 Endurance, 12
Namecheap, and 238 Vercel tools. Vercel list_teams and Namecheap domains_list
succeeded through the relay. No deployment or DNS change was performed.

The launchd job ran successfully. After deliberately killing the daemon, a new
process became healthy in 1.53 seconds. The LaunchAgent's persistent RunAtLoad
and KeepAlive settings were checked. A reinstall race was reproduced and fixed
with bounded bootstrap retries. Two consecutive service reinstalls completed
successfully and reported readiness before returning.

## Platform limits

The machine was not rebooted. macOS login startup is configured, while physical
reboot/login behaviour remains unexercised. Sleep suspends the daemon.

The Linux systemd user-service definition is supplied but has not been installed
on a real systemd user session here. Linux/macOS CI is configured, but the
organization disables Actions for this repository. No remote CI success is
claimed; release binaries are built locally.

The Linux ARM64 container built successfully. Its smoke test passed with a
non-root daemon, separate data/key volumes, a read-only key mount, authenticated
health, restart persistence, and an inspected unless-stopped restart policy.
An initial bind-mount permission failure under Colima motivated the named-volume
default.
The container requires Docker itself to start on boot. Browser OAuth callbacks
are a native-mode workflow; the container can use credentials prepared with the
same explicitly selected key and data directory.

Optional MCP sampling, elicitation, tasks, subscriptions, completion, resource
templates, and notification fan-out are excluded and not advertised. This is
not an independent MCP conformance certification or security audit.

## Release distribution

The v0.2.0 installer and updater use private GitHub releases. The installer uses
the existing gh login; the Rust updater also accepts GH_TOKEN or GITHUB_TOKEN.
SHA-256 and declared download size are checked before atomic binary replacement.
Tests reject corrupted, ambiguous and truncated distributions and preserve the
previous executable. Release builds cover macOS and Linux on ARM64 and x86_64.

All four v0.2.0 binaries compiled locally. The macOS and Linux ARM64 binaries
passed version smoke checks. macOS x86_64 execution requires Rosetta on this
host and was not exercised; Linux x86_64 execution and live private-release
installation/update checks were skipped at the user's request. The existing
native service remains on v0.1.0 because Keychain denied the new binary access
to the vault. Upgrading the running service requires local Keychain approval.

The latest stable specification was rechecked at the official MCP latest URL:
2026-07-28. The official Rust SDK latest release remains rmcp 3.8.0. Discovery
and older-client negotiation remain covered by the acceptance suite.
