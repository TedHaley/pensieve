//! Claude Code memory files: the frontmatter reader, the surgical update and the writer of a new file.
//!
//! A memory file is `---`, a few `key: value` lines, `---`, then a markdown body. Claude Code has written several
//! layouts over time: keys nested under `metadata:` (with or without a trailing space after the colon), a legacy
//! flat layout with `type:` and `originSessionId:` at the top level, double-quoted, single-quoted and bare values.
//! One tolerant line parser reads all of them (no YAML crate, so there is one parse path). The reader never rejects
//! a file: a value it cannot read is None.
//!
//! The update changes only the values of `description`, `type` and `modified` and the body. Every other byte of the
//! frontmatter stays: the creator's `originSessionId`, unknown keys, key order, quote style and line endings. The
//! file is parsed back before it is returned, and a mismatch is an error, so a caller never writes a wrong file.

/// The kind of a memory, as Claude Code names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Type {
    User,
    Feedback,
    Project,
    Reference,
}

impl Type {
    pub fn parse(s: &str) -> Option<Type> {
        match s.trim().to_ascii_lowercase().as_str() {
            "user" => Some(Type::User),
            "feedback" => Some(Type::Feedback),
            "project" => Some(Type::Project),
            "reference" => Some(Type::Reference),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Type::User => "user",
            Type::Feedback => "feedback",
            Type::Project => "project",
            Type::Reference => "reference",
        }
    }
}

/// Where the metadata keys are: under `metadata:`, at the top level (legacy), or nowhere.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Layout {
    Nested,
    Flat,
    #[default]
    None,
}

/// How a value was written.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Quote {
    Double,
    Single,
    #[default]
    Bare,
    /// A `>` or `|` block scalar: the value is on the indented lines that follow the key.
    Block,
}

/// One entry of the frontmatter: a key line and the block-scalar lines under it, with their exact bytes.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct FmLine {
    /// The exact text of the entry, line endings included.
    pub raw: String,
    /// None for a line the grammar does not know (a comment, a blank line, a list item).
    pub key: Option<String>,
    /// Under `metadata:`.
    pub nested: bool,
    pub quote: Quote,
    /// The decoded value. None when it is empty or cannot be read.
    pub value: Option<String>,
    /// The byte offset in `raw` where the value starts (after `key:` and its spaces).
    vstart: usize,
}

/// A parsed memory file.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct MemFile {
    /// None when the file has no frontmatter or no `name:`; the caller uses the file stem.
    pub name: Option<String>,
    pub description: Option<String>,
    pub mtype: Option<Type>,
    /// `originSessionId`: the session that created the memory.
    pub origin: Option<String>,
    pub modified: Option<String>,
    pub node_type: Option<String>,
    pub has_frontmatter: bool,
    /// The byte offset of the body: after the closing `---` line, or 0 when there is no frontmatter.
    pub body_offset: usize,
    pub layout: Layout,
    pub crlf: bool,
    /// Every frontmatter entry in file order, unknown keys included.
    pub lines: Vec<FmLine>,
}

impl MemFile {
    /// The body of `text`, the text this MemFile was parsed from.
    pub fn body<'a>(&self, text: &'a str) -> &'a str {
        text.get(self.body_offset..).unwrap_or("")
    }
}

/// What the writer puts in a file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fields {
    pub name: String,
    pub description: String,
    pub mtype: Type,
    /// UTC ISO 8601 with milliseconds and Z, as [`now_modified`] gives.
    pub modified: String,
    pub body: String,
}

/// The time now in the form Claude Code writes in `modified`: `2026-12-08T21:07:09.520Z`.
pub fn now_modified() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

fn strip_eol(line: &str) -> &str {
    line.strip_suffix('\n').map(|l| l.strip_suffix('\r').unwrap_or(l)).unwrap_or(line)
}

fn indent_of(s: &str) -> usize {
    s.len() - s.trim_start_matches([' ', '\t']).len()
}

/// `key` and the rest of the line after `key:`, when the line is a key line.
fn key_of(s: &str) -> Option<(&str, &str)> {
    let (k, rest) = s.split_once(':')?;
    let ok = !k.is_empty()
        && k.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && k.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'));
    (ok && (rest.is_empty() || rest.starts_with([' ', '\t']))).then_some((k, rest))
}

