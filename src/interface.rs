//! What of a Rust file the crates that use its crate can see when they are checked, from its tokens. No I/O.
//!
//! [`File::interface`] keeps every token of the file but for what a dependent's `cargo check` and `cargo clippy` never read:
//!
//! - comments that aren't documentation, and how much blank space is between two tokens;
//! - a module under `#[cfg(test)]`, as a dependency is built without `test`;
//! - the body of a function that is surely plain. Its signature stays, private or not.
//!
//! It is a token scan, not a parser, and what it doesn't know stays in, so two files whose interfaces are equal are the same
//! to a dependent, and two that differ may be. A body stays when a dependent's check can read it or be changed by it:
//!
//! - `const fn` (evaluated in a dependent's types), `async fn` and a function that names `impl` (what it returns leaks its
//!   auto traits), `#[inline]`, generic functions, all in a generic `impl` block, and a trait's own functions;
//! - one with an `impl`, a macro's definition, or a macro that isn't one of [`MACROS`]: an `impl` in a body counts
//!   everywhere;
//! - one under an attribute that isn't one of [`ATTRIBUTES`], on it or on what is around it, or among a macro's tokens: a
//!   macro can make anything of it.
//!
//! [`File::whole_crate_matters`] says when not even that holds for the crate the file is in, and [`File::takes_foreign_names`]
//! when it may not because of what another crate's macro does.

use std::ops::Range;

/// The standard library's macros that define nothing outside the body they are in.
const MACROS: &[&str] = &[
    "assert",
    "assert_eq",
    "assert_ne",
    "cfg",
    "concat",
    "dbg",
    "debug_assert",
    "debug_assert_eq",
    "debug_assert_ne",
    "env",
    "eprint",
    "eprintln",
    "format",
    "format_args",
    "matches",
    "option_env",
    "panic",
    "print",
    "println",
    "stringify",
    "todo",
    "unimplemented",
    "unreachable",
    "vec",
    "write",
    "writeln",
];

/// More of the standard library's macros, which mean the same wherever they are written.
const PLACELESS: &[&str] = &["compile_error", "include_bytes", "include_str", "thread_local"];

/// Where a path to the standard library or to the crate itself starts.
#[cfg(feature = "clippy")]
const STANDARD: &[&str] = &["alloc", "core", "std"];
#[cfg(feature = "clippy")]
const OWN: &[&str] = &["crate", "self", "super"];

/// The attributes that leave a function's body as it is and to itself.
const ATTRIBUTES: &[&str] = &[
    "allow",
    "cfg",
    "cold",
    "deny",
    "deprecated",
    "doc",
    "expect",
    "forbid",
    "ignore",
    "must_use",
    "should_panic",
    "test",
    "track_caller",
    "warn",
];

/// Modules and `impl` blocks this deep in others are kept whole, as each takes a part of the stack.
const MAX_DEPTH: usize = 32;

/// What stands for a function's body that is left out. No token is written like this.
const BODY: &str = "{ .. }";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    /// A name or a keyword; a raw identifier with its prefix.
    Word,
    /// A string, a character or a number.
    Literal,
    Lifetime,
    /// A documentation comment.
    Doc,
    /// One character of punctuation, or a bracket.
    Punct,
}

#[derive(Clone, Copy, Debug)]
struct Token<'a> {
    kind: Kind,
    text: &'a str,
    /// Whether a blank or a comment is before it: a macro can tell `a - b` from `a -b`.
    spaced: bool,
    /// For a bracket that opens, where the one that closes it is; else its own place.
    shut: usize,
}

/// What a dependent can see of a file: equal for two versions of it only when they are the same to a dependent.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Interface(Vec<(bool, String)>);

#[cfg(feature = "clippy")]
impl Interface {
    /// The same bytes only for the same interface.
    pub(crate) fn bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        for (spaced, text) in &self.0 {
            out.push(u8::from(*spaced));
            out.extend(text.len().to_le_bytes());
            out.extend(text.as_bytes());
        }
        out
    }
}

