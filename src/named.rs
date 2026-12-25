//! Which files a Rust file can name in another crate's directory: the paths it writes, and whether one leads to a given
//! file. No I/O.
//!
//! [`platforms::Names`] asks whether anything may still name a file that is gone, by the end of a
//! path. That is too wide for a file that only changed, as `lib.rs` and `mod.rs` are in every crate. So a path here is read
//! from where rustc reads it: the directory of the file that writes it, or its package's. One that can't be read (a macro's
//! `$name`, a variable of the environment) can be any file whose name it can end in, and the answer says so ([`Leads::May`]).

use std::collections::{BTreeMap, BTreeSet};

use crate::cfg::{self, Cfg, Target};
use crate::platforms::{
    self, Imported, MacroTokens, blank_spaces, close, ident, lex, macro_tokens, mod_name, path_values, raw_start, skip_space,
};

/// How a path is written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum How {
    /// Any string. A macro or a test may read it as a path.
    Text,
    /// What `include_str!` or `include_bytes!` reads.
    Read,
    /// What `include!` reads: Rust, whatever its extension.
    Code,
    /// A `#[path]`: a Rust file, or on an inline module the directory of its modules.
    Module,
}

/// Where a path starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum From {
    /// The directory of the file.
    File,
    /// `env!("CARGO_MANIFEST_DIR")`.
    Package,
    /// The directory of the file, or of its package.
    Either,
    /// Not known: a macro's body is read from where the macro is called.
    Anywhere,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Written {
    /// As many directories up, and then these parts.
    up: usize,
    tail: Vec<String>,
    absolute: bool,
    how: How,
    from: From,
    /// The `cfg`s that a `#[path]` is under, as far as they are read: without one of them it reads nothing.
    under: Vec<Cfg>,
    /// A macro that may be a procedural one is handed it.
    handed: bool,
}

/// A path that an include puts together and that can't be read here.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Built {
    /// What it ends in, when that is a string.
    end: Option<String>,
    /// A macro makes it, or it goes by a name that is exported, so another crate can be the one that reads.
    elsewhere: bool,
}

/// The paths one Rust file writes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Named {
    written: Vec<Written>,
    built: Vec<Built>,
    /// The modules a `mod name;` declares, and the inline ones.
    mods: BTreeSet<String>,
    inline: BTreeSet<String>,
    climbs: bool,
    /// What each string ends in, past its last separator.
    ends: BTreeSet<String>,
    /// The character literals.
    chars: BTreeSet<String>,
    /// A macro has an `include!` whose path can't be read: any string here may be it.
    any_code: bool,
    /// The parts of each string that can be a path.
    parts: BTreeSet<String>,
    /// The parts of each such string in their order: [`runs`].
    runs: BTreeSet<Vec<String>>,
    /// How far up the strings go that have only `..`s, and whether one is in the brackets of a call that lists a directory.
    ups: BTreeSet<(usize, bool)>,
    /// It lists directories.
    lists: bool,
    /// Of each string with a wildcard, in code with a glob: how far up it goes, and the parts before the one with the wildcard.
    globs: BTreeSet<(usize, Vec<String>)>,
    /// The variables of [`GIVEN`] that it names.
    given: BTreeSet<&'static str>,
}

/// The variables in which cargo gives a crate the path of a file that its manifest names.
pub const GIVEN: [&str; 2] = ["CARGO_PKG_README", "CARGO_PKG_LICENSE_FILE"];

/// What code that lists a directory has in it. Not each `glob` is one: `Text::globs`.
pub const LISTS: [&str; 5] = ["read_dir", "WalkDir", "WalkBuilder", "glob", "globwalk"];

/// Where a file is, `/` between the parts: its directory and its package's.
#[derive(Clone, Copy, Debug)]
pub struct Place<'a> {
    pub dir: &'a str,
    pub package: &'a str,
}

/// What a path leads to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Leads {
    /// An include whose path can't be read may read the file, or a module of a Rust file that this one takes. `elsewhere`: also from another crate.
    May { elsewhere: bool },
    /// The code lists directories, and by its strings one above the file can be among them.
    Lists,
    /// A string leads to it.
    Text,
    /// An include or a `#[path]` outside a macro reads exactly this file, if rustc compiles it.
    Compiles,
}

/// The files that are looked for. On a disk that ignores case they are compared in lower case, and a part that isn't ASCII
/// is as good as any other: the disk may fold it, or its form (NFC, NFD), as it likes.
#[derive(Debug, Default)]
pub struct Targets {
    blind: bool,
    files: Vec<(Vec<String>, bool)>,
    by_name: BTreeMap<String, Vec<usize>>,
    /// Where a Rust file that a crate takes from another one's directory can have modules that matter, and for which file.
    dirs: BTreeMap<Vec<String>, usize>,
    /// Those of `files` that are a directory, or a symlink to one: a path can go through it.
    whole: Vec<usize>,
    /// What rustc builds for. None if that isn't known.
    built_for: Vec<Target<'static>>,
    /// How many parts the path of the repository has.
    top: usize,
}

impl Targets {
    pub fn new(blind: bool) -> Targets {
        Targets { blind, ..Targets::default() }
    }

    /// In the repository at `top`: a string that says only the name of that directory, or of one above it, says nothing.
    #[must_use]
    pub fn inside(mut self, top: &str) -> Targets {
        self.top = parts(top, self.blind).len();
        self
    }

    /// For a build for these triples alone: a `#[path]` under a `cfg` that none of them has doesn't compile a file.
    #[must_use]
    pub fn built_for<'a>(mut self, triples: impl IntoIterator<Item = &'a str>) -> Targets {
        let known = [cfg::AARCH64_MACOS, cfg::X86_64_LINUX, cfg::AARCH64_LINUX, cfg::X86_64_WINDOWS];
        let target = |triple: &str| known.into_iter().find(|t| t.triple == triple);
        self.built_for = triples.into_iter().map(target).collect::<Option<_>>().unwrap_or_default();
        self
    }

    /// Adds a file. `compiled`: only who compiles it matters, as it didn't change itself and reads one that did. `package` is
    /// the directory of its package. Whether it is new.
    pub fn add(&mut self, path: &str, package: &str, compiled: bool) -> bool {
        let parts = parts(path, self.blind);
        let Some(name) = parts.last().cloned() else { return false };
        let same = self.by_name.entry(name).or_default();
        if same.iter().any(|&i| self.files[i].0 == parts && (compiled || !self.files[i].1)) {
            return false;
        }
        let at = self.files.len();
        same.push(at);
        self.files.push((parts, compiled));
        if std::path::Path::new(path).extension().is_some_and(|e| e.eq_ignore_ascii_case("rs")) {
            self.modules(at, package);
        }
        true
    }

    /// Adds a directory, or a symlink to one, that changed as a whole.
    pub fn add_whole(&mut self, path: &str, package: &str) -> bool {
        let at = self.files.len();
        let new = self.add(path, package, false);
        if new {
            self.whole.push(at);
            self.modules(at, package);
        }
        new
    }

    /// The Rust files in a directory from the package's down to this file can have it among their modules.
    fn modules(&mut self, at: usize, package: &str) {
        let parts = &self.files[at].0;
        for end in self::parts(package, self.blind).len()..parts.len() {
            self.dirs.entry(parts[..end].to_vec()).or_insert(at);
        }
    }

    /// The changed directories that a path with this `tail` can go through, each with what is before the part of `tail` that it
    /// ends in.
    fn through<'a>(&'a self, tail: &'a [String]) -> impl Iterator<Item = (usize, &'a [String])> + 'a {
        let parts = move |i: usize, k: usize| self.files[i].0.strip_suffix(&tail[..k]).map(|start| (i, start));
        self.whole.iter().flat_map(move |&i| (1..tail.len()).filter_map(move |k| parts(i, k)))
    }

    /// Whether the modules of a Rust file in `dir` can be among these files, or read one.
    pub fn below(&self, dir: &str) -> bool {
        self.dirs.contains_key(&parts(dir, self.blind))
    }

    /// The file at `path`, and whether only who compiles it matters.
    pub fn at(&self, path: &str) -> Option<(usize, bool)> {
        let parts = parts(path, self.blind);
        let same = self.by_name.get(parts.last()?)?;
        same.iter().filter(|&&i| self.files[i].0 == parts).map(|&i| (i, self.files[i].1)).min_by_key(|(_, compiled)| *compiled)
    }

    /// Whether this one changed itself.
    pub fn changed(&self, target: usize) -> bool {
        self.files.get(target).is_some_and(|(_, compiled)| !compiled)
    }

    pub fn len(&self) -> usize {
        self.files.len()
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }
}

fn parts(path: &str, blind: bool) -> Vec<String> {
    path.split('/').filter(|p| !p.is_empty()).map(|p| fold(p, blind)).collect()
}

fn fold(part: &str, blind: bool) -> String {
    match (blind, part.is_ascii()) {
        (false, _) => part.to_owned(),
        (true, true) => part.to_ascii_lowercase(),
        (true, false) => ODD.to_owned(),
    }
}

/// Stands for every part that isn't ASCII, on a disk that ignores case.
const ODD: &str = "\u{fffd}";

