from html import escape


def pre(text):
    """A code block; lines that start with # are comments."""
    out = []
    for line in text.strip("\n").split("\n"):
        e = escape(line)
        if line.lstrip().startswith("#") and not line.lstrip().startswith("#!"):
            e = f'<span class="c">{e}</span>'
        elif "   # " in line:
            a, _, b = line.partition("   # ")
            e = f'{escape(a)}   <span class="c"># {escape(b)}</span>'
        out.append(e)
    return "<pre><code>" + "\n".join(out) + "</code></pre>"


def table(head, rows, num=()):
    th = "".join(f'<th{" class=n" if i in num else ""}>{h}</th>' for i, h in enumerate(head))
    trs = "".join("<tr>" + "".join(f'<td{" class=n" if i in num else ""}>{c}</td>' for i, c in enumerate(r)) + "</tr>"
                  for r in rows)
    return f'<div class="tbl"><table><thead><tr>{th}</tr></thead><tbody>{trs}</tbody></table></div>'


PAGES = []


def page(slug, nav, title, desc, h1, lede, body, crumb="Docs"):
    PAGES.append(dict(slug=slug, nav=nav, title=title, desc=desc, h1=h1, lede=lede, body=body, crumb=crumb))


page("", "Overview",
     "pond.wiki docs: a local index and MCP server for Claude Code and Codex",
     "pond.wiki documentation. A free Mac app that indexes your code, documents and agent sessions, and gives "
     "Claude Code and Codex search, thoughts and memory over MCP.",
     "pond.wiki documentation",
     "This page tells you what pond.wiki is, what its parts do, and where to start.",
     f"""
<p>pond.wiki makes your coding agents faster, and it makes them use fewer tokens. It indexes your code, documents and
agent sessions on your Mac. Your agents search the index over MCP in one call, in place of a chain of grep calls.
pond.wiki also joins your work across agent sessions as <a href="/docs/thoughts/">thoughts</a>, and it keeps the
memories of your agents.</p>
<p>pond.wiki is free and open source under the MIT license. It runs on a Mac with Apple silicon and macOS 14 or later.</p>

<div class="cards">
  <a href="/docs/install/"><b><i style="--c:var(--ink)"></i>Install</b><span>One command. It sets up Claude Code and Codex.</span></a>
  <a href="/docs/agents/"><b><i style="--c:var(--c-agents)"></i>Agents</b><span>What install adds to Claude Code and Codex, and how to connect other MCP clients.</span></a>
  <a href="/docs/mcp-tools/"><b><i style="--c:var(--c-agents)"></i>MCP tools</b><span>The 13 tools, their arguments and what they return.</span></a>
  <a href="/docs/memory/"><b><i style="--c:var(--c-owners)"></i>Memory</b><span>How pond.wiki saves, finds and forgets the memories of your agents.</span></a>
</div>

<h2 id="parts">The four parts</h2>
{table(["Part", "What it does"], [
    ["Background indexer", "Indexes your code, documents and agent sessions. File events start the work. Indexing runs at background priority."],
    ["MCP server", "Gives your agents 13 tools: search, thoughts across sessions, earlier decisions and memory."],
    ["Three skills", "<code>pondwiki-search</code> tells agents when a search is better than grep. <code>pondwiki-thoughts</code> tells them how to show your thoughts. <code>pondwiki-memory</code> tells them how to save and find memories."],
    ["Menu bar item", "Shows the status and the query stats. It opens the settings window."],
])}
<p>You use pond.wiki through your agents and the <code>pondwiki</code> command. The menu bar item has no other
window. pond.wiki shows no notifications.</p>

<h2 id="search">Search</h2>
<p>Search finds code, documents and agent sessions by meaning and by exact words in one call. Each hit shows the
path, the line, the enclosing definition and the line that matched. Your agents search with the <code>search</code>
tool. You can run the same search in a terminal:</p>
{pre('pondwiki search "retry logic for webhooks" --kind code')}
{table(["Query", "Finds"], [
    ["<code>retry failed webhook delivery</code>", "Items about that subject, by meaning and by words"],
    ["<code>\"rate limit\"</code>", "Items that contain those exact words"],
    ["<code>-draft</code>", "Items without that word"],
    ["<code>kind:code</code>", "Code only. Also <code>kind:doc</code>, <code>kind:session</code>, <code>kind:folder</code>, <code>kind:repo</code> and <code>kind:person</code>"],
    ["<code>ext:py</code>", "One file type"],
    ["<code>in:my-app</code>", "The path contains this text"],
    ["<code>by:sam</code>", "Only what that person wrote"],
    ["<code>since:3d</code>, <code>until:2026-10-01</code>", "Only what changed in that time. Use a date, a time back (<code>3d</code>, <code>2w</code>) or <code>yesterday</code>."],
    ["<code>project:my-app</code>", "Agent sessions of that project only"],
    ["<code>kind:session since:yesterday</code>", "With no other words: the sessions of that time, newest first"],
])}

<h2 id="thoughts">Thoughts</h2>
<p>A thought is one piece of work that pond.wiki joins across your agent sessions, with its pull requests, tickets
and files. Ask your agent “where did I leave off?”, or run <code>pondwiki thoughts</code>. Each thought has a
<code>pondwiki://thought/th_…</code> link. Paste the link into an agent session to continue that work.
<a href="/docs/thoughts/">Read about thoughts</a>.</p>

<h2 id="memory">Memory</h2>
<p>pond.wiki indexes the Claude Code memory files in <code>~/.claude/projects/*/memory</code>. Agents save memories
with <code>remember</code> and find them with <code>memory</code> when a memory applies. The <code>decisions</code>
tool finds earlier decisions on a topic in your other sessions and memory files. Each decision links to the
exchange where you made it. <a href="/docs/memory/">Read about memory</a>.</p>

<h2 id="share">Share by project</h2>
<p>You put your repos into projects, and you mark each project shared or local. <code>pondwiki export</code> writes
the session and memory chunks of the shared projects to a file, for a team index. Side projects, and repos in no
project, stay local. <a href="/docs/share/">Read about sharing</a>.</p>

<h2 id="query-stats">Query stats</h2>
<p>The menu shows the queries of your agents in the last day, week and month. For each window, it shows the tokens
and the time that the queries saved and spent. The saving is an estimate. It comes from a model of grep hunts,
measured in agent transcripts.</p>
<ul>
  <li>Each query that found something gets the cost of one grep hunt, times the share of queries that replace a hunt (19 of 45 in a replay).</li>
  <li>A grep hunt in code costs about 1,421 tokens and 14.1 seconds. A grep hunt in past sessions costs about 2,819 tokens and 21.7 seconds. These numbers come from 2,150 hunts.</li>
  <li>The output and the time of each query count as spent, also when the query saved nothing.</li>
  <li><code>read</code>, <code>list_repos</code>, <code>name_thought</code> and the memory tools are not queries. They get no saving.</li>
</ul>

<h2 id="what-gets-indexed">What pond.wiki indexes</h2>
<ul>
  <li><strong>Agent sessions:</strong> the Claude Code sessions in <code>~/.claude</code> and the Codex sessions in <code>~/.codex</code>. You can add other folders of sessions in Settings → Sources.</li>
  <li><strong>Git repositories:</strong> the repos below your home folder, to 4 folder levels. A repo with more than 5,000 tracked files is indexed only when an agent works in it, or when you add it.</li>
  <li><strong>Documents:</strong> the files in <code>~/Documents</code>, <code>~/Desktop</code>, <code>~/Downloads</code> and the folders that you add.</li>
  <li><strong>Images, video and audio:</strong> by content, only for the files that you use. A file is in use after 2 opens, 2 edits at least one hour apart, or 1 agent session. The other files in the folder of a file in use are also in use. pond.wiki downloads the image part or the sound part of the model when the first such file is in use.</li>
</ul>
<p>pond.wiki never indexes files that look like secrets, such as <code>.env</code> files, keys and password exports.
The settings window has four tabs: General, Sources, File Types and Privacy.</p>

<h2 id="model">The model</h2>
<p>pond.wiki has one model: EmbeddingGemma 2. It turns text, images and sound into vectors on the GPU of your Mac.
pond.wiki has no text model, and it needs no API key.</p>
""")