/// What the walk over a file's items finds.
#[derive(Default)]
struct Found {
    kept: Vec<(bool, String)>,
    /// Where the `#[cfg(test)]` modules are, in order: no dependent is built with them.
    tests: Vec<Range<usize>>,
}

/// A Rust file's tokens.
pub(crate) struct File<'a>(Vec<Token<'a>>);

impl<'a> File<'a> {
    /// `None` for a text that can't be read as Rust's tokens.
    pub(crate) fn read(text: &'a str) -> Option<File<'a>> {
        let mut tokens = tokens(text)?;
        let mut open = Vec::new();
        for i in 0..tokens.len() {
            if tokens[i].kind != Kind::Punct {
                continue;
            }
            match tokens[i].text {
                "(" | "[" | "{" => open.push(i),
                shut @ (")" | "]" | "}") => {
                    let from = open.pop()?;
                    if !matches!((tokens[from].text, shut), ("(", ")") | ("[", "]") | ("{", "}")) {
                        return None;
                    }
                    tokens[from].shut = i;
                }
                _ => {}
            }
        }
        open.is_empty().then_some(File(tokens))
    }

    pub(crate) fn interface(&self) -> Interface {
        Interface(self.walk().kept)
    }

    fn walk(&self) -> Found {
        let mut out = Found::default();
        self.items(0..self.0.len(), 0, &mut out);
        out
    }

    /// The places of the tokens outside `#[cfg(test)]` modules.
    fn shown(&self) -> Vec<usize> {
        let mut shown = Vec::with_capacity(self.0.len());
        let mut at = 0;
        for tests in self.walk().tests {
            shown.extend(at..tests.start);
            at = tests.end;
        }
        shown.extend(at..self.0.len());
        shown
    }

    /// Whether any change to this file's crate may be one a dependent sees, whatever [`File::interface`] says: the file asks
    /// where it is (`line!`, `column!`, `Location::caller`), so blank space counts; it takes in Rust source, as text or as
    /// code from a file that may not be scanned; it gives one of the names in [`MACROS`], [`PLACELESS`] or [`ATTRIBUTES`] to
    /// something else; or it turns on an unstable feature, some of which let a body give a type its meaning. A
    /// `#[cfg(test)]` module does none of it.
    pub(crate) fn whole_crate_matters(&self) -> bool {
        let known = |name: &str| [MACROS, PLACELESS, ATTRIBUTES].iter().any(|names| names.contains(&unraw(name)));
        self.shown().into_iter().any(|i| {
            let token = &self.0[i];
            if token.kind != Kind::Word {
                return false;
            }
            let called = self.is(i + 1, "!");
            match unraw(token.text) {
                "line" | "column" => called,
                "caller" => i > 0 && self.is(i - 1, ":"),
                "include" => true,
                "path" => self.names_a_module(i) && self.0.get(i + 2).is_none_or(|file| !file.text.ends_with(".rs\"")),
                "include_str" | "include_bytes" => !called || !self.takes_a_named_file(i + 2),
                // Also in a `cfg_attr`; a `cfg` writes `feature = ".."`.
                "feature" => self.is(i + 1, "("),
                "macro_rules" => called && self.0.get(i + 2).is_some_and(|name| known(name.text)),
                "use" => {
                    let names = self.0[i + 1..].iter().enumerate().take_while(|(_, t)| t.text != ";");
                    let known = |name: &str| known(name) || matches!(unraw(name), "line" | "column");
                    names.into_iter().any(|(at, t)| t.kind == Kind::Word && known(t.text) && !self.is(i + 2 + at, ":"))
                }
                _ => false,
            }
        })
    }

    /// Whether another crate's macro may do in this file what [`File::whole_crate_matters`] looks for, which its tokens don't
    /// show: all of another crate's names are brought in (`use other::*`, `extern crate`), so one of them may be a macro with a standard
    /// one's name; or a macro that is neither standard nor of this file is called where a dependent can read what it makes, such as
    /// the line it is on. In the body of a function that isn't `const` it can't.
    ///
    /// Not seen: what a derive or an attribute does, and names of another crate that come by way of this one (`use crate::prelude::*`).
    #[cfg(feature = "clippy")]
    pub(crate) fn takes_foreign_names(&self) -> bool {
        let shown = self.shown();
        let declared = |by: &[&str], name: &str| {
            shown.iter().any(|&i| self.word(i).is_some_and(|w| by.contains(&w)) && self.word(i + 1) == Some(name))
        };
        let defined = |name: &str| shown.iter().any(|&i| self.word(i) == Some("macro_rules") && self.word(i + 2).map(unraw) == Some(name));
        let mut past = 0;
        shown.iter().any(|&i| match self.word(i) {
            Some("use") if !self.is(i + 1, "<") => {
                let own = |first: &str| STANDARD.contains(&first) || OWN.contains(&first) || declared(&["mod", "enum"], first);
                let glob = (i + 1..self.0.len()).take_while(|&at| !self.is(at, ";")).any(|at| self.is(at, "*"));
                glob && !self.word(i + 1).is_some_and(own)
            }
            Some("extern") => self.word(i + 1) == Some("crate") && !self.word(i + 2).is_some_and(|name| STANDARD.contains(&name)),
            Some("fn") if i >= past && self.word(i + 1).is_some() && !self.is_const(i) => {
                if let Some(open) = self.body(i + 2, self.0.len()) {
                    let body = open + 1..self.0[open].shut;
                    if !body.clone().any(|at| self.word(at) == Some("impl")) {
                        past = body.end;
                    }
                    // The signature is before it.
                    return (i + 2..open).any(|at| self.opens_a_macro(at));
                }
                false
            }
            None if i >= past && self.opens_a_macro(i) => {
                let name = unraw(self.0[i - 1].text);
                let path = i > 1 && self.is(i - 2, ":");
                let standard = MACROS.contains(&name) || PLACELESS.contains(&name);
                !if path {
                    standard && i > 3 && self.word(i - 4).is_some_and(|of| STANDARD.contains(&of))
                } else {
                    standard || defined(name)
                }
            }
            _ => false,
        })
    }

    /// Whether the `fn` at `at` is a `const` one.
    #[cfg(feature = "clippy")]
    fn is_const(&self, at: usize) -> bool {
        let before = self.0[..at].iter().rev();
        let mut before = before.skip_while(|t| matches!(t.text, "unsafe" | "safe" | "async" | "extern") || t.kind == Kind::Literal);
        before.next().is_some_and(|t| t.text == "const")
    }

    /// Whether a module's file is named with `#[path]`, so that it can be anywhere.
    #[cfg(feature = "clippy")]
    pub(crate) fn places_modules(&self) -> bool {
        self.shown().into_iter().any(|i| self.names_a_module(i))
    }

    /// Whether the word at `at` is the `path` of an attribute, or of a `cfg_attr`.
    fn names_a_module(&self, at: usize) -> bool {
        self.word(at).map(unraw) == Some("path")
            && self.is(at + 1, "=")
            && at > 0
            && ["[", "(", ","].iter().any(|before| self.is(at - 1, before))
    }

    fn is(&self, at: usize, text: &str) -> bool {
        self.0.get(at).is_some_and(|t| t.kind == Kind::Punct && t.text == text)
    }

    fn word(&self, at: usize) -> Option<&'a str> {
        self.0.get(at).filter(|t| t.kind == Kind::Word).map(|t| t.text)
    }