/// `path` without what it takes back itself: how many directories up, and the parts after that.
fn walk(path: &str) -> (usize, Vec<String>) {
    let (mut up, mut tail) = (0, Vec::new());
    for part in path.split(['/', '\\']) {
        match part {
            "" | "." => {}
            ".." if tail.is_empty() => up += 1,
            ".." => drop(tail.pop()),
            part => tail.push(part.to_owned()),
        }
    }
    (up, tail)
}

/// The directories that `path` goes through, each as the parts that lead there: all of it, and what a `..` in it takes back. One
/// more starts after each part that may have a variable or a wildcard in it, which can stand for any directories, or be a name.
fn runs(path: &str) -> BTreeSet<Vec<String>> {
    let (mut runs, mut tail) = (BTreeSet::new(), Vec::new());
    let mut add = |tail: &[String]| {
        let starts = (0..tail.len()).filter(|&i| i == 0 || tail[i - 1].contains(['{', '*', '?', '[', '$']));
        runs.extend(starts.map(|i| tail[i..].to_vec()));
    };
    for part in path.split(['/', '\\']) {
        match part {
            "" | "." => {}
            ".." => {
                add(&tail);
                tail.pop();
            }
            part => tail.push(part.to_owned()),
        }
    }
    add(&tail);
    runs
}

/// How many directories up a path goes that has a wildcard of a glob, and the parts before the one with the first. After a
/// variable of a `format!` it starts again, from the directory that the variable is taken for.
fn before_wildcard(path: &str) -> Option<(usize, Vec<String>)> {
    let (mut start, mut at) = (0, 0);
    loop {
        at += path[at..].find(['*', '?', '[', '{'])?;
        let rest = &path[at + 1..];
        match path.as_bytes()[at] {
            b'[' if !rest.split(['/', '\\']).next().is_some_and(|part| part.contains(']')) => at += 1,
            b'{' => match rest.split_once('}') {
                // `{a,b}` is one of the two, and `{a}` or `{:?}` is a variable.
                Some((inside, _)) if !inside.contains(',') => {
                    at += inside.len() + 2;
                    start = at;
                }
                Some(_) => break,
                None => at += 1,
            },
            _ => break,
        }
    }
    let before = &path[start..at];
    Some(walk(before.rfind(['/', '\\']).map_or("", |end| &before[..end])))
}

/// The directory `up` above `dir`.
fn above(dir: &[String], up: usize) -> Option<&[String]> {
    dir.get(..dir.len().checked_sub(up)?)
}

/// One piece of a path that an include is given.
pub(crate) enum Piece {
    Text(String),
    Package,
    /// `env!("OUT_DIR")`, `env!("CARGO_BIN_FILE_..")` and the like: what a build wrote.
    Out,
    Unknown,
}

impl Piece {
    fn as_text(&self) -> Option<&str> {
        if let Piece::Text(text) = self { Some(text) } else { None }
    }

    /// The path that these are, if each is a text.
    pub(crate) fn text(pieces: &[Piece]) -> Option<String> {
        pieces.iter().map(Piece::as_text).collect()
    }

    /// The text that the path ends in, if the last of these is one.
    pub(crate) fn end(pieces: &[Piece]) -> Option<String> {
        pieces.last()?.as_text().map(str::to_owned)
    }
}

/// A `concat!` this deep in others isn't read, as each takes a part of the stack.
const MAX_DEPTH: usize = 32;

/// A file as the lexer reads it.
pub(crate) struct Text {
    clean: Vec<u8>,
    pub(crate) code: Vec<u8>,
    /// Each string: its opening quote and its closing one.
    pub(crate) quotes: Vec<(usize, usize)>,
    /// Whether the file has a `concat!` of its own.
    own_concat: bool,
}

impl Text {
    pub(crate) fn read(text: &str) -> Text {
        let (clean, mut code) = lex(text.as_bytes());
        blank_spaces(&mut code);
        // A string is a `"` in the code, a run of blanks and the next `"`: the lexer blanked what is inside.
        let at: Vec<usize> = code.iter().enumerate().filter(|(_, b)| **b == b'"').map(|(at, _)| at).collect();
        let quotes = at.as_chunks::<2>().0.iter().map(|&[open, shut]| (open, shut)).collect();
        let own_concat = platforms::words(&code, "macro_rules").into_iter().any(|at| {
            let bang = skip_space(&code, at + "macro_rules".len());
            code.get(bang) == Some(&b'!') && ident(&code, skip_space(&code, bang + 1)) == "concat"
        });
        Text { clean, code, quotes, own_concat }
    }

    /// What the string at these quotes says.
    pub(crate) fn string(&self, (from, to): (usize, usize)) -> String {
        let text = String::from_utf8_lossy(&self.clean[from + 1..to]).into_owned();
        let hashes = self.code[..from].iter().rev().take_while(|&&b| b == b'#').count();
        let raw = from.checked_sub(hashes + 1).is_some_and(|r| self.code[r] == b'r' && raw_start(&self.code, r));
        if raw || !text.contains('\\') { text } else { unescape(&text) }
    }

    /// What each character literal says. The lexer blanked it too, and no lifetime starts with a blank.
    pub(crate) fn chars(&self) -> BTreeSet<String> {
        let mut chars = BTreeSet::new();
        let mut at = 0;
        while let Some(open) = self.code[at..].iter().position(|&b| b == b'\'').map(|p| at + p) {
            let len = self.code[open + 1..].iter().take_while(|&&b| b == b' ').count();
            at = open + 1 + len;
            if len > 0 && self.code.get(at) == Some(&b'\'') {
                chars.insert(unescape(&String::from_utf8_lossy(&self.clean[open + 1..at])));
                at += 1;
            }
        }
        chars
    }

    /// The end of the bracket at `at`, if there is one.
    pub(crate) fn shut(&self, at: usize) -> Option<usize> {
        let shut = match self.code.get(at)? {
            b'(' => b')',
            b'[' => b']',
            b'{' => b'}',
            _ => return None,
        };
        Some(close(&self.code, at, self.code[at], shut))
    }

    /// The pieces of the path between `from` and `to`, `depth` calls down.
    pub(crate) fn pieces(&self, from: usize, to: usize, depth: usize) -> Vec<Piece> {
        let mut from = skip_space(&self.code, from).min(to);
        let mut to = from + self.code[from..to].trim_ascii_end().len();
        if self.code[from..to].ends_with(b",") {
            to = from + self.code[from..to - 1].trim_ascii_end().len();
        }
        let quote = self.quotes.partition_point(|q| q.0 < from);
        if let Some(&(open, end)) = self.quotes.get(quote).filter(|q| q.1 < to) {
            let bare = |bytes: &[u8]| bytes.iter().all(|b| *b == b'#');
            let before = &self.code[from..open];
            if bare(before.strip_prefix(b"r").unwrap_or(before)) && bare(&self.code[end + 1..to]) {
                return vec![Piece::Text(self.string((open, end)))];
            }
        }
        for prefix in [&b"::"[..], b"std::", b"core::"] {
            from += if self.code[from..to].starts_with(prefix) { prefix.len() } else { 0 };
        }
        let name = ident(&self.code, from);
        let bang = skip_space(&self.code, from + name.len());
        let open = skip_space(&self.code, bang + 1);
        if self.code.get(bang) != Some(&b'!') || open >= to || self.shut(open) != Some(to) {
            return vec![Piece::Unknown];
        }
        match name {
            "concat" if !self.own_concat && depth < MAX_DEPTH => {
                let (mut pieces, mut start, mut at) = (Vec::new(), open + 1, open + 1);
                while at < to - 1 {
                    if self.code[at] == b',' {
                        pieces.extend(self.pieces(start, at, depth + 1));
                        start = at + 1;
                    }
                    at = self.shut(at).unwrap_or(at + 1);
                }
                if skip_space(&self.code, start) < to - 1 {
                    pieces.extend(self.pieces(start, to - 1, depth + 1));
                }
                pieces
            }
            "env" => vec![match &self.pieces(open + 1, to - 1, depth + 1)[..] {
                // In any case: a file is read in lower case where the disk ignores case.
                [Piece::Text(name)] if name.eq_ignore_ascii_case("CARGO_MANIFEST_DIR") => Piece::Package,
                [Piece::Text(name)] if name.eq_ignore_ascii_case("OUT_DIR") => Piece::Out,
                [Piece::Text(name)] if name.to_ascii_uppercase().starts_with("CARGO_BIN_") => Piece::Out,
                _ => Piece::Unknown,
            }],
            _ => vec![Piece::Unknown],
        }
    }
}

/// The escapes of a string literal. One that isn't Rust's stays as it is.
fn unescape(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find('\\') {
        out.push_str(&rest[..at]);
        rest = &rest[at + 1..];
        let Some(kind) = rest.chars().next() else { break };
        let after = &rest[kind.len_utf8()..];
        let hex = |digits: &str| u32::from_str_radix(&digits.replace('_', ""), 16).ok().and_then(char::from_u32);
        let (char, left) = match kind {
            'n' => (Some('\n'), after),
            't' => (Some('\t'), after),
            'r' => (Some('\r'), after),
            '0' => (Some('\0'), after),
            '\\' | '"' | '\'' => (Some(kind), after),
            '\n' | '\r' => (None, after.trim_start()),
            'x' => (after.get(..2).and_then(hex), after.get(2..).unwrap_or("")),
            'u' => match after.strip_prefix('{').and_then(|a| a.split_once('}')) {
                Some((digits, left)) => (hex(digits), left),
                None => (None, after),
            },
            _ => (Some('\\'), rest),
        };
        out.extend(char);
        rest = left;
    }
    out + rest
}

