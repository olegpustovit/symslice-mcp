# Symslice

Symslice is a local MCP server that gives coding agents just the code they ask for. It indexes your repository, and when an agent needs a function, class or method, Symslice returns that symbol's source instead of a whole file or a page of grep output. The agent keeps more of its context for the actual task.

It also searches and outlines symbols, and lists the code that may depend on a symbol, with every answer labelled by how it was found. Everything runs on your machine: no network calls, no model API, and the index lives outside your repository.

![Actual MCP fixture results for outline, source reading and a missing reference](docs/demo/mcp.png)

## Install

macOS and Linux, one line:

```sh
curl -fsSL https://github.com/olegpustovit/symslice-mcp/releases/latest/download/install.sh | sh
```

The installer picks the right build for your system (Linux x86_64/arm64, macOS Intel/Apple Silicon), checks its SHA-256 checksum, installs `symslice-mcp` into `~/.local/bin` and registers it with Claude Code and Codex when they are installed (set `SYMSLICE_NO_REGISTER=1` to skip). No Rust needed. On Windows, run it inside [WSL](https://learn.microsoft.com/windows/wsl/install).

## Get started in three steps

**1. Install** with the command above.

**2. Check that your shell finds it.** If `symslice-mcp --version` says "command not found", add `~/.local/bin` to your PATH and open a new terminal:

```sh
echo 'export PATH="$HOME/.local/bin:$PATH"' >> ~/.zshrc   # or ~/.bashrc
symslice-mcp --version
```

There is no indexing step. The server indexes the workspace (the agent's project root, or the git root it starts in) in the background when the agent connects; until the index is ready, answers come from the current files and carry `"index": "building"`.

**3. Open your coding agent in a checkout.** Claude Code and Codex can start in a subfolder. Try “Use Symslice to outline the main source file.” For clients that need registration, use agentpack or the setup below.

### With agentpack (all agents at once)

[agentpack](https://github.com/olegpustovit/agentpack) pins skills, plugins and MCP servers for coding agents in one project file. Install it:

```sh
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/olegpustovit/agentpack/releases/latest/download/agentpack-installer.sh | sh
```

Then, in your repository, add the Symslice plugin and start your agent through agentpack:

```sh
agentpack init        # only if the repository has no agentpack.toml yet
agentpack add olegpustovit/symslice-mcp/plugins/symslice-mcp
agentpack claude      # or: agentpack codex, agentpack opencode, agentpack agent (Cursor), agentpack grok, agentpack agy
```

The plugin registers the Symslice server for Claude Code, Codex, Cursor, OpenCode, Grok and Antigravity, and adds a short rule that tells the agent when to use it. For Claude Code there is also an optional hooks plugin that nudges the agent from Grep/Glob to Symslice: `agentpack add olegpustovit/symslice-mcp/plugins/symslice-hooks`.

### Claude Code

Once, from any folder:

```sh
claude mcp add --transport stdio --scope user symslice -- "$HOME/.local/bin/symslice-mcp"
```

Restart Claude Code and check `/mcp`.

### Codex

Once, from any folder:

```sh
codex mcp add symslice -- "$HOME/.local/bin/symslice-mcp"
```

Restart Codex and check `codex mcp list`.

### Cursor

Create `.cursor/mcp.json` in your repository, with your own home directory in the path:

```json
{
  "mcpServers": {
    "symslice": {
      "command": "/Users/you/.local/bin/symslice-mcp",
      "args": ["serve", "--workspace", "${workspaceFolder}"]
    }
  }
}
```

Restart Cursor and check the server under MCP settings.

### OpenCode

Add to `opencode.json` in your repository:

```json
{
  "mcp": {
    "symslice": {
      "type": "local",
      "command": ["/Users/you/.local/bin/symslice-mcp", "serve"],
      "enabled": true
    }
  }
}
```

### VS Code (GitHub Copilot)

Create `.vscode/mcp.json` in your repository:

```json
{
  "servers": {
    "symslice": {
      "type": "stdio",
      "command": "/Users/you/.local/bin/symslice-mcp",
      "args": ["serve", "--workspace", "${workspaceFolder}"]
    }
  }
}
```

### Gemini CLI

Add to `.gemini/settings.json` in your repository:

```json
{
  "mcpServers": {
    "symslice": {
      "command": "/Users/you/.local/bin/symslice-mcp",
      "args": ["serve"]
    }
  }
}
```

Any other MCP client works the same way: launch `symslice-mcp serve --workspace /path/to/repo` over stdio. Use the full path to the binary in JSON configs, because editors started from the dock or start menu may not see your shell's PATH (the installer prints it).

## Try it

Ask your agent something like "Use symslice to outline `src/main.rs`, then read the `main` function." It calls Symslice's tools:

| Tool | What it returns |
|---|---|
| `search` | Symbols matching a name or description |
| `outline` | The symbols in a file or directory |
| `read` | The source of just the requested symbols |
| `references` | Places that refer to a symbol |
| `impact` | Files that may depend on a symbol, with how each was found |
| `health` | Code-quality analyses of the indexed files: hotspots, dead code, untested complex functions, readiness scores |

Each answer carries a confidence label (`safe`, `partial`, `heuristic` or `unreliable`). Dependency lists come from names and imports, so treat a missing entry as unknown, not as proof that nothing depends on the symbol. See the [limitations](docs/reference.md#limitations).

## Use Symslice from the shell

The installer adds `symslice` alongside `symslice-mcp`. Run it from anywhere in a Git checkout and give paths relative to its root.

```sh
symslice grep -n 'def get_queryset' django/db   # rg flags and output, plus enclosing-symbol headers
symslice show django/db/models/query.py:QuerySet.filter django/db/models/query.py:120-180
symslice search QuerySet --scope 'django/db/**' --limit 5
symslice outline django/db/models/query.py
symslice read django/db/models/query.py:QuerySet
symslice refs django/db/models/query.py::QuerySet
symslice impact django/db/models/query.py::QuerySet --rename ResultSet
symslice health hotspots
```

Use `--json` for the MCP envelope. The first call builds the shared index. Subsequent calls start refresh batches within a 250 ms budget. A batch that starts can finish and commit, and changes that require rebuilding the import graph publish in one transaction. If files remain, the next call continues refreshing. Text output gives the remaining count, and JSON includes `stale` and `stale_files`. A running MCP server also watches the checkout for edits. See the [agent snippet](docs/agent-snippet.md) for `AGENTS.md` or `CLAUDE.md`.

`symslice grep` takes ripgrep's flags (`-i -w -F -l -c -A/-B/-C -g -t -e`) and prints `path:line:text` like `rg -n --sort path`, with a `## path > Foo.bar L120-180` line when matches enter a symbol whose def line is not among them; `--no-symbols` drops those lines. It reads the index when a file's fingerprint matches and parses the file otherwise, so it never builds an index or waits for one. `symslice show` prints numbered lines (`cat -n` format) for ranges, a line's enclosing symbol, `path:Name` or a bare `Name`, several per call. Results go to stdout; errors, warnings and freshness notes go to stderr, so every command works in a pipe.

To give agents these headers without changing how they search, link the binary as `rg` and `grep` in a directory ahead of the real tools on PATH (`ln -s "$(command -v symslice-mcp)" ~/.symslice/bin/rg`, same for `grep`). The shim runs the real tool and passes its output through byte for byte, adding header lines only when the output goes straight to the calling agent: never into another program through a pipe or `$(...)`, never with `-l -c -q -o -Z --json` or an unknown flag, never for stdin input, paths outside the workspace or when `RIPGREP_CONFIG_PATH` is set. It recognises an agent reading a pipe and Claude Code's capture files (`.../claude-*/.../tasks/*.output`); agent harnesses should set `SYMSLICE_SHIM_HEADERS=1` in the agent's environment, which also allows headers when stdout is any regular file or a terminal. `SYMSLICE_SHIM=off` turns it off.

The CLI exits `1` when a requested ref cannot be found and the query returns no result, and `symslice grep` exits `1` when no line matched. Invalid arguments, including an empty search query, exit `2`.

## Update or uninstall

Run the install command again to update to the latest release, then restart your agent. To install a specific version: `curl -fsSL https://github.com/olegpustovit/symslice-mcp/releases/latest/download/install.sh | sh -s -- v0.3.2`. To uninstall, delete `~/.local/bin/symslice`, `~/.local/bin/symslice-mcp` and the index folder (`~/.local/share/symslice-mcp` on Linux, `~/Library/Application Support/symslice-mcp` on macOS).

## More

- [Installation and tool reference](docs/reference.md): manual downloads, platform details, all options and environment variables.
- [Build from source](docs/reference.md#build-from-source) with a stable Rust toolchain.
- The [SANER 2027 Tool Demo paper](docs/reference.md#paper-and-reproduction-package) evaluated an earlier revision, `5d0f620`; later changes have not been reevaluated in that study.

[Architecture](ARCHITECTURE.md) · [Contributing](CONTRIBUTING.md) · [Apache-2.0 license](LICENSE) · [Third-party notices](NOTICE)
