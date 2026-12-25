//! What a change to `Cargo.lock` or the root `Cargo.toml` is about, from its old and new text, and the features of each
//! package, from what `cargo tree` prints. No I/O.
//!
//! `None` means it can't be narrowed. These are line scanners for the forms cargo and people write, not TOML parsers:
//! what they don't recognize could affect any crate.

use std::collections::{BTreeMap, BTreeSet};

/// Lines that belong together, without the blank ones and the comments.
type Lines<'a> = Vec<&'a str>;

/// A package as `Cargo.lock` names it.
#[derive(Debug, PartialEq, Eq)]
pub struct Locked {
    pub name: String,
    pub version: String,
    /// A package by path has none.
    pub source: Option<String>,
}

/// The packages that are new or different in the new lockfile. One that is only gone is not listed: whatever used it
/// is different too.
pub fn changed_packages(old: &str, new: &str) -> Option<Vec<Locked>> {
    let ((old_rest, old), (new_rest, new)) = (packages(old)?, packages(new)?);
    let known = new_rest.contains(&"version = 3") || new_rest.contains(&"version = 4");
    if !known || old_rest != new_rest {
        return None;
    }
    Some(new.into_iter().filter(|(block, _)| !old.contains_key(block)).map(|(_, package)| package).collect())
}

/// The lines outside every `[[package]]`, and each package by its lines.
fn packages(text: &str) -> Option<(Lines<'_>, BTreeMap<Lines<'_>, Locked>)> {
    let mut sections = vec![Vec::new()];
    for line in lines(text)? {
        if line.starts_with('[') {
            sections.push(Vec::new());
        }
        sections.last_mut()?.push(line);
    }
    let (blocks, rest): (Vec<_>, Vec<_>) = sections.into_iter().partition(|s| s.first() == Some(&"[[package]]"));
    let mut packages = BTreeMap::new();
    for block in blocks {
        let package = locked(&block)?;
        if packages.insert(block, package).is_some() {
            return None;
        }
    }
    Some((rest.concat(), packages))
}

fn locked(block: &[&str]) -> Option<Locked> {
    let mut fields = BTreeMap::new();
    let mut in_list = false;
    for line in block.iter().skip(1) {
        if in_list {
            in_list = *line != "]";
            if in_list {
                string(line.trim_start().strip_suffix(',')?)?;
            }
            continue;
        }
        match line.split_once(" = ")? {
            ("dependencies", "[") => in_list = true,
            (key @ ("name" | "version" | "source" | "checksum"), value) => {
                if fields.insert(key, string(value)?).is_some() {
                    return None;
                }
            }
            _ => return None,
        }
    }
    let package = Locked { name: fields.remove("name")?, version: fields.remove("version")?, source: fields.remove("source") };
    (!in_list).then_some(package)
}

/// A package of `Cargo.lock` and what it uses, each as the lockfile names it: `name`, `name version` or
/// `name version (source)`.
#[derive(Debug, PartialEq, Eq)]
pub struct Uses {
    pub package: Locked,
    pub dependencies: Vec<String>,
}

/// Every package of `Cargo.lock` with what it uses, in the order of the file. `None` when it isn't a lockfile of
/// version 3 or 4 that these scanners read.
pub fn graph(text: &str) -> Option<Vec<Uses>> {
    let (rest, packages) = packages(text)?;
    if !rest.contains(&"version = 3") && !rest.contains(&"version = 4") {
        return None;
    }
    let mut all = Vec::new();
    for (block, package) in packages {
        // Cargo writes the list one entry per line. Any other form would read as no dependencies, which answers
        // narrower than the truth, so it isn't read at all.
        if block.iter().any(|line| line.starts_with("dependencies") && *line != "dependencies = [") {
            return None;
        }
        let list = block.iter().skip_while(|line| **line != "dependencies = [").skip(1).take_while(|line| **line != "]");
        let dependencies = list.map(|line| string(line.trim_start().strip_suffix(',')?)).collect::<Option<_>>()?;
        all.push(Uses { package, dependencies });
    }
    Some(all)
}

fn string(value: &str) -> Option<String> {
    let inner = value.strip_prefix('"')?.strip_suffix('"')?;
    (!inner.contains(['"', '\\'])).then(|| inner.to_owned())
}

/// What `features` reads: `cargo tree --charset utf8 --format` with this.
pub const TREE: &str = "{p}\t{f}";

/// The features of each package that cargo builds. One that is built for the host as well, for a build script or a macro, is
/// there twice, as its features can be others. A package by path goes by its name and directory, because a change can give it
/// another version, and the others by name, version and source.
pub type Features = BTreeMap<String, String>;

/// From `cargo tree`, with `prefix` taken off every directory.
pub fn features(tree: &str, prefix: &str) -> Features {
    let mut all = Features::new();
    // Of the packages that a line is below: whether it is built for the host, and whether what it uses is.
    let mut above = Vec::<(bool, bool)>::new();
    for line in tree.lines() {
        let text = line.trim_start_matches(['│', '├', '└', '─', ' ']);
        let depth = (line.chars().count() - text.chars().count()) / 4;
        let Some((package, features)) = text.split_once('\t') else {
            // `[build-dependencies]` or `[dev-dependencies]`, as far in as the package they are of.
            if let Some((host, uses)) = above.get_mut(depth) {
                *uses = *host || text == "[build-dependencies]";
            }
            continue;
        };
        let host = package.contains(" (proc-macro)") || depth.checked_sub(1).and_then(|user| above.get(user)).is_some_and(|user| user.1);
        above.truncate(depth);
        above.push((host, host));
        let package = package.replacen(" (proc-macro)", "", 1);
        let mut key = match (package.split_once(' '), package.split_once(" (/")) {
            (Some((name, _)), Some((_, dir))) => {
                let dir = format!("/{dir}");
                format!("{name} ({}", dir.strip_prefix(prefix).unwrap_or(&dir))
            }
            _ => package,
        };
        if host {
            key.push_str(" [host]");
        }
        // Cargo marks a package whose own dependencies it printed before.
        all.insert(key, features.trim_end_matches(" (*)").to_owned());
    }
    all
}