impl Named {
    pub fn of(text: &str) -> Named {
        let text = Text::read(text);
        let code = &text.code;
        let mut named = Named { chars: text.chars(), ..Named::default() };
        for (_, name, next) in platforms::mods(code).into_iter().filter(|(_, name, _)| !name.is_empty()) {
            let kind = if next == Some(b'{') { &mut named.inline } else { &mut named.mods };
            kind.insert(name.to_owned());
        }

        let tokens = macro_tokens(code);
        let in_rules = |at: usize| tokens.around(at).any(|t| t.rules);
        // The strings that an include reads.
        let mut read = BTreeSet::new();
        platforms::mentions(code, &BTreeSet::new(), |m| {
            if let Some((open, end)) = m.call.and_then(|open| Some((open, text.shut(open)?))) {
                let from = text.quotes.partition_point(|q| q.0 < open);
                read.extend(text.quotes[from..].iter().take_while(|q| q.1 < end).map(|q| q.0));
                let how = if m.include == Some("include") { How::Code } else { How::Read };
                named.include(&text.pieces(open + 1, end - 1, 0), how, in_rules(m.at));
                return false;
            }
            if let Some(Imported { public, alias }) = m.imported {
                // Another file can call it by this name.
                if alias.is_some() || (public && m.renamed) {
                    named.built.push(Built { end: None, elsewhere: public });
                }
            } else if tokens.around(m.at).next().is_some() {
                // A macro is handed the name, or writes the rest of the call from what it is handed.
                named.built.push(Built { end: None, elsewhere: in_rules(m.at) });
            }
            true
        });

        let calls =
            |name: &str| platforms::words(code, name).into_iter().any(|at| code.get(skip_space(code, at + name.len())) == Some(&b'('));
        named.climbs = ["parent", "ancestors", "pop"].into_iter().any(calls);

        let attributes: BTreeSet<usize> = path_values(code).into_iter().collect();
        let ends = |name: &str| -> Vec<usize> {
            let found = if name == "glob" { text.globs() } else { platforms::words(code, name) };
            found.into_iter().map(|at| at + name.len()).collect()
        };
        let lists: Vec<(&str, usize)> = LISTS.iter().flat_map(|name| ends(name).into_iter().map(|end| (*name, end))).collect();
        named.lists = !lists.is_empty();
        // To the others a `*` is a name like any.
        let globs = lists.iter().any(|(name, _)| matches!(*name, "glob" | "globwalk"));
        let lists = lists.into_iter().map(|(_, end)| end).collect();
        let listing = text.brackets(lists);
        let macros = own_macros(code);
        for (&quote, call) in text.quotes.iter().zip(text.calls()) {
            let string = text.string(quote);
            named.given.extend(GIVEN.iter().filter(|name| **name == string));
            if read.contains(&quote.0) {
                continue;
            }
            let first = named.written.len();
            // Rust that a build script writes, with a path that goes up.
            named.climbs |= string.contains('\n') && string.contains("../");
            if attributes.contains(&quote.0) {
                named.write(&string, How::Module, if in_rules(quote.0) { From::Anywhere } else { From::File });
            } else if !string.contains('\n') && string.len() < 4096 {
                named.ends.insert(platforms::last(&string).to_owned());
                let (up, tail) = walk(&string);
                named.globs.extend(before_wildcard(&string).filter(|_| globs));
                named.parts.extend(string.split(['/', '\\']).filter(|p| !matches!(*p, "" | "." | "..")).map(str::to_owned));
                named.runs.extend(runs(&string));
                if up > 0 && tail.is_empty() {
                    let before = listing.partition_point(|&(open, _)| open < quote.0);
                    named.ups.insert((up, before.checked_sub(1).is_some_and(|last| quote.0 < listing[last].1)));
                }
                // Also the path in `cargo::rerun-if-changed=../x`.
                for path in [Some(&*string), string.rsplit_once('=').map(|(_, path)| path)].into_iter().flatten() {
                    let ups = path.split(['/', '\\']).any(|part| part == "..");
                    named.climbs |= ups && (path.contains('{') || walk(path).1.is_empty());
                    // In the text of a `format!`, a variable before the path is taken for the package's directory.
                    match path.rsplit_once('}').and_then(|(_, rest)| rest.split_once('/')) {
                        Some((_, rest)) => named.write(rest, How::Text, From::Package),
                        None => named.write(path, How::Text, From::Either),
                    }
                }
            }
            if named.written.len() > first {
                let is_path = attributes.contains(&quote.0);
                let under = if is_path { text.under(&tokens, quote.0) } else { Vec::new() };
                let handed = !is_path && text.handed(&tokens, &macros, quote.0, call);
                for written in &mut named.written[first..] {
                    (written.under, written.handed) = (under.clone(), handed);
                }
            }
        }
        named
    }

    /// The path an include is given. `rules`: in the body of a macro, so from wherever that is called.
    fn include(&mut self, pieces: &[Piece], how: How, rules: bool) {
        let at = |from| if rules { From::Anywhere } else { from };
        match pieces {
            [Piece::Package, rest @ ..] if Piece::text(rest).is_some() => {
                self.write(&Piece::text(rest).unwrap_or_default(), how, at(From::Package));
            }
            _ if Piece::text(pieces).is_some() => self.write(&Piece::text(pieces).unwrap_or_default(), how, at(From::File)),
            // What a build script wrote is no file of ours.
            [Piece::Out, rest @ ..] if Piece::text(rest).is_some_and(|t| !t.contains("..")) => {}
            _ => {
                self.any_code |= how == How::Code;
                self.built.push(Built { end: Piece::end(pieces), elsewhere: rules });
            }
        }
    }

    fn write(&mut self, path: &str, how: How, from: From) {
        let (up, tail) = walk(path);
        // Up again from below a directory: if that is a symlink, the disk goes up from where it leads.
        let ups = path.split('/').skip_while(|part| matches!(*part, "" | "." | "..")).any(|part| part == "..");
        if ups && how != How::Text {
            self.built.push(Built { end: Some(path.to_owned()), elsewhere: from == From::Anywhere });
        }
        if !tail.is_empty() || how == How::Module {
            self.written.push(Written {
                up,
                tail,
                absolute: path.starts_with('/') && from != From::Package,
                how,
                from,
                under: Vec::new(),
                handed: false,
            });
        }
    }

    /// What this file, at `place`, leads to: for each of `targets` its best answer.
    pub fn leads(&self, place: Place<'_>, targets: &Targets) -> BTreeMap<usize, Leads> {
        let mut found = BTreeMap::new();
        let mut add = |target: usize, leads: Leads| {
            let best = found.entry(target).or_insert(leads);
            *best = leads.max(*best);
        };
        let [dir, package] = [place.dir, place.package].map(|d| parts(d, targets.blind));
        for w in &self.written {
            let compiles = matches!(w.how, How::Code | How::Module);
            let tail: Vec<String> = w.tail.iter().map(|p| fold(p, targets.blind)).collect();
            for &i in tail.last().and_then(|name| targets.by_name.get(name)).into_iter().flatten() {
                let (path, only_compiled) = &targets.files[i];
                if (compiles || !only_compiled) && path.ends_with(&tail) && w.starts(&path[..path.len() - tail.len()], &dir, &package) {
                    let runs = w.how == How::Text || w.from == From::Anywhere || w.is_off(&targets.built_for);
                    add(i, if runs { Leads::Text } else { Leads::Compiles });
                }
            }
            for (i, _) in targets.through(&tail).filter(|(_, start)| w.starts(start, &dir, &package)) {
                add(i, Leads::Text);
            }
            if compiles {
                // The file it names, or the directory, has the modules that matter below it.
                let parent = &tail[..tail.len().saturating_sub(1)];
                let ends = [Some(parent), (w.how == How::Module).then_some(&tail[..])];
                for (path, &i) in &targets.dirs {
                    let below = |end: &[String]| path.ends_with(end) && w.starts(&path[..path.len() - end.len()], &dir, &package);
                    // Which modules there are isn't read: rustc tells.
                    if ends.into_iter().flatten().any(below) {
                        add(i, Leads::May { elsewhere: false });
                    }
                }
            }
        }
        let parts: BTreeSet<String> = self.parts.iter().map(|p| fold(p, targets.blind)).collect();
        let runs: BTreeSet<Vec<String>> = self.runs.iter().map(|run| run.iter().map(|p| fold(p, targets.blind)).collect()).collect();
        let listed = self.listed(&dir, &package, targets.blind);
        let wild = self.wild();
        for (i, (path, only_compiled)) in targets.files.iter().enumerate() {
            let below = |end: usize| listed.get(&path[..end]).is_some_and(|all| *all || wild || names_dir(&runs, path, end));
            // Code in a package above the file can list all of its own directory, and nothing in the code has to say so.
            let lists = || {
                let named = || (1..path.len()).any(below) || self.lists_part(path, &package, &runs, targets.top);
                self.lists && (path.starts_with(&package) || named())
            };
            if !only_compiled && self.joins(path, &package, &parts) {
                add(i, Leads::Text);
            } else if !only_compiled && lists() {
                add(i, Leads::Lists);
            }
        }
        for built in &self.built {
            let leads = Leads::May { elsewhere: built.elsewhere };
            for (i, (path, _)) in targets.files.iter().enumerate() {
                if built.end.as_deref().is_none_or(|end| ends_in(path, end, targets.blind)) {
                    add(i, leads);
                }
            }
        }
        found
    }

