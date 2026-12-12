from pages_a import page, pre, table


def tools(rows):
    return table(["Tool", "Arguments", "Returns"], [[f"<code>{n}</code>", a, r] for n, a, r in rows])


SEARCH = [
    ("search", "<code>query</code>, <code>limit</code> = 8, <code>kind</code>",
     "One line per hit, best first: <code>path:line</code>, the enclosing definition, the line that matched, and an id "
     "for <code>read</code>, <code>similar</code> and <code>recall</code>. Query syntax: <code>\"exact\"</code>, "
     "<code>-word</code>, <code>ext:py</code>, <code>in:&lt;path&gt;</code>, <code>by:&lt;person&gt;</code>, "
     "<code>person:&lt;name&gt;</code>, <code>kind:code|doc|session|folder|repo|person</code>, <code>since:</code> and "
     "<code>until:</code> (<code>2026-10-01</code>, <code>3d</code>, <code>2w</code>, <code>yesterday</code>), "
     "<code>project:&lt;name&gt;</code> (sessions of that project)."),
    ("read", "<code>id</code> (one id, or several ids separated by spaces), <code>max_chars</code> = 12000, <code>ref</code>",
     "The full text of a result: code with its owners and recent commits, a document, or a session. Several ids share "
     "<code>max_chars</code>. With <code>max_chars</code>, a code hit continues into the code after it in its file. "
     "With <code>ref</code> (a git ref such as <code>origin/main</code>), pond.wiki reads the same definition as it is at "
     "that ref."),
    ("similar", "<code>id</code>, <code>limit</code> = 8",
     "The items most similar in meaning to a result, for example other code that does the same thing."),
    ("list_repos", "none", "The indexed git repos in the scope, with their size and the number of agent sessions in each."),
    ("repo", "<code>repo</code> (default: the repo that the agent is in), <code>part</code> = <code>overview</code> | "
     "<code>gaps</code> | <code>unexplored</code>, <code>inactive_days</code> = 180",
     "<code>overview</code>: where things are. That is the size, the languages, the top folders, the start of the "
     "README, the dependencies, the largest files, and the topics with their files and authors. <code>gaps</code>: the "
     "areas that people with no commits in <code>inactive_days</code> wrote most of, who knows each one best now, and "
     "its bus factor. <code>unexplored</code>: the areas next to your own work that your agent sessions did not touch, "
     "and who owns them."),
]

WORK = [
    ("thoughts", "<code>query</code>, <code>limit</code> = 8",
     "JSON, one card for each thought: its name, your words at its start (<code>asked</code>) and at its end "
     "(<code>left_off</code>), how the last reply ended, the session titles, the pull requests, tickets and files, a "
     "command that resumes the newest session (<code>resume</code>), a command that starts a new session on the "
     "thought (<code>start</code>), and two links (<code>link</code>, <code>session_link</code>). <code>query</code>: "
     "words that describe the work, a thought id or a <code>pondwiki://</code> link. With no query, the newest "
     "thoughts come first."),
    ("recall", "<code>thought</code>",
     "The context of one thought: the part of each session in time order, with your prompts, the files, and where the "
     "last reply ended. <code>thought</code>: a thought id (<code>th_…</code>), a <code>pondwiki://thought/</code> or "
     "<code>pondwiki://session/</code> link, a session id from <code>search</code>, or words that describe the work. A "
     "session id of a Claude memory file gives the text of that file. A link to one exchange, "
     "<code>pondwiki://session/&lt;id&gt;#&lt;k&gt;</code>, gives that prompt and its reply in full, the prompts "
     "before and after it, and a command that resumes the session."),
    ("name_thought", "<code>id</code>, <code>name</code>",
     "Saves a name for a thought. The name stays when pond.wiki builds the thoughts again. An empty name gives back the "
     "automatic name."),
    ("decisions", "<code>query</code>, <code>limit</code> = 8, <code>since</code>, <code>project</code>, "
     "<code>exclude_session</code>",
     "Earlier decisions about a topic from your other agent sessions and Claude memory files, newest first, grouped by "
     "thought. Each row has the date, a link to the exchange that matched (<code>pondwiki://session/&lt;id&gt;#&lt;k&gt;</code>), "
     "what you asked and the part of the reply about the topic. “No earlier decisions” means that no session or memory file is about the topic. The "
     "session that calls the tool is left out."),
]