    /// Whether the bracket at `at` holds one string, that surely isn't the name of a Rust file.
    fn takes_a_named_file(&self, at: usize) -> bool {
        let Some(name) = self.0.get(at + 1) else { return false };
        let end = if self.is(at + 2, ",") { at + 3 } else { at + 2 };
        self.0[at].shut == end
            && name.kind == Kind::Literal
            && name.text.starts_with('"')
            && !name.text.contains('\\')
            && !name.text.to_ascii_lowercase().ends_with(".rs\"")
    }

    fn keep(&self, range: Range<usize>, out: &mut Vec<(bool, String)>) {
        out.extend(self.0[range].iter().map(|t| (t.spaced, t.text.to_owned())));
    }

    /// The items in `range`: a file's, a module's or an `impl` block's.
    fn items(&self, range: Range<usize>, depth: usize, out: &mut Found) {
        let mut at = range.start;
        while at < range.end {
            let (head, plain, test) = self.attributes(at, range.end);
            let start = self.past_visibility(head);
            if plain && start < range.end {
                // A module or an `impl` block: where its body is.
                let block = match self.word(start) {
                    Some("mod") if self.is(start + 2, "{") => Some(start + 2),
                    Some("impl") if !self.is(start + 1, "<") => self.body(start + 1, range.end),
                    _ => None,
                };
                if let Some(open) = block {
                    let shut = self.0[open].shut;
                    if test && self.word(start) == Some("mod") {
                        out.tests.push(at..shut + 1);
                        at = shut + 1;
                        continue;
                    }
                    if depth < MAX_DEPTH {
                        self.keep(at..open + 1, &mut out.kept);
                        self.items(open + 1..shut, depth + 1, out);
                        self.keep(shut..shut + 1, &mut out.kept);
                        at = shut + 1;
                        continue;
                    }
                }
                if let Some(open) = self.plain_function(start, range.end) {
                    self.keep(at..open, &mut out.kept);
                    out.kept.push((false, BODY.to_owned()));
                    at = self.0[open].shut + 1;
                    continue;
                }
            }
            // Anything else stays as it is, to the end of what may be an item. Where that is too early, what is left
            // doesn't start like an item.
            let mut end = head;
            while end < range.end {
                let shut = self.0[end].shut;
                let last = self.is(end, ";") || self.is(end, "{");
                end = shut + 1;
                if last {
                    break;
                }
            }
            self.keep(at..end, &mut out.kept);
            at = end;
        }
    }