/// Whether a key of `Features` is this package.
pub fn is_key(key: &str, name: &str, version: &str, by_path: bool) -> bool {
    let Some(rest) = key.strip_prefix(name) else { return false };
    if by_path {
        return rest.starts_with(" (");
    }
    rest.strip_prefix(" v").and_then(|r| r.strip_prefix(version)).is_some_and(|r| r.is_empty() || r.starts_with(' '))
}

/// The keys of `[workspace.dependencies]` whose entries are new, different or gone, if that is all that changed in the
/// root manifest.
pub fn changed_workspace_deps(old: &str, new: &str) -> Option<BTreeSet<String>> {
    let ((old_rest, old), (new_rest, new)) = (workspace_deps(old)?, workspace_deps(new)?);
    if old_rest != new_rest {
        return None;
    }
    Some(old.keys().chain(new.keys()).filter(|key| old.get(*key) != new.get(*key)).map(|key| (*key).to_owned()).collect())
}

/// Whether the table `[<of>.metadata.one-unit]` is there in both and the same. Written in another form, it counts as different.
pub fn same_lists(old: &str, new: &str, of: &str) -> bool {
    let header = format!("[{of}.metadata.one-unit]");
    let table = |text| -> Option<Lines<'_>> {
        let mut lines = plain_lines(text)?.skip_while(|line| line.trim() != header);
        lines.next()?;
        Some(lines.take_while(|line| !line.trim_start().starts_with('[')).collect())
    };
    table(old).is_some_and(|old| Some(old) == table(new))
}

/// The paths in `reads` of `[package.metadata.one-unit]` in a package's `Cargo.toml`, as written, and none if there is no
/// such table. `None` when the list, or anything that could hold a part of it, is in a form not read here: a backslash in
/// any header or key (an escape can spell `one-unit`), the table written as dotted keys or inline, another key in it, a
/// string with an escape, an empty path, a `[project]` (cargo reads it as `[package]` before edition 2024), a manifest TOML
/// rejects for a table or key defined twice or for other whitespace than a space or tab outside strings and comments. Not checked, and so not `None`: a value TOML
/// rejects in a key outside the list (`x = [,]`, a bad escape, a date that isn't one); `affected` can't tell there either. Headers and keys are read part by part, quoted or not, so only a list that is
/// read in full is ever an answer.
pub(crate) fn reads(manifest: &str) -> Option<Vec<String>> {
    const OURS: [&str; 3] = ["package", "metadata", "one-unit"];
    // Whether a key at this path can hold the list, or a part of it, without being the table itself.
    let holds = |path: &[String]| path.len() < OURS.len() && path.iter().zip(OURS).all(|(part, ours)| part == ours);
    let inside = |path: &[String]| path.len() >= OURS.len() && path.iter().zip(OURS).all(|(part, ours)| part == ours);
    let (mut table, mut seen, mut found, mut value) = (Vec::<String>::new(), false, None::<Vec<String>>, None::<String>);
    let mut depth = 0;
    // Every line, as `plain_lines` leaves out one that is blank, or a comment, to `trim`.
    if !manifest.split('\n').all(only_toml_blanks) {
        return None;
    }
    let mut seen_paths = Seen::default();
    for line in plain_lines(manifest)? {
        let bare = line.trim();
        let continues = depth > 0;
        depth = nesting(line, depth)?;
        if let Some(text) = value.as_mut() {
            text.push('\n');
            text.push_str(line);
            if depth == 0 {
                found = Some(strings(&value.take()?)?);
            }
            continue;
        }
        if continues {
            continue;
        }
        if bare.contains('\\') && (bare.starts_with('[') || key_text(bare)?.contains('\\')) {
            return None;
        }
        if let Some(header) = bare.strip_prefix('[') {
            let (array, header) = header.strip_prefix('[').map_or((false, header), |h| (true, h));
            let (key, rest) = split_key(header, ']')?;
            let rest = if array { rest.strip_prefix(']')? } else { rest };
            if !rest.trim().is_empty() && !rest.trim_start().starts_with('#') {
                return None;
            }
            table = key_parts(key)?;
            if table.first().is_some_and(|first| first == "project") || !seen_paths.header(&table, array) {
                return None;
            }
            if inside(&table) && (array || table.len() > OURS.len() || seen) {
                return None;
            }
            seen |= inside(&table);
            continue;
        }
        let key = key_parts(key_text(bare)?)?;
        let path: Vec<String> = table.iter().chain(&key).cloned().collect();
        if path.first().is_some_and(|first| first == "project") || !seen_paths.key(&table, path.clone()) {
            return None;
        }
        if holds(&path) {
            // `metadata = { ... }` under `[package]`, and the like: an inline table this doesn't read.
            return None;
        }
        if !inside(&path) {
            continue;
        }
        if table.len() != OURS.len() || key != ["reads"] || found.is_some() {
            return None;
        }
        let rest = bare.split_at(key_text(bare)?.len()).1.trim_start().strip_prefix('=')?;
        if depth == 0 {
            found = Some(strings(rest)?);
        } else {
            value = Some(rest.to_owned());
        }
    }
    if value.is_some() || depth > 0 {
        return None;
    }
    Some(found.unwrap_or_default())
}

/// The headers and keys seen so far, to give up on what TOML rejects: a table or key defined twice, or a key that is also a table.
#[derive(Default)]
struct Seen {
    headers: Vec<(Vec<String>, bool)>,
    keys: Vec<Vec<String>>,
    dotted: Vec<Vec<String>>,
}

impl Seen {
    /// Whether this header is allowed; an array of tables starts its elements afresh.
    fn header(&mut self, path: &[String], array: bool) -> bool {
        let clash = self.keys.iter().any(|k| path.starts_with(k))
            // A table that dotted keys made can't be opened again, but one under it can.
            || self.dotted.iter().any(|d| d == path)
            || self.headers.iter().any(|(h, was_array)| h == path && !(array && *was_array))
            // `[a.b]` made `a` a table, which `[[a]]` can't make an array.
            || (array && !self.headers.iter().any(|(h, _)| h == path) && self.headers.iter().any(|(h, _)| h.starts_with(path)));
        if clash {
            return false;
        }
        if array {
            self.headers.retain(|(h, _)| !(h.len() > path.len() && h.starts_with(path)));
            self.keys.retain(|k| !k.starts_with(path));
            self.dotted.retain(|d| !d.starts_with(path));
        }
        if !self.headers.iter().any(|(h, _)| h == path) {
            self.headers.push((path.to_vec(), array));
        }
        true
    }

