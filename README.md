# mcp-relay

One local MCP endpoint for all your agents. Log in to your MCP servers once, and every harness and
SDK on your machine can use them.

[Setup](docs/setup.md) · [Architecture](docs/architecture.md) · [Validation](docs/validation.md)

## Install

```sh
curl -fsSL https://raw.githubusercontent.com/rhighs/mcp-relay/main/install.sh | sh
```

macOS and Linux. On macOS this also creates the vault and starts the background service; Linux
needs a key file first, see [setup](docs/setup.md). Update with `mcp-relay update`.

## Agent setup prompt

```text
Install mcp-relay with `curl -fsSL https://raw.githubusercontent.com/rhighs/mcp-relay/main/install.sh | sh`, add the MCP servers I name with `mcp-relay add`, and tell me which `mcp-relay auth` commands to run myself. Never ask me for a secret. Then run `mcp-relay service restart` and `mcp-relay doctor`, and connect my harness.
```

## Features

- One endpoint for HTTP and stdio servers, with tools namespaced by server.
- OAuth, bearer, and environment secrets, stored in an encrypted vault.
- A background service that starts at login and restarts after a crash.
- Loopback only; your clients' credentials are never forwarded upstream.
- `mcp-relay run` calls any tool from a shell, with flags built from its schema.

## Examples

### Add servers

```sh
mcp-relay add vercel --url https://mcp.vercel.com --auth oauth
mcp-relay auth login vercel

mcp-relay add github --url https://api.githubcopilot.com/mcp/ --auth bearer
mcp-relay auth set github

mcp-relay add files --command /opt/homebrew/bin/npx -- -y @modelcontextprotocol/server-filesystem /Users/me/notes

mcp-relay service restart
mcp-relay doctor
```

### Connect agents

```sh
mcp-relay client-config >> ~/.codex/config.toml
claude mcp add --transport http relay http://127.0.0.1:7811/mcp \
  --header "Authorization: $(mcp-relay credential-header | jq -r .Authorization)"
```

Codex fetches the bearer from the vault on each start. The Claude Code entry stores it in Claude's
config. Any other MCP client or SDK uses `http://127.0.0.1:7811/mcp` with the header from
`mcp-relay credential-header`. Tools appear as `github__list_issues`, `files__list_directory`.

### Use tools from a shell

```sh
mcp-relay run                                    # configured servers
mcp-relay run github tools                       # tools with their arguments
mcp-relay run github call list_issues --help     # flags generated from the tool's schema
mcp-relay run github call list_issues --owner rhighs --repo mcp-relay
mcp-relay run files call list_directory --path /Users/me/notes
mcp-relay run --json github call get_me | jq -r '.content[0].text'
echo '{"owner":"rhighs","repo":"mcp-relay"}' | mcp-relay run github call list_issues -
```

Secrets go in a stdin body, never in flags. Exit codes are stable for scripts and agents:

```sh
mcp-relay run github call get_me
case $? in
  0) ;;
  3) echo "the tool returned an error" ;;
  4) echo "the server rejected the call" ;;
  5) echo "transient failure; the call may have run" ;;
  6) echo "start the relay: mcp-relay service install" ;;
esac
```

The full grammar and exit-code table are in [setup](docs/setup.md#use-tools-from-a-shell).

Apache-2.0 licensed. No telemetry.
