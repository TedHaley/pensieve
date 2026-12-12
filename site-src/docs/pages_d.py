from pages_a import page, pre, table

page("benchmark", "Benchmark",
     "pond.wiki benchmark: MCP code search against grep for Claude Code agents",
     "How the Python app of pond.wiki (0.21 and earlier) was measured against grep with Claude Sonnet in Claude Code, "
     "and the first-index energy of 0.22 against 0.21. The method, the results and the limits.",
     "Benchmark",
     "This page tells you how we measured pond.wiki against grep, what the results are, and what we did not measure.",
     f"""
<div class="note warn"><p>The agent and search results on this page measured the Python app of pond.wiki (0.21
and earlier). pond.wiki 0.22 is a new app in Rust. The agent benchmark has not been run on 0.22 yet. Only the
<a href="#first-index">first-index numbers</a> measured 0.22.</p></div>

<div class="stats">
  <div><b>−47%</b><span>tool calls per lookup: 1.81 against 3.42</span></div>
  <div><b>−23%</b><span>cost per lookup: $0.039 against $0.051</span></div>
  <div><b>−29%</b><span>time per lookup: 6.8 s against 9.5 s</span></div>
  <div><b>90%</b><span>tasks solved, the same as with grep (129 / 144)</span></div>
</div>
<p>These four numbers are from the last batch (2026-10-13), with clean Claude Code settings. pond.wiki solved as many
tasks as grep, with about half the tool calls. An earlier batch, with pond.wiki 0.5.6, solved 91% against 85% with
grep. The later clean batches did not repeat this gain.</p>

<h2 id="method">Method</h2>
<ol>
  <li>A script made tasks from indexed code. Each task described one piece of code. The answer was the file that held it.</li>
  <li>It wrote each task in one of these styles: a plain description, a name that the code defines, an error string from the code, or a mix of a name and words.</li>
  <li>It split the tasks into a dev set, which we used to tune pond.wiki, and a test set, which we did not use to tune.</li>
  <li>It ran Claude Sonnet headless through Claude Code (<code>claude -p</code>) on each test task, once in each setup.</li>
  <li>It recorded whether the answer named the right file, the tool calls, the tokens, the time, and the cost that Claude Code reported.</li>
</ol>
{table(["Setup", "Tools that the agent had"], [
    ["grep", "Read, Grep and Glob"],
    ["guided", "Read, Grep and Glob, plus pond.wiki's <code>search</code>, <code>read</code> and <code>similar</code>, plus a “search before you grep” instructions block"],
    ["only", "pond.wiki's tools and Read, with no Grep or Glob. Only in the later batches."],
])}
{table(["Item", "Value"], [
    ["Model", "Claude Sonnet, in Claude Code"],
    ["Tasks", "72 held-out (test) tasks"],
    ["Repos", "4 repos, from 504 to 34,847 files"],
    ["Runs", "Each task twice in each setup: 144 runs per setup"],
    ["Order", "All setups of a batch ran interleaved, in one batch"],
])}
<p>Cost depends on the state of the prompt cache of Claude. The same tokens can cost 4 times more with a cold cache.
Thus we compare cost only between setups in one batch.</p>

<h2 id="results">Results: first batch (pond.wiki 0.5.6)</h2>
{table(["", "grep", "guided (pond.wiki)", "Change"], [
    ["Tasks solved", "123 / 144 (85%)", "<strong>131 / 144 (91%)</strong>", "+6 points"],
    ["Tool calls per lookup", "3.44", "<strong>1.97</strong>", "−43%"],
    ["Cost per lookup", "$0.050", "<strong>$0.041</strong>", "−18%"],
    ["Tokens per lookup", "67k", "<strong>57k</strong>", "−16%"],
    ["Time per lookup (mean)", "10.9 s", "<strong>8.6 s</strong>", "−21%"],
], num=(1, 2, 3))}

<h2 id="clean-runs">Results: later batches with clean settings</h2>
<p>The first batch loaded the Claude Code settings of the computer that ran it. The later batches loaded only the
settings of the repo (<code>--setting-sources project,local</code>). This is the last of them, run on 2026-10-13
with the same 72 tasks:</p>
{table(["Setup", "Solved", "Tool calls", "Cost per lookup", "Time (mean)"], [
    ["grep", "129 / 144", "3.42", "$0.051", "9.5 s"],
    ["guided", "129 / 144", "1.81", "$0.039", "6.8 s"],
    ["only", "130 / 144", "1.70", "$0.038", "6.5 s"],
], num=(1, 2, 3, 4))}
<ul>
  <li><strong>Accuracy was level with grep.</strong> This task set suits grep: most descriptions use words that are in the code.</li>
  <li><strong>Cost and time were lower.</strong> Guided was 23 to 25% cheaper and 25 to 29% faster than grep in the two clean batches.</li>
  <li><strong>6 tasks failed in every setup.</strong> Their description fits a near-copy of the answer as well as the answer.</li>
</ul>

<h2 id="search-only">Search alone, with no agent</h2>
<p>A second set measured one search, with no agent. It had 2,377 queries in the same four repos. Each query had one
right file. “@1” is the share of queries where the right file was first. The grep row is one case-insensitive grep,
with files ranked by the number of matches.</p>
{table(["Query kind", "Queries", "pond.wiki 0.6.4 @1", "grep @1"], [
    ["Question in plain words", "334", "47.9%", "0%"],
    ["Name plus words", "333", "70.9%", "0%"],
    ["Name", "219", "94.1%", "51.3%"],
    ["Exact string", "714", "84.6%", "85.2%"],
    ["String that 2 or more files contain", "404", "37.1%", "39.7%"],
    ["Message as it shows in a log", "373", "56.3%", "0%"],
    ["<strong>All</strong>", "2,377", "<strong>65.9%</strong>", "37.1%"],
], num=(1, 2, 3))}
<p>In the top 8 results, pond.wiki had the right file for 91.6% of queries. Grep had it for 53.1%. Grep was level
with pond.wiki on exact strings.</p>

<h2 id="overview-tool">Repo overviews</h2>
<p>We asked “Give me a high-level overview of this repository” in five repos, three times each. A second Claude run
checked each claim against the code. Only confirmed errors count.</p>
{table(["Setup", "Wrong claims (15 answers)", "Tool calls", "Cost", "Time (median)"], [
    ["grep, repo with no CLAUDE.md", "10", "4.1", "$0.056", "13.0 s"],
    ["Repo overview, repo with no CLAUDE.md", "<strong>4</strong>", "1.4", "$0.034", "12.0 s"],
    ["grep, repo with its CLAUDE.md", "3", "1.5", "$0.035", "10.0 s"],
    ["Repo overview, repo with its CLAUDE.md", "2", "1.2", "$0.044", "11.9 s"],
], num=(1, 2, 3, 4))}
<p>If a repo has good notes for the agent, grep needs no help. The overview helps most when a repo has no notes.
Today, <code>repo</code> with <code>part=overview</code> gives the overview.</p>

<h2 id="first-index">First index: 0.22 against 0.21</h2>
<p>Each version indexed the same repo (238 tracked files) into an empty data folder, on an Apple M4 Max on AC power.
Each number comes from one run.</p>
{table(["", "0.21", "0.22"], [
    ["Time to the full index", "115 s", "100 s"],
    ["CPU seconds", "64.1", "5.2"],
    ["Energy Impact, mean until the full index", "24.8", "3.8"],
    ["Peak memory", "4.1 GB", "2.3 GB"],
    ["Energy Impact when idle after the index", "9.4", "0.02"],
], num=(1, 2))}
<p>Energy Impact is the <code>POWER</code> column of <code>top</code>. It is a relative score, not watts. 0.22
embeds on the GPU, and CPU seconds do not include GPU time. These are thus not verified energy numbers.</p>

<h2 id="limits">What we did not measure</h2>
<ul>
  <li><strong>pond.wiki 0.22 with agents.</strong> The agent and search results above measured the Python app.</li>
  <li><strong>Other models and agents.</strong> Every agent run used Claude Sonnet in Claude Code. We did not measure Codex.</li>
  <li><strong>Other repos.</strong> The tasks came from four repos on one computer. We do not publish their names, and the run files are not public.</li>
  <li><strong>Full coding tasks.</strong> Each task asked the agent to find one file. We did not measure whether pond.wiki helps an agent fix a bug or ship a feature.</li>
  <li><strong>Generated tasks.</strong> A model wrote the tasks from the code. Real questions from real sessions are noisier.</li>
  <li><strong>Independent runs.</strong> Nobody outside the project has run the benchmark.</li>
</ul>
""")