    /// Past the attributes and documentation at `at`; whether each is one of [`ATTRIBUTES`]; and whether one is `cfg(test)`.
    fn attributes(&self, mut at: usize, end: usize) -> (usize, bool, bool) {
        let (mut plain, mut test) = (true, false);
        while at < end {
            if self.0[at].kind == Kind::Doc {
                at += 1;
                continue;
            }
            let open = if self.is(at + 1, "!") { at + 2 } else { at + 1 };
            if !self.is(at, "#") || !self.is(open, "[") {
                break;
            }
            plain &= self.plain_attribute(open);
            let shut = self.0[open].shut;
            let inner: Vec<&str> = self.0[open + 1..shut].iter().map(|t| t.text).collect();
            test |= open == at + 1 && inner == ["cfg", "(", "test", ")"];
            at = shut + 1;
        }
        (at, plain, test)
    }

    fn plain_attribute(&self, open: usize) -> bool {
        let alone = self.is(open + 2, "(") || self.is(open + 2, "=") || self.is(open + 2, "]");
        alone && self.word(open + 1).is_some_and(|name| ATTRIBUTES.contains(&name))
    }

    fn past_visibility(&self, at: usize) -> usize {
        match self.word(at) {
            Some("pub") if self.is(at + 1, "(") => self.0[at + 1].shut + 1,
            Some("pub") => at + 1,
            _ => at,
        }
    }

    /// The `{` of the body that a signature or a header from `at` leads to. `None` when it has none, or when the first one
    /// may be a constant among generic arguments (`Buffer<{ N }>`), or when what is around it ends first.
    fn body(&self, mut at: usize, end: usize) -> Option<usize> {
        while at < end {
            if [";", ")", "]", "}"].iter().any(|last| self.is(at, last)) {
                return None;
            }
            if self.is(at, "{") {
                let constant = ["<", ",", "=", "-"].iter().any(|before| self.is(at - 1, before));
                return (!constant).then_some(at);
            }
            at = self.0[at].shut + 1;
        }
        None
    }

