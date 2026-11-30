# MeasyCode

> AI coding agent that lives in your terminal.

[![Release](https://img.shields.io/github/v/release/measyai/measycode?style=flat-square&color=orange)](https://github.com/measyai/measycode/releases/latest)
[![License](https://img.shields.io/badge/license-MIT-blue?style=flat-square)](LICENSE)

`cd` into a project. Type `measy`. Describe what you want.
It reads your code, writes changes, runs builds, fixes errors — and keeps going until it works.

Version 2 is a rewrite in Rust: a single small binary that starts instantly, with a new terminal interface, saved conversations, a non-interactive mode for scripts and CI, parallel helper agents and built-in updates.

## Install

**macOS / Linux**

```bash
curl -fsSL https://github.com/measyai/measycode/releases/latest/download/install.sh | bash
```

**Windows**

```powershell
irm https://github.com/measyai/measycode/releases/latest/download/install.ps1 | iex
```

Already installed? `measy update` (or `/update` inside a session) installs the latest version. A sign-in from 1.x keeps working.

<details>
<summary>Advanced options</summary>

```bash
PREFIX=/usr/local/bin ./install.sh     # custom install directory
VERSION=2.0.0 ./install.sh             # specific version
```

```powershell
.\install.ps1 -Dir "C:\tools"
.\install.ps1 -Version "2.0.0"
```

</details>

## Usage

```bash
measy                           # start in the current folder
measy "fix the failing test"    # start with a first message
measy -c                        # continue the last conversation here
measy -r                        # pick a conversation to continue
measy -m measyai/meridian       # pick a model (/model remembers it)
measy --mode plan               # read-only: look around and write a plan
measy --auto                    # Developer mode: never ask
measy login | logout | whoami
measy update
```

### In a session

| | |
|---|---|
| `@path` | attach a file or an image (Tab completes) |
| `Alt+V` | attach an image from the clipboard (a screenshot, a copied file) |
| `!command` | run a command yourself |
| `# note` | save a note to project memory |
| `ultrathink …` | think harder for one message |
| `ultracode …` | plan with parallel read-only helper agents, then review the change |
| `Shift+Tab` | cycle the approval mode |
| `Esc` / `Ctrl+C` | interrupt a reply (Ctrl+C twice on an empty prompt quits) |
| `Alt+Enter` or `\` + Enter | new line |
| `↑` / `↓` | history |

### Commands

| | |
|---|---|
| `/model [name]` | pick or switch the model |
| `/effort [level]` | low · medium · high · ultracode |
| `/mode [mode]` | safe · balanced · edits · developer · plan |
| `/resume [id]` | continue an earlier conversation in this folder |
| `/clear` | start a new conversation |
| `/usage` | what is left of your 5-hour and weekly limits |
| `/init` | write a `MEASY.md` for this project |
| `/memory` | show project memory |
| `/switch <path>` | change the workspace |
| `/git status\|diff\|log\|commit <msg>` | built-in git |
| `/search <query>` | search the web yourself |
| `/mcp` | MCP server status |
| `/think` | show or hide the model's reasoning |
| `/login` · `/logout` · `/whoami` | account |
| `/update` | install the latest version |

### Approval modes

| Mode | Reads | File edits | Commands, MCP tools |
|---|---|---|---|
| Safe | asks | asks | asks |
| **Balanced** (default) | free | asks | asks |
| Auto-edit | free | free | asks |
| Developer | free | free | free |
| Plan | free | — | — |

Reading a file that looks like it holds secrets (`.env`, keys, credentials) always asks, except in Developer mode. When asked, you can allow once, allow that kind of action for the rest of the session (e.g. all `cargo test` commands), or decline and tell the agent what to do instead.

## Scripts and CI

```bash
measy -p "update the changelog for the last 5 commits" --auto
git diff | measy -p "review this diff" --output json
measy -p "summarise the open TODOs" --output stream-json
measy -p "build this layout" -i mockup.png
```

`-p` runs one task without the interface. Anything that needs approval is refused unless the mode allows it (`--auto`, `--mode edits`). `--output` is `text` (the answer), `json` (answer, session id, tokens, duration) or `stream-json` (events as they happen). `--verbose` prints tool progress to stderr. `MEASYAI_API_KEY` in the environment wins over a stored sign-in.

## Images

Attach screenshots, mockups or diagrams: `Alt+V` pastes the image on the clipboard, `@shot.png` or a file dragged into the terminal attaches a file, `-i file.png` does it with `-p`. PNG, JPEG, GIF and WebP up to 5 MB, 4 per message; only the newest few images stay in the conversation. Delete the `[Image #1]` tag to drop one before sending. Over `-jsonl`, a `prompt` command takes `"images": ["shot.png", "data:image/png;base64,…"]`.

## Project instructions

Drop a `MEASY.md` (or `AGENTS.md`, `CLAUDE.md`, `.measycode/instructions.md`) into your project root and MeasyCode reads it into every session — build commands, style rules, off-limits areas. First match wins; files are capped at 20,000 characters. `/init` writes one for you.

Notes saved with `remember` or `# note` go to `.measycode/memory.md` and are loaded in later sessions.

## MCP servers

Configure in `~/.measycode/config.json` (every workspace) or `<project>/.measycode/config.json` (wins per server name):

```json
{
  "mcp_servers": {
    "github": {
      "command": "npx",
      "args": ["-y", "@modelcontextprotocol/server-github"],
      "env": { "GITHUB_PERSONAL_ACCESS_TOKEN": "ghp_..." }
    },
    "company_api": {
      "url": "https://mcp.internal.company.com/mcp",
      "headers": { "Authorization": "Bearer sk-..." },
      "timeout": 180
    }
  }
}
```

Tools appear as `mcp_<server>_<tool>` and ask for approval like a command. Server processes get a filtered environment — secrets stay out unless passed via `env`.

## Files

Everything lives in `~/.measycode`: `credentials.json` (owner-only), `settings.json` (model, mode, effort you picked), `sessions/` (conversations per folder), `history.txt` (prompt history), `config.json` (MCP).

## Editors and apps

`measy -jsonl -dir <folder>` speaks a JSON-lines protocol on stdio; the VS Code extension and the MeasyCode app use it.

## Build from source

```bash
git clone https://github.com/measyai/measycode.git
cd measycode
cargo build --release      # target/release/measy
cargo test
```

## License

[MIT](LICENSE)