SHARE_SAMPLE = "\n".join([
    "## project: pond-wiki", "share: yes", "tickets: PW-", "- github.com/me/pondwiki", "- github.com/me/*", "",
    "## project: side", "share: no", "- github.com/me/toy", "- ~/scratch/**", "",
    "## blocked", "- ticket: PW-42",
])

page("share", "Share by project",
     "pond.wiki share rules: export work sessions, keep side projects local",
     "pond.wiki exports the session and memory chunks of the projects that you share, with their vectors, as JSONL. "
     "Side projects and repos in no project stay local. File contents never go.",
     "Share by project",
     "This page tells you how to choose the sessions and memories that pond.wiki exports, and what a record holds.",
     f"""
<p>You can share the agent work of a project with your team, and keep your side projects local. You put repos and
folders into projects in a rules file. <code>pondwiki export</code> then writes the session and memory chunks of
the shared projects to a JSONL file. The export reads the index only. It sends nothing on the network.</p>
<p>An export holds only session and memory chunks. It never holds the contents of a file, or the vectors of your
code and documents.</p>

<h2 id="rules">The rules file</h2>
<p><code>pondwiki share init</code> writes a sample to <code>~/.pondwiki/share-rules.md</code>. Each project starts
with a <code>## project:</code> line:</p>
{pre(SHARE_SAMPLE)}
{table(["Line", "What it does"], [
    ["<code>share: yes</code> or <code>share: no</code>", "A project with no share line does not share."],
    ["<code>- github.com/me/app</code>", "A git remote. Use <code>*</code> in the owner or the name."],
    ["<code>- ~/scratch/**</code>", "A folder glob. <code>*</code> is one part of a path. <code>**</code> is all the folders below."],
    ["<code>tickets: PW-, POND-</code>", "The prefixes of the ticket keys of the project. A record names a ticket only when its key has one of these prefixes. A project with no tickets line names no tickets."],
    ["<code>## blocked</code>", "Subjects that never go, one <code>- kind: value</code> on each line. The kinds are <code>repo</code>, <code>session</code>, <code>pr</code> and <code>ticket</code>."],
])}

<h2 id="what-goes">What goes and what stays local</h2>
<p>A session chunk is one exchange: one prompt and its reply. It relates to the repo of its working folder and to the
repos of the files that it touched. A memory relates to the repo of its folder. pond.wiki applies these rules in
this order:</p>
<ol>
  <li>A record that relates to a <code>share: no</code> project stays local, also when it relates to a shared project.</li>
  <li>A record that relates to a repo in no project stays local.</li>
  <li>A record that relates to no project stays local.</li>
  <li>A record that relates to two shared projects goes to the first of them in the file.</li>
  <li>A record with a blocked subject stays local.</li>
</ol>
<p>Run <code>pondwiki share status</code> before an export. It shows each repo with its project, and the counts of
the exchanges and memories that export or stay local.</p>
{pre('''pondwiki share status
pondwiki export --out chunks.jsonl --project pond-wiki --since 2026-12-01T00:00:00Z''')}

<h2 id="record">What a record holds</h2>
{table(["Field", "Value"], [
    ["<code>kind</code>", "<code>session</code> or <code>memory</code>"],
    ["<code>project</code>", "The slug of its project"],
    ["<code>source_ref</code>", "A hash of the local id with a salt. The salt is in <code>~/.pondwiki/cloud-salt</code> and never goes out."],
    ["<code>text</code>", "The prompt and the reply, or the memory text. Your home folder becomes <code>~</code>. At most 16 KB."],
    ["<code>embedding</code>", "The 768 numbers of its EmbeddingGemma vector"],
    ["<code>subjects</code>", "The shared repos, the hashed session, and the pull requests and tickets that it names"],
    ["<code>created_at</code>", "The time of the exchange or of the memory"],
])}
<p>A record never holds an absolute path, a working folder, a branch name or a raw session id. The subjects let you
remove every record of one repo, session, pull request or ticket later.</p>
""")