    /// The `{` of the body of the function at `at`, when no dependent's check reads what is in it.
    fn plain_function(&self, mut at: usize, end: usize) -> Option<usize> {
        if self.word(at) == Some("unsafe") {
            at += 1;
        }
        if self.word(at) == Some("extern") {
            at += if self.0.get(at + 1)?.kind == Kind::Literal { 2 } else { 1 };
        }
        if self.word(at) != Some("fn") || self.0.get(at + 1)?.kind != Kind::Word || !self.is(at + 2, "(") {
            return None;
        }
        let open = self.body(at + 2, end)?;
        let signature = at + 2..open;
        // A macro in a signature can stand for `impl Trait`.
        let leaks = signature.into_iter().any(|i| self.word(i) == Some("impl") || self.opens_a_macro(i));
        (!leaks && self.stays_inside(open + 1..self.0[open].shut)).then_some(open)
    }

    /// Whether the token at `at` is the `!` of a macro's call.
    fn opens_a_macro(&self, at: usize) -> bool {
        self.is(at, "!") && ["(", "[", "{"].iter().any(|open| self.is(at + 1, open)) && at > 0 && self.0[at - 1].kind == Kind::Word
    }

    /// Whether nothing in this body counts outside it.
    fn stays_inside(&self, mut body: Range<usize>) -> bool {
        body.all(|i| match self.0[i].kind {
            Kind::Word => !matches!(self.0[i].text, "impl" | "macro_rules" | "macro"),
            Kind::Punct if self.is(i, "#") => self.plain_attribute(if self.is(i + 1, "!") { i + 2 } else { i + 1 }),
            // `return !(a)` and `in !{a}` look like calls too: the body stays, which is only wider.
            Kind::Punct if self.opens_a_macro(i) => MACROS.contains(&self.0[i - 1].text) && !self.is(i - 2, ":"),
            _ => true,
        })
    }
}

/// The tokens of `text`; `None` when a string, a character or a comment has no end.
fn tokens(text: &str) -> Option<Vec<Token<'_>>> {
    let mut out: Vec<Token<'_>> = Vec::new();
    let mut spaced = false;
    let mut at = 0;
    while let Some(first) = text[at..].chars().next() {
        let rest = &text[at..];
        // U+200E and U+200F are blanks to Rust alone.
        if first.is_whitespace() || matches!(first, '\u{200E}' | '\u{200F}') {
            spaced = true;
            at += first.len_utf8();
            continue;
        }
        let (kind, len) = if rest.starts_with("//") {
            let len = rest.find('\n').unwrap_or(rest.len());
            let doc = rest.starts_with("//!") || rest.starts_with("///") && !rest.starts_with("////");
            (doc.then_some(Kind::Doc), len)
        } else if rest.starts_with("/*") {
            let doc = rest.starts_with("/*!") || rest.starts_with("/**") && !rest.starts_with("/***") && !rest.starts_with("/**/");
            (doc.then_some(Kind::Doc), block_comment(rest)?)
        } else if first == '"' {
            (Some(Kind::Literal), quoted(rest, '"')?)
        } else if first == '\'' {
            let mut chars = rest[1..].chars();
            let inner = chars.next()?;
            if inner == '\\' || chars.next() == Some('\'') {
                (Some(Kind::Literal), quoted(rest, '\'')?)
            } else {
                (Some(Kind::Lifetime), 1 + word(&rest[1..]))
            }
        } else if is_word(first) {
            prefixed(rest)?
        } else {
            (Some(Kind::Punct), first.len_utf8())
        };
        match kind {
            Some(kind) => {
                out.push(Token { kind, text: &rest[..len], spaced, shut: out.len() });
                spaced = false;
            }
            None => spaced = true,
        }
        at += len;
    }
    Some(out)
}

/// A name without the `r#` of a raw identifier: `r#line!()` is `line!()`.
fn unraw(name: &str) -> &str {
    name.strip_prefix("r#").unwrap_or(name)
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || !c.is_ascii()
}

fn word(text: &str) -> usize {
    text.find(|c: char| !is_word(c) || c.is_whitespace() || matches!(c, '\u{200E}' | '\u{200F}')).unwrap_or(text.len())
}

