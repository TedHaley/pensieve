from pages_a import page, pre, table

STDIO_JSON = '''{
  "mcpServers": {
    "pondwiki": {
      "command": "/Users/you/.pondwiki/bin/pondwiki",
      "args": ["mcp"]
    }
  }
}'''

page("agents", "Agents",
     "pond.wiki for Claude Code, Codex and other MCP clients",
     "What pondwiki install adds to Claude Code and Codex: the MCP server, the skills, the memory block and the "
     "prompt hook. How to connect other MCP clients over stdio or HTTP, and how scopes work.",
     "Agents",
     "This page tells you what install adds to Claude Code and Codex, and how to connect other MCP clients.",
     f"""
<p><code>pondwiki install</code> sets up Claude Code and Codex. It skips an agent that is not installed. Restart
each open session after install, because an agent loads its MCP servers when it starts. You can connect other MCP
clients manually.</p>

<h2 id="claude-code">Claude Code</h2>
{table(["Part", "Where", "What it does"], [
    ["MCP server", "<code>~/.claude.json</code>, through <code>claude mcp add --scope user</code>", "Gives Claude Code the 13 tools in every project. Claude Code shows them as <code>mcp__pondwiki__search</code>, <code>mcp__pondwiki__read</code> and more."],
    ["Skills", "<code>~/.agents/skills</code>, with a link in <code>~/.claude/skills</code>", "<code>pondwiki-search</code>, <code>pondwiki-thoughts</code> and <code>pondwiki-memory</code>."],
    ["Memory block", "<code>~/.claude/CLAUDE.md</code>", "Tells Claude to call <code>memory</code> at the start of a task, to save with <code>remember</code>, and to call <code>record_state</code> when it stops."],
    ["Prompt hook", "<code>UserPromptSubmit</code> in <code>~/.claude/settings.json</code>", 'Finds memories that can apply to a prompt. It starts in shadow mode and shows nothing (see <a href="/docs/memory/#prompt-hook">The prompt hook</a>).'],
])}
<p>Install uses the <code>claude</code> command to add the MCP server. If the command is not found, install skips
the MCP server for Claude Code.</p>

<h2 id="codex">Codex</h2>
{table(["Part", "Where", "What it does"], [
    ["MCP server", "<code>~/.codex/config.toml</code>", "Gives Codex the 13 tools."],
    ["Skills", "<code>~/.agents/skills</code>, with a link in <code>~/.codex/skills</code>", "The same three skills."],
])}
<p>Install writes its entry between two marker lines. When uninstall removes the entry, the rest of the file stays
the same.</p>
{pre('''# pondwiki:start
[mcp_servers.pondwiki]
command = "/Users/you/.pondwiki/bin/pondwiki"
args = ["mcp"]
# pondwiki:end''')}
<p>Codex has no memory block and no prompt hook. pond.wiki indexes your Codex sessions from <code>~/.codex</code>,
so <code>search</code>, <code>thoughts</code> and <code>decisions</code> also find earlier Codex work.</p>

<h2 id="instructions">How agents know when to use pond.wiki</h2>
<ul>
  <li>The MCP server sends short instructions when an agent connects. They tell the agent to search before grep, to call <code>recall</code> for a <code>pondwiki://</code> link, and to call <code>decisions</code> before it recommends a design.</li>
  <li>The description of each tool says when to call it.</li>
  <li>The three skills give the details. Agents that read <code>~/.agents/skills</code> also get them.</li>
</ul>

<h2 id="other-clients">Other MCP clients</h2>
<p>Install does not set up other MCP clients. To connect one, add a stdio server that runs
<code>pondwiki mcp</code>. Use the full path of the program, because a client can have a different
<code>PATH</code> than your terminal. Replace <code>/Users/you</code> with your home folder.</p>
{pre(STDIO_JSON)}
<p>The key and the file name are different for each client. Read the MCP documentation of your client.</p>
<ul>
  <li><code>pondwiki mcp</code> connects to the daemon on port 8790. It does not start the daemon. The LaunchAgent that install adds keeps the daemon running.</li>
  <li>A client that speaks streamable HTTP can connect to <code>http://127.0.0.1:8790/mcp</code>.</li>
  <li>To use the skills, copy them from <code>~/.agents/skills</code> to the skills folder of your client, if it has one.</li>
</ul>

<h2 id="scope">Scopes</h2>
<p>Each MCP connection works in a scope: a part of the index. The tools return only items in the scope.</p>
<ul>
  <li><strong>auto</strong> is the default for <code>pondwiki mcp</code>. It uses the folder that the agent started in. In an indexed repo, the scope is that repo. Outside a repo, the scope is everything.</li>
  <li>In a repo that pond.wiki does not index, <code>search</code> tells the agent to use grep for code. Agent sessions and memory files are still in the scope.</li>
  <li>An HTTP connection has no folder. With no <code>?scope=</code> in the URL, it gets everything.</li>
</ul>
{pre('''pondwiki mcp --scope all                  # everything
pondwiki mcp --scope repos/<repo path>    # one repo''')}
""")