/// The end of a double-quoted scalar that starts at byte 0 of `v`: the byte index of its closing quote.
fn dq_end(v: &str) -> Option<usize> {
    let mut esc = false;
    for (i, c) in v.char_indices().skip(1) {
        match c {
            _ if esc => esc = false,
            '\\' => esc = true,
            '"' => return Some(i),
            _ => {}
        }
    }
    None
}

/// The value of a single-quoted scalar that starts at byte 0 of `v`, and the byte index of its closing quote.
fn single_quoted(v: &str) -> Option<(String, usize)> {
    let mut out = String::new();
    let mut it = v.char_indices().skip(1).peekable();
    while let Some((i, c)) = it.next() {
        if c == '\'' {
            if it.peek().is_some_and(|&(_, n)| n == '\'') {
                it.next();
                out.push('\'');
            } else {
                return Some((out, i));
            }
        } else {
            out.push(c);
        }
    }
    None
}

/// The value of a key line (`rest` is what follows `key:`) and its quote style. `more` are the lines after the key
/// line; a block scalar takes the ones indented deeper than `indent` and says how many it took.
fn value_of(rest: &str, indent: usize, more: &[&str]) -> (Option<String>, Quote, usize) {
    let v = rest.trim();
    // A quoted scalar with more text after it (`"LinkedIn ID" and "page" differ`) is not YAML; the writer meant the
    // whole line as plain text, so it reads as bare. A comment after the quote is fine.
    let tail_ok = |end: usize| {
        let t = v[end + 1..].trim_start();
        t.is_empty() || (t.starts_with('#') && v[end + 1..].starts_with([' ', '\t']))
    };
    if v.starts_with('"') {
        match dq_end(v) {
            Some(e) if tail_ok(e) => return (serde_json::from_str::<String>(&v[..=e]).ok(), Quote::Double, 0),
            Some(_) => return (Some(v.to_string()), Quote::Bare, 0),
            None => return (None, Quote::Double, 0),
        }
    }
    if v.starts_with('\'') {
        return match single_quoted(v) {
            Some((s, e)) if tail_ok(e) => (Some(s), Quote::Single, 0),
            Some(_) => (Some(v.to_string()), Quote::Bare, 0),
            None => (None, Quote::Single, 0),
        };
    }
    let block = v.starts_with(['>', '|']) && v[1..].chars().all(|c| matches!(c, '+' | '-' | '0'..='9'));
    if block {
        let mut taken = 0;
        for l in more {
            let s = strip_eol(l);
            if s.trim().is_empty() || indent_of(s) > indent {
                taken += 1;
            } else {
                break;
            }
        }
        // trailing blank lines belong to the frontmatter, not to the scalar
        while taken > 0 && strip_eol(more[taken - 1]).trim().is_empty() {
            taken -= 1;
        }
        let lines: Vec<&str> = more[..taken].iter().map(|l| strip_eol(l)).collect();
        let cut = lines.iter().filter(|l| !l.trim().is_empty()).map(|l| indent_of(l)).min().unwrap_or(0);
        let body: Vec<&str> = lines.iter().map(|l| l.get(cut..).unwrap_or("")).collect();
        let text = if v.starts_with('|') {
            body.join("\n")
        } else {
            let mut out = String::new();
            for l in body {
                if l.is_empty() {
                    out.push('\n');
                } else {
                    if !out.is_empty() && !out.ends_with('\n') {
                        out.push(' ');
                    }
                    out.push_str(l);
                }
            }
            out
        };
        let text = text.trim().to_string();
        return ((!text.is_empty()).then_some(text), Quote::Block, taken);
    }
    ((!v.is_empty()).then(|| v.to_string()), Quote::Bare, 0)
}