/// What starts with a letter or a digit: a word, a raw identifier, a number, or a string or character with a prefix.
fn prefixed(text: &str) -> Option<(Option<Kind>, usize)> {
    let len = word(text);
    let (name, rest) = text.split_at(len);
    let raw = matches!(name, "r" | "br" | "cr");
    if raw && rest.starts_with(['"', '#']) {
        let hashes = rest.len() - rest.trim_start_matches('#').len();
        if rest[hashes..].starts_with('"') {
            let shut = format!("\"{}", &rest[..hashes]);
            let end = rest[hashes + 1..].find(&shut)?;
            return Some((Some(Kind::Literal), len + hashes + 1 + end + shut.len()));
        }
        if name == "r" && hashes == 1 {
            return Some((Some(Kind::Word), len + 1 + word(&rest[1..])));
        }
    }
    if matches!(name, "b" | "c") && rest.starts_with('"') {
        return Some((Some(Kind::Literal), len + quoted(rest, '"')?));
    }
    if name == "b" && rest.starts_with('\'') {
        return Some((Some(Kind::Literal), len + quoted(rest, '\'')?));
    }
    let kind = if name.starts_with(|c: char| c.is_ascii_digit()) { Kind::Literal } else { Kind::Word };
    Some((Some(kind), len))
}

/// The length of the literal at the start of `text`, both quotes included.
fn quoted(text: &str, quote: char) -> Option<usize> {
    let mut chars = text.char_indices().skip(1);
    while let Some((at, c)) = chars.next() {
        if c == quote {
            return Some(at + 1);
        }
        if c == '\\' {
            chars.next();
        }
    }
    None
}