    /// Whether it goes up from a directory, and not only in the path of an include.
    fn leaves(&self) -> bool {
        self.climbs || self.written.iter().any(|w| w.how == How::Text && w.up > 0)
    }

    /// Whether a string starts with a wildcard, which stands for any name below the directory that it is joined to.
    fn wild(&self) -> bool {
        self.globs.contains(&(0, Vec::new()))
    }

    /// Whether it can put `path` together from whole parts, as in `dir.join("..").join("a").join("x.txt")`: it goes up, unless
    /// `path` is below its own `package`, and names each part from the directory that both are in. `parts` are the ones it names.
    fn joins(&self, path: &[String], package: &[String], parts: &BTreeSet<String>) -> bool {
        let rest = &path[shared(path, package)..];
        !rest.is_empty() && rest.iter().all(|part| parts.contains(part)) && (path.starts_with(package) || self.leaves())
    }

    /// The directories that a string names, for code that lists them. One that only goes up is mostly where a longer path starts
    /// (`false`): then the next part has to be named too, but not in the call that lists.
    fn listed(&self, dir: &[String], package: &[String], blind: bool) -> BTreeMap<Vec<String>, bool> {
        let ups = self.ups.iter().map(|&(up, all)| (up, Vec::new(), all));
        let texts = self.written.iter().filter(|w| w.how == How::Text);
        let whole = texts.map(|w| (w.up, &w.tail)).chain(self.globs.iter().map(|(up, tail)| (*up, tail)));
        let named = whole.map(|(up, tail)| (up, tail.iter().map(|p| fold(p, blind)).collect(), true));
        let mut listed = BTreeMap::new();
        for (up, tail, all) in ups.chain(named).filter(|_| self.lists) {
            for base in [dir, package].into_iter().filter_map(|base| above(base, up)) {
                *listed.entry([base, &tail[..]].concat()).or_default() |= all;
            }
        }
        listed
    }

    /// Whether it goes up and names, of the directories that `path` is in, the one that its own `package` is in too or the next.
    /// A wildcard at the start of a string names each.
    fn lists_part(&self, path: &[String], package: &[String], runs: &BTreeSet<Vec<String>>, top: usize) -> bool {
        let at = shared(path, package);
        let named = |i: usize| i >= top && i < path.len() && (self.wild() || names_dir(runs, path, i));
        (named(at) || at.checked_sub(1).is_some_and(named)) && self.leaves()
    }

    /// Whether it names this variable of [`GIVEN`].
    pub fn asks(&self, variable: &str) -> bool {
        self.given.contains(variable)
    }

    /// Those of `targets` whose path a macro is handed that may be a procedural one: it can read the file and not tell rustc.
    pub fn handed(&self, place: Place<'_>, targets: &Targets) -> BTreeSet<usize> {
        let written = self.written.iter().filter(|w| w.handed).cloned().collect();
        Named { written, ..Named::default() }.leads(place, targets).into_keys().filter(|&i| targets.changed(i)).collect()
    }

    /// Whether it can go up from a directory to a path that it puts together. A build script may then read any file.
    pub fn climbs(&self) -> bool {
        self.climbs
    }

    /// Whether a string here starts with a `..`.
    pub fn goes_up(&self) -> bool {
        self.written.iter().any(|w| w.up > 0)
    }

    /// Whether a build script, given as its files, can put the name of the file at `path` together from its strings, as
    /// [`Names::put_together`](crate::platforms::Names::put_together) has it, and one names the directory it is in. `blind`: on
    /// a disk that ignores case.
    pub fn put_together(script: &[&Named], path: &str, blind: bool) -> bool {
        let fold = |text: &str| if blind { text.to_lowercase() } else { text.to_owned() };
        let path = fold(path);
        let Some((above, name)) = path.rsplit_once('/') else { return false };
        let dir = platforms::last(above);
        let ends: Vec<String> = script.iter().flat_map(|n| n.ends.iter().chain(&n.chars)).map(|end| fold(end)).collect();
        script.iter().flat_map(|n| &n.written).flat_map(|w| &w.tail).any(|part| fold(part) == dir)
            && platforms::put_together(ends.iter().map(String::as_str), name)
    }

    /// The files that this one, at `place`, takes in as Rust, as far as they can be read: what an `include!` or a `#[path]`
    /// names, and where the file of a module can be. Not each is there.
    pub fn takes(&self, place: Place<'_>, stem: &str) -> Vec<String> {
        let mut files = Vec::new();
        let [base, package] = [place.dir, place.package].map(|d| parts(d, false));
        // Also below an inline module.
        let mut dirs = vec![base.clone(), [&base[..], &[stem.to_owned()]].concat()];
        let inline = self.inline.iter().flat_map(|m| dirs.iter().map(|d| [&d[..], std::slice::from_ref(m)].concat()));
        dirs.extend(inline.collect::<Vec<_>>());
        for w in self.written.iter().filter(|w| matches!(w.how, How::Code | How::Module) || (self.any_code && w.how == How::Text)) {
            let starts = match w.from {
                _ if w.absolute => &[Vec::new()][..],
                From::Package => std::slice::from_ref(&package),
                _ if w.how == How::Module => &dirs,
                _ => std::slice::from_ref(&base),
            };
            files.extend(starts.iter().filter_map(|start| Some([above(start, w.up)?, &w.tail].concat())));
        }
        for (dir, module) in dirs.iter().flat_map(|d| self.mods.iter().map(move |m| (d, m))) {
            files.push([&dir[..], &[format!("{module}.rs")]].concat());
            files.push([&dir[..], &[module.clone(), "mod.rs".to_owned()]].concat());
        }
        files.into_iter().map(|parts| format!("/{}", parts.join("/"))).collect()
    }

    /// The paths of files that a build script in `package` may read, whichever file of it writes them (each string is one, also
    /// below a variable's directory, as in `format!("{dir}/x")`), with what each leads to. A string that names a directory
    /// above a file leads to it too.
    pub fn script_reads(&self, package: &str, dir: &str, targets: &Targets) -> BTreeMap<usize, ScriptRead> {
        let mut found: BTreeMap<usize, ScriptRead> = BTreeMap::new();
        let [dir, package] = [dir, package].map(|d| parts(d, targets.blind));
        for w in &self.written {
            let tail: Vec<String> = w.tail.iter().map(|p| fold(p, targets.blind)).collect();
            let Some(name) = tail.last() else { continue };
            for &i in targets.by_name.get(name).into_iter().flatten() {
                let (path, compiled) = &targets.files[i];
                if *compiled || !path.ends_with(&tail) {
                    continue;
                }
                let start = &path[..path.len() - tail.len()];
                let exact = w.from != From::Anywhere && w.starts(start, &dir, &package);
                let read = ScriptRead { exact, path: [&".".to_owned()].into_iter().chain(&tail).cloned().collect::<Vec<_>>().join("/") };
                let best = found.entry(i).or_insert_with(|| read.clone());
                if exact && !best.exact {
                    *best = read;
                }
            }
            for (i, _) in targets.through(&tail).filter(|(_, start)| w.starts(start, &dir, &package)) {
                found.entry(i).or_insert(ScriptRead { exact: true, path: String::new() });
            }
            let named = [&dir, &package].map(|base| above(base, w.up).map(|b| [b, &tail].concat()));
            for (i, (path, compiled)) in targets.files.iter().enumerate() {
                if !compiled && named.iter().flatten().any(|named| path.starts_with(named)) {
                    found.entry(i).or_insert(ScriptRead { exact: true, path: String::new() });
                }
            }
        }
        found
    }
}

/// How a build script reads a file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScriptRead {
    /// From its package's directory or its own. Else only the end of the path is the same.
    pub exact: bool,
    /// That end.
    pub path: String,
}

/// Whether one of `runs` names the directory of `path` that its part `at` is, with nothing before it that isn't in `path` there:
/// `x/a` names no directory above `a/d/x.txt`. What comes after it can differ, as code can go up from there again.
fn names_dir(runs: &BTreeSet<Vec<String>>, path: &[String], at: usize) -> bool {
    at + 1 < path.len() && runs.iter().any(|run| (0..run.len().min(at + 1)).any(|k| run[..=k] == path[at - k..=at]))
}

/// How many parts two paths have in common at their start.
fn shared(a: &[String], b: &[String]) -> usize {
    a.iter().zip(b).take_while(|(a, b)| a == b).count()
}

/// The names of the macros that a file defines with `macro_rules!`.
fn own_macros(code: &[u8]) -> BTreeSet<String> {
    let name = |at: usize| {
        let bang = skip_space(code, at + "macro_rules".len());
        (code.get(bang) == Some(&b'!')).then(|| mod_name(code, skip_space(code, bang + 1)).0.to_owned())
    };
    platforms::words(code, "macro_rules").into_iter().filter_map(name).collect()
}

