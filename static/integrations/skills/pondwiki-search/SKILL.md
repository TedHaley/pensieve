---
name: pondwiki-search
description: Find code, docs or past agent sessions fast with pond.wiki's MCP search instead of chains of grep. Use whenever you need to locate where something is implemented, find code similar to what you're about to write, look up an error message or identifier, or recall what an earlier session decided.
---

# Finding things with pond.wiki

The `search` tool of pond.wiki (MCP server `pondwiki`) ranks a whole repo by meaning, keywords and exact names in one call. On its benchmark the
right file is the first result for ~96% of error strings, ~92% of identifiers and ~67% of plain-English
descriptions, and agents using it solve more lookups with ~40% fewer tool calls than grep-first searching.

## Locate code

1. Call `search` with the request as you understand it. Good queries:
   - what it does: `where do we refresh expired OAuth tokens`
   - a name: `fetchCompanies`, `build_unified_record`
   - an error or log line, unquoted: `Entity value still exists`
   - a mix: `fetchCompanies retry on 429`
2. Open the top result's `path` at its `line` with your normal file reader. Check the next two or three results only
   if the first doesn't fit; they're usually siblings (a test, a twin `person_`/`company_` file).
3. If nothing fits, rephrase once in the codebase's vocabulary (names you saw in the results), then fall back to
   Grep. Don't run more than two searches for the same thing.

Filters: `kind:code` (just code), `kind:file` (documents), `kind:session` (agent history), `in:<repo or folder>`,
`ext:<extension>`, `-word` to exclude, `"exact phrase"` to require text, `since:3d` and `until:2026-10-01` (a date,
`12h`, `3d`, `2w`, `1m`, `today` or `yesterday`), and `project:<name>` (agent sessions of that project).
To check one folder only, such as one workspace of copies in sibling folders, add `in:<folder>`
(`databricks_grants in:prod-us`). A hit that has copies in sibling folders shows them as "near-copies also in …".
A hit marked "(branch …)" is from another worktree: code on that branch, which may not be merged.

## Use Grep for

- every usage of a name you already know (`search` returns the best files, not an exhaustive list);
- confirming an exact string before an edit.

## Before writing new code

`search` for code that already does something similar, then `similar(id)` on the best hit. Reuse its
helpers and conventions; mention near-duplicates you found rather than adding another.

## Use the ids of hits

Each hit ends with an id in brackets, such as `[code:12]` or `[session:claude:<id>]`. Give that id as is:

1. `read` for the full text. Several ids go in one call: `code:12 code:40`. A code hit is about 20 lines; give
   `max_chars` (such as 4000) to read on into the code after it in the same file. Give `ref` (such as
   `origin/main`) to read the same definition as it is at that git ref, in place of `git show | grep`.
2. `similar` for items like it.
3. `recall` with a session id for the work of that session, with its thought.

Do not search again for a hit that you already have.

## Recall earlier work

`search` with `kind:session` finds earlier agent sessions on a topic; `read(id)` shows the transcript and summary.
Add `since:`, `until:` or `project:` for "last week's sessions in this repo". With no topic words
(`kind:session since:2d`), the result is the matching sessions, newest first.
Use it when the user says "like we did before".

## Check earlier decisions

1. Before you recommend a design, a threshold, a table, a rule or an approach, call `decisions` with the topic.
   Also call it before you decide again something that the user may have decided before.
2. If a row conflicts with your plan, name it with its date and link, and ask the user which one holds.
3. For the full context of a row, call `recall` with its link.

## Memories

For saved memories, call `memory` (skill pondwiki-memory). Do not search for them with `search`.