fn block_comment(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let (mut depth, mut at) = (0usize, 0);
    while at + 1 < bytes.len() {
        match &bytes[at..at + 2] {
            b"/*" => depth += 1,
            b"*/" => depth -= 1,
            _ => {
                at += 1;
                continue;
            }
        }
        at += 2;
        if depth == 0 {
            return Some(at);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn same(a: &str, b: &str) -> bool {
        let of = |text: &str| File::read(text).unwrap_or_else(|| panic!("no tokens: {text}")).interface();
        of(a) == of(b)
    }

    /// `text` with `1` where the `@` is, and with `2`.
    fn sees(text: &str) -> bool {
        assert!(text.contains('@'), "{text}");
        !same(&text.replace('@', "1"), &text.replace('@', "2"))
    }

    #[test]
    fn comments_blanks_and_plain_bodies_are_not_seen() {
        for text in [
            "fn f() {} // @",
            "fn f() {} /* @ /* nested */ */",
            "//// @\nfn f() {}",
            "fn f() { @; }",
            "pub fn f(a: &str) -> Vec<u8> { let b = [@; 3]; vec![1] }",
            "pub(crate) unsafe extern \"C\" fn f() -> ! { panic!(\"@\") }",
            "impl S { pub fn f(&self) { @; } }",
            "impl fmt::Display for S { fn fmt(&self, f: &mut F<'_>) -> R { write!(f, \"{}\", @) } }",
            "mod m { #[must_use] /// Docs.\n pub fn f() -> u8 { @ } }",
            "#[cfg(test)] mod tests { impl S { const N: u8 = @; } }",
            "fn f() { if a != (b) { @; } }",
            "fn f() where u8: Copy { @; }",
            "fn f<'a>() {} fn g() { @; }",
            "fn f() { #[allow(unused)] let x = '\"'; let y = b'\\''; r#\"\"@\"#; }",
        ] {
            assert!(!sees(text), "{text}");
        }
        assert!(same("fn f() {}\n", "fn f() {}\n\n// more\n"));
        assert!(same("fn f() {}\n#[cfg(test)]\nmod tests { fn t() {} }", "fn f() {}"));
    }

    #[test]
    fn what_a_dependent_can_read_is_seen() {
        for text in [
            "/// @\nfn f() {}",
            "//! @\nfn f() {}",
            "/** @ */ fn f() {}",
            "fn f(a: [u8; @]) {}",
            "pub const N: u8 = @;",
            "pub static N: u8 = { fn f() -> u8 { @ } f() };",
            "struct S([u8; @]);",
            "enum E { A = { @ } }",
            "const fn f() -> u8 { @ }",
            "pub async fn f() { @; }",
            "fn f() -> impl Sized { @ }",
            "fn f(a: impl Sized) { @; }",
            "fn f<T>(a: T) { @; }",
            "impl<T> S<T> { fn f() { @; } }",
            "trait T { fn f() { @; } }",
            "#[inline] fn f() { @; }",
            "#[tokio::main] fn f() { @; }",
            "#[cfg_attr(unix, inline)] fn f() { @; }",
            "#[other] mod m { fn f() { @; } }",
            "#[other] impl S { fn f() { @; } }",
            "macro_rules! m { () => { fn f() { @; } } }",
            "items! { fn f() { @; } }",
            "fn f() -> opaque!() { @ }",
            "fn f() { impl S { const N: u8 = @; } }",
            "fn f() { #[derive(Clone)] struct S([u8; @]); }",
            "fn f() { other!(@); }",
            "fn f() { mine::vec![@]; }",
            "fn f() { #[macro_export] macro_rules! m { () => { @ } } }",
            "fn f() -> S<{ @ }> {}",
            "fn f() -> S<u8, { @ }> {}",
            "impl S<{ @ }> { fn f() {} }",
            "#[cfg(not(test))] mod m { const N: u8 = @; }",
            "#[other] #[cfg(test)] mod m { const N: u8 = @; }",
        ] {
            assert!(sees(text), "{text}");
        }
        assert!(!same("m!(a - b);", "m!(a -b);"), "a macro can tell");
        assert!(!same("m!(/// a\nb);", "m!(/// a b\n);"));
        assert!(!same("#[cfg(unix)] fn f() {}", "#[cfg(windows)] fn f() {}"));
        assert!(!same("fn f() { a(); }", "fn f() { impl A for B {} }"), "a body that starts to matter");
    }

    #[test]
    fn some_files_make_the_whole_crate_matter() {
        let matters = |text: &str| File::read(text).expect(text).whole_crate_matters();
        for text in [
            "const L: u32 = line!();",
            "const L: u32 = std::column!();",
            "const L: &L = Location::caller();",
            "const S: &str = include_str!(\"lib.rs\");",
            "const S: &str = include_str!(concat!(\"a\", \".rs\"));",
            "const S: &str = include_str!(\"lib.r\\x73\");",
            "use std::include_str as text;",
            "use std::line as here; pub const L: u32 = here!();",
            "include!(\"items.in\");",
            "#[path = \"items.in\"] mod items;",
            "#[cfg_attr(unix, path = \"items.in\")] mod items;",
            "#[cfg(test)] mod tests {} const L: u32 = line!();",
            "#![feature(type_alias_impl_trait)]",
            "#![cfg_attr(nightly, feature(impl_trait_in_assoc_type))]",
            "#![r#feature(type_alias_impl_trait)]",
            "const L: u32 = r#line!();",
            "macro_rules! r#vec { () => {} }",
            "use other::my_vec as r#vec;",
            "macro_rules! vec { () => {} }",
            "use other::{a, format};",
            "use other::test;",
            "use other::my_vec as vec;",
            "use other::thread_local;",
            "use other::here as thread_local;",
            "use other::{a, here as compile_error};",
            "macro_rules! thread_local { () => {} }",
        ] {
            assert!(matters(text), "{text}");
        }
        for text in [
            "const S: &str = include_str!(\"page.html\");",
            "use std::vec::Vec; use std::{fmt, io::Write};",
            "let line = 1; let column = line; caller(line);",
            "#[cfg(feature = \"a\")] fn f() { vec![1]; }",
            "macro_rules! mine { () => {} }",
            "#[path = \"other/items.rs\"] mod items; fn f(path: &str) { let path = \"a\"; }",
            "#[cfg(test)] mod tests { use other::test; const L: u32 = line!(); }",
        ] {
            assert!(!matters(text), "{text}");
        }
    }

    #[cfg(feature = "clippy")]
    #[test]
    fn names_from_another_crate_may_be_any_macro() {
        let foreign = |text: &str| File::read(text).expect(text).takes_foreign_names();
        for text in [
            "use other::*;",
            "use ::other::prelude::*; mod other {}",
            "use {other::*, std::fmt};",
            "fn f() { use other::{a, b::*}; }",
            "#[macro_use] extern crate other;",
            "const L: u32 = here!();",
            "const L: u32 = other::vec![];",
            "const L: u32 = r#here!();",
            "impl S { const L: u32 = here!(); }",
            "impl<T> S<T> { fn f() {} const L: u32 = here!(); }",
            "other::items! { fn f() {} }",
            "const fn f() -> u32 { here!() }",
            "const unsafe extern \"C\" fn f() -> u32 { here!() }",
            "fn f(a: [u8; here!()]) {}",
            "fn f() { impl S { const L: u32 = here!(); } }",
            "macro_rules! mine { () => { $crate::other::here!() } }",
            "trait T { fn f(); } const L: u32 = here!();",
            "m!(fn f) ; const L: u32 = here!();",
            "#[cfg(test)] mod tests {} use other::*;",
        ] {
            assert!(foreign(text), "{text}");
        }
        for text in [
            "use std::io::prelude::*; use super::*; use crate::a::*; use self::b::*;",
            "mod more; pub use more::*; enum E { A } use E::*;",
            "fn f<'a>() -> impl Sized + use<'a> { a * b }",
            "extern crate alloc; extern \"C\" { fn f(); }",
            "fn f() { other::info!(\"a\"); } async fn g<T>() { here!() }",
            "impl<T> S<T> { fn f() { here!() } }",
            "const S: &str = concat!(\"a\", std::stringify!(b)); const B: &[u8] = include_bytes!(\"a.bin\");",
            "macro_rules! mine { ($a:expr) => { $a } } const N: u8 = mine!(1);",
            "std::thread_local! { static N: u8 = 1; }",
            "#[cfg(test)] mod tests { use other::prelude::*; const L: u32 = here!(); }",
        ] {
            assert!(!foreign(text), "{text}");
        }
    }

    #[cfg(feature = "clippy")]
    #[test]
    fn an_interfaces_bytes_differ_as_it_does() {
        let bytes = |text: &str| File::read(text).expect(text).interface().bytes();
        assert_eq!(bytes("fn f() { a(); }"), bytes("fn f() { b(); } // c"));
        for (a, b) in
            [("fn f() {}", "fn g() {}"), ("m!(a b);", "m!(ab);"), ("m!(a - b);", "m!(a -b);"), ("m!(\"a\" b);", "m!(\"a\\\" b\");")]
        {
            assert_ne!(bytes(a), bytes(b), "{a}");
        }
    }

    #[test]
    fn a_text_that_isnt_rust_has_no_tokens() {
        for text in ["fn f() {", "fn f() }", "fn f(]", "\"", "/* /* */", "'", "r#\"\"", "b\"", "'\\"] {
            assert!(File::read(text).is_none(), "{text}");
        }
        assert!(File::read("").is_some());
    }

    #[test]
    fn many_modules_in_each_other_take_no_more_stack() {
        let deep = |inner: &str| format!("{}{inner}{}", "mod a {\n".repeat(100_000), "\n}".repeat(100_000));
        assert!(same(&deep(""), &deep("// c\n")));
        assert!(!same(&deep("fn f() { 1; }"), &deep("fn f() { 2; }")), "kept whole, which is wider");
    }

    #[test]
    fn this_crates_own_files_have_tokens() {
        for text in [include_str!("platforms.rs"), include_str!("named.rs"), include_str!("reach.rs")] {
            let file = File::read(text).expect("tokens");
            let (kept, all) = (file.interface().0.len(), file.0.len());
            assert!(kept < all / 2, "most of it is bodies and tests: {kept} of {all}");
        }
    }
}