/// Read a memory file. Never fails: what it cannot read is None.
pub fn parse(text: &str) -> MemFile {
    let mut m = MemFile::default();
    let start = if text.starts_with("---\n") {
        4
    } else if text.starts_with("---\r\n") {
        5
    } else {
        return m;
    };
    let mut raw: Vec<&str> = Vec::new();
    let mut pos = start;
    let mut close = None;
    while pos < text.len() {
        let end = text[pos..].find('\n').map_or(text.len(), |i| pos + i + 1);
        let line = &text[pos..end];
        if strip_eol(line) == "---" {
            close = Some(end);
            break;
        }
        raw.push(line);
        pos = end;
    }
    let Some(close) = close else { return m };
    m.has_frontmatter = true;
    m.crlf = start == 5;
    m.body_offset = close;
    let mut in_meta = false;
    let mut has_meta = false;
    let mut i = 0;
    while i < raw.len() {
        let line = raw[i];
        let s = strip_eol(line);
        let ind = indent_of(s);
        let key = key_of(s.trim_start());
        let nested = ind > 0 && in_meta;
        let mut e = FmLine { raw: line.to_string(), ..Default::default() };
        i += 1;
        match key {
            Some((k, rest)) if ind == 0 || nested => {
                if ind == 0 {
                    in_meta = k == "metadata" && rest.trim().is_empty();
                    has_meta |= in_meta;
                }
                let (value, quote, taken) = value_of(rest, ind, &raw[i..]);
                for l in &raw[i..i + taken] {
                    e.raw.push_str(l);
                }
                i += taken;
                e.vstart = s.len() - rest.trim_start().len();
                e.key = Some(k.to_string());
                e.nested = nested;
                e.quote = quote;
                e.value = value;
            }
            _ => {}
        }
        m.lines.push(e);
    }
    // the last of a repeated key wins; metadata wins over the top level, except for name and description
    let get = |key: &str, nested: bool| {
        m.lines.iter().rev().find(|e| e.key.as_deref() == Some(key) && e.nested == nested).and_then(|e| e.value.clone())
    };
    let pick = |key: &str, meta_first: bool| {
        if meta_first { get(key, true).or_else(|| get(key, false)) } else { get(key, false).or_else(|| get(key, true)) }
    };
    m.name = pick("name", false);
    m.description = pick("description", false);
    m.mtype = pick("type", true).as_deref().and_then(Type::parse);
    m.origin = pick("originSessionId", true);
    m.modified = pick("modified", true);
    m.node_type = pick("node_type", true);
    let top = |key: &str| m.lines.iter().any(|e| !e.nested && e.key.as_deref() == Some(key));
    m.layout = if has_meta {
        Layout::Nested
    } else if top("type") || top("originSessionId") {
        Layout::Flat
    } else {
        Layout::None
    };
    m
}

/// A description on one line: a newline becomes a space.
fn one_line(s: &str) -> String {
    s.trim().replace("\r\n", " ").replace(['\r', '\n'], " ")
}

/// A value YAML reads back as the same string when written bare.
fn bare_safe(s: &str) -> bool {
    let special = ["true", "false", "null", "yes", "no", "on", "off", "~"];
    !s.is_empty()
        && s.trim() == s
        && !s.starts_with(['-', '?', ':', ',', '[', ']', '{', '}', '#', '&', '*', '!', '|', '>', '\'', '"', '%', '@', '`'])
        && !s.contains(": ")
        && !s.contains(" #")
        && !s.ends_with(':')
        && !s.chars().any(char::is_control)
        && !special.contains(&s.to_ascii_lowercase().as_str())
        && s.parse::<f64>().is_err()
}

fn double(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into())
}

/// `s` written bare when that is safe, else double-quoted.
fn scalar(s: &str) -> String {
    if bare_safe(s) { s.to_string() } else { double(s) }
}

/// `s` in the quote style `q`, or double-quoted when `s` is not safe in it.
fn in_style(s: &str, q: Quote) -> String {
    match q {
        Quote::Single => format!("'{}'", s.replace('\'', "''")),
        Quote::Bare if bare_safe(s) => s.to_string(),
        _ => double(s),
    }
}

/// The body as it goes into a file: trimmed, with the file's line endings, and one final line ending.
fn body_text(body: &str, eol: &str) -> String {
    let b = body.trim().replace("\r\n", "\n");
    let b = if eol == "\n" { b } else { b.replace('\n', eol) };
    format!("{b}{eol}")
}