page("privacy", "Privacy and data",
     "pond.wiki privacy: a local index, and what goes over the network",
     "pond.wiki indexes and searches on your Mac. This page lists where pond.wiki keeps data, what it changes, and "
     "each time it uses the network: the app download and the model download.",
     "Privacy and data",
     "This page tells you where pond.wiki keeps your data, and each time that pond.wiki or your agent uses the network.",
     f"""
<h2 id="local">What stays on your Mac</h2>
<ul>
  <li>Indexing and search run on your Mac. The model runs on the GPU of your Mac.</li>
  <li>The daemon listens on <code>127.0.0.1</code> only, port 8790 by default. Other computers cannot connect to it.</li>
  <li>pond.wiki has no analytics and no account.</li>
  <li>pond.wiki never indexes files that look like secrets: keys, <code>.env</code> files, password exports and recovery codes. The Privacy tab of the settings window lists the patterns.</li>
  <li>pond.wiki does not write to your repos.</li>
</ul>

<h2 id="where">Where pond.wiki keeps data</h2>
{table(["Path", "What it holds"], [
    ["<code>~/.pondwiki</code>", "The index, the settings (<code>settings.json</code>), the program, the log of MCP calls, the versions of your memory files, the memory trash, and the backups of the files that install changed. <code>pondwiki uninstall --purge</code> removes it."],
    ["<code>~/.cache/huggingface/hub</code>", "The model files."],
    ["<code>~/.claude/projects/*/memory</code>", 'The memory files that <code>remember</code> writes (see <a href="/docs/memory/">Memory</a>).'],
])}
<p>pond.wiki logs each MCP call: the tool, its arguments, the time and the size of the answer. The query stats come
from this log. For the prompt hook, the log keeps the length of the prompt, not its text.</p>
<p>Install also changes the files of Claude Code and Codex. See
<a href="/docs/install/#what-install-does">What install changes</a>.</p>

<h2 id="network">When pond.wiki uses the network</h2>
{table(["When", "What goes over the network", "To"], [
    ["You run the install script", "The download of <code>Pond.dmg</code>", "GitHub Releases"],
    ["The first start of the daemon", "The download of the config, the tokenizer and the text part of EmbeddingGemma 2", "Hugging Face (<code>huggingface.co</code>)"],
    ["The first image, video or audio file in use", "The download of the image part (about 340 MB) or the sound part (about 610 MB) of the model", "Hugging Face"],
])}
<p>If <code>HF_TOKEN</code> is set, or a Hugging Face token file exists, the model download sends that token.
pond.wiki makes no other network calls. It does not look for updates, and it does not call GitHub or your git
remotes.</p>
<p><code>pondwiki export</code> writes the sessions and memories of shared projects to a file on your Mac. It sends
nothing. See <a href="/docs/share/">Share by project</a>.</p>

<h2 id="agents">Your agent</h2>
<p>pond.wiki is a tool that your agent calls. If you use a cloud agent, such as Claude Code or Codex, what the agent
reads from pond.wiki goes to its provider. This is the same as a file that the agent reads with grep. pond.wiki sends
nothing to the agent until the agent calls a tool.</p>
<p>The prompt hook is the exception. When it is on and a floor is measured, it adds memory cards to a prompt. In
shadow mode, which install sets, it adds nothing.</p>

<h2 id="site">This website</h2>
<p>pensieve.tools counts page views with <a href="https://www.goatcounter.com/">GoatCounter</a>, which sets no
cookies. The app does not use it.</p>
""")