    /// Whether this key, at `path` in `table`, is allowed.
    fn key(&mut self, table: &[String], path: Vec<String>) -> bool {
        let related = |a: &[String], b: &[String]| a.starts_with(b) || b.starts_with(a);
        if self.keys.iter().any(|k| related(k, &path)) || self.headers.iter().any(|(h, _)| h.starts_with(&path)) {
            return false;
        }
        for end in table.len().saturating_add(1)..path.len() {
            let implied = &path[..end];
            if self.headers.iter().any(|(h, _)| h == implied) {
                return false;
            }
            if !self.dotted.iter().any(|d| d == implied) {
                self.dotted.push(implied.to_vec());
            }
        }
        self.keys.push(path);
        true
    }
}

/// The key of a `key = value` line, up to the `=` that isn't in quotes.
fn key_text(line: &str) -> Option<&str> {
    split_key(line, '=').map(|(key, _)| key)
}

/// `text` up to the first `end` outside quotes, and what follows that `end`.
fn split_key(text: &str, end: char) -> Option<(&str, &str)> {
    let mut quote = None;
    for (at, c) in text.char_indices() {
        match (quote, c) {
            (None, '"' | '\'') => quote = Some(c),
            (Some(q), c) if c == q => quote = None,
            (None, c) if c == end => return Some((&text[..at], &text[at + c.len_utf8()..])),
            _ => {}
        }
    }
    None
}

/// The parts of a dotted key: bare, or quoted with no escape. `None` for anything else.
fn key_parts(key: &str) -> Option<Vec<String>> {
    let mut parts = Vec::new();
    for part in split_dots(key)? {
        let part = part.trim_matches([' ', '\t']);
        let quoted = |q: char| part.strip_prefix(q).and_then(|p| p.strip_suffix(q)).filter(|p| !p.contains([q, '\\']));
        let bare = |p: &str| !p.is_empty() && p.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
        parts.push(quoted('"').or_else(|| quoted('\'')).or_else(|| bare(part).then_some(part))?.to_owned());
    }
    Some(parts)
}

/// `key` split at each `.` outside quotes.
fn split_dots(key: &str) -> Option<Vec<&str>> {
    let (mut parts, mut from, mut quote) = (Vec::new(), 0, None);
    for (at, c) in key.char_indices() {
        match (quote, c) {
            (None, '"' | '\'') => quote = Some(c),
            (Some(q), c) if c == q => quote = None,
            (None, '.') => {
                parts.push(&key[from..at]);
                from = at + 1;
            }
            _ => {}
        }
    }
    parts.push(&key[from..]);
    quote.is_none().then_some(parts)
}

/// A TOML array of plain strings, with comments and line breaks between them.
fn strings(array: &str) -> Option<Vec<String>> {
    let mut chars = array.trim().strip_prefix('[')?.chars();
    let (mut all, mut after_one) = (Vec::new(), false);
    loop {
        match chars.next()? {
            ' ' | '\t' | '\n' => {}
            '#' => drop(chars.by_ref().find(|&c| c == '\n')?),
            ',' if after_one => after_one = false,
            ']' => break,
            quote @ ('"' | '\'') if !after_one => {
                let text: String = chars.by_ref().take_while(|&c| c != quote).collect();
                if text.is_empty() || text.contains(['\\', '\n']) {
                    return None;
                }
                all.push(text);
                after_one = true;
            }
            _ => return None,
        }
    }
    let rest = chars.as_str().trim();
    (rest.is_empty() || rest.starts_with('#')).then_some(all)
}

/// The lines of every other section, and the lines of each workspace dependency by its key.
fn workspace_deps(text: &str) -> Option<(Lines<'_>, BTreeMap<&str, Lines<'_>>)> {
    let (mut rest, mut entries, mut headers) = (Vec::new(), BTreeMap::<_, Lines>::new(), BTreeSet::new());
    let mut in_table = false;
    let mut key = None;
    let mut depth = 0;
    for line in plain_lines(text)? {
        let bare = line.trim();
        let continues = depth > 0;
        depth = nesting(line, depth)?;
        if !continues && bare.starts_with('[') {
            in_table = bare == "[workspace.dependencies]";
            key = match bare.strip_prefix("[workspace.dependencies.") {
                Some(sub) => Some(name(sub.strip_suffix(']')?)?),
                None => None,
            };
            if depth > 0 || ((in_table || key.is_some()) && !headers.insert((in_table, key))) {
                return None;
            }
            if in_table {
                continue;
            }
        } else if !continues && in_table {
            let (before, after) = bare.split_at(bare.find(['=', '.', ' ', '\t'])?);
            if !after.trim_start().starts_with(['=', '.']) {
                return None;
            }
            key = Some(name(before)?);
        }
        match key {
            Some(key) => entries.entry(key).or_default().push(line),
            None => rest.push(line),
        }
    }
    (depth == 0).then_some((rest, entries))
}

/// A bare or quoted key with nothing in it but what a crate's name has.
fn name(key: &str) -> Option<&str> {
    let quoted = |q: char| key.strip_prefix(q).and_then(|k| k.strip_suffix(q));
    let key = quoted('"').or_else(|| quoted('\'')).unwrap_or(key);
    (!key.is_empty() && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')).then_some(key)
}

/// How many brackets are open after this line, when `depth` were before it.
fn nesting(line: &str, mut depth: usize) -> Option<usize> {
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match c {
            '#' => break,
            '[' | '{' => depth += 1,
            ']' | '}' => depth = depth.checked_sub(1)?,
            '"' | '\'' => skip_string(&mut chars, c)?,
            _ => {}
        }
    }
    Some(depth)
}