MEMORY = [
    ("remember", "<code>name</code>, <code>description</code>, <code>type</code> = <code>user</code> | "
     "<code>feedback</code> | <code>project</code> | <code>reference</code>, <code>body</code>; to update: "
     "<code>id</code>, <code>expect_sha</code>; also <code>force_new</code>, <code>scope</code> = <code>project</code> | "
     "<code>global</code>, <code>project</code>, <code>section</code>, <code>session</code>",
     "Writes a Claude Code memory file in the memory folder of the repo, and its line in <code>MEMORY.md</code>. If a "
     "similar memory exists, it tells the agent to update that one. <code>force_new</code> saves a new memory anyway. "
     "<code>scope=global</code> saves a rule for every repo."),
    ("forget", "<code>id</code>, <code>reason</code>, <code>expect_sha</code>, <code>session</code>",
     "Moves a wrong or obsolete memory file to the trash, and removes its line from <code>MEMORY.md</code>. pond.wiki "
     "keeps the text, so <code>pondwiki memory restore</code> can write it back."),
    ("memory", "<code>query</code> or <code>id</code>; also <code>project</code>, <code>scope</code> = <code>all</code> | "
     "<code>project</code>, <code>type</code>, <code>limit</code> = 5, <code>history</code>, <code>session</code>",
     "With <code>query</code>: the memories that rank for the topic, one line each, and the start of the best one. With "
     "<code>id</code>: one memory in full, with its sha, the sessions that wrote and edited it, its PRs, tickets, files, "
     "versions and links. <code>history=true</code> adds the earlier texts. With neither: the memories of this repo and "
     "of your home folder, newest first, and the open work of this repo."),
    ("record_state", "<code>status</code> = <code>active</code> | <code>waiting</code> | <code>blocked</code> | "
     "<code>done</code> | <code>dropped</code>, <code>next</code>, <code>blocked</code>, <code>waiting_on</code>, "
     "<code>thought</code>, <code>session</code>",
     "Records what the evidence of the work cannot show: the next step, a blocker, or who the work waits on. pond.wiki "
     "shows this line with its date after the evidence of the thought, and marks it when newer work exists."),
]

page("mcp-tools", "MCP tools",
     "pond.wiki MCP tools reference: search, thoughts, decisions and memory",
     "Reference for the 13 tools of the pond.wiki MCP server: search, read, similar, list_repos, repo, thoughts, "
     "recall, name_thought, decisions, remember, forget, memory and record_state, with their arguments.",
     "MCP tools reference",
     "This page lists the 13 tools of the pond.wiki MCP server, their arguments and what they return.",
     f"""
<p>Every connection gets all 13 tools. Each tool obeys the <a href="/docs/agents/#scope">scope</a> of the
connection. A default value follows <code>=</code>.</p>
{table(["Group", "Tools"], [
    ["Search", "<code>search</code>, <code>read</code>, <code>similar</code>, <code>list_repos</code>, <code>repo</code>"],
    ["Work across sessions", "<code>thoughts</code>, <code>recall</code>, <code>name_thought</code>, <code>decisions</code>"],
    ["Memory", "<code>remember</code>, <code>forget</code>, <code>memory</code>, <code>record_state</code>"],
])}

<h2 id="search">Search tools</h2>
{tools(SEARCH)}

<h3 id="search-output">What a search returns</h3>
<p>The result is short, because the agent reads it again on every later turn. One hit looks like this:</p>
{pre('src/billing/retry.rs:42  fn schedule_retry ▸ if decline.hard { return None; }  [code:1832]')}
<p>pond.wiki adds a note to some hits:</p>
<ul>
  <li><strong>(edited since indexed):</strong> the file changed after pond.wiki indexed it.</li>
  <li><strong>(main checkout; differs in your worktree):</strong> the agent works in a linked worktree, and its copy of the file is different.</li>
</ul>
<p>To see what an agent gets, run the same search in a terminal in the repo:</p>
{pre('pondwiki search "retry failed webhook delivery" --kind code')}

<h2 id="work">Tools for work across sessions</h2>
<p>See <a href="/docs/thoughts/">Thoughts</a> for how pond.wiki builds thoughts.</p>
{tools(WORK)}

<h2 id="memory">Memory tools</h2>
<p>A memory id has the form <code>claude:memory/&lt;folder&gt;/&lt;stem&gt;</code>. You can also give the path of
the memory file. See <a href="/docs/memory/">Memory</a>.</p>
{tools(MEMORY)}

<h2 id="errors">Errors and the log</h2>
<p>A bad argument, an unknown id or an item outside the scope comes back to the agent as a readable error. pond.wiki
logs each call on your Mac. The <a href="/docs/#query-stats">query stats</a> in the menu come from this log.</p>
""")