/// The macros of the standard library that take a string, and the attributes that rustc reads itself.
const PLAIN: &[&str] = &[
    "allow",
    "assert",
    "assert_eq",
    "assert_ne",
    "cfg",
    "cfg_attr",
    "compile_error",
    "concat",
    "dbg",
    "debug_assert",
    "debug_assert_eq",
    "debug_assert_ne",
    "deny",
    "deprecated",
    "derive",
    "doc",
    "env",
    "eprint",
    "eprintln",
    "expect",
    "export_name",
    "forbid",
    "format",
    "format_args",
    "ignore",
    "include",
    "include_bytes",
    "include_str",
    "link",
    "link_section",
    "matches",
    "must_use",
    "option_env",
    "panic",
    "print",
    "println",
    "should_panic",
    "stringify",
    "thread_local",
    "todo",
    "unimplemented",
    "unreachable",
    "vec",
    "warn",
    "write",
    "writeln",
];

/// Whether this byte can be in a name.
fn is_word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80
}

/// The identifier that `code` ends in, or `""`.
fn last_ident(code: &[u8]) -> &str {
    let start = code.iter().rposition(|&b| !is_word(b)).map_or(0, |p| p + 1);
    ident(code, start)
}

/// Whether a path that starts with `before` goes on in a type: `Value::`, `<T>::`. Not a macro's `$Name::`, nor one of
/// `modules`.
fn of_type(before: &[u8], modules: &BTreeSet<&str>) -> bool {
    let Some(path) = before.strip_suffix(b"::") else { return false };
    // In `=> ::glob` the path starts there.
    if path.ends_with(b">") {
        return !path.ends_with(b"=>");
    }
    let path = path.trim_ascii_end();
    let name = last_ident(path);
    let start = path[..path.len() - name.len()].trim_ascii_end();
    name.starts_with(|c: char| c.is_ascii_uppercase()) && !start.ends_with(b"$") && !modules.contains(name)
}

/// Attributes of one item that are looked at on each side of a `#[path]`.
const MAX_ATTRIBUTES: usize = 32;

impl Text {
    /// The `cfg`s that decide about the attribute with the string at `quote`, as far as they can be read: its own `cfg_attr`, and
    /// each `#[cfg]` next to it on the same item.
    fn under(&self, tokens: &MacroTokens, quote: usize) -> Vec<Cfg> {
        let is_attribute = |open: usize| self.code[open] == b'[' && self.code[..open].trim_ascii_end().ends_with(b"#");
        let Some(own) = tokens.around(quote).find(|t| is_attribute(t.open)) else { return Vec::new() };
        // The first argument of `name(...)`, when that is what the attribute at `open` is.
        let argument = |open: usize, name: &str| {
            let at = skip_space(&self.code, open + 1);
            let from = skip_space(&self.code, at + name.len());
            let to = self.shut(from).filter(|_| ident(&self.code, at) == name && self.code[from] == b'(')?;
            let mut end = from + 1;
            while end < to - 1 && self.code[end] != b',' {
                end = self.shut(end).unwrap_or(end + 1);
            }
            cfg::parse(std::str::from_utf8(&self.clean[from + 1..end]).ok()?)
        };
        let mut under = Vec::from_iter(argument(own.open, "cfg_attr"));
        let mut open = own.open;
        for _ in 0..MAX_ATTRIBUTES {
            let before = self.code[..open].trim_ascii_end().strip_suffix(b"#").unwrap_or_default().trim_ascii_end().len();
            let Some(last) = before.checked_sub(1).filter(|&last| self.code[last] == b']') else { break };
            let Some(other) = tokens.around(last).find(|t| t.shut == before && is_attribute(t.open)) else { break };
            under.extend(argument(other.open, "cfg"));
            open = other.open;
        }
        let mut shut = own.shut;
        for _ in 0..MAX_ATTRIBUTES {
            let mark = skip_space(&self.code, shut);
            let next =
                tokens.opened(skip_space(&self.code, mark + 1)).filter(|t| self.code.get(mark) == Some(&b'#') && is_attribute(t.open));
            let Some(other) = next else { break };
            under.extend(argument(other.open, "cfg"));
            shut = other.shut;
        }
        under
    }

    /// Whether a macro that may be a procedural one is handed the string at `quote`: in its brackets, and not as an argument of a
    /// call there, which opens the file when it runs. `own` are the macros that this file defines, `call` is the nearest call.
    fn handed(&self, tokens: &MacroTokens, own: &BTreeSet<String>, quote: usize, call: Option<usize>) -> bool {
        let code = &self.code[..];
        let Some(nearest) = tokens.around(quote).next().filter(|t| !t.rules) else { return false };
        let before = code[..nearest.open].trim_ascii_end();
        if before.ends_with(b"#") || before.ends_with(b"#!") {
            return !PLAIN.contains(&ident(code, skip_space(code, nearest.open + 1)));
        }
        // What is before the `!`.
        let before = before.strip_suffix(b"!").unwrap_or(before).trim_ascii_end();
        let name = std::str::from_utf8(&before[before.iter().rposition(|&b| !is_word(b)).map_or(0, |p| p + 1)..]).unwrap_or("");
        if PLAIN.contains(&name) || own.contains(name) {
            return false;
        }
        call.is_none_or(|call| call < nearest.open)
    }

    /// Where a `glob` is that can be the function of the `glob` crate, a re-export of it, or the crate. In doubt it is one.
    fn globs(&self) -> Vec<usize> {
        let code = &self.code[..];
        let mut found = platforms::words(code, "glob");
        if found.is_empty() {
            return found;
        }
        // By one of these names a module can look like a type: `use glob as Files;`.
        let named = |word: &str| -> Vec<&str> {
            let name = |at: usize| mod_name(code, skip_space(code, at + word.len())).0;
            platforms::words(code, word).into_iter().map(name).collect()
        };
        let modules: BTreeSet<&str> = ["as", "mod"].into_iter().flat_map(named).collect();
        found.retain(|&at| {
            let before = code[..at].trim_ascii_end();
            // `x.glob()`, but not `..glob()`.
            let is_method = before.ends_with(b".") && !before.ends_with(b"..");
            let is_declared = matches!(last_ident(before), "fn" | "mod");
            !is_method && !is_declared && self.goes_on_to_glob(at + "glob".len()).unwrap_or_else(|| !of_type(before, &modules))
        });
        found
    }

    /// Whether a path that goes on at `at`, after a `glob`, can lead to `glob_with`. A `glob` in it is looked at by itself. None
    /// if the path ends there.
    fn goes_on_to_glob(&self, mut at: usize) -> Option<bool> {
        let code = &self.code[..];
        let mut goes_on = None;
        loop {
            let colons = skip_space(code, at);
            if !code[colons..].starts_with(b"::") {
                return goes_on;
            }
            let start = skip_space(code, colons + 2);
            let (name, len) = mod_name(code, start);
            if code.get(start) == Some(&b'{') {
                return Some(self.group_has_glob(start));
            }
            // A `*`, a macro's `$name`: it can be there.
            if matches!(name, "" | "glob_with") {
                return Some(true);
            }
            goes_on = Some(false);
            at = start + len;
        }
    }

    /// Whether the `{...}` of a `use` at `open` can bring in `glob_with`, by its name or by one that isn't told here: with a `*`, a
    /// macro's `$name` or `self`, which can get another name. In `glob::pattern::{Case, Mode}` nothing can.
    fn group_has_glob(&self, open: usize) -> bool {
        let Some(shut) = self.shut(open) else { return true };
        let group = &self.code[open..shut];
        group.iter().any(|b| b"*$".contains(b)) || ["glob_with", "self"].iter().any(|name| !platforms::words(group, name).is_empty())
    }

    /// The brackets after each of these names, which end there, also those of `WalkDir::new(...)`: sorted, and each with the
    /// furthest end so far, so that the last one before a string tells whether any is around it.
    fn brackets(&self, names: Vec<usize>) -> Vec<(usize, usize)> {
        let code = &self.code[..];
        let brackets = names.into_iter().filter_map(|end| {
            let after = skip_space(code, end);
            let open = if code[after..].starts_with(b"::") { after + 2 + ident(code, after + 2).len() } else { after };
            Some((open, self.shut(open)?))
        });
        let mut brackets: Vec<(usize, usize)> = brackets.collect();
        brackets.sort_unstable();
        let mut furthest = 0;
        for (_, shut) in &mut brackets {
            furthest = furthest.max(*shut);
            *shut = furthest;
        }
        brackets
    }

    /// For each string, where the nearest call around it opens: a `(` right after a name.
    fn calls(&self) -> Vec<Option<usize>> {
        let mut calls = Vec::with_capacity(self.quotes.len());
        let mut around: Vec<Option<usize>> = Vec::new();
        let mut last = None;
        for (at, &b) in self.code.iter().enumerate() {
            let outer = around.last().copied().flatten();
            match b {
                b'(' if last.is_some_and(is_word) => around.push(Some(at)),
                b'(' | b'[' | b'{' => around.push(outer),
                b')' | b']' | b'}' => drop(around.pop()),
                b'"' if self.quotes.get(calls.len()).is_some_and(|q| q.0 == at) => calls.push(outer),
                _ => {}
            }
            last = if b.is_ascii_whitespace() { last } else { Some(b) };
        }
        calls
    }
}

