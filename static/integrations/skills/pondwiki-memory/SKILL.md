---
name: pondwiki-memory
description: Save, update, find and forget memories with pond.wiki. Use when the user corrects you, states a preference, confirms an approach or makes a decision; when you need earlier rules or facts about a repo; and when you stop or hand off a piece of work.
---

# Memory with pond.wiki

pond.wiki (MCP server `pondwiki`) keeps memories as Claude Code memory files in `~/.claude/projects/*/memory`. Save them with `remember`,
find them with `memory`, and remove a wrong one with `forget`.

## When to save

Save a memory when:

- the user corrects you ("no, do X");
- the user confirms an approach that you suggested;
- the user states a preference;
- the user makes a decision. Write the reason;
- you learn a project fact that you will need again. Write absolute dates (YYYY-MM-DD);
- you learn a reference: a URL, a dashboard, a ticket key, an owner;
- you learn a fact about the user.

## What not to save

- Facts that the code shows.
- Git history.
- Details of only this conversation.
- Secrets.
- The current state of a PR or a ticket. Write its number. pond.wiki finds the state.

## Types

- `user`: a fact about the user. It applies to all repos.
- `feedback`: how to work. The body has a **Why:** line and a **How to apply:** line.
- `project`: a fact or a decision of one repo, with its date.
- `reference`: where a thing is.

## Format

- `name`: short, in kebab-case.
- `description`: one line that states the rule or the fact. The prompt hook shows only this line.
- Body: absolute dates, PR numbers and ticket keys.

## Update, do not duplicate

1. Call `memory` with the topic before you save.
2. To update a memory, call `memory` with its `id`. Then call `remember` with the same `id` and with `expect_sha`
   set to the sha that `memory` gave.
3. A conflict means that the file changed after you read it. Read it again and merge the two texts.
4. If `remember` says that a similar memory exists, update that memory. Pass `force_new=true` only when your fact
   is different.
5. To remove a wrong memory, call `forget` with its id and a reason.

## Folder

- A memory goes to the memory folder of the repo of your working folder.
- If the session started in a different folder, pass `project=<repo path>`.
- A rule for every repo: pass `scope=global`.

## Reading

- The prompt hook shows at most 2 cards, and often none. A card is a saved note and can be stale. Read the file
  before you rely on its details.
- For more, call `memory` with a topic. With no arguments, `memory` lists the memories of this repo.
- A subagent gets no cards. At the start of a task in a named area, a subagent calls `memory` with the topic.

## State

- pond.wiki shows the state of the work from evidence first: PRs, tickets, commits.
- `record_state` adds only what the evidence cannot show: the next step, a blocker, or a person that you wait for.
- Call `record_state` when you stop or hand off a piece of work.

## Do not edit memory files directly

Do not edit memory files with Write, Edit or Bash, unless the user asks. pond.wiki sees such edits within seconds
and keeps the old text. But it cannot check for duplicates, and it cannot always record the session.