page("thoughts", "Thoughts",
     "Thoughts: your work joined across agent sessions | pond.wiki",
     "A pond.wiki thought joins one piece of work across your Claude Code and Codex sessions, with its pull requests, "
     "tickets and files. Continue it with a pondwiki://thought link or the pondwiki command.",
     "Thoughts",
     "This page tells you what a thought is, how pond.wiki builds it, and how you and your agents use it.",
     f"""
<h2 id="what-a-thought-is">What a thought is</h2>
<p>A thought is one piece of work that pond.wiki joins across your agent sessions. It holds the pull requests,
tickets and files that the sessions name. One session can hold parts of several thoughts. One thought can hold
parts of many sessions.</p>
<p>pond.wiki builds thoughts from your Claude Code and Codex sessions. After it indexes new session text, it builds
the thoughts again.</p>

<h2 id="how">How pond.wiki builds thoughts</h2>
<ol>
  <li>Each exchange gets one vector. An exchange is one prompt, the reply of the agent and the files that it touched.</li>
  <li>pond.wiki cuts each session into parts. Each part is a run of exchanges about one topic.</li>
  <li>pond.wiki joins the parts that are about the same work. Meaning, shared files, and a pull request or ticket that both parts name make a join more likely. Another project, another branch and a long time between them make it less likely.</li>
</ol>
<p>Meaning alone thus joins only work that is near in time. Shared evidence joins work at any distance in time.</p>
<p>A thought takes the title of its main session, when the thought is the main work of that session. If not, it
takes the start of your first full prompt. A name from you or from an agent always wins.</p>

<h2 id="card">What a thought shows</h2>
{table(["Field", "What it is"], [
    ["Name", "The name of the work."],
    ["Asked", "Your own words at the start of the work."],
    ["Left off", "Your own words at the end of the work."],
    ["Ended", "How the last reply ended."],
    ["PRs, tickets, files", "The pull requests, tickets and files that the sessions name."],
    ["State", 'The next step, the blocker or who the work waits on, from <code>record_state</code> (see <a href="/docs/memory/#record-state">Record state</a>).'],
    ["Link", "<code>pondwiki://thought/th_…</code>: paste it into an agent session to continue the thought."],
    ["Session link", "<code>pondwiki://session/…</code>: the newest session of the thought."],
])}

<h2 id="cli">Thoughts from the terminal</h2>
{pre('''pondwiki thoughts            # a numbered list of your work
pondwiki thoughts webhooks   # the thoughts that match these words
pondwiki open 2              # continue thought 2 in a new tab
pondwiki open 2 --new        # start a new session that reads thought 2
pondwiki open 2 --print      # only print the command
pondwiki recall 2            # print the full context of thought 2
pondwiki name 2 "retry logic for webhooks"
pondwiki watch               # the newest thoughts, refreshed every 15 s''')}
<ul>
  <li>A thought can be a number of the last list, an id (<code>th_…</code>), a <code>pondwiki://</code> link, or words that describe the work. <code>name</code> takes a number or an id.</li>
  <li><code>open</code> resumes the newest session of the thought. It opens a new tab in Terminal, iTerm, Orca or tmux. In another terminal app, it prints the command.</li>
  <li><code>open</code> works only for thoughts with Claude Code or Codex sessions.</li>
  <li><code>thoughts --json</code> prints the cards as JSON.</li>
</ul>
<p>In <code>watch</code>, use these keys:</p>
{table(["Key", "What it does"], [
    ["Click, or <kbd>1</kbd> to <kbd>9</kbd>", "Resumes the thought in a new tab."],
    ["<kbd>f</kbd>, or click [fork]", "Starts a new session that reads the thought."],
    ["<kbd>c</kbd>, or click [link]", "Copies the thought link."],
    ["<kbd>s</kbd>, or click [session]", "Copies the session link."],
    ["<kbd>r</kbd>", "Refreshes the list."],
    ["<kbd>q</kbd>", "Quits."],
])}

<h2 id="agents">Thoughts for your agents</h2>
<p>Ask your agent “what did I work on this week?” or “where did I leave off on the webhook retries?”. The agent
calls <code>thoughts</code> and shows the cards as the <code>pondwiki-thoughts</code> skill tells it. When you paste
a <code>pondwiki://</code> link, the agent calls <code>recall</code> and continues that work. When you give a thought
a name, the agent calls <code>name_thought</code>. See the <a href="/docs/mcp-tools/#work">MCP tools</a>.</p>
""")

