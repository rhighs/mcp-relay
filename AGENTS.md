# Agent instructions

Run `scripts/check` before finishing (requires `ast-grep`, `rumdl`, and `cargo-deny`). Code carries
no comments; put explanations in names, types, tests, or the commit message. Use single-line
conventional commit messages.

Keep protocol handling in rmcp; do not implement a competing JSON-RPC stack. Never log credentials
or forward client authorization to upstreams. Do not call mutating upstream tools as tests. Modules
stay at most 400 non-blank lines after formatting and runtime dependencies at most the ceiling
enforced by `tests/guards.rs`.

Agents without MCP support can reach every configured tool through
`mcp-relay run SERVER call TOOL --PROP VALUE`; see `mcp-relay run --help`.
