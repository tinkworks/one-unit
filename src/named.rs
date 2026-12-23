//! Which files a Rust file can name in another crate's directory: the paths it writes, and whether one leads to a given
//! file. No I/O.
//!
//! [`platforms::Names`] asks whether anything may still name a file that is gone, by the end of a
//! path. That is too wide for a file that only changed, as `lib.rs` and `mod.rs` are in every crate. So a path here is read
//! from where rustc reads it: the directory of the file that writes it, or its package's. One that can't be read (a macro's
//! `$name`, a variable of the environment) can be any file whose name it can end in, and the answer says so ([`Leads::May`]).

use std::collections::{BTreeMap, BTreeSet};

use crate::platforms::{self, Uses, blank_spaces, close, ident, lex, macro_tokens, mod_name, path_values, raw_start, skip_space};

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
}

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
}

impl Targets {
    pub fn new(blind: bool) -> Targets {
        Targets { blind, ..Targets::default() }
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
        for at in platforms::words(code, "mod") {
            let name_at = skip_space(code, at + 3);
            let (name, len) = mod_name(code, name_at);
            let kind = if code.get(skip_space(code, name_at + len)) == Some(&b'{') { &mut named.inline } else { &mut named.mods };
            if !name.is_empty() {
                kind.insert(name.to_owned());
            }
        }

        let tokens = macro_tokens(code);
        let in_rules = |at: usize| tokens.around(at).any(|t| t.rules);
        let uses = Uses::of(code);
        // The strings that an include reads.
        let mut read = BTreeSet::new();
        let mut includes =
            vec![("include".to_owned(), How::Code), ("include_str".to_owned(), How::Read), ("include_bytes".to_owned(), How::Read)];
        let own = includes.len();
        let mut i = 0;
        while let Some((name, how)) = includes.get(i).cloned() {
            for at in platforms::words(code, &name) {
                let bang = skip_space(code, at + name.len());
                let open = skip_space(code, bang + 1);
                if let Some(end) = text.shut(open).filter(|_| code.get(bang) == Some(&b'!')) {
                    let from = text.quotes.partition_point(|q| q.0 < open);
                    read.extend(text.quotes[from..].iter().take_while(|q| q.1 < end).map(|q| q.0));
                    named.include(&text.pieces(open + 1, end - 1, 0), how, in_rules(at));
                } else if let Some(public) = uses.public(code, at) {
                    if ident(code, bang) == "as" {
                        let (alias, _) = mod_name(code, skip_space(code, bang + 2));
                        // Another file can call it by this name.
                        named.built.push(Built { end: None, elsewhere: public });
                        if !includes.iter().any(|(n, _)| n == alias) && !alias.is_empty() {
                            includes.push((alias.to_owned(), how));
                        }
                    } else if public && i >= own {
                        named.built.push(Built { end: None, elsewhere: true });
                    }
                } else if tokens.around(at).next().is_some() {
                    // A macro is handed the name, or writes the rest of the call from what it is handed.
                    named.built.push(Built { end: None, elsewhere: in_rules(at) });
                }
            }
            i += 1;
        }

        let calls =
            |name: &str| platforms::words(code, name).into_iter().any(|at| code.get(skip_space(code, at + name.len())) == Some(&b'('));
        named.climbs = ["parent", "ancestors", "pop"].into_iter().any(calls);

        let attributes: BTreeSet<usize> = path_values(code).into_iter().collect();
        for &quote in text.quotes.iter().filter(|q| !read.contains(&q.0)) {
            let string = text.string(quote);
            // Rust that a build script writes, with a path that goes up.
            named.climbs |= string.contains('\n') && string.contains("../");
            if attributes.contains(&quote.0) {
                named.write(&string, How::Module, if in_rules(quote.0) { From::Anywhere } else { From::File });
            } else if !string.contains('\n') && string.len() < 4096 {
                named.ends.insert(platforms::last(&string).to_owned());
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
        }
        named
    }

    /// The path an include is given. `rules`: in the body of a macro, so from wherever that is called.
    fn include(&mut self, pieces: &[Piece], how: How, rules: bool) {
        let texts = |pieces: &[Piece]| {
            let text = |p: &Piece| if let Piece::Text(text) = p { Some(text.clone()) } else { None };
            pieces.iter().map(text).collect::<Option<String>>()
        };
        let at = |from| if rules { From::Anywhere } else { from };
        match pieces {
            [Piece::Package, rest @ ..] if texts(rest).is_some() => self.write(&texts(rest).unwrap_or_default(), how, at(From::Package)),
            _ if texts(pieces).is_some() => self.write(&texts(pieces).unwrap_or_default(), how, at(From::File)),
            // What a build script wrote is no file of ours.
            [Piece::Out, rest @ ..] if texts(rest).is_some_and(|t| !t.contains("..")) => {}
            _ => {
                let end = pieces.last().and_then(|p| if let Piece::Text(text) = p { Some(text.clone()) } else { None });
                self.any_code |= how == How::Code;
                self.built.push(Built { end, elsewhere: rules });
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
            self.written.push(Written { up, tail, absolute: path.starts_with('/') && from != From::Package, how, from });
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
                    add(i, if w.how == How::Text || w.from == From::Anywhere { Leads::Text } else { Leads::Compiles });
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

impl Written {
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
            ("const A: &str = call!(include_str, concat!(\"../../a/\", \"x.txt\"));", may(false)),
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
