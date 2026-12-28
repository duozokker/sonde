# Set up Sonde for a coding agent

You are a coding agent and your user asked you to set up Sonde. Do the steps in order.
Each one says when it is done. The end state: the `sonde` binary works, your host starts
`sonde mcp`, the skill is in place, and the user has seen the results of step 5.

**The token stays in the environment.** Write it as `$SONDE_API_TOKEN` everywhere, in
commands, files and messages. Test whether it is there with this line, which prints no value:

```sh
[ -n "${SONDE_URL:-}" ] && echo "server: $SONDE_URL"; [ -n "${SONDE_API_TOKEN:-}" ] && echo "token: set"
```

- **`SONDE_URL` is set:** use that server. The local binary only relays to it.
- **It is not set:** everything runs on this machine. There is no server to start and no
  token to create.

## 1. Install the binary

```sh
curl -fsSL https://raw.githubusercontent.com/duozokker/sonde/main/install.sh | sh
export PATH="$HOME/.local/bin:$PATH"
sonde --version
```

The script downloads the latest release, checks its SHA-256 and writes one file,
`~/.local/bin/sonde`. It has builds for Linux on x86-64 and ARM and for macOS on Apple
silicon. Done when the last line prints a version.

## 2. Check the server, only with `SONDE_URL`

```sh
sonde status
sonde scrape https://example.com
```

Done when the first prints `up` and the second prints the page. On `missing or wrong API
token`, stop and ask the user to correct `SONDE_API_TOKEN` in their environment.

## 3. Register the MCP server

```sh
sonde install --dry-run
sonde install
```

This adds `sonde mcp` to the user settings of Claude Code, Codex, OpenCode, Cursor, Gemini
CLI and Hermes, whichever it finds, and keeps a backup next to each file it changes. To
register only your own host, add `--agent` with `claude`, `codex`, `opencode`, `cursor`,
`gemini` or `hermes`. For any other host, add a stdio server by hand: the command is the
full path of `sonde`, the only argument is `mcp`.

Done when your host is listed as `installed` or `unchanged`.

**With `SONDE_URL`, the server process also needs both variables.** Add names, never values:

| Host | What to add |
|---|---|
| Claude Code, OpenCode | Nothing. They pass their environment on |
| Codex, `~/.codex/config.toml` | Under `[mcp_servers.sonde]`: `env_vars = ["SONDE_URL", "SONDE_API_TOKEN"]` |
| Cursor, `~/.cursor/mcp.json` | In the `sonde` entry: `"env": {"SONDE_URL": "${env:SONDE_URL}", "SONDE_API_TOKEN": "${env:SONDE_API_TOKEN}"}` |
| Gemini CLI, `~/.gemini/settings.json` | In the `sonde` entry: `"env": {"SONDE_URL": "$SONDE_URL", "SONDE_API_TOKEN": "$SONDE_API_TOKEN"}` |

The variables must exist wherever the user starts the host. If they were only exported in
one shell, tell the user to add them to their shell profile or secret store themselves.

## 4. Install the skill

It tells you which command fits which job, and how to hand a login to a person.

```sh
skill=https://raw.githubusercontent.com/duozokker/sonde/main/skills/sonde/SKILL.md
mkdir -p ~/.agents/skills/sonde && curl -fsSL "$skill" -o ~/.agents/skills/sonde/SKILL.md
if [ -d ~/.claude ]; then
  mkdir -p ~/.claude/skills/sonde && cp ~/.agents/skills/sonde/SKILL.md ~/.claude/skills/sonde/
fi
```

Codex, Cursor and OpenCode read `~/.agents/skills`, Claude Code reads `~/.claude/skills`.
Done when `head -3 ~/.agents/skills/sonde/SKILL.md` shows `name: sonde`.

## 5. Check

Run all four, also when one fails:

```sh
# 1. Reads a page. Expect the text of example.com and a line that starts with "200".
sonde scrape https://example.com

# 2. Searches. Expect results with links.
sonde search "rust http client" --max 3

# 3. Speaks MCP. Expect five names, among them sonde_search and sonde_scrape.
printf '%s\n' \
  '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"check","version":"1"}}}' \
  '{"jsonrpc":"2.0","id":2,"method":"tools/list"}' | sonde mcp | grep -o '"name":"sonde_[a-z]*"'

# 4. Opens a browser. Expect the same page as in 1.
sonde scrape --js https://example.com
```

Two results are about the machine and leave the setup complete. Pass their `fix:` line on:

- **Search says that no general web engine answered.** Search engines often refuse
  addresses of datacenters. A Brave or Serper key, a SearXNG or a proxy helps.
- **The browser check says `no Chromium found` or that the sandbox is blocked.** Search and
  scraping work without Chromium. Browser sessions need it. With `SONDE_URL` the browser runs
  on that server, so it is missing there and nothing on this machine helps. Without it, ask
  the user before you install a browser or change a system setting.

## 6. Tell the user

- which files you changed, and where the binary is
- the result of each check, with the exact message of any that failed
- if `~/.local/bin` is not on their `PATH`, the line that adds it to their shell profile
- that they must restart their agent, because it loads MCP servers and skills at the start

To undo everything: `sonde install --uninstall`, then delete `~/.local/bin/sonde` and the
two `skills/sonde` folders.