/// The bytes of a new memory file, in the layout and key order Claude Code writes. Without `origin` (the creating
/// session is not known) the `originSessionId` line is left out.
pub fn new_file(f: &Fields, origin: Option<&str>) -> Result<String, String> {
    let mut out = format!("---\nname: {}\ndescription: {}\nmetadata:\n  node_type: memory\n  type: {}\n",
                          scalar(f.name.trim()), double(&one_line(&f.description)), f.mtype.as_str());
    if let Some(o) = origin {
        out.push_str(&format!("  originSessionId: {}\n", scalar(o.trim())));
    }
    out.push_str(&format!("  modified: {}\n---\n\n{}", scalar(&f.modified), body_text(&f.body, "\n")));
    verify(&out, f)?;
    Ok(out)
}

/// Check that `text` reads back as `f`.
pub fn verify(text: &str, f: &Fields) -> Result<(), String> {
    let m = parse(text);
    let mut bad = Vec::new();
    if m.name.as_deref() != Some(f.name.trim()) {
        bad.push("name");
    }
    if m.description.as_deref() != Some(one_line(&f.description).as_str()) {
        bad.push("description");
    }
    if m.mtype != Some(f.mtype) {
        bad.push("type");
    }
    if m.modified.as_deref() != Some(f.modified.as_str()) {
        bad.push("modified");
    }
    if m.body(text).trim().replace("\r\n", "\n") != f.body.trim().replace("\r\n", "\n") {
        bad.push("body");
    }
    if bad.is_empty() { Ok(()) } else { Err(format!("the new file does not read back: {} differ", bad.join(", "))) }
}

/// How many keyless lines after entry `i` belong to its value: a quoted value that the reader could not read on its
/// own line goes on to the line that closes its quote. Err: the quote never closes before the next key.
fn continuation(m: &MemFile, i: usize) -> Result<usize, String> {
    let e = &m.lines[i];
    if e.value.is_some() || !matches!(e.quote, Quote::Double | Quote::Single) {
        return Ok(0);
    }
    let closed = |v: &str| if e.quote == Quote::Double { dq_end(v).is_some() } else { single_quoted(v).is_some() };
    let mut v = e.raw.get(e.vstart..).unwrap_or("").trim_start().to_string();
    if closed(&v) {
        return Ok(0);
    }
    for (k, l) in m.lines[i + 1..].iter().enumerate() {
        if l.key.is_some() {
            break;
        }
        v.push_str(&l.raw);
        if closed(&v) {
            return Ok(k + 1);
        }
    }
    Err(format!("the {} value in the frontmatter opens a quote that does not close; fix the file by hand",
                e.key.as_deref().unwrap_or("")))
}

/// Rewrite an entry's value in place: the key, its indent and its spacing stay.
fn replace_value(e: &FmLine, value: &str, eol: &str) -> String {
    let first = strip_eol(e.raw.split_inclusive('\n').next().unwrap_or(""));
    let head = &first[..e.vstart.min(first.len())];
    let sep = if head.ends_with([' ', '\t']) { "" } else { " " };
    format!("{head}{sep}{value}{eol}")
}