/// Moves past the end of a string that `quote` opened. `None` if it doesn't end.
fn skip_string(chars: &mut std::str::Chars<'_>, quote: char) -> Option<()> {
    loop {
        match chars.next()? {
            '\\' if quote == '"' => drop(chars.next()?),
            end if end == quote => return Some(()),
            _ => {}
        }
    }
}

/// Whether the line has no whitespace that TOML rejects, where `trim` accepts it: any but a space or tab, except that a
/// string or comment can hold what isn't ASCII. `false` too if a string doesn't end on the line.
fn only_toml_blanks(line: &str) -> bool {
    let blank = |c: char| matches!(c, ' ' | '\t');
    if line.chars().any(|c| c.is_ascii() && c.is_whitespace() && !blank(c)) {
        return false;
    }
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match c {
            '#' => break,
            '"' | '\'' if skip_string(&mut chars, c).is_none() => return false,
            c if c.is_whitespace() && !blank(c) => return false,
            _ => {}
        }
    }
    true
}

/// `None` if there is a multi-line string, which can hold anything, a header too.
fn plain_lines(text: &str) -> Option<impl Iterator<Item = &str>> {
    (!text.contains("\"\"\"") && !text.contains("'''")).then(|| lines(text))?
}

/// Every line but the blank ones and the comments. `None` for line ends that aren't `\n`.
fn lines(text: &str) -> Option<impl Iterator<Item = &str>> {
    let says_something = |line: &&str| !line.trim().is_empty() && !line.trim_start().starts_with('#');
    (!text.contains('\r')).then(|| text.lines().filter(says_something))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn graph_reads_only_the_lists_cargo_writes() {
        let lock = |deps: &str| {
            format!(
                "version = 4\n\n[[package]]\nname = \"a\"\nversion = \"0.1.0\"\n{deps}\n[[package]]\nname = \"b\"\nversion = \"0.1.0\"\n"
            )
        };
        let read = graph(&lock("dependencies = [\n \"b\",\n]\n")).expect("cargo's form");
        assert_eq!(read[0].dependencies, ["b"]);
        assert_eq!(graph(&lock("dependencies = [\"b\"]\n")), None, "one line would read as no dependencies");
        assert_eq!(graph(&lock("dependencies=[\n \"b\",\n]\n")), None);
    }

    const LOCK: &str = r#"# This file is automatically @generated by Cargo.
version = 4

[[package]]
name = "app"
version = "0.0.0"
dependencies = [
 "log",
 "rand 0.8.5",
]

[[package]]
name = "log"
version = "0.4.1"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "aa"

[[package]]
name = "rand"
version = "0.8.5"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "bb"

[[package]]
name = "rand"
version = "0.9.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "cc"
"#;

    /// `name version` of each changed package when `from` becomes `to` in `LOCK`.
    fn relocked(from: &str, to: &str) -> Option<Vec<String>> {
        assert!(LOCK.contains(from), "{from}");
        Some(changed_packages(LOCK, &LOCK.replace(from, to))?.into_iter().map(|p| format!("{} {}", p.name, p.version)).collect())
    }

    #[test]
    fn a_lockfile_narrows_to_the_packages_that_are_new_or_different() {
        assert_eq!(changed_packages(LOCK, LOCK), Some(vec![]));
        let registry = Some("registry+https://github.com/rust-lang/crates.io-index".to_owned());
        let log = Locked { name: "log".into(), version: "0.4.2".into(), source: registry };
        assert_eq!(changed_packages(LOCK, &LOCK.replace("0.4.1", "0.4.2")), Some(vec![log]));
        // One version of two.
        assert_eq!(relocked("0.9.0", "0.9.1").unwrap(), ["rand 0.9.1"]);
        // The same package from elsewhere.
        assert_eq!(relocked("checksum = \"aa\"", "checksum = \"ab\"").unwrap(), ["log 0.4.1"]);
        // Only the edge changed: the user is the changed one, and has no source.
        assert_eq!(relocked("rand 0.8.5", "rand 0.9.0").unwrap(), ["app 0.0.0"]);

        let with_new = format!("{LOCK}\n[[package]]\nname = \"zed\"\nversion = \"1.0.0\"\n");
        let zed = Locked { name: "zed".into(), version: "1.0.0".into(), source: None };
        assert_eq!(changed_packages(LOCK, &with_new), Some(vec![zed]));
        assert_eq!(changed_packages(&with_new, LOCK), Some(vec![]), "what used it changed as well");
        assert_eq!(relocked("# This file is automatically @generated by Cargo.\n", "\n# x\n").unwrap().len(), 0);
    }

    #[test]
    fn a_lockfile_with_anything_else_in_it_does_not_narrow() {
        for (from, to) in [
            ("version = 4", "version = 3"),
            ("version = 4\n", "version = 4\nx = 1\n"),
            ("checksum = \"cc\"\n", "checksum = \"cc\"\n\n[[patch.unused]]\nname = \"x\"\nversion = \"1.0.0\"\n"),
            ("checksum = \"cc\"\n", "checksum = \"cc\"\n\n[metadata]\nx = \"y\"\n"),
            ("checksum = \"cc\"", "replace = \"cc\""),
            ("checksum = \"cc\"", "version = \"cc\""),
            ("checksum = \"cc\"", "<<<<<<< HEAD"),
            ("checksum = \"cc\"", "checksum = \"cc"),
            ("checksum = \"cc\"", "dependencies = [\n \"log\","),
            (" \"log\",\n", " log\n"),
            ("version = \"0.9.0\"\n", ""),
            // The same package twice.
            ("checksum = \"cc\"\n", &"\n[[package]]\nname = \"zed\"\nversion = \"1.0.0\"\n".repeat(2)),
            ("\n", "\r\n"),
        ] {
            assert_eq!(relocked(from, to), None, "{from:?} -> {to:?}");
        }
        // The same in both, but not a version these scanners know.
        for version in ["", "version = 5"] {
            let lock = LOCK.replace("version = 4", version);
            assert_eq!(changed_packages(&lock, &lock), None);
        }
        assert_eq!(changed_packages("", LOCK), None);
    }

    const MANIFEST: &str = r#"[workspace]
members = [
  "crates/*", # [workspace.dependencies]
  "apps/rb",
]
[workspace.package]
version = "0.1.0"

# Shared.
[workspace.dependencies]
log = "0.4"
serde = { version = "1", features = ["derive"] }
tokio = { version = "1", features = [
  "rt", # ] "
  "net",
] }
http.version = "1"
http.default-features = false
"quoted" = '1'

[workspace.dependencies.rand]
version = "0.8"
features = [
  "std",
]

[profile.dev]
debug = 1

[patch.crates-io]
log = { path = "log" }
"#;

    /// The changed keys when `from` becomes `to` in `MANIFEST`.
    fn edited(from: &str, to: &str) -> Option<Vec<String>> {
        assert!(MANIFEST.contains(from), "{from}");
        Some(changed_workspace_deps(MANIFEST, &MANIFEST.replacen(from, to, 1))?.into_iter().collect())
    }

    #[test]
    fn a_manifest_narrows_to_the_workspace_dependencies_that_differ() {
        assert_eq!(changed_workspace_deps(MANIFEST, MANIFEST), Some(BTreeSet::new()));
        for (from, to, keys) in [
            ("log = \"0.4\"", "log = \"0.5\"", &["log"][..]),
            ("log = \"0.4\"\n", "", &["log"]),
            ("log = \"0.4\"\n", "log = \"0.4\"\nnew = \"1\"\n", &["new"]),
            ("log = \"0.4\"", "logger = \"0.4\"", &["log", "logger"]),
            ("\"derive\"", "\"derive\", \"rc\"", &["serde"]),
            ("  \"net\",\n", "", &["tokio"]),
            ("  \"net\",\n", "  \"net\",\n  \"time\",\n", &["tokio"]),
            ("http.version = \"1\"", "http.version = \"2\"", &["http"]),
            ("http.default-features = false\n", "", &["http"]),
            ("'1'", "'2'", &["quoted"]),
            ("  \"std\",\n", "", &["rand"]),
            ("version = \"0.8\"", "version = \"0.9\"", &["rand"]),
            ("[workspace.dependencies.rand]", "[workspace.dependencies.'rand_core']", &["rand", "rand_core"]),
            ("# Shared.", "# Shared by all.\n", &[]),
            ("  \"std\",\n", "  # Needed.\n\n  \"std\",\n", &[]),
        ] {
            assert_eq!(
                edited(from, to).as_deref(),
                Some(&keys.iter().map(|&k| k.to_owned()).collect::<Vec<_>>()[..]),
                "{from:?} -> {to:?}"
            );
        }
    }

    #[test]
    fn a_manifest_that_differs_elsewhere_or_reads_oddly_does_not_narrow() {
        for (from, to) in [
            ("version = \"0.1.0\"", "version = \"0.2.0\""),
            ("debug = 1", "debug = 0"),
            ("  \"apps/rb\",\n", ""),
            ("{ path = \"log\" }", "{ path = \"log2\" }"),
            ("[profile.dev]\ndebug = 1\n", ""),
            ("[profile.dev]", "[profile.release]"),
            // Not the table, by a name these scanners don't take for it.
            ("[workspace.dependencies]\nlog", "[ workspace.dependencies ]\nlog"),
            ("[workspace.dependencies]\nlog", "[workspace.dependencies] # x\nlog"),
            ("[workspace.dependencies.rand]", "[workspace.dependencies.rand.x]"),
            ("[workspace.dependencies.rand]", "[workspace.dependencies.rand] # x"),
            ("[profile.dev]", "[workspace.dependencies.rand]\nx = 1\n[profile.dev]"),
            ("[profile.dev]", "[workspace.dependencies]\nx = 1\n[profile.dev]"),
            // No one key, or no end.
            ("log = \"0.4\"", "\"l.og\" = \"0.4\""),
            ("log = \"0.4\"", "log \"0.4\""),
            ("log = \"0.4\"", "log"),
            ("log = \"0.4\"", "log = \"0.4"),
            ("log = \"0.4\"", "log = [\"0.4\""),
            ("log = \"0.4\"", "log = \"0.4\"]"),
            ("log = \"0.4\"", "log = \"\"\"0.4\"\"\""),
            ("log = \"0.4\"", "log = '''0.4'''"),
            ("log = \"0.4\"\n", "log = \"0.4\"\r\n"),
        ] {
            assert_eq!(edited(from, to), None, "{from:?} -> {to:?}");
        }
    }

    #[test]
    fn reads_is_read_only_in_forms_that_mean_one_thing() {
        let list = |table: &str| reads(&format!("[package]\nname = \"a\"\n{table}\n[lints]\nworkspace = true\n"));
        let header = "[package.metadata.one-unit]\n";
        assert_eq!(list(""), Some(vec![]));
        assert_eq!(list("[dependencies]\none-unit.workspace = true"), Some(vec![]), "a dependency named one-unit");
        assert_eq!(list("[workspace.metadata.one-unit]\nignore = [\"x\"]"), Some(vec![]), "the workspace's list");
        assert_eq!(list(&format!("{header}reads = []")), Some(vec![]));
        let two = Some(vec!["../x".to_owned(), "y".to_owned()]);
        for header in ["[package.'metadata'.\"one-unit\"]\n", "[ package . metadata . 'one-unit' ] # ours\n"] {
            assert_eq!(list(&format!("{header}\"reads\" = [\"../x\", 'y']")), two, "{header}");
        }
        assert_eq!(list("[features]\n\"a\\u0041\" = []"), None, "a backslash in any key");
        assert_eq!(list("description = \"a\\u0041\""), Some(vec![]), "a backslash in a value elsewhere");
        assert_eq!(list("[target.'cfg(unix)'.dependencies]\nlibc = \"0.2\""), Some(vec![]));
        for table in ["reads = [\"../x\", 'y']", "reads = [\"../x\", 'y',] # z", "reads=[\n \"../x\",\n # z\n 'y', # w\n]"] {
            assert_eq!(list(&format!("{header}{table}")), two, "{table}");
        }
        for table in [
            format!("{header}reads = [\"x\"]\nignore = []"),
            format!("{header}reads = [\"x\"]\nreads = [\"y\"]"),
            format!("{header}reads = \"x\""),
            format!("{header}reads = [\"a\\\\b\"]"),
            format!("{header}reads = [\"\"]"),
            format!("{header}reads = [1]"),
            format!("{header}reads = [\"x\""),
            format!("{header}reads = [\"x\"]\n[package.metadata.one-unit]"),
            format!("{header}reads = [\"x\"]\ndescription = '''\n[lints]\n'''"),
            "[package.metadata]\none-unit.reads = [\"x\"]".to_owned(),
            "[package.metadata]\none-unit = { reads = [\"x\"] }".to_owned(),
            "[package.metadata.one-unit.reads]".to_owned(),
            "[package]\nmetadata.one-unit.reads = [\"x\"]".to_owned(),
            // Escapes that spell `one-unit` or `metadata` (#72).
            "[package.metadata.\"one\\u002dunit\"]\nreads = [\"x\"]".to_owned(),
            "[package.\"metad\\u0061ta\".one-unit]\nreads = [\"x\"]".to_owned(),
            "[package]\nmetadata.\"one\\u002Dunit\".reads = [\"x\"]".to_owned(),
            "[package.metadata]\n\"\\u006Fne-unit\" = { reads = [\"x\"] }".to_owned(),
            "[package.\"metad\\u0061ta\"]\n\"one\\u002dunit\".reads = [\"x\"]".to_owned(),
            "[package.metadata.one-unit]\n\"r\\u0065ads\" = [\"x\"]".to_owned(),
            // Written as dotted keys, or inline, anywhere that can hold it.
            "[package]\nmetadata = { one-unit = { reads = [\"x\"] } }".to_owned(),
            "[package.metadata]\n'one-unit'.\"reads\" = [\"x\"]".to_owned(),
            "[[package.metadata.one-unit]]\nreads = [\"x\"]".to_owned(),
        ] {
            assert_eq!(list(&table), None, "{table}");
        }
    }

    #[test]
    fn a_project_table_is_read_by_cargo_as_a_package_before_edition_2024() {
        for manifest in [
            "[project]\nname = \"a\"\n[project.metadata.one-unit]\nreads = [\"../x\"]\n",
            "[package]\nname = \"a\"\n[project.metadata.one-unit]\nreads = [\"../x\"]\n",
            "[\"project\".metadata.one-unit]\nreads = [\"../x\"]\n",
            "[ 'project' . metadata . one-unit ]\nreads = [\"../x\"]\n",
            "project.metadata.one-unit.reads = [\"../x\"]\n",
            "project = { metadata = { one-unit = { reads = [\"../x\"] } } }\n",
            "[project]\nmetadata.one-unit.reads = [\"../x\"]\n",
            "[project]\nname = \"a\"\n",
        ] {
            assert_eq!(reads(manifest), None, "{manifest}");
        }
    }

    #[test]
    fn a_manifest_toml_rejects_gives_none() {
        for manifest in [
            "[package]\nname = \"a\"\n[package]\nname = \"b\"\n",
            "[package]\nname = \"a\"\nname = \"b\"\n",
            "[dependencies]\n[dependencies]\n",
            "[package]\nname = \"a\"\n\u{a0}[dependencies]\n",
            "\u{a0}# a comment\n[package]\n",
            "[package]\n\u{a0}\n",
            "[package]\nname = \"a\"\u{a0}\n",
            "[package]\nname\u{2003}= \"a\"\n",
            "[package]\nname = \"a\u{b}\"\n",
            "[package]\nname = \"a\u{c}\"\n",
            "# a\u{c}\n[package]\n",
            "[dependencies]\nx = 1\n[dependencies.x]\n",
            "a = 1\n[a]\n",
            "a = 1\n[a.b]\n",
            "a.b = 1\na = 2\n",
            "[a]\nb.c = 1\n[a.b]\n",
            "[a]\nb.c = 1\n[[a.b]]\n",
            "[a]\nb.c = 1\n[a.b.c]\n",
            "[a]\nb.c.d = 1\n[a.b.c]\n",
            "[a]\nb.c = 1\n[a.b.d]\n[a.b.d]\n",
            "[a.b]\n[a]\nb = 1\n",
            "[[a]]\n[a]\n",
            "[a]\n[[a]]\n",
            "[a.b]\n[[a]]\n",
            "[[a.b]]\n[[a]]\n",
            "[package.metadata.one-unit]\nreads = []\nreads = []\n",
        ] {
            assert!(toml::from_str::<toml::Table>(manifest).is_err(), "toml takes {manifest}");
            assert_eq!(reads(manifest), None, "{manifest}");
        }
        for manifest in
            ["[[bin]]\nname = \"a\"\n[[bin]]\nname = \"b\"\n", "[[a]]\nx = 1\n[a.b]\n[[a]]\nx = 2\n[a.b]\n", "[a.b]\n[a]\nc = 1\n"]
        {
            assert!(toml::from_str::<toml::Table>(manifest).is_ok(), "toml rejects {manifest}");
            assert_eq!(reads(manifest), Some(vec![]), "{manifest}");
        }
    }

    #[test]
    fn reads_the_list_beside_dotted_keys_and_non_ascii_whitespace() {
        let list = "[package.metadata.one-unit]\nreads = [\"../x\"]\n";
        for before in [
            "[package]\nmetadata.docs.rs.x = 1\n",
            "[package]\nmetadata.docs.rs.x = 1\n[package.metadata.docs.other]\ny = 1\n",
            "package.metadata.docs.rs.x = 1\n",
            "[package]\ndescription = \"a\u{a0}b\\\"\u{3000}\"\n",
            "[package]\ndescription = 'a\u{85}\u{2028}b' # c\u{a0}d\n",
            "# a\u{a0}comment\n[package]\nkeywords = [\n \"a\u{2003}\",\n]\n",
            "[package.metadata.\"a\u{a0}b\"]\n'c\u{a0}d' = 1\n",
        ] {
            let manifest = format!("{before}{list}");
            assert_eq!(meant(&manifest), Ok(vec!["../x".to_owned()]), "{manifest}");
            assert_eq!(reads(&manifest), Some(vec!["../x".to_owned()]), "{manifest}");
        }
        let manifest = "[package.metadata.one-unit]\nreads = [\"../a\u{a0}b\"]\n";
        assert_eq!(reads(manifest), Some(vec!["../a\u{a0}b".to_owned()]), "in a path of the list");
    }

    /// What TOML means: the manifest doesn't parse (`Err(true)`), `reads` isn't a list of strings (`Err(false)`), or the paths.
    fn meant(manifest: &str) -> Result<Vec<String>, bool> {
        let table: toml::Table = manifest.parse().map_err(|_| true)?;
        let list = table.get("package").and_then(|p| p.get("metadata")).and_then(|m| m.get("one-unit")).and_then(|o| o.get("reads"));
        let Some(list) = list else { return Ok(Vec::new()) };
        list.as_array().and_then(|a| a.iter().map(|v| v.as_str().map(str::to_owned)).collect()).ok_or(false)
    }

    /// One of a few spellings, by a fixed-seed `SplitMix64`.
    struct Picks(u64);

    impl Picks {
        fn below(&mut self, n: usize) -> usize {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            usize::try_from((z ^ (z >> 31)) % u64::try_from(n).expect("small")).expect("small")
        }

        /// A key part: bare, quoted, literal, with blanks around it, or with its first letter as an escape.
        fn key(&mut self, part: &str) -> String {
            let escaped = || format!("\"\\u{:04x}{}\"", u32::from(part.as_bytes()[0]), &part[1..]);
            match self.below(6) {
                0 => format!("\"{part}\""),
                1 => format!("'{part}'"),
                2 => format!(" {part} "),
                3 => escaped(),
                _ => part.to_owned(),
            }
        }

        fn dotted(&mut self, parts: &[&str]) -> String {
            parts.iter().map(|p| self.key(p)).collect::<Vec<_>>().join(".")
        }

        /// The array, on one line or several, with comments and a trailing comma, strings basic or literal.
        fn array(&mut self, paths: &[&str]) -> String {
            let strings: Vec<String> = paths
                .iter()
                .map(|p| match self.below(4) {
                    0 => format!("'{p}'"),
                    1 => format!("\"{}\"", p.replace('a', "\\u0061")),
                    _ => format!("\"{p}\""),
                })
                .collect();
            match if strings.is_empty() { 0 } else { self.below(3) } {
                0 => format!("[{}]", strings.join(", ")),
                1 => format!("[{},]", strings.join(",")),
                _ => format!(
                    "[\n # what the tests open\n{}\n] # end",
                    strings.iter().map(|s| format!("  {s}, # one")).collect::<Vec<_>>().join("\n")
                ),
            }
        }
    }

    #[test]
    fn reads_agrees_with_toml_or_cant_tell() {
        let mut picks = Picks(72);
        let pool = ["../x", "data", "../../a/b.txt", "tests/cases/", "a\u{a0}b"];
        let (mut agreed, mut lists, mut rejected) = (0, 0, 0);
        for _ in 0..7000 {
            let paths: Vec<&str> = (0..picks.below(4)).map(|_| pool[picks.below(pool.len())]).collect();
            let array = picks.array(&paths);
            let reads = picks.key("reads");
            let list = match picks.below(18) {
                0 => format!("[{}]\n{reads} = {array}", picks.dotted(&["package", "metadata", "one-unit"])),
                1 => format!("[{}]\n{} = {array}", picks.dotted(&["package", "metadata"]), picks.dotted(&["one-unit", "reads"])),
                2 => format!("[package]\nname = \"a\"\n{} = {array}", picks.dotted(&["metadata", "one-unit", "reads"])),
                3 => format!("[{}]\n{} = {{ {reads} = {array} }}", picks.dotted(&["package", "metadata"]), picks.key("one-unit")),
                4 => format!("[package]\n{} = {{ one-unit = {{ {reads} = {array} }} }}", picks.key("metadata")),
                5 => {
                    format!("[{}]\n{reads} = {array}", picks.dotted(&["package", "metadata", "one-unit"]).replace("one-unit", "one-units"))
                }
                6 => format!("[workspace.metadata.one-unit]\nignore = {array}\n[dependencies]\n{} = \"0.3\"", picks.key("one-unit")),
                7 => format!("[{}]\n{reads} = {array}", picks.dotted(&["project", "metadata", "one-unit"])),
                8 => format!("{} = {array}", picks.dotted(&["project", "metadata", "one-unit", "reads"])),
                9 => format!("[package]\n[{}]\n{reads} = {array}", picks.dotted(&["package", "metadata", "one-unit"])),
                10 => format!("[dependencies]\n[dependencies]\n{} = {array}", picks.dotted(&["package", "metadata", "one-unit", "reads"])),
                11 => format!("[{}]\n{reads} = {array}\n{reads} = []", picks.dotted(&["package", "metadata", "one-unit"])),
                12 => format!("\u{a0}[{}]\n{reads} = {array}", picks.dotted(&["package", "metadata", "one-unit"])),
                13 => {
                    format!("[{}]\n{reads} = {array}\n[package.metadata]\none-unit = 1", picks.dotted(&["package", "metadata", "one-unit"]))
                }
                14 => format!("[[{}]]\n{reads} = {array}\n[[bin]]\n[[bin]]", picks.dotted(&["package", "metadata", "one-unit"])),
                15 => {
                    let other = ["docs", "one-unit", "a\u{a0}b"][picks.below(3)];
                    let dotted = picks.dotted(&["metadata", other, "x"]);
                    let header = picks.dotted(&["package", "metadata", "one-unit"]);
                    format!("[{}]\n{dotted} = 1\n[{header}]\n{reads} = {array}", picks.key("package"))
                }
                16 => {
                    let blank = ["\u{a0}", "\u{85}", "\u{2003}", "\u{b}", "\u{c}"][picks.below(5)];
                    let line = ["d = \"a~b\"", "d = 'a~'", "d = 1 # a~b", "# ~", "~# a", "~", "d =~1", "d = \"a\"~"][picks.below(8)];
                    format!("{}\n[{}]\n{reads} = {array}", line.replace('~', blank), picks.dotted(&["package", "metadata", "one-unit"]))
                }
                _ => String::new(),
            };
            let head = if picks.below(2) == 0 { "[package]\nname = \"a\"\nversion = \"0.1.0\"\n# a comment\n" } else { "" };
            let manifest = format!("{head}{list}\n\n[lints]\nworkspace = true\n");
            let meant = match meant(&manifest) {
                Err(true) => {
                    assert_eq!(super::reads(&manifest), None, "TOML rejects it:\n{manifest}");
                    rejected += 1;
                    continue;
                }
                other => other.ok(),
            };
            let read = super::reads(&manifest);
            assert!(read.is_none() || read == meant, "{manifest}\nreads {read:?}, TOML means {meant:?}");
            agreed += usize::from(read.is_some());
            lists += usize::from(read.as_ref().is_some_and(|r| !r.is_empty()));
        }
        assert!(agreed > 1000 && lists > 100, "only {agreed} answers, {lists} with paths: the cases test little");
        assert!(rejected > 100, "only {rejected} manifests TOML rejects");
    }

    /// Headers, arrays of tables and dotted keys over a few names, in any order: which ones TOML takes depends on what came before.
    #[test]
    fn reads_never_takes_an_order_of_tables_that_toml_rejects() {
        let mut picks = Picks(73);
        let names = ["package", "metadata", "one-unit", "b"];
        let (mut read, mut rejected) = (0, 0);
        for _ in 0..20_000 {
            let mut manifest = String::new();
            for _ in 0..=picks.below(5) {
                let path = (0..=picks.below(3)).map(|_| names[picks.below(names.len())]).collect::<Vec<_>>().join(".");
                manifest += &match picks.below(5) {
                    0 => format!("[[{path}]]\n"),
                    1 | 2 => format!("[{path}]\n"),
                    _ => format!("{path} = 1\n"),
                };
            }
            let (meant, answer) = (meant(&manifest), reads(&manifest));
            assert!(answer.is_none() || answer == meant.clone().ok(), "{manifest}\nreads {answer:?}, TOML means {meant:?}");
            read += usize::from(answer.is_some());
            rejected += usize::from(meant == Err(true));
        }
        assert!(read > 1000 && rejected > 1000, "only {read} answers and {rejected} rejected: the cases test little");
    }

    #[test]
    fn a_list_is_the_same_only_if_all_of_its_table_is() {
        const LIST: &str = "[package]\nname = \"a\"\n[package.metadata.one-unit]\nreads = [\n \"../x\",\n]\n[lints]\nworkspace = true\n";
        for (from, to, same) in [
            ("\"a\"", "\"b\"", true),
            ("[lints]\n", "\n# x\n[features]\nx = []\n[lints]\n", true),
            (" \"../x\",\n", " \"../x\",\n \"../y\",\n", false),
            ("../x", "..", false),
            // Forms that aren't read here.
            ("[package.metadata.one-unit]\n", "[package.metadata]\none-unit.", false),
            ("\"a\"", "\"a\"\ndescription = '''a'''", false),
        ] {
            assert!(LIST.contains(from), "{from}");
            let other = LIST.replace(from, to);
            assert_eq!((same_lists(LIST, &other, "package"), same_lists(&other, LIST, "package")), (same, same), "{from:?} -> {to:?}");
        }
        assert!(!same_lists(LIST, LIST, "workspace"));
    }

    #[test]
    fn a_package_has_the_features_of_each_build_of_it() {
        let tree = "\
app v0.1.0 (/tmp/x/w/app)\t
├── mac v1.0.0 (proc-macro)\tdefault
│   └── serde v1.0.2\t
├── serde v1.0.2\tderive,std
│   └── log v0.4.1 (https://example.com/log#0123abcd)\tstd
[build-dependencies]
└── cc v1.0.0\t
    └── log v0.4.1 (https://example.com/log#0123abcd)\t
[dev-dependencies]
└── rand v0.9.0\t
    [build-dependencies]
    └── serde v1.0.2\t (*)

tool v0.2.0 (proc-macro) (/tmp/x/w/tool)\t
[dev-dependencies]
└── rand v0.9.0\tstd
";
        let all = features(tree, "/tmp/x");
        assert_eq!(
            all.iter().map(|(key, f)| (key.as_str(), f.as_str())).collect::<Vec<_>>(),
            [
                ("app (/w/app)", ""),
                ("cc v1.0.0 [host]", ""),
                ("log v0.4.1 (https://example.com/log#0123abcd)", "std"),
                ("log v0.4.1 (https://example.com/log#0123abcd) [host]", ""),
                ("mac v1.0.0 [host]", "default"),
                ("rand v0.9.0", ""),
                ("rand v0.9.0 [host]", "std"),
                ("serde v1.0.2", "derive,std"),
                ("serde v1.0.2 [host]", ""),
                ("tool (/w/tool) [host]", ""),
            ]
        );
    }

    #[test]
    fn a_key_is_the_package_of_its_name_and_version() {
        assert!(is_key("serde v1.0.2", "serde", "1.0.2", false));
        assert!(is_key("serde v1.0.2 [host]", "serde", "1.0.2", false));
        assert!(is_key("log v0.4.1 (https://example.com/log#0123abcd)", "log", "0.4.1", false));
        assert!(is_key("app (/w/app)", "app", "0.1.0", true));
        for (key, name, version, by_path) in [
            ("serde v1.0.21", "serde", "1.0.2", false),
            ("serde v1.0.2", "serde", "1.0.3", false),
            ("serde_json v1.0.2", "serde", "1.0.2", false),
            ("serde v1.0.2", "serde", "1.0.2", true),
            ("app (/w/app)", "app", "0.1.0", false),
        ] {
            assert!(!is_key(key, name, version, by_path), "{key}");
        }
    }
}
