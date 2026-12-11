# memowees

<!-- mcp-name: io.github.TedHaley/memowees -->

[![Release](https://img.shields.io/github/v/release/TedHaley/memowees)](https://github.com/TedHaley/memowees/releases/latest)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![Platform: macOS](https://img.shields.io/badge/platform-macOS%20%28Apple%20Silicon%29-lightgrey.svg)](https://pensieve.tools)

memowees makes your coding agents faster and makes them use fewer tokens, and it keeps your work together across
agent sessions as thoughts.

It has four parts:

- **A background indexer.** It indexes your code, documents and agent sessions on your Mac. It runs at background
  priority and starts work only on file events.
- **An MCP server** for your agents: search (`search`, `read`, `similar`, `repo`), work across sessions (`thoughts`,
  `recall`, `name_thought`, `decisions`) and memory (`remember`, `forget`, `memory`, `record_state`).
- **Three skills.** `memowees-search` tells agents when a search is better than grep. `memowees-thoughts` tells them
  how to show your thoughts. `memowees-memory` tells them how to save and find memories.
- **A menu bar item** that shows the status, the query stats and the settings.

Everything stays on your Mac. memowees has one model, EmbeddingGemma, for the embeddings. It has no text model.

## Install

memowees needs a Mac with Apple silicon and macOS 26.

```bash
curl -fsSL https://pensieve.tools/install.sh | sh
```

`memowees install` adds a LaunchAgent, the MCP server for Claude Code and Codex, the skills, the memory block in
`~/.claude/CLAUDE.md` and the prompt hook in shadow mode. `memowees uninstall --purge` removes all of them and the
index.

memowees was named pensieve before. If the old install is on your Mac, `memowees install` stops the old daemon and
moves `~/.pensieve` to `~/.memowees`. It does not copy or delete data. It replaces the old MCP server, skills, memory
block and prompt hook. A `~/.pensieve` link and a `pensieve` command link stay until the next release.
`pensieve://` links and `PENSIEVE_*` variables still work.

To build from source, use Rust and the Swift command-line tools:

```bash
cargo build --release
sh mac/build.sh
target/release/memowees install
```

## Memory

memowees indexes the Claude Code memory files in `~/.claude/projects/*/memory` and writes them through `remember`.
Agents find memories with the `memory` tool when a memory applies, not at the start of each session. Each memory
links to the sessions that read or changed it. `record_state` keeps the next step and the blocker of each piece of
work.

The prompt hook adds memories to a prompt only when their score is above a measured floor. It starts in shadow
mode: it logs what it would show and shows nothing. `memowees status` shows its mode.

## Query stats

The menu shows the queries of the last day, week and month, with the tokens and time that they saved and spent. The
saving is an estimate from a model of grep hunts in agent transcripts.

## Thoughts

A thought is one piece of work that memowees joins across your agent sessions, with its pull requests, tickets and
files. Ask your agent "where did I leave off?", or use the terminal:

```bash
memowees thoughts            # a numbered list of your work
memowees open 2              # continue thought 2 in a new tab
memowees open 2 --new        # start a new session that reads thought 2
memowees recall 2            # print the full context of thought 2
memowees watch               # a list of the newest thoughts that refreshes itself
```

Each thought has a `memowees://thought/th_…` link. Paste the link into an agent session to continue that work.

## Search

```bash
memowees search "retry logic for webhooks" --kind code
```

Agents use the same search through MCP.

## Settings

The menu bar item opens the settings window: General, Sources, File Types and Privacy. memowees reads images, video
and audio by content only for the files that you use.

## Design

- [`GOALS.md`](GOALS.md): the scope and the principles.
- [`BASELINE.md`](BASELINE.md): the measurements of 0.21, which this version must beat.

## License

MIT