/// The file `old` with the description, type, modified and body of `f`. The name is not changed: a `f.name` that
/// differs from the file's name is an error. A file without frontmatter gets the frontmatter of a new file.
pub fn update(old: &str, f: &Fields) -> Result<String, String> {
    let m = parse(old);
    if !m.has_frontmatter {
        return new_file(f, None);
    }
    if m.name.as_deref() != Some(f.name.trim()) {
        return Err(format!("the name of a memory does not change (file: {:?}, asked: {:?})", m.name, f.name));
    }
    let eol = if m.crlf { "\r\n" } else { "\n" };
    let last = |key: &str, nested: bool| m.lines.iter().rposition(|e| e.key.as_deref() == Some(key) && e.nested == nested);
    let desc_at = last("description", false);
    let type_at = if m.layout == Layout::Nested { last("type", true) } else { last("type", false) };
    let mod_at = last("modified", true).or_else(|| last("modified", false));
    let desc = one_line(&f.description);
    let mut out: Vec<String> = m.lines.iter().map(|e| e.raw.clone()).collect();
    let replace = |i: usize, value: String, out: &mut Vec<String>| -> Result<(), String> {
        let more = continuation(&m, i)?;
        out[i] = value;
        for line in out.iter_mut().skip(i + 1).take(more) {
            line.clear();
        }
        Ok(())
    };
    if let Some(i) = desc_at {
        let e = &m.lines[i];
        let q = if e.quote == Quote::Block { Quote::Double } else { e.quote };
        replace(i, replace_value(e, &in_style(&desc, q), eol), &mut out)?;
    }
    if let Some(i) = type_at {
        replace(i, replace_value(&m.lines[i], &in_style(f.mtype.as_str(), m.lines[i].quote), eol), &mut out)?;
    }
    if let Some(i) = mod_at {
        replace(i, replace_value(&m.lines[i], &in_style(&f.modified, m.lines[i].quote), eol), &mut out)?;
    }
    // insertions, from the back so that earlier indexes stay valid
    let mut inserts: Vec<(usize, String)> = Vec::new();
    match m.layout {
        Layout::Nested => {
            let meta = m.lines.iter().position(|e| !e.nested && e.key.as_deref() == Some("metadata")).unwrap_or(0);
            let end = m.lines.iter().enumerate().skip(meta + 1).take_while(|(_, e)| e.nested || e.key.is_none())
                .filter(|(_, e)| e.nested).map(|(i, _)| i + 1).last().unwrap_or(meta + 1);
            if type_at.is_none() {
                inserts.push((end, format!("  type: {}{eol}", f.mtype.as_str())));
            }
            if mod_at.is_none() {
                inserts.push((end, format!("  modified: {}{eol}", scalar(&f.modified))));
            }
        }
        Layout::Flat => {
            let at = type_at.map_or(m.lines.len(), |i| i + 1);
            if type_at.is_none() {
                inserts.push((at, format!("type: {}{eol}", f.mtype.as_str())));
            }
            if mod_at.is_none() {
                inserts.push((at, format!("modified: {}{eol}", scalar(&f.modified))));
            }
        }
        Layout::None => {
            let mut block = format!("metadata:{eol}");
            if type_at.is_none() {
                block.push_str(&format!("  type: {}{eol}", f.mtype.as_str()));
            }
            if mod_at.is_none() {
                block.push_str(&format!("  modified: {}{eol}", scalar(&f.modified)));
            }
            inserts.push((m.lines.len(), block));
        }
    }
    if desc_at.is_none() {
        let at = last("name", false).map_or(0, |i| i + 1);
        inserts.push((at, format!("description: {}{eol}", double(&desc))));
    }
    // same position: keep the order they were pushed in
    inserts.sort_by_key(|(i, _)| *i);
    for (i, text) in inserts.into_iter().rev() {
        out.insert(i, text);
    }
    let open = if m.crlf { "---\r\n" } else { "---\n" };
    let text = format!("{open}{}---{eol}{eol}{}", out.concat(), body_text(&f.body, eol));
    verify(&text, f)?;
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields(desc: &str, t: Type, body: &str) -> Fields {
        Fields { name: "x".into(), description: desc.into(), mtype: t, modified: "2026-12-08T21:07:09.520Z".into(), body: body.into() }
    }

    type Five = (Option<String>, Option<String>, Option<Type>, Option<String>, Option<String>);

    /// (name, description, type, origin, modified) of a parse.
    fn five(text: &str) -> Five {
        let m = parse(text);
        (m.name, m.description, m.mtype, m.origin, m.modified)
    }

    fn s(v: &str) -> Option<String> {
        Some(v.to_string())
    }

    #[test]
    fn every_frontmatter_variant_parses() {
        let full = (s("n"), s("d"), Some(Type::Project), s("abc"), s("2026-01-02T03:04:05.006Z"));
        // nested metadata, 4 keys, both orders
        let a = "---\nname: n\ndescription: \"d\"\nmetadata:\n  node_type: memory\n  type: project\n  originSessionId: abc\n  modified: 2026-01-02T03:04:05.006Z\n---\n\nbody\n";
        let b = "---\nname: n\ndescription: \"d\"\nmetadata:\n  modified: 2026-01-02T03:04:05.006Z\n  originSessionId: abc\n  type: project\n  node_type: memory\n---\n\nbody\n";
        assert_eq!(five(a), full);
        assert_eq!(five(b), full);
        assert_eq!(parse(a).layout, Layout::Nested);
        assert_eq!(parse(a).node_type, s("memory"));
        assert_eq!(parse(a).body(a), "\nbody\n");
        // metadata with type only; node_type + type
        assert_eq!(five("---\nname: n\ndescription: d\nmetadata:\n  type: user\n---\nb"), (s("n"), s("d"), Some(Type::User), None, None));
        let m = parse("---\nname: n\ndescription: d\nmetadata:\n  node_type: memory\n  type: reference\n---\nb");
        assert_eq!((m.mtype, m.node_type.as_deref()), (Some(Type::Reference), Some("memory")));
        // legacy flat layout
        let flat = "---\nname: n\ndescription: d\ntype: feedback\noriginSessionId: abc\n---\nb\n";
        assert_eq!(five(flat), (s("n"), s("d"), Some(Type::Feedback), s("abc"), None));
        assert_eq!(parse(flat).layout, Layout::Flat);
        // metadata wins over the top level
        assert_eq!(parse("---\nname: n\ntype: user\nmetadata:\n  type: project\n---\n").mtype, Some(Type::Project));
        // `metadata: ` with a trailing space
        assert_eq!(five("---\nname: n\ndescription: d\nmetadata: \n  type: project\n  originSessionId: abc\n---\nb").2, Some(Type::Project));
        // value forms
        let d = |line: &str| parse(&format!("---\nname: n\n{line}\n---\nb")).description;
        assert_eq!(d(r#"description: "say \"hi\" — ok""#), s("say \"hi\" — ok"));
        assert_eq!(d("description: 'it''s: fine'"), s("it's: fine"));
        assert_eq!(d("description: bare: with colon # and hash"), s("bare: with colon # and hash"));
        assert_eq!(d("description: >\n  folded\n  text\n\n  para"), s("folded text\npara"));
        assert_eq!(d("description: |-\n  kept\n  lines"), s("kept\nlines"));
        assert_eq!(d("description:"), None);
        assert_eq!(d("description: \"unterminated"), None);
        // shapes from real files: quotes inside a double-quoted value; a quoted start with more text (not YAML)
        assert_eq!(d(r#"description: "'Monitor X' is not approval""#), s("'Monitor X' is not approval"));
        assert_eq!(d(r#"description: "LinkedIn ID" and "page" differ"#), s(r#""LinkedIn ID" and "page" differ"#));
        assert_eq!(d("description: 'a' and b"), s("'a' and b"));
        assert_eq!(d(r#"description: "quoted" # comment"#), s("quoted"));
        // no modified, CRLF, no final newline
        assert_eq!(five("---\r\nname: n\r\ndescription: \"d\"\r\nmetadata:\r\n  type: project\r\n  originSessionId: abc\r\n---\r\nb\r\n"),
                   (s("n"), s("d"), Some(Type::Project), s("abc"), None));
        assert!(parse("---\r\nname: n\r\n---\r\n").crlf);
        let nofinal = "---\nname: n\ndescription: d\n---";
        assert_eq!(five(nofinal).1, s("d"));
        assert_eq!(parse(nofinal).body(nofinal), "");
        // no frontmatter, unterminated frontmatter
        let none = parse("just a note\n");
        assert_eq!((none.has_frontmatter, none.name, none.body_offset), (false, None, 0));
        assert!(!parse("---\nname: n\nno end").has_frontmatter);
        // unknown keys are kept with their bytes
        let u = parse("---\nname: n\nx-custom:  'v'  \n# comment\ndescription: d\n---\n");
        assert_eq!(u.description, s("d"));
        assert!(u.lines.iter().any(|e| e.raw == "x-custom:  'v'  \n" && e.key.as_deref() == Some("x-custom")));
        assert!(u.lines.iter().any(|e| e.raw == "# comment\n" && e.key.is_none()));
        // unknown type
        assert_eq!(parse("---\ntype: other\n---\n").mtype, None);
    }

    #[test]
    fn update_changes_only_description_type_modified_and_body() {
        let old = "---\nname: n\ndescription: \"old\"\nx-keep: 'q'   \nmetadata: \n  node_type: memory\n  type: project\n  originSessionId: abc\n  modified: 2026-01-01T00:00:00.000Z\n  extra: 1\n---\n\nold body\n";
        let new = update(old, &Fields { name: "n".into(), ..fields("new \"desc\"", Type::Feedback, "new body") }).unwrap();
        assert_eq!(new, "---\nname: n\ndescription: \"new \\\"desc\\\"\"\nx-keep: 'q'   \nmetadata: \n  node_type: memory\n  type: feedback\n  originSessionId: abc\n  modified: 2026-12-08T21:07:09.520Z\n  extra: 1\n---\n\nnew body\n");
    }

    #[test]
    fn update_keeps_quote_style_and_crlf() {
        let f = |d: &str| Fields { name: "n".into(), ..fields(d, Type::User, "b\nc") };
        let sq = "---\r\nname: n\r\ndescription: 'old'\r\nmetadata:\r\n  type: 'project'\r\n  modified: \"2026-01-01T00:00:00.000Z\"\r\n---\r\nx\r\n";
        assert_eq!(update(sq, &f("it's")).unwrap(),
                   "---\r\nname: n\r\ndescription: 'it''s'\r\nmetadata:\r\n  type: 'user'\r\n  modified: \"2026-12-08T21:07:09.520Z\"\r\n---\r\n\r\nb\r\nc\r\n");
        let bare = "---\nname: n\ndescription: old\nmetadata:\n  type: user\n---\nx";
        assert!(update(bare, &f("plain words")).unwrap().contains("\ndescription: plain words\n"));
        // not safe bare: becomes double-quoted
        assert!(update(bare, &f("a: b")).unwrap().contains("\ndescription: \"a: b\"\n"));
        // a block scalar becomes one double-quoted line, and the lines under it go
        let block = "---\nname: n\ndescription: >\n  one\n  two\nmetadata:\n  type: user\n---\nx";
        let out = update(block, &f("new\nline")).unwrap();
        assert!(out.starts_with("---\nname: n\ndescription: \"new line\"\nmetadata:\n  type: user\n  modified: 2026-12-08T21:07:09.520Z\n---\n"), "{out}");
    }

    #[test]
    fn update_replaces_a_quoted_value_over_several_lines_whole() {
        let f = |d: &str| Fields { name: "n".into(), ..fields(d, Type::User, "b") };
        let dq = "---\nname: n\ndescription: \"first part\n  second part\"\nmetadata:\n  type: user\n---\nx";
        assert_eq!(parse(dq).description, None, "the reader takes one line only");
        let out = update(dq, &f("new text")).unwrap();
        assert!(out.starts_with("---\nname: n\ndescription: \"new text\"\nmetadata:\n  type: user\n"), "{out}");
        assert!(!out.contains("second part"), "{out}");
        let sq = "---\nname: n\ndescription: 'it''s\n  long'\nmetadata:\n  type: user\n---\nx";
        assert!(!update(sq, &f("short")).unwrap().contains("long'"));
        // a quote that never closes before the next key: nothing is written
        let open = "---\nname: n\ndescription: \"never closed\n  more\nmetadata:\n  type: user\n---\nx";
        assert!(update(open, &f("x")).unwrap_err().contains("does not close"));
    }

    #[test]
    fn update_keeps_a_flat_file_flat_and_inserts_modified_after_type() {
        let flat = "---\nname: n\ndescription: d\ntype: feedback\noriginSessionId: abc\n---\nb\n";
        let out = update(flat, &Fields { name: "n".into(), ..fields("d2", Type::Project, "b2") }).unwrap();
        assert_eq!(out, "---\nname: n\ndescription: d2\ntype: project\nmodified: 2026-12-08T21:07:09.520Z\noriginSessionId: abc\n---\n\nb2\n");
        assert_eq!(parse(&out).layout, Layout::Flat);
        // nested without modified: inserted as the last key of metadata, before keys after the section
        let nested = "---\nname: n\nmetadata:\n  type: user\n  originSessionId: abc\nzzz: tail\n---\nb";
        let out = update(nested, &Fields { name: "n".into(), ..fields("d", Type::User, "b") }).unwrap();
        assert_eq!(out, "---\nname: n\ndescription: \"d\"\nmetadata:\n  type: user\n  originSessionId: abc\n  modified: 2026-12-08T21:07:09.520Z\nzzz: tail\n---\n\nb\n");
        // no metadata and no type: a metadata block is added
        let out = update("---\nname: n\ndescription: d\n---\nb", &Fields { name: "n".into(), ..fields("d", Type::User, "b") }).unwrap();
        assert_eq!(out, "---\nname: n\ndescription: d\nmetadata:\n  type: user\n  modified: 2026-12-08T21:07:09.520Z\n---\n\nb\n");
    }

    #[test]
    fn update_refuses_a_name_change_and_a_file_that_does_not_read_back() {
        let old = "---\nname: n\ndescription: d\nmetadata:\n  type: user\n---\nb";
        assert!(update(old, &Fields { name: "other".into(), ..fields("d", Type::User, "b") }).is_err());
        let good = update(old, &Fields { name: "n".into(), ..fields("d", Type::User, "b") }).unwrap();
        // a forced mismatch: the parse-back check names the field
        let e = verify(&good, &Fields { name: "n".into(), ..fields("d", Type::Project, "b") }).unwrap_err();
        assert!(e.contains("type"), "{e}");
        let e = verify(&good, &Fields { name: "n".into(), ..fields("d", Type::User, "other") }).unwrap_err();
        assert!(e.contains("body"), "{e}");
    }

    #[test]
    fn new_file_has_claude_code_bytes() {
        let f = Fields { name: "memopool-is-the-memory".into(), description: "Decided 2026-12-08: say \"x\"\nnow".into(),
                         mtype: Type::Project, modified: "2026-12-08T21:07:09.520Z".into(), body: "\n  On 2026-12-08 the user decided.\n\n".into() };
        let text = new_file(&f, Some("6b889daf-403d-4c36-af80-d5cb211d1155")).unwrap();
        assert_eq!(text, "---\nname: memopool-is-the-memory\ndescription: \"Decided 2026-12-08: say \\\"x\\\" now\"\nmetadata:\n  node_type: memory\n  type: project\n  originSessionId: 6b889daf-403d-4c36-af80-d5cb211d1155\n  modified: 2026-12-08T21:07:09.520Z\n---\n\nOn 2026-12-08 the user decided.\n");
        let m = parse(&text);
        assert_eq!((m.name.as_deref(), m.description.as_deref(), m.mtype, m.origin.as_deref(), m.layout),
                   (Some("memopool-is-the-memory"), Some("Decided 2026-12-08: say \"x\" now"), Some(Type::Project),
                    Some("6b889daf-403d-4c36-af80-d5cb211d1155"), Layout::Nested));
        // no session: no originSessionId line
        let text = new_file(&f, None).unwrap();
        assert!(!text.contains("originSessionId"));
        assert_eq!(parse(&text).origin, None);
        // a name that is not safe bare is double-quoted and reads back
        let odd = new_file(&Fields { name: "a: b".into(), ..f.clone() }, None).unwrap();
        assert!(odd.contains("\nname: \"a: b\"\n"));
        assert_eq!(parse(&odd).name.as_deref(), Some("a: b"));
        // a name Claude Code writes bare stays bare
        let t = new_file(&Fields { name: "Field-handle convention (.name / .type)".into(), ..f }, None).unwrap();
        assert!(t.contains("\nname: Field-handle convention (.name / .type)\n"));
    }

    #[test]
    fn modified_is_utc_with_milliseconds() {
        let re = regex::Regex::new(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{3}Z$").unwrap();
        let now = now_modified();
        assert!(re.is_match(&now), "{now}");
    }

    #[test]
    fn a_file_without_frontmatter_gets_new_frontmatter_on_update() {
        let out = update("plain note\n", &Fields { name: "x".into(), ..fields("d", Type::User, "plain note") }).unwrap();
        assert_eq!(parse(&out).name.as_deref(), Some("x"));
        assert!(out.ends_with("---\n\nplain note\n"));
    }
}