FAQ = [
    ("Is pond.wiki free?", "Yes. pond.wiki is free and open source under the MIT license. The code is on <a href=\"https://github.com/TedHaley/pondwiki\">GitHub</a>. There is no account and no paid plan."),
    ("Which Macs can run pond.wiki?", "A Mac with Apple silicon and macOS 14 or later. See <a href=\"/docs/install/#requirements\">Requirements</a>."),
    ("Which agents can use it?", "<code>pondwiki install</code> sets up Claude Code and Codex. Other MCP clients can connect manually over stdio or HTTP. See <a href=\"/docs/agents/\">Agents</a>."),
    ("Does anything leave my Mac?", "Your files, code and sessions do not leave because of pond.wiki. pond.wiki downloads the app and the model, and makes no other network calls. If your agent is a cloud agent, what it reads goes to its provider. See <a href=\"/docs/privacy/\">Privacy and data</a>."),
    ("Can I share my sessions with my team and keep side projects private?", "Yes. Put your repos into projects in <code>~/.pondwiki/share-rules.md</code>, and mark each project <code>share: yes</code> or <code>share: no</code>. <code>pondwiki export</code> writes only the sessions and memories of the shared projects to a file. A repo in no project stays local. See <a href=\"/docs/share/\">Share by project</a>."),
    ("Do I need an AI model or an API key?", "No. pond.wiki has one local model, EmbeddingGemma 2, for the search. It downloads the model at the first start. It has no text model."),
    ("Why does my terminal not find the pondwiki command?", "Install links the command into <code>/opt/homebrew/bin</code>, <code>/usr/local/bin</code> or <code>~/.local/bin</code>, and it prints the folder. If the folder is <code>~/.local/bin</code> and it is not on your <code>PATH</code>, add <code>export PATH=\"$HOME/.local/bin:$PATH\"</code> to <code>~/.zshrc</code>. You can also type the full path <code>~/.pondwiki/bin/pondwiki</code>."),
    ("How do I make my agent use pond.wiki and not grep?", "<code>pondwiki install</code> adds the MCP server and the <code>pondwiki-search</code> skill. The MCP server also tells the agent to search before grep. Agents still use grep to list every use of a name that they already know."),
    ("Is it better than grep?", "In our benchmark of the Python app, it found the right file with about half the tool calls, at 18 to 25% lower cost. pond.wiki 0.22 is not measured yet. See the <a href=\"/docs/benchmark/\">benchmark</a> for the method and the limits."),
    ("Does pond.wiki replace Claude Code auto memory?", "Not yet. pond.wiki reads and writes the same memory files, and auto memory stays on. <code>pondwiki install --memory</code> turns auto memory off only after the prompt hook has a measured floor. See <a href=\"/docs/memory/#auto-memory\">Auto memory</a>."),
    ("Why does the prompt hook show nothing?", "Install sets the hook to shadow mode. It finds memories and logs them, but it shows nothing. No floor is measured yet, so it shows no cards in <code>on</code> mode either. See <a href=\"/docs/memory/#prompt-hook\">The prompt hook</a>."),
    ("How do I see what pond.wiki indexes?", "Run <code>pondwiki status</code>. It shows the number of repos, code chunks, files and sessions, and what pond.wiki indexes now. The menu bar item shows a short status."),
    ("Can I limit an agent to one repo?", "By default, the scope of an agent is the repo that it started in. See <a href=\"/docs/agents/#scope\">Scopes</a>."),
    ("How do I uninstall it?", "Run <code>pondwiki uninstall</code>, or <code>pondwiki uninstall --purge</code> to also remove the index. See <a href=\"/docs/install/#uninstall\">Uninstall</a>."),
    ("How do I report a bug?", "Open an issue on <a href=\"https://github.com/TedHaley/pondwiki/issues/new/choose\">GitHub</a>."),
]

page("faq", "FAQ",
     "pond.wiki FAQ: Macs, privacy, agents, memory and grep",
     "Answers about pond.wiki: price, which Macs and agents it works with, privacy, the model, memory, the prompt "
     "hook, and how it compares with grep.",
     "Frequently asked questions",
     "This page answers the questions that people ask most about pond.wiki.",
     "".join(f'<h2 id="q{i}">{q}</h2><p>{a}</p>' for i, (q, a) in enumerate(FAQ, 1)),
     )