page("install", "Install",
     "Install pond.wiki on a Mac: the MCP server for Claude Code and Codex",
     "Install pond.wiki with one command on a Mac with Apple silicon and macOS 14. What pondwiki install changes, "
     "how to update, and how to uninstall.",
     "Install pond.wiki",
     "This page tells you how to install, update and uninstall pond.wiki, and what install changes on your Mac.",
     f"""
<h2 id="requirements">Requirements</h2>
<ul>
  <li>A Mac with Apple silicon.</li>
  <li>macOS 14 or later.</li>
  <li>Claude Code, Codex, or both. Install sets up only these two agents. Other MCP clients need a manual entry (see <a href="/docs/agents/#other-clients">Other MCP clients</a>).</li>
</ul>

<h2 id="install">Install</h2>
<h3 id="script">With the install script</h3>
<ol>
  <li>Open Terminal.</li>
  <li>Run the install script:
{pre("curl -fsSL https://pensieve.tools/install.sh | sh")}</li>
  <li>Start a new Claude Code or Codex session. An agent loads its MCP servers when it starts, so a session that is open now does not have the tools.</li>
</ol>
<p>The script downloads the latest <code>Pond.dmg</code> from GitHub Releases. It copies the app to
<code>~/Applications</code>, then runs <code>pondwiki install</code> from the app. At the end, it opens the app.</p>
{table(["Variable", "What it does"], [
    ["<code>PONDWIKI_REF=v0.22.0</code>", "Installs that release, not the latest."],
    ["<code>PONDWIKI_APP=/path/Pond.app</code>", "Puts the app at that path."],
    ["<code>PONDWIKI_NO_START=1</code>", "Does not open the app at the end."],
])}

<h3 id="dmg">With the disk image</h3>
<ol>
  <li>Download <code>Pond.dmg</code> from <a href="https://github.com/TedHaley/pondwiki/releases/latest">GitHub Releases</a>.</li>
  <li>Open it, and drag Pond.app to Applications.</li>
  <li>Open Pond.app. At the first start, it asks to install. Click <strong>Continue</strong>.</li>
</ol>
<p>If you click Cancel, you can install later: click the menu bar item, click <strong>Settings…</strong>, then click
<strong>Install for Claude Code and Codex…</strong> on the General tab.</p>

<h3 id="source">From source</h3>
<p>You need Rust and the Swift command-line tools. Xcode is not necessary.</p>
{pre('''cargo build --release
sh mac/build.sh                    # builds mac/build/Pond.app
target/release/pondwiki install''')}

<h2 id="what-install-does">What <code>pondwiki install</code> changes</h2>
{table(["Change", "Where"], [
    ["Copies the program", "<code>~/.pondwiki/bin/pondwiki</code>. The LaunchAgent and the agents run this copy."],
    ["Links the command, so that a terminal finds <code>pondwiki</code>", "The first of <code>/opt/homebrew/bin</code>, <code>/usr/local/bin</code> and <code>~/.local/bin</code> that you can write to. Install prints the folder."],
    ["Adds a LaunchAgent that starts the daemon at login", "<code>~/Library/LaunchAgents/wiki.pond.plist</code>"],
    ["Adds the MCP server for Claude Code", "<code>~/.claude.json</code>, through <code>claude mcp add --scope user</code>"],
    ["Adds the MCP server for Codex", "<code>~/.codex/config.toml</code>, between <code># pondwiki:start</code> and <code># pondwiki:end</code>"],
    ["Adds the three skills", "<code>~/.agents/skills</code>, with links in <code>~/.claude/skills</code> and <code>~/.codex/skills</code>"],
    ["Adds a memory block", "<code>~/.claude/CLAUDE.md</code>, between <code>&lt;!-- pondwiki:memory:start --&gt;</code> markers"],
    ["Adds the prompt hook in shadow mode", "<code>UserPromptSubmit</code> in <code>~/.claude/settings.json</code>"],
])}
<ul>
  <li>Install skips an agent that is not installed.</li>
  <li>Install does not change an MCP server or a skill named <code>pondwiki</code> that it did not add. It stops with an error that tells you what to remove.</li>
  <li>Before install changes a file in <code>~/.claude</code>, it keeps a copy in <code>~/.pondwiki/backup</code>. It keeps the 5 newest copies of each file.</li>
  <li>Install does not change <code>settings.json</code> if the file is not in the 2-space JSON layout that Claude Code writes.</li>
  <li>The prompt hook starts in shadow mode. It finds memories and logs them, but it shows nothing. See <a href="/docs/memory/#prompt-hook">The prompt hook</a>.</li>
  <li>Install leaves Claude Code auto memory (<code>autoMemoryEnabled</code>) on. <code>pondwiki install --memory</code> turns it off, but only after all its checks pass. See <a href="/docs/memory/#auto-memory">Auto memory</a>.</li>
</ul>
<p>Indexing starts at once. The daemon first downloads the text part of the model. To see the progress, run:</p>
{pre("pondwiki status")}
<div class="note"><p>If install put the command link in <code>~/.local/bin</code> and that folder is not on your
<code>PATH</code>, add the line <code>export PATH="$HOME/.local/bin:$PATH"</code> to <code>~/.zshrc</code>.
Install does not change your shell files.</p></div>

<h2 id="commands">Commands</h2>
{table(["Command", "What it does"], [
    ["<code>pondwiki install [--memory]</code>", "Adds the parts in the table above."],
    ["<code>pondwiki status</code>", "Shows the daemon, the index, the model download, the prompt hook and auto memory."],
    ["<code>pondwiki uninstall [--purge]</code>", "Removes what install added. <code>--purge</code> also removes the index."],
    ["<code>pondwiki search &lt;query&gt;</code>", "Searches the index, as an agent does. Options: <code>--kind code|doc|session</code>, <code>--limit 8</code>."],
    ["<code>pondwiki thoughts</code>, <code>open</code>, <code>recall</code>, <code>watch</code>, <code>name</code>", 'Your work across sessions (see <a href="/docs/thoughts/#cli">Thoughts</a>).'],
    ["<code>pondwiki decisions &lt;topic&gt;</code>", "Earlier decisions about a topic. Options: <code>--limit 8</code>, <code>--since 2w</code>, <code>--project name</code>."],
    ["<code>pondwiki memory restore &lt;id&gt;</code>", 'Writes a forgotten memory file back (see <a href="/docs/memory/#forget">Forget and restore</a>).'],
    ["<code>pondwiki share init</code>, <code>share status</code>", "Writes a sample share rules file to <code>~/.pondwiki/share-rules.md</code>. Shows for each repo its project, and the sessions and memories that export or stay local."],
    ["<code>pondwiki export</code>", "Writes the session and memory chunks of shared projects, with their vectors, as JSONL. It sends nothing on the network. Options: <code>--project slug</code>, <code>--since</code> RFC 3339 time, <code>--out FILE</code> (default stdout)."],
    ["<code>pondwiki serve</code>", "Runs the daemon in this terminal. After install, launchd runs it."],
    ["<code>pondwiki mcp</code>", "MCP over stdio, connected to the daemon. Agents run this command."],
])}
<p>Each command takes <code>--port N</code> (or <code>PONDWIKI_PORT</code>, default 8790) and <code>--data DIR</code>
(or <code>PONDWIKI_DATA</code>, default <code>~/.pondwiki</code>).</p>

<h2 id="update">Update</h2>
<p>pond.wiki does not look for updates. To update, run the install script again:</p>
{pre("curl -fsSL https://pensieve.tools/install.sh | sh")}
<p>The script quits the app, replaces it, and runs <code>pondwiki install</code> again. Install copies the new
program and starts the daemon again. If you use the disk image, drag the new app to Applications. Then click
<strong>Install for Claude Code and Codex…</strong> again.</p>

<h3 id="from-pensieve">Update from pensieve</h3>
<p>pond.wiki was named pensieve before. When <code>pondwiki install</code> finds the old install, it:</p>
<ul>
  <li>Stops the old daemon and removes its LaunchAgent (<code>tools.pensieve</code>).</li>
  <li>Moves <code>~/.pensieve</code> to <code>~/.pondwiki</code>. It does not copy or delete data. A link
  <code>~/.pensieve</code> → <code>~/.pondwiki</code> stays until the next release.</li>
  <li>Replaces the <code>pensieve</code> MCP server, skills, memory block and prompt hook with the
  <code>pondwiki</code> ones. It removes only what the old install added.</li>
  <li>Puts a <code>pensieve</code> link to the new program in <code>~/.pondwiki/bin</code> until the next
  release.</li>
</ul>
<p><code>pensieve://</code> links and the <code>PENSIEVE_*</code> variables still work. Restart each agent session
that is open, so that it loads the <code>pondwiki</code> MCP server.</p>

<h2 id="uninstall">Uninstall</h2>
<ol>
  <li>Remove what install added:
{pre('''pondwiki uninstall           # the index stays in ~/.pondwiki
pondwiki uninstall --purge   # also removes ~/.pondwiki''')}</li>
  <li>Remove <code>Pond.app</code> from <code>~/Applications</code> or <code>/Applications</code>.</li>
</ol>
<p>Uninstall removes the prompt hook, the memory block, the skills, the MCP servers and the LaunchAgent. If
<code>install --memory</code> turned auto memory off, uninstall puts back the earlier value. Uninstall does not
remove your memory files. It does not remove the model, which is in the Hugging Face cache
(<code>~/.cache/huggingface/hub/models--google--embeddinggemma-2</code>).</p>
<p>You can also click <strong>Uninstall…</strong> on the General tab of the settings window. This keeps the
index.</p>
""")
