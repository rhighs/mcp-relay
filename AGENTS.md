# Agent instructions

Follow `superaligned-to/guidelines`: general/code-style,
general/engineering-practices, and general/rust. Canonical checkout:
`../guidelines`. Read the standards before changing code.

Run `scripts/check` before finishing. Keep protocol handling in rmcp; do not
implement a competing JSON-RPC stack. Never log credentials or forward client
authorization to upstreams. Do not change live DNS, deploy projects, or call
mutating upstream tools as tests.