impl Written {
    /// Whether a `cfg` leaves it out of a build for each of these, and there is one.
    fn is_off(&self, built_for: &[Target<'_>]) -> bool {
        !built_for.is_empty() && built_for.iter().all(|target| self.under.iter().any(|cfg| cfg.off(target)))
    }

    /// Whether this path, without its last parts, can stand for `start`.
    fn starts(&self, start: &[String], dir: &[String], package: &[String]) -> bool {
        let file = || match self.how {
            // In an inline module it starts below: `mod a { #[path = "x.rs"] mod b; }`.
            How::Module => start.starts_with(dir) || (dir.starts_with(start) && dir.len() - start.len() <= self.up),
            _ => above(dir, self.up) == Some(start),
        };
        let package = || above(package, self.up) == Some(start);
        (self.absolute && start.is_empty())
            || match self.from {
                From::Anywhere => true,
                From::File => !self.absolute && file(),
                From::Package => package(),
                From::Either => file() || package(),
            }
    }
}

/// Whether a path that ends in the text `end` can be `path`.
fn ends_in(path: &[String], end: &str, blind: bool) -> bool {
    let mut end: Vec<String> = end.split(['/', '\\']).map(|p| fold(p, blind)).collect();
    // After a `..` what is before it doesn't show.
    if let Some(up) = end.iter().rposition(|p| p == "..") {
        end.drain(..=up);
        end.insert(0, String::new());
    }
    let whole: Vec<String> = end.split_off(1).into_iter().filter(|p| !p.is_empty() && p != ".").collect();
    let Some(rest) = path.strip_suffix(&whole[..]) else { return false };
    rest.last().is_none_or(|part| part.ends_with(&end[0]) || part == ODD || end[0] == ODD)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a file `b/src/lib.rs` of the package `b` with this text says of `a/x.txt`, `a/src/m.rs` or another file of `a`.
    fn leads(text: &str, file: &str) -> Option<Leads> {
        leads_from("/w/b/src", text, file, false)
    }

    fn leads_from(dir: &str, text: &str, file: &str, blind: bool) -> Option<Leads> {
        let mut targets = Targets::new(blind);
        assert!(targets.add(&format!("/w/{file}"), "/w/a", false));
        Named::of(text).leads(Place { dir, package: "/w/b" }, &targets).get(&0).copied()
    }

    #[test]
    fn a_path_is_read_from_where_rustc_reads_it() {
        for (text, answer) in [
            ("const A: &str = include_str!(\"../../a/x.txt\");", Some(Leads::Compiles)),
            ("const A: &str = include_str!(r#\"../../a/x.txt\"#,);", Some(Leads::Compiles)),
            ("const A: &str = std::include_str!(\"../src/.././../a/x.txt\");", Some(Leads::Compiles)),
            ("const A: &str = include_str!(\"../../a/\\x78.t\\u{78}t\");", Some(Leads::Compiles)),
            ("const A: &str = include_str!(concat!(\"../..\", \"/a/\", \"x.txt\"));", Some(Leads::Compiles)),
            ("const A: &str = include_str!(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/../a/x.txt\"));", Some(Leads::Compiles)),
            // The same end, of another file.
            ("const A: &str = include_str!(\"x.txt\");", None),
            ("const A: &str = include_str!(\"../a/x.txt\");", None),
            ("const A: &str = include_str!(\"../../c/a/x.txt\");", None),
            ("const A: &str = include_str!(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/x.txt\"));", None),
            ("const A: &str = include_str!(concat!(env!(\"OUT_DIR\"), \"/x.txt\"));", None),
            ("// include_str!(\"../../a/x.txt\")", None),
            // A test reads it when it runs, from its package.
            ("fn a() { std::fs::read(\"../a/x.txt\"); }", Some(Leads::Text)),
            ("fn a() { std::fs::read(\"a/x.txt\"); }", None),
            ("fn a() { std::fs::read(format!(\"{}/../a/x.txt\", env!(\"CARGO_MANIFEST_DIR\"))); }", Some(Leads::Text)),
            ("fn a() { std::fs::read(format!(\"{dir}/x.txt\")); }", None),
        ] {
            assert_eq!(leads(text, "a/x.txt"), answer, "{text}");
        }
    }

    #[test]
    fn a_path_in_parts_or_below_a_listed_directory_leads_to_the_file() {
        let (text, lists) = (Some(Leads::Text), Some(Leads::Lists));
        for (code, file, answer) in [
            ("fn a() { read(dir.join(\"..\").join(\"a/x.txt\")); }", "a/x.txt", text),
            ("fn a() { read(dir.join(\"..\").join(\"a\").join(\"x.txt\")); }", "a/x.txt", text),
            ("fn a() { read(dir.join(\"../a\").join(\"x.txt\")); }", "a/x.txt", text),
            ("fn a() { read(dir.parent().unwrap().join(\"a\").join(\"x.txt\")); }", "a/x.txt", text),
            ("fn a() { read(dir.join(\"a\").join(\"x.txt\")); }", "a/x.txt", None),
            ("fn a() { read(dir.join(\"..\").join(\"c\").join(\"x.txt\")); }", "a/x.txt", None),
            ("fn a() { read(dir.join(\"..\").join(\"a\").join(\"y.txt\")); }", "a/x.txt", None),
            // What an include reads says nothing of where a test goes.
            ("const A: &str = include_str!(\"../y.txt\"); fn a() { read(dir.join(\"a/x.txt\")); }", "a/x.txt", None),
            ("fn a() { read_dir(\"../a\"); }", "a/d/x.txt", lists),
            ("fn a() { read_dir(dir.join(\"..\")); }", "a/d/x.txt", lists),
            ("fn a() { WalkDir::new(dir.parent().unwrap().join(\"a\")); }", "a/d/x.txt", lists),
            ("fn a() { read_dir(dir.parent().unwrap().parent().unwrap().join(\"w\")); }", "a/x.txt", lists),
            ("fn a() { WalkDir::new(\"..\"); }", "a/d/x.txt", lists),
            // Where a longer path starts.
            ("fn a() { let top = dir.join(\"..\"); read_dir(top.join(\"a\")); }", "a/d/x.txt", lists),
            ("fn a() { let top = dir.join(\"..\"); read_dir(top.join(\"c\")); }", "a/d/x.txt", None),
            ("fn a() { let top = dir.join(\"..\"); read_dir(top.join(\"a/d\")); }", "a/d/x.txt", lists),
            ("fn a() { let top = dir.join(\"..\"); read_dir(top.join(\"w/a\")); }", "a/d/x.txt", lists),
            ("fn a() { let top = dir.join(\"..\"); read_dir(top.join(\"c/../a\")); }", "a/d/x.txt", lists),
            ("fn a() { let top = dir.join(\"..\"); read_dir(format!(\"{top}/a/{name}\")); }", "a/d/x.txt", lists),
            ("fn a() { read_dir(dir.join(\"..\").join(\"a/y.txt\").parent().unwrap()); }", "a/d/x.txt", lists),
            ("fn a() { let top = dir.join(\"..\"); read_dir(top.join(\"[a]\")); }", "[a]/d/x.txt", lists),
            ("fn a() { let top = dir.join(\"..\"); read_dir(format!(\"{top}/$a\")); }", "$a/d/x.txt", lists),
            ("fn a() { let top = dir.join(\"..\"); WalkDir::new(top.join(\"a/..\")); }", "a/d/x.txt", lists),
            ("fn a() { let top = dir.join(\"..\"); WalkDir::new(top.join(\"a/d/../../c\")); }", "a/d/x.txt", lists),
            // The name of the directory, in a path that leads elsewhere.
            ("fn a() { let top = dir.join(\"..\"); read_dir(top.join(\"c/a\")); }", "a/d/x.txt", None),
            ("fn a() { stack.pop(); read_dir(made.join(\"c/a/d\")); }", "a/d/x.txt", None),
            ("fn a() { stack.pop(); read_dir(made); }", "a/d/x.txt", None),
            ("fn a() { read_dir(\"../c\"); }", "a/d/x.txt", None),
            ("fn a() { read_dir(\"d\"); }", "a/d/x.txt", None),
            ("fn a() { create_dir(\"../a\"); }", "a/d/x.txt", None),
            // A wildcard stands for the name of the directory, or for a part of it.
            ("fn a() { glob(\"../*/x.txt\"); }", "a/x.txt", lists),
            ("fn a() { glob(\"../**/*.txt\"); }", "a/d/x.txt", lists),
            ("fn a() { glob(\"../?/x.txt\"); }", "a/x.txt", lists),
            ("fn a() { glob(\"../[ab]/x.txt\"); }", "a/x.txt", lists),
            ("fn a() { glob(\"../{a,b}/x.txt\"); }", "a/x.txt", lists),
            ("fn a() { glob(\"../a/*.txt\"); }", "a/x.txt", lists),
            ("fn a() { glob(&format!(\"{}/../*/x.txt\", env!(\"CARGO_MANIFEST_DIR\"))); }", "a/x.txt", lists),
            ("fn a() { glob(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/../*/x.txt\")); }", "a/x.txt", lists),
            ("fn a() { let top = dir.join(\"..\"); glob(top.join(\"*/x.txt\")); }", "a/x.txt", lists),
            ("fn a() { glob(dir.parent().unwrap().join(\"*/x.txt\")); }", "a/x.txt", lists),
            ("fn a() { glob(\"../c/*.txt\"); }", "a/x.txt", None),
            ("fn a() { glob(\"*/x.txt\"); }", "a/x.txt", None),
            ("fn a() { read(\"../*/x.txt\"); }", "a/x.txt", None),
            ("fn a() { stack.pop(); read_dir(dir); parse(\"use b::{c, d};\"); }", "a/x.txt", None),
            ("fn a() { read(\"../a/donn\\u{e9}es.txt\"); }", "a/donn\u{e9}es.txt", text),
            ("fn a() { read(\"../a/\\\n    x.txt\"); }", "a/x.txt", text),
        ] {
            assert_eq!(leads(code, file), answer, "{code}");
        }
        // The name of the checkout says nothing.
        let mut targets = Targets::new(false).inside("/w");
        targets.add("/w/a/x.txt", "/w/a", false);
        let named = Named::of("fn a() { read_dir(dir.parent().unwrap().join(\"w\")); }");
        assert_eq!(named.leads(Place { dir: "/w/b/src", package: "/w/b" }, &targets).len(), 0);
        let blind = |text: &str| leads_from("/w/b/src", text, "a/D/x.txt", true);
        assert_eq!(blind("fn a() { read_dir(\"../A/d\"); }"), lists);
        assert_eq!(blind("fn a() { read(dir.join(\"..\").join(\"A\").join(\"d\").join(\"X.txt\")); }"), text);
    }

    #[test]
    fn a_package_above_the_file_needs_no_way_up() {
        let (text, lists) = (Some(Leads::Text), Some(Leads::Lists));
        for (code, answer) in [
            ("fn a() { read(dir.join(\"a\").join(\"d\").join(\"x.txt\")); }", text),
            ("fn a() { read(dir.join(\"a/d\").join(\"x.txt\")); }", text),
            ("fn a() { read(dir.join(\"a\").join(\"x.txt\")); }", None),
            ("fn a() { read(dir.join(\"a\").join(\"d\").join(\"y.txt\")); }", None),
            ("fn a() { WalkDir::new(env!(\"CARGO_MANIFEST_DIR\")); }", lists),
            ("fn a() { read_dir(\".\"); }", lists),
            ("fn a() { glob(\"*/d/x.txt\"); }", lists),
            ("fn a() { read(env!(\"CARGO_MANIFEST_DIR\")); }", None),
        ] {
            let mut targets = Targets::new(false).inside("/w");
            targets.add("/w/a/d/x.txt", "/w/a", false);
            let found = Named::of(code).leads(Place { dir: "/w/tests", package: "/w" }, &targets);
            assert_eq!(found.get(&0).copied(), answer, "{code}");
        }
    }

    #[test]
    fn a_glob_that_cant_be_the_crates_function_lists_nothing() {
        // Goes up, so that any code that lists directories leads to the file.
        let of = |code: &str| leads(&format!("{code} fn up() {{ v.pop(); read(\"../*/x.txt\"); }}"), "a/x.txt");
        for code in [
            // A method.
            "fn a() { set.glob(\"q\"); }",
            "fn a() { set\n    // One.\n    .glob(\"q\"); }",
            "fn a() { set.glob::<u8>(\"q\"); }",
            // An associated function of a type.
            "fn a() { Value::glob(\"q\"); }",
            "fn a() { super::Value::glob(\"q\"); }",
            "fn a() { Self :: glob(\"q\"); }",
            "fn a() { <T as Make>::glob(\"q\"); }",
            "fn a() { Set::<u8>::glob(\"q\"); }",
            "fn a() { all.map(Value::glob); }",
            // Where one is declared.
            "impl Value { pub fn glob(_: &str) -> Self { Value } }",
            "pub mod glob;",
            // A module in a longer path.
            "fn a() { glob::pattern::Case; }",
            "fn a() { crate::glob::parse(\"q\"); }",
            "use glob::Pattern;",
            "use glob::{MatchOptions, Pattern};",
            "use gix_ignore::glob::pattern::{Case, Mode};",
            "use gix_ignore::{glob::{pattern::{Case, Mode}, Pattern}, Search};",
        ] {
            assert_eq!(of(code), None, "{code}");
        }
        for code in [
            "fn a() { glob::glob(\"q\"); }",
            "fn a() { ::glob::glob(\"q\"); }",
            "fn a() { match b { _ => ::glob::glob(\"q\") } }",
            "fn a() { match b { _ =>::glob(\"q\") } }",
            "fn a() { [..glob(\"q\")]; }",
            "use glob::glob;",
            "use glob::{MatchOptions, glob_with};",
            "use glob::{MatchOptions, r#glob_with as find};",
            "use glob::{Pattern, glob};",
            "use glob::{sync::{Pattern, glob_with}};",
            "use glob::{sync::*};",
            "use glob::{self as files, Pattern};",
            "macro_rules! m { ($f:ident) => { use glob::{Pattern, $f}; }; }",
            "use {glob::*, std::fs};",
            "use glob as files;",
            "extern crate glob;",
            "fn a() { glob::glob_with(\"q\", options); }",
            "fn a() { glob :: r#glob_with(\"q\", options); }",
            "fn a() { crate::glob::sync::glob_with(\"q\", options); }",
            // A re-export.
            "fn a() { nu_glob::glob(\"q\"); }",
            "fn a() { util::glob::glob(\"q\"); }",
            "fn a() { all.map(util::glob); }",
            // A macro that lists files.
            "fn a() { insta::glob!(\"q\", |path| {}); }",
            "macro_rules! m { ($M:ident) => { $M::glob(\"q\") }; }",
            "macro_rules! m { ($f:ident) => { glob::$f(\"q\") }; }",
            // A module that is named as a type is.
            "use util as Util; fn a() { Util::glob(\"q\"); }",
            "fn a() { Value::glob(\"q\"); glob::glob(\"q\"); }",
        ] {
            assert_eq!(of(code), Some(Leads::Lists), "{code}");
        }
    }

    #[test]
    fn the_directory_before_a_wildcard_is_what_a_glob_lists() {
        for (path, before) in [
            ("../*/x", Some((1, vec![]))),
            ("../a/b*/x", Some((1, vec!["a"]))),
            ("a/**/*.rs", Some((0, vec!["a"]))),
            ("*", Some((0, vec![]))),
            ("{dir}/../a/{b,c}/x", Some((1, vec!["a"]))),
            ("../{b/c,d}/x", Some((1, vec![]))),
            ("../a/{x}", None),
            ("{:?}", None),
            ("{", None),
            ("a[", None),
            ("[/]", None),
            ("\u{e9}/\u{e9}*", Some((0, vec!["\u{e9}"]))),
            ("../a/x.txt", None),
            ("", None),
        ] {
            let before = before.map(|(up, tail)| (up, tail.into_iter().map(str::to_owned).collect::<Vec<_>>()));
            assert_eq!(before_wildcard(path), before, "{path}");
        }
    }

    #[test]
    fn a_macro_that_may_be_a_procedural_one_is_handed_a_path() {
        for (text, handed) in [
            ("const A: &str = embed!(\"../a/x.txt\");", true),
            ("const A: &str = m::embed! { file: [\"../a/x.txt\"] };", true),
            ("#[m::cases(\"../a/x.txt\")] fn a() {}", true),
            // A call, which reads it when it runs.
            ("m::cases! { fn a() { read(\"../a/x.txt\"); } }", false),
            ("fn a() { assert_eq!(read(\"../a/x.txt\"), \"\"); }", false),
            ("fn a() { std::format!(\"../a/x.txt\"); }", false),
            ("fn a() { read(\"../a/x.txt\"); }", false),
            ("macro_rules! embed { ($p:literal) => { read($p) }; } fn a() { embed!(\"../a/x.txt\"); }", false),
            ("const A: &str = embed!(\"../c/x.txt\");", false),
        ] {
            let mut targets = Targets::new(false);
            targets.add("/w/a/x.txt", "/w/a", false);
            let found = Named::of(text).handed(Place { dir: "/w/b/src", package: "/w/b" }, &targets);
            assert_eq!(found.contains(&0), handed, "{text}");
        }
    }

    #[test]
    fn a_path_attribute_for_another_platform_compiles_nothing() {
        const LINUX: &str = "x86_64-unknown-linux-gnu";
        let on = |text: &str, triples: &[&str]| {
            let mut targets = Targets::new(false).built_for(triples.iter().copied());
            targets.add("/w/a/src/m.rs", "/w/a", false);
            Named::of(text).leads(Place { dir: "/w/b/src", package: "/w/b" }, &targets).get(&0).copied()
        };
        let path = "path = \"../../a/src/m.rs\"";
        for (text, off) in [
            (format!("#[cfg(windows)] #[{path}] mod m;"), true),
            (format!("#[{path}] #[allow(dead_code)] #[cfg(target_os = \"macos\")] mod m;"), true),
            (format!("#[cfg_attr(windows, {path})] mod m;"), true),
            (format!("#[cfg_attr(all(windows, feature = \"x\"), allow(a), {path})] mod m;"), true),
            (format!("#[cfg(unix)] #[{path}] mod m;"), false),
            (format!("#[{path}] mod m;"), false),
            // Only the build knows.
            (format!("#[cfg(feature = \"x\")] #[{path}] mod m;"), false),
            (format!("#[cfg(any(windows, feature = \"x\"))] #[{path}] mod m;"), false),
            // Of another item.
            (format!("#[cfg(windows)] mod w; #[{path}] mod m;"), false),
            (format!("#[{path}] mod m; #[cfg(windows)] mod w;"), false),
        ] {
            assert_eq!(on(&text, &[LINUX]), Some(if off { Leads::Text } else { Leads::Compiles }), "{text}");
            assert_eq!(on(&text, &[]), Some(Leads::Compiles), "{text}");
            assert_eq!(on(&text, &[LINUX, "riscv64gc-unknown-linux-gnu"]), Some(Leads::Compiles), "{text}");
        }
        let windows = format!("#[cfg(windows)] #[{path}] mod m;");
        assert_eq!(on(&windows, &[LINUX, "x86_64-pc-windows-msvc"]), Some(Leads::Compiles));
    }

    #[test]
    fn an_include_that_cant_be_read_may_lead_to_any_file_it_can_end_in() {
        let may = |elsewhere| Some(Leads::May { elsewhere });
        for (text, answer) in [
            ("const A: &str = include_str!(at!());", may(false)),
            ("const A: &str = include_str!(env!(\"X\"));", may(false)),
            // `link` may lead to `a/src`.
            ("const A: &str = include_str!(\"link/../x.txt\");", may(false)),
            ("const A: &str = include_str!(\"link/../y.txt\");", None),
            ("const A: &str = include_str!(concat!(env!(\"X\"), \"/x.txt\"));", may(false)),
            ("const A: &str = include_str!(concat!(env!(\"X\"), \"/y.txt\"));", None),
            ("macro_rules! m { ($p:expr) => { include_str!($p) }; }", may(true)),
            ("macro_rules! m { ($p:expr) => { include_str!(concat!(\"a/\", $p, \".txt\")) }; }", may(true)),
            ("macro_rules! m { ($p:expr) => { include_str!(concat!(\"a/\", $p, \".sql\")) }; }", None),
            ("macro_rules! m { () => { include_str!(\"x.txt\") }; }", Some(Leads::Text)),
            ("use std::include_str as inc;", may(false)),
            ("pub use std::include_str as inc;", may(true)),
            // Its parts are there, also for a test.
            ("const A: &str = call!(include_str, concat!(\"../../a/\", \"x.txt\"));", Some(Leads::Text)),
            ("const A: &str = call!(include_str, concat!(\"../../a/\", at!()));", may(false)),
            ("const A: &str = call!(include_str, \"../../a/x.txt\");", Some(Leads::Text)),
            ("macro_rules! concat { ($a:expr, $b:expr) => { $a }; } const A: &str = include_str!(concat!(\"q\", \"y\"));", may(false)),
            ("struct S { include: bool }", None),
        ] {
            assert_eq!(leads(text, "a/x.txt"), answer, "{text}");
        }
    }

    #[test]
    fn a_rust_file_brings_the_modules_below_it() {
        let may = Some(Leads::May { elsewhere: false });
        for (text, answer) in [
            ("#[path = \"../../a/src/m/n.rs\"] mod n;", Some(Leads::Compiles)),
            ("mod a { mod b { #[path = \"../../../../a/src/m/n.rs\"] mod n; } }", Some(Leads::Compiles)),
            ("#[path = \"../../a/src/m\"] mod x { mod n; }", may),
            ("#[cfg_attr(unix, path = \"../../a/src/lib.rs\")] mod a;", may),
            ("include!(\"../../a/src/m.rs\");", may),
            ("const A: &str = include_str!(\"../../a/src/m.rs\");", None),
            ("#[path = \"../../c/src/lib.rs\"] mod c;", None),
            ("#[path = \"m/n.rs\"] mod n;", None),
        ] {
            assert_eq!(leads(text, "a/src/m/n.rs"), answer, "{text}");
        }
    }

    #[test]
    fn who_only_reads_a_file_as_text_doesnt_compile_what_it_names() {
        let mut targets = Targets::new(false);
        assert!(targets.add("/w/a/src/m.rs", "/w/a", true));
        assert!(!targets.add("/w/a/src/m.rs", "/w/a", true));
        let place = Place { dir: "/w/b/src", package: "/w/b" };
        let of = |text: &str| Named::of(text).leads(place, &targets).len();
        assert_eq!(of("const A: &str = include_str!(\"../../a/src/m.rs\");"), 0);
        assert_eq!(of("#[path = \"../../a/src/m.rs\"] mod m;"), 1);
        assert!(targets.add("/w/a/src/m.rs", "/w/a", false), "it changed too");
    }

    #[test]
    fn a_path_through_a_link_that_changed_leads_to_it() {
        let mut targets = Targets::new(false);
        assert!(targets.add_whole("/w/a/link", "/w/a"));
        let place = Place { dir: "/w/b/src", package: "/w/b" };
        let of = |text: &str| Named::of(text).leads(place, &targets).get(&0).copied();
        assert_eq!(of("const A: &str = include_str!(\"../../a/link/in/x.txt\");"), Some(Leads::Text));
        assert_eq!(of("const A: &str = include_str!(\"../../a/links/x.txt\");"), None);
        assert_eq!(of("const A: &str = include_str!(\"../../c/link/x.txt\");"), None);
    }

    #[test]
    fn a_disk_that_ignores_case_folds_what_it_likes() {
        let text = "const A: &str = include_str!(\"../../A/X.txt\");";
        assert_eq!(leads_from("/w/B/src", text, "a/x.TXT", true), Some(Leads::Compiles));
        assert_eq!(leads_from("/w/b/src", text, "a/x.TXT", false), None);
        let text = "const A: &str = include_str!(\"../../a/\u{e9}.txt\");";
        assert_eq!(leads_from("/w/b/src", text, "a/e\u{301}.txt", true), Some(Leads::Compiles));
    }

    #[test]
    fn a_build_script_reads_what_its_strings_name() {
        let mut targets = Targets::new(false);
        targets.add("/w/a/in/x.txt", "/w/a", false);
        for (text, exact) in [
            ("fn main() { read(\"../a/in/x.txt\"); }", Some(true)),
            ("fn main() { println!(\"cargo::rerun-if-changed=../a/in/x.txt\"); }", Some(true)),
            ("fn main() { read_dir(\"../a/in\"); }", Some(true)),
            ("fn main() { read(format!(\"{top}/a/in/x.txt\")); }", Some(false)),
            ("fn main() { read(top.join(\"x.txt\")); }", Some(false)),
            ("fn main() { read(\"../c/in/x.txt\"); }", None),
            ("fn main() { read_dir(\"../b\"); }", None),
        ] {
            let found = Named::of(text).script_reads("/w/b", "/w/b", &targets);
            assert_eq!(found.get(&0).map(|r| r.exact), exact, "{text}");
        }
        let named = Named::of("fn main() { read(format!(\"../a/{}.TXT\", \"x\")); }");
        let can = |path: &str, blind| Named::put_together(&[&named], path, blind);
        assert!(can("/w/a/x.TXT", false) && can("/w/A/X.txt", true));
        assert!(!can("/w/a/x.txt", false) && !can("/w/a/y.TXT", true));
        assert!(!can("/w/b/x.TXT", false), "in another directory");
        for (text, climbs) in [
            ("fn main() { read(format!(\"../a/{x}.txt\")); }", true),
            ("fn main() { println!(\"cargo::rerun-if-changed={dir}/../a/{x}\"); }", true),
            ("fn main() { read(dir.join(\"..\").join(x)); }", true),
            ("fn main() { read(dir.parent().unwrap().join(x)); }", true),
            ("fn main() { write(\"fn a() {\\n    include_str!(\\\"{dir}/../a/x.txt\\\"); }\"); }", true),
            ("fn main() { read(\"../a/in/x.txt\"); }", false),
            ("fn main() { read(format!(\"{dir}/x.txt\")); }", false),
            ("struct S { parent: u8 } // \"..\"", false),
        ] {
            assert_eq!(Named::of(text).climbs(), climbs, "{text}");
        }
    }

    #[test]
    fn a_file_takes_in_others_as_rust() {
        let text = "mod a; mod i { mod b; } include!(\"c.inc\"); #[path = \"d.rs\"] mod e; \
                    include!(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/f.inc\")); \"g.inc\"";
        let place = Place { dir: "/w/b/x", package: "/w/b" };
        let takes = Named::of(text).takes(place, "build");
        for file in ["x/a.rs", "x/a/mod.rs", "x/i/b.rs", "x/build/a.rs", "x/c.inc", "x/d.rs", "x/i/d.rs", "f.inc"] {
            assert!(takes.contains(&format!("/w/b/{file}")), "{file}: {takes:?}");
        }
        assert!(!takes.contains(&"/w/b/x/g.inc".to_owned()));
        // A macro may be handed it.
        let text = "macro_rules! m { ($p:literal) => { include!($p); } } m!(\"g.inc\");";
        assert_eq!(Named::of(text).takes(place, "build"), ["/w/b/x/g.inc"]);
    }

    #[test]
    fn a_concat_in_many_others_takes_no_more_stack() {
        let text = format!("const A: &str = include_str!({}\"../../a/x.txt\"{});", "concat!(".repeat(5000), ")".repeat(5000));
        assert_eq!(leads(&text, "a/x.txt"), Some(Leads::May { elsewhere: false }));
    }
}