page("memory", "Memory",
     "pond.wiki memory: Claude Code memory files, saved and found over MCP",
     "pond.wiki indexes the Claude Code memory files, writes them with remember, finds them with memory, and keeps "
     "every version. The prompt hook, auto memory and record_state.",
     "Memory",
     "This page tells you how pond.wiki saves, finds and forgets the memories of your agents.",
     f"""
<h2 id="files">Where memories are</h2>
<p>pond.wiki keeps memories as Claude Code memory files, in <code>~/.claude/projects/*/memory</code>. These are the
folders of Claude Code auto memory. Each folder has a <code>MEMORY.md</code> file with one line for each memory.</p>
<p>pond.wiki indexes these files. It keeps each version of each file. Each memory links to the sessions that read or
changed it, and to its pull requests, tickets and files.</p>
<p>Agents find memories when a memory applies, not at the start of each session.</p>

<h2 id="remember">Save a memory</h2>
<p>Agents save a memory with <code>remember</code>. The <code>pondwiki-memory</code> skill and the memory block in
<code>~/.claude/CLAUDE.md</code> tell them when:</p>
<ul>
  <li>The user corrects the agent, or states a preference.</li>
  <li>The user confirms an approach or makes a decision.</li>
  <li>The user gives a project fact or a reference that the agent will need again.</li>
</ul>
<p>Agents do not save what the code or the git history shows, details of only one conversation, or secrets.</p>
{table(["Type", "What it holds"], [
    ["<code>user</code>", "A fact about the user. It goes in the memory folder of your home folder."],
    ["<code>feedback</code>", "A rule from a correction, with <strong>Why:</strong> and <strong>How to apply:</strong>."],
    ["<code>project</code>", "A fact about a repo."],
    ["<code>reference</code>", "A pointer to a document, a ticket or another source."],
])}
<ul>
  <li>pond.wiki writes the file and its line in <code>MEMORY.md</code>. Two writes to one folder never mix.</li>
  <li>If a similar memory exists, <code>remember</code> tells the agent to update that memory.</li>
  <li>To update a memory, the agent gives its id and the sha of the text that it read. If the file changed after the agent read it, pond.wiki refuses the write.</li>
  <li>Before its first write, pond.wiki copies every memory folder into one archive in <code>~/.pondwiki</code>.</li>
</ul>

<h2 id="find">Find a memory</h2>
<p>Agents call <code>memory</code>:</p>
<ul>
  <li>With a topic: the memories that rank for the topic.</li>
  <li>With an id: one memory in full, with its sessions, versions and links.</li>
  <li>With no arguments: the memories of this repo and of your home folder, and the open work of this repo.</li>
</ul>
<p>Memories are saved notes and can be stale. The memory block and the <code>memory</code> tool tell agents to
check the state of a pull request or a ticket with <code>gh</code>.</p>

<h2 id="forget">Forget and restore</h2>
<p><code>forget</code> moves a memory file to <code>~/.pondwiki/memory/trash</code>, and removes its line from
<code>MEMORY.md</code>. The agent must give a reason. pond.wiki keeps the text. To write the file back, run:</p>
{pre('''pondwiki memory restore claude:memory/<folder>/<stem>
pondwiki memory restore claude:memory/<folder>/<stem> --version 2   # an earlier version''')}

<h2 id="record-state">Record state</h2>
<p>When an agent stops or hands off work, it calls <code>record_state</code>. The state holds what the evidence
cannot show: the next step, a blocker, or who or what the work waits on. The status is <code>active</code>,
<code>waiting</code>, <code>blocked</code>, <code>done</code> or <code>dropped</code>. pond.wiki shows the state on
the <a href="/docs/thoughts/">thought</a>, with its date. It marks the state when newer work exists.</p>

<h2 id="decisions">Earlier decisions</h2>
<p><code>decisions</code> finds earlier decisions about a topic in your other sessions and memory files. The MCP
server tells agents to call it before they recommend a design, a threshold, a rule or an approach. If an earlier
decision conflicts with the plan, the agent names it with its date and link, and asks you. You can run it in a
terminal:</p>
{pre('pondwiki decisions "retry policy for webhooks" --since 2w')}

<h2 id="prompt-hook">The prompt hook</h2>
<p>The prompt hook runs in Claude Code on each prompt. It finds memories that can apply to the prompt, and adds
them as cards. It adds a card only when its score is more than a measured floor. The setting
<code>memory_hook</code> in <code>~/.pondwiki/settings.json</code> has three values:</p>
{table(["Value", "What the hook does"], [
    ["<code>off</code>", "Nothing."],
    ["<code>shadow</code>", "Finds the memories and logs them. It shows nothing. Install sets this value."],
    ["<code>on</code>", "Shows up to 2 cards (<code>memory_hook_cards</code>), but only with a floor measured for the model."],
])}
<ul>
  <li>No floor is measured yet. Thus the hook shows no cards, also with <code>on</code>. <code>pondwiki status</code> shows the mode and the floor.</li>
  <li>The hook skips slash commands, prompts of subagents, and prompts with fewer than 4 words or 24 characters.</li>
  <li>The hook has a limit of 120 ms. If the daemon does not answer in time, the prompt continues with no card.</li>
  <li>The log keeps the length of the prompt, not its text.</li>
</ul>

<h2 id="auto-memory">Auto memory</h2>
<p>Claude Code auto memory writes the same memory files, and it loads <code>MEMORY.md</code> at the start of each
session. Install leaves auto memory on. <code>pondwiki install --memory</code> sets <code>autoMemoryEnabled</code>
to false in <code>~/.claude/settings.json</code>, but only when all these checks pass:</p>
<ul>
  <li>The prompt hook is in Claude Code.</li>
  <li>The floor of the hook is measured for the model.</li>
  <li>The setting <code>memory_hook</code> is <code>on</code>.</li>
  <li>The daemon imported the memory files.</li>
</ul>
<p>If a check fails, auto memory stays on, and install names the check. No floor is measured yet, so auto memory
stays on for now. <code>pondwiki uninstall</code> puts back the earlier value.</p>
""")
