//! Which crates of a workspace can behave differently on one target than on another, and why. No I/O: the caller
//! hands over `Cargo.lock`, the crates' manifests, the repository's paths and a way to read a file ([`Source::read`],
//! whose answer depends on the file's text alone, so a caller may keep it by blob id and read only what changed).
//!
//! A crate is in when, on the target `on` compared with `against`:
//!
//! - a Rust file of its own that isn't surely left out on `on` has an item, a file or a module under a `cfg` that can
//!   hold on `on` and not on `against` (`#[cfg]`, `#![cfg]`), or a `cfg!` or a `cfg_attr` (other than one that only
//!   sets lint levels) whose predicate can differ between them;
//! - its `Cargo.toml` has a target section that can apply on `on` and not on `against`, or names a triple other than
//!   `against`'s;
//! - its build script reads the target (`CARGO_CFG_TARGET_*`, `TARGET`);
//! - it carries Objective-C or Swift, or C or C++ that tests a platform macro (`__APPLE__`, `__linux__`, `_WIN32`, ...);
//! - or it builds on `on` and uses a crate that is in, as `Cargo.lock` records it (normal, build and dev dependencies).
//!
//! It is a token scan, not a Rust parser, and answers wider, never narrower, than one that compiles:
//!
//! - A file is left out only when the module tree from the crate's roots (`src/lib.rs`, `src/main.rs`, `src/bin/`,
//!   `tests/`, `examples/`, `benches/`, `build.rs`) reaches it only through a `mod` or a `#![cfg]` that is surely off
//!   on `on`. A file no `mod` names, or one a macro declares, is scanned.
//! - A gated `use` or `extern crate` doesn't count by itself; every other gated item does.
//! - A cfg a build script sets is unknown: the same choice on both targets. The build script that sets it reads the
//!   target, which puts its crate in.
//! - A cfg it can't read, or a file it can't read, puts the crate in.

use std::cell::LazyCell;
use std::collections::{BTreeMap, BTreeSet};

use crate::cfg::{self, Cfg, Target};
use crate::deps;
use crate::named::{Piece, Text};

/// A workspace crate: its package name, its directory relative to the repository's root (as
/// [`crate::reach::Package::dir`]), and its `Cargo.toml`.
#[derive(Clone, Copy, Debug)]
pub struct Crate<'a> {
    pub name: &'a str,
    pub dir: &'a str,
    pub manifest: &'a str,
}

/// The answer.
#[derive(Debug, PartialEq, Eq)]
pub enum Platforms {
    /// The crates that can behave differently, by name, each with its reasons (at least one).
    Crates(BTreeMap<String, Vec<String>>),
    /// `Cargo.lock` can't be read, so what uses what is unknown: every crate.
    Everything(String),
}

/// The macros C and C++ test for a platform.
const PLATFORM_MACROS: [&str; 6] = ["__APPLE__", "__MACH__", "TARGET_OS_", "__linux__", "_WIN32", "__ANDROID__"];

/// Which of `crates` can behave differently on `on` than on `against`. `paths` is every file of the repository, with
/// `/` between the parts; `source` gives [`Source::read`] of a file, `None` when it can't be read. It is asked for the
/// crates' Rust, C and C++ files only.
pub fn platforms(
    lock: &str,
    crates: &[Crate<'_>],
    paths: &[&str],
    source: &mut dyn FnMut(&str) -> Option<Source>,
    on: &Target<'_>,
    against: &Target<'_>,
) -> Platforms {
    match analyze(lock, crates, paths, source, on, against) {
        Ok((found, _)) => Platforms::Crates(found),
        Err(why) => Platforms::Everything(why),
    }
}

/// Of the crates [`platforms`] finds, the tests that can behave differently on `on`, as a [nextest filterset] term for
/// each crate: the tests in the modules whose files differ, by the module tree walked from each test target's root
/// (`#[path]` included), or the whole of a target whose root file differs. The whole crate (`package(=name)`) when what
/// differs is beyond its own Rust files (its manifest, its build script, C or Objective-C, a crate it uses), when its
/// manifest names its targets (`[lib]`, `[[bin]]`, `[[test]]`), or when a file that differs is reached from no
/// target's root. `Err` says why it can't tell, as [`Platforms::Everything`] does.
///
/// It selects by module, as simee's `ci-scope.py mac-filter` does: a test in a module that doesn't differ but calls
/// into one that does is left out. Within that choice it answers wider, never narrower.
///
/// [nextest filterset]: https://nexte.st/docs/filtersets/
pub fn tests(
    lock: &str,
    crates: &[Crate<'_>],
    paths: &[&str],
    source: &mut dyn FnMut(&str) -> Option<Source>,
    on: &Target<'_>,
    against: &Target<'_>,
) -> Result<BTreeMap<String, String>, String> {
    let (found, terms) = analyze(lock, crates, paths, source, on, against)?;
    Ok(found.keys().map(|name| (name.clone(), terms.get(name).cloned().flatten().unwrap_or_else(|| format!("package(={name})")))).collect())
}

/// A crate's filterset term ([`tests`]) when only its own Rust files differ and each is placed in a test target;
/// `None` for the whole crate.
type Differing = Option<String>;

/// The crates found, with their reasons, and what of each differs.
type Analysis = (BTreeMap<String, Vec<String>>, BTreeMap<String, Differing>);

fn analyze(
    lock: &str,
    crates: &[Crate<'_>],
    paths: &[&str],
    source: &mut dyn FnMut(&str) -> Option<Source>,
    on: &Target<'_>,
    against: &Target<'_>,
) -> Result<Analysis, String> {
    let Some(graph) = deps::graph(lock) else { return Err("Cargo.lock can't be read".to_owned()) };

    // Each path belongs to the crate whose directory is the deepest manifest directory that holds it.
    let manifest_dirs: BTreeSet<&str> =
        paths.iter().filter_map(|p| p.strip_suffix("Cargo.toml")).map(|d| d.trim_end_matches('/')).collect();
    let by_dir: BTreeMap<&str, usize> = crates.iter().enumerate().map(|(i, c)| (c.dir, i)).collect();
    let mut files: Vec<Vec<&str>> = vec![Vec::new(); crates.len()];
    for &path in paths {
        let mut dir = path;
        let owner = loop {
            dir = dir.rsplit_once('/').map_or("", |(d, _)| d);
            if manifest_dirs.contains(dir) || by_dir.contains_key(dir) {
                break by_dir.get(dir);
            }
            if dir.is_empty() {
                break None;
            }
        };
        if let Some(&i) = owner {
            files[i].push(path);
        }
    }

    let mut found: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut differing: BTreeMap<String, Differing> = BTreeMap::new();
    let mut builds = vec![true; crates.len()];
    for (i, krate) in crates.iter().enumerate() {
        let (reasons, built, term) = own_reasons(krate, &files[i], source, on, against);
        builds[i] = built;
        if !reasons.is_empty() {
            differing.insert(krate.name.to_owned(), term);
            found.insert(krate.name.to_owned(), reasons);
        }
    }

    // What uses what, among the crates, from the lockfile.
    let index: BTreeMap<&str, usize> = crates.iter().enumerate().map(|(i, c)| (c.name, i)).collect();
    let mut uses: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); crates.len()];
    for user in graph.iter().filter(|u| u.package.source.is_none()) {
        let Some(&from) = index.get(user.package.name.as_str()) else { continue };
        for dependency in &user.dependencies {
            for to in crate::reach::resolve(&graph, dependency) {
                if graph[to].package.source.is_none()
                    && let Some(&to) = index.get(graph[to].package.name.as_str())
                    && to != from
                {
                    uses[from].insert(to);
                }
            }
        }
    }
    loop {
        let mut grew = false;
        for (i, krate) in crates.iter().enumerate() {
            if !builds[i] || found.contains_key(krate.name) {
                continue;
            }
            let via: Vec<&str> = uses[i].iter().map(|&d| crates[d].name).filter(|name| found.contains_key(*name)).collect();
            if !via.is_empty() {
                found.insert(krate.name.to_owned(), vec![format!("uses {}", via.join(", "))]);
                differing.insert(krate.name.to_owned(), None);
                grew = true;
            }
        }
        if !grew {
            break;
        }
    }
    Ok((found, differing))
}

/// A target as nextest runs it.
#[derive(Clone)]
enum Binary {
    /// Its binary id.
    Tests(String),
    /// An example or a bench: no tests run.
    None,
}

/// Where a file is: its target and its module path from the target's root.
type Places = BTreeMap<String, Vec<(Binary, Vec<String>)>>;

/// The target whose root is `root` (relative to the crate), by Cargo's conventions; `None` for a root it can't name.
fn binary(name: &str, root: &str) -> Option<Binary> {
    let parts: Vec<&str> = root.split('/').collect();
    Some(match parts.as_slice() {
        ["src", "lib.rs"] => Binary::Tests(name.to_owned()),
        ["src", "main.rs"] => Binary::Tests(format!("{name}::bin/{name}")),
        ["src", "bin", file] => Binary::Tests(format!("{name}::bin/{}", file.strip_suffix(".rs")?)),
        ["src", "bin", dir, "main.rs"] => Binary::Tests(format!("{name}::bin/{dir}")),
        ["tests", file] => Binary::Tests(format!("{name}::{}", file.strip_suffix(".rs")?)),
        ["tests", dir, "main.rs"] => Binary::Tests(format!("{name}::{dir}")),
        ["examples" | "benches", ..] => Binary::None,
        _ => return None,
    })
}

/// The targets the manifest names by path, by their root (relative to the crate); `None` when it names one it can't
/// place (a `[[bin]]` or `[[test]]` with a path and no name).
fn named_targets(krate: &Crate<'_>) -> Option<BTreeMap<String, Binary>> {
    let mut out = BTreeMap::new();
    let mut section = "";
    let (mut name, mut path): (Option<String>, Option<String>) = (None, None);
    let mut end = |section: &str, name: &mut Option<String>, path: &mut Option<String>| -> Option<()> {
        if let Some(path) = path.take() {
            let binary = match section {
                "[lib]" => Binary::Tests(krate.name.to_owned()),
                "[[bin]]" => Binary::Tests(format!("{}::bin/{}", krate.name, name.as_ref()?)),
                "[[test]]" => Binary::Tests(format!("{}::{}", krate.name, name.as_ref()?)),
                _ => Binary::None,
            };
            out.insert(path, binary);
        }
        *name = None;
        Some(())
    };
    for line in krate.manifest.lines().map(str::trim) {
        if line.starts_with('[') {
            end(section, &mut name, &mut path)?;
            section = line;
            continue;
        }
        if !matches!(section, "[lib]" | "[[bin]]" | "[[test]]" | "[[example]]" | "[[bench]]") {
            continue;
        }
        let value = |key: &str| {
            let rest = line.strip_prefix(key)?.trim_start().strip_prefix('=')?.trim();
            Some(rest.strip_prefix('"')?.strip_suffix('"')?.to_owned())
        };
        if let Some(v) = value("name") {
            name = Some(v);
        } else if let Some(v) = value("path") {
            path = Some(v.trim_start_matches("./").to_owned());
        }
    }
    end(section, &mut name, &mut path)?;
    Some(out)
}

/// The filterset term for the tests of crate `name` that `differing` (files relative to the crate) can change, from the
/// module tree of each target compiled on `target`; `None` for the whole crate.
fn selection(
    krate: &Crate<'_>,
    scans: &BTreeMap<String, (String, Source)>,
    roots: &[(String, Kind)],
    differing: &BTreeSet<String>,
    target: &Target<'_>,
) -> Option<String> {
    let named = named_targets(krate)?;
    // Each file, with where it is: its target's binary id (`None`: no tests) and its module path there.
    let mut places: Places = BTreeMap::new();
    for (root, _) in roots.iter().filter(|(_, kind)| *kind == Kind::Code) {
        let id = match named.get(root.as_str()) {
            Some(id) => id.clone(),
            None => binary(krate.name, root)?,
        };
        let mut walked = BTreeSet::new();
        place(scans, root, true, Vec::new(), target, &mut walked, &mut |file, path| {
            places.entry(file.to_owned()).or_default().push((id.clone(), path.to_vec()));
        });
    }
    let mut whole: BTreeSet<String> = BTreeSet::new();
    let mut modules: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for file in differing {
        for (id, path) in places.get(file)? {
            let Binary::Tests(id) = id else { continue };
            if path.is_empty() {
                whole.insert(id.clone());
            } else {
                modules.entry(id.clone()).or_default().insert(path.join("::"));
            }
        }
    }
    let ids: BTreeSet<&String> = whole.iter().chain(modules.keys()).collect();
    let terms: Vec<String> = ids
        .into_iter()
        .map(|id| match modules.get(id).filter(|_| !whole.contains(id)) {
            Some(paths) => {
                format!("(binary_id(={id}) & test(/^(?:{})(?:::|$)/))", paths.iter().map(String::as_str).collect::<Vec<_>>().join("|"))
            }
            None => format!("binary_id(={id})"),
        })
        .collect();
    (!terms.is_empty()).then(|| terms.join(" | "))
}

/// Walks the module tree from `path` as [`visit`] does, through the modules compiled on `target` only, telling `found`
/// each file and its module path from the target's root.
fn place(
    scans: &BTreeMap<String, (String, Source)>,
    path: &str,
    owns_dir: bool,
    module: Vec<String>,
    target: &Target<'_>,
    walked: &mut BTreeSet<String>,
    found: &mut dyn FnMut(&str, &[String]),
) {
    let Some((_, scan)) = scans.get(path) else { return };
    if scan.file_cfgs.iter().any(|c| c.as_ref().is_some_and(|c| c.off(target))) || !walked.insert(path.to_owned()) {
        return;
    }
    found(path, &module);
    let here = path.rsplit_once('/').map_or("", |(d, _)| d);
    let join = |dir: &str, rest: &str| if dir.is_empty() { rest.to_owned() } else { format!("{dir}/{rest}") };
    let own = if owns_dir { here.to_owned() } else { join(here, path.rsplit_once('/').map_or(path, |(_, f)| f).trim_end_matches(".rs")) };
    for child in &scan.mods {
        if child.cfgs.iter().any(|c| c.as_ref().is_some_and(|c| c.off(target))) {
            continue;
        }
        let candidates = match &child.path {
            Some(p) => vec![normalize(&join(here, p))],
            None => vec![join(&own, &format!("{}.rs", child.name)), join(&own, &format!("{}/mod.rs", child.name))],
        };
        if let Some(file) = candidates.into_iter().find(|c| scans.contains_key(c)) {
            let owns = file.ends_with("/mod.rs") || file == "mod.rs";
            let mut inner = module.clone();
            inner.push(child.name.clone());
            place(scans, &file, owns, inner, target, walked, found);
        }
    }
}

/// The reasons of a crate's own, and whether it builds on `on` at all.
fn own_reasons(
    krate: &Crate<'_>,
    files: &[&str],
    source: &mut dyn FnMut(&str) -> Option<Source>,
    on: &Target<'_>,
    against: &Target<'_>,
) -> (Vec<String>, bool, Differing) {
    let mut reasons = manifest_reasons(krate, on, against);
    // Reasons beyond the crate's own Rust files make its whole crate differ.
    let mut beyond = !reasons.is_empty();
    let mut rust: BTreeSet<String> = BTreeSet::new();
    let rel = |path: &str| -> String { if krate.dir.is_empty() { path.to_owned() } else { path[krate.dir.len() + 1..].to_owned() } };

    let mut scans: BTreeMap<String, (String, Source)> = BTreeMap::new();
    for &path in files {
        let ext = path.rsplit_once('.').map_or("", |(_, e)| e);
        match ext {
            "rs" | "c" | "h" | "cc" | "cpp" | "hpp" => match source(path) {
                Some(found) if ext != "rs" => {
                    if found.platform_macro {
                        reasons.push(format!("{path} tests a platform macro"));
                        beyond = true;
                    }
                }
                Some(found) => {
                    scans.insert(rel(path), (path.to_owned(), found));
                }
                None => {
                    reasons.push(format!("{path} can't be read"));
                    beyond = true;
                }
            },
            "m" | "mm" | "swift" => {
                reasons.push(format!("{path} is Objective-C or Swift"));
                beyond = true;
            }
            _ => {}
        }
    }

    let roots = roots(krate, &scans);
    let mut seen: BTreeMap<String, bool> = BTreeMap::new();
    let mut builds = roots.iter().all(|(_, kind)| *kind == Kind::Build);
    for (root, kind) in &roots {
        let root_on = visit(&scans, root, true, true, on, &mut seen);
        if *kind != Kind::Build && root_on {
            builds = true;
        }
    }
    for (relative, (path, scan)) in &scans {
        if seen.get(relative) == Some(&false) {
            continue;
        }
        let build = roots.iter().any(|(root, kind)| root == relative && *kind == Kind::Build);
        if let Some(reason) = scan.reason(on, against) {
            reasons.push(format!("{path}{reason}"));
            if build {
                beyond = true;
            } else {
                rust.insert(relative.clone());
            }
        }
        if build && scan.reads_target {
            reasons.push(format!("{path} is a build script that reads the target"));
            beyond = true;
        }
    }
    if !builds {
        reasons.clear();
    }
    let term = if beyond { None } else { selection(krate, &scans, &roots, &rust, on) };
    (reasons, builds, term)
}

/// The target sections of a manifest that can apply on `on` and not on `against`.
fn manifest_reasons(krate: &Crate<'_>, on: &Target<'_>, against: &Target<'_>) -> Vec<String> {
    let mut reasons = Vec::new();
    let manifest = if krate.dir.is_empty() { "Cargo.toml".to_owned() } else { format!("{}/Cargo.toml", krate.dir) };
    for line in krate.manifest.lines() {
        let Some(rest) = line.trim().strip_prefix("[target.") else { continue };
        let key = match rest.as_bytes().first() {
            Some(&quote @ (b'\'' | b'"')) => rest[1..].split(char::from(quote)).next(),
            _ => rest.split(['.', ']']).next(),
        };
        let counts = match key {
            Some(key) => match key.trim().strip_prefix("cfg(").and_then(|k| k.strip_suffix(')')) {
                Some(predicate) => cfg::parse(predicate).is_none_or(|c| c.only_on(on, against)),
                None => key.trim() != against.triple,
            },
            None => true,
        };
        if counts {
            reasons.push(format!("{manifest} [target.{}", rest.trim_end()));
        }
    }
    reasons
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Code,
    Build,
}

/// The crate's roots, relative to its directory: the ones cargo finds by convention and the `path`s its manifest names.
fn roots(krate: &Crate<'_>, scans: &BTreeMap<String, (String, Source)>) -> Vec<(String, Kind)> {
    let mut out = Vec::new();
    for path in scans.keys() {
        let kind = match path.split('/').collect::<Vec<_>>().as_slice() {
            ["build.rs"] => Kind::Build,
            ["src", "lib.rs" | "main.rs"] | ["src", "bin", _, "main.rs"] | ["tests" | "examples" | "benches", _, "main.rs"] => Kind::Code,
            ["src", "bin", file] | ["tests" | "examples" | "benches", file] if file.rsplit_once('.').is_some_and(|(_, e)| e == "rs") => {
                Kind::Code
            }
            _ => continue,
        };
        out.push((path.clone(), kind));
    }
    let mut section = "";
    for line in krate.manifest.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            section = line;
            continue;
        }
        let named = |key: &str| line.strip_prefix(key).map(str::trim_start).and_then(|r| r.strip_prefix('=')).map(str::trim);
        let value = if section == "[package]" { named("build").map(|v| (v, Kind::Build)) } else { named("path").map(|v| (v, Kind::Code)) };
        if let Some((value, kind)) = value
            && let Some(path) = value.strip_prefix('"').and_then(|v| v.strip_suffix('"'))
        {
            let path = path.trim_start_matches("./").to_owned();
            if scans.contains_key(&path) && !out.iter().any(|(p, _)| *p == path) {
                out.push((path, kind));
            }
        }
    }
    out
}

/// Walks the module tree from `path`, recording in `seen` whether each file is compiled on `target` (once compiled
/// through any way to it, it stays compiled). Returns whether `path` itself is.
fn visit(
    scans: &BTreeMap<String, (String, Source)>,
    path: &str,
    mut on: bool,
    owns_dir: bool,
    target: &Target<'_>,
    seen: &mut BTreeMap<String, bool>,
) -> bool {
    let Some((_, scan)) = scans.get(path) else { return on };
    if on && scan.file_cfgs.iter().any(|c| c.as_ref().is_some_and(|c| c.off(target))) {
        on = false;
    }
    match seen.get(path) {
        Some(true) => return true,
        Some(false) if !on => return false,
        _ => {}
    }
    seen.insert(path.to_owned(), on);
    let here = path.rsplit_once('/').map_or("", |(d, _)| d);
    let join = |dir: &str, rest: &str| if dir.is_empty() { rest.to_owned() } else { format!("{dir}/{rest}") };
    let own = if owns_dir { here.to_owned() } else { join(here, path.rsplit_once('/').map_or(path, |(_, f)| f).trim_end_matches(".rs")) };
    for module in &scan.mods {
        let child_on = on && !module.cfgs.iter().any(|c| c.as_ref().is_some_and(|c| c.off(target)));
        let candidates = match &module.path {
            Some(p) => vec![normalize(&join(here, p))],
            None => vec![join(&own, &format!("{}.rs", module.name)), join(&own, &format!("{}/mod.rs", module.name))],
        };
        if let Some(child) = candidates.into_iter().find(|c| scans.contains_key(c)) {
            let owns = child.ends_with("/mod.rs") || child == "mod.rs";
            visit(scans, &child, child_on, owns, target, seen);
        }
    }
    on
}

/// `a/./b/../c` as `a/c`.
fn normalize(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            _ => parts.push(part),
        }
    }
    parts.join("/")
}

/// A `mod name;` declaration, with its cfgs (`None`: one that can't be read) and its `#[path]`.
#[derive(Clone, Debug, Default)]
struct Mod {
    name: String,
    cfgs: Vec<Option<Cfg>>,
    path: Option<String>,
}

/// A cfg in a file: where, how it gates, and the predicate (`None`: one that can't be read).
#[derive(Clone, Debug)]
struct Use {
    line: usize,
    /// An item, a module or the file is left out where it doesn't hold (`#[cfg]`, `#![cfg]`); otherwise it picks a
    /// value (`cfg!`, `cfg_attr`).
    gates: bool,
    cfg: Option<Cfg>,
    text: String,
}

/// What one file says that matters here ([`Source::read`]).
#[derive(Clone, Debug, Default)]
pub struct Source {
    /// The file's own `#![cfg]`s.
    file_cfgs: Vec<Option<Cfg>>,
    mods: Vec<Mod>,
    uses: Vec<Use>,
    /// Whether it names `CARGO_CFG_TARGET_*` or `TARGET`, as a build script reads the target.
    reads_target: bool,
    /// C or C++ that tests one of [`PLATFORM_MACROS`].
    platform_macro: bool,
}

impl Source {
    /// Why the file can behave differently on `on`, as `:<line> ...`, or `None`.
    fn reason(&self, on: &Target<'_>, against: &Target<'_>) -> Option<String> {
        for u in &self.uses {
            let counts = match &u.cfg {
                None => return Some(format!(":{} has a cfg it can't read: {}", u.line, u.text)),
                Some(c) if u.gates => c.only_on(on, against),
                Some(c) => c.differs(on, against),
            };
            if counts {
                return Some(format!(":{} {}", u.line, u.text));
            }
        }
        for module in &self.mods {
            if module.cfgs.iter().any(|c| c.as_ref().is_none_or(|c| c.only_on(on, against))) {
                return Some(format!(": mod {} is only on {}", module.name, on.triple));
            }
        }
        None
    }
}

/// What a cfg must name for a target to fix it: [`Target`] fixes only these keys and names.
const FIXED: [&str; 3] = ["target_", "unix", "windows"];

impl Source {
    /// What the file at `path` says: a Rust file's cfgs and modules, whether C or C++ tests a platform macro. Its
    /// answer depends on the text alone, so a caller may keep it by the file's blob id.
    pub fn read(path: &str, text: &str) -> Source {
        if path.rsplit_once('.').is_some_and(|(_, e)| e == "rs") {
            let mut found = scan(text);
            found.reads_target = text.contains("TARGET") && (text.contains("CARGO_CFG_TARGET_") || text.contains("\"TARGET\""));
            found
        } else {
            Source { platform_macro: PLATFORM_MACROS.iter().any(|m| text.contains(m)), ..Source::default() }
        }
    }
}

/// Whether the Rust file `text` can name a file that is gone, `file` (its name, such as `x.rs`), whose module is
/// `module` (`x`, or the directory's name for a `mod.rs`): a `mod module;` under any cfg or in any inline module, a
/// `mod` whose name a macro gives (`mod $name;`), or a string that ends in `file` (`#[path]`, `include!`). Wider, never
/// narrower, than rustc: it doesn't place the file in the module tree.
#[deprecated(since = "0.3.8", note = "use `Names::of`, then `Names::mod_of` and `Names::path`, which see more ways to name a file")]
pub fn may_name(text: &str, module: &str, file: &str) -> bool {
    let names = Names::of(text);
    names.mod_of(module)
        || names.strings.iter().any(|(s, _)| s == file || s.ends_with(&format!("/{file}")) || s.ends_with(&format!("\\{file}")))
}

/// What in a string makes it code that can name a file.
const WRITTEN: [&str; 5] = ["mod ", "#[path", "include!", "include_str!", "include_bytes!"];

/// What one Rust file can name, from one read of it, so a file is read once however many files are gone. Wider, never
/// narrower, than rustc: it doesn't place a file in the module tree.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Names {
    /// The modules a `mod name;` declares, under any cfg or in any inline module. A `$` for a `mod $name;` in a macro, which can
    /// declare any.
    mods: BTreeSet<String>,
    /// Its string literals, and once more the path of each `include!`, `include_str!` and `include_bytes!`, with `true`.
    strings: Vec<(String, bool)>,
    /// The end of each path of an include that can't be read (a macro's `$name`, another macro's `at!()`, a variable of the
    /// environment): the last piece, when that is a string, or `None` when it isn't and the path can be any file.
    built: Vec<Option<String>>,
    /// The strings of a `path = "..."` in an attribute (`#[path]`, or in a `cfg_attr`): on an inline module, a directory
    /// whose files its `mod`s declare.
    dirs: Vec<String>,
    /// A string holds one of [`WRITTEN`]: code that a build script writes out and an `include!` reads, which can name a
    /// file of its crate.
    writes_code: bool,
    /// Any string can be a path that is read: an include is among a macro's tokens, which can call it with any of them,
    /// or this is a build script ([`Names::reading`]).
    reads: bool,
    /// A macro is handed the name of an include, which it can call with a string in its own body ([`Names::hands`]).
    hands: bool,
    /// Its character literals.
    chars: BTreeSet<String>,
    /// The strings in the bodies of its `macro_rules!`.
    bodies: Vec<String>,
    /// The names a private `use` here gives an include. The other files of its crate can call it by them too.
    aliases: BTreeSet<String>,
    /// The paths a manifest names, from the top: where its directory makes them lead.
    files: Vec<String>,
}

impl Names {
    pub fn of(text: &str) -> Names {
        Names::of_crate(text, &BTreeSet::new())
    }

    /// As [`Names::of`], in a crate where other files give an include the names `aliases` ([`Names::aliases`]).
    pub fn of_crate(text: &str, aliases: &BTreeSet<String>) -> Names {
        let text = Text::read(text);
        let (code, quotes) = (&text.code[..], &text.quotes[..]);
        let mut names = Names { chars: text.chars(), ..Names::default() };
        for (_, name, next) in mods(code) {
            if name.is_empty() && next == Some(b'$') {
                names.mods.insert("$".to_owned());
            } else if !name.is_empty() && next == Some(b';') {
                names.mods.insert(name.to_owned());
            }
        }
        let tokens = macro_tokens(code);
        let macros = names.includes(code, &tokens, aliases);
        // Each call: its name and its `!`.
        let bangs = |name: &str| {
            let call = |at: usize| (at, skip_space(code, at + name.len()));
            words(code, name).into_iter().map(call).filter(|&(_, bang)| code.get(bang) == Some(&b'!')).collect::<Vec<_>>()
        };
        // The path of each include, and each `concat!` that can be one: from where to where.
        let mut paths = Vec::new();
        for (_, bang) in macros.iter().flat_map(|name| bangs(name)) {
            let open = skip_space(code, bang + 1);
            paths.extend(text.shut(open).map(|end| (open + 1, end - 1)));
        }
        if names.reads {
            paths.extend(bangs("concat").into_iter().filter_map(|(at, bang)| Some((at, text.shut(skip_space(code, bang + 1))?))));
            if code.contains(&b'$') {
                names.built.push(None);
            }
        }
        for (from, to) in paths.into_iter().filter(|&(from, to)| from < to && skip_space(code, from) < to) {
            let mut pieces = &text.pieces(from, to, 0)[..];
            if let [Piece::Out, rest @ ..] = pieces {
                // What a build wrote. A script can copy a file there under its own name, so one of that name counts.
                if rest.is_empty() {
                    continue;
                }
            } else if let [Piece::Package, rest @ ..] = pieces {
                pieces = rest;
            }
            match Piece::text(pieces) {
                Some(path) => names.strings.push((path, true)),
                None => names.built.push(Piece::end(pieces)),
            }
        }
        let attributes: BTreeSet<usize> = path_values(code).into_iter().collect();
        for &quote in quotes {
            let string = text.string(quote);
            names.writes_code |= WRITTEN.iter().any(|w| string.contains(w));
            if attributes.contains(&quote.0) {
                names.dirs.push(string.clone());
            }
            if tokens.around(quote.0).any(|t| t.rules) {
                names.bodies.push(string.clone());
            }
            names.strings.push((string, false));
        }
        names
    }

    /// The strings of a `Cargo.toml` in `dir` that are a path cargo reads, from `dir`: a target's `path`, and `build`.
    /// Of any table: a dependency's `path` is a directory, and leads to no file.
    pub fn of_manifest(text: &str, dir: &str) -> Names {
        let mut names = Names::default();
        for line in text.lines() {
            let mut rest = line;
            // The string before this one: a key can be quoted.
            let mut last = "";
            while let Some(open) = rest.find(['"', '\'']) {
                let quote = rest.as_bytes()[open];
                let tail = &rest[open + 1..];
                let mut end = None;
                let mut escaped = false;
                for (i, b) in tail.bytes().enumerate() {
                    if escaped {
                        escaped = false;
                    } else if b == b'\\' && quote == b'"' {
                        escaped = true;
                    } else if b == quote {
                        end = Some(i);
                        break;
                    }
                }
                let Some(end) = end else { break };
                let key = rest[..open].trim_end().strip_suffix('=').map(str::trim_end);
                let key = key.map(|k| if k.is_empty() { last } else { k });
                if key.is_some_and(|k| k.ends_with("path") || k.ends_with("build")) {
                    let path = tail[..end].replace("\\\\", "/").replace('\\', "/");
                    names.files.push(normalize(&if path.starts_with('/') { path } else { format!("{dir}/{path}") }));
                }
                last = &tail[..end];
                rest = &tail[end + 1..];
            }
        }
        names
    }

    /// This file as one that reads files at a path a string gives: a build script.
    #[must_use]
    pub fn reading(mut self) -> Names {
        self.reads = true;
        self
    }

    /// Whether a macro is handed the name of an include here, without a path in brackets after it. The macro can be in any
    /// file, and have the path in its body: [`Names::path_in_a_macro`].
    pub fn hands(&self) -> bool {
        self.hands
    }

    /// Whether a string in the body of a `macro_rules!` here can lead to `path`, as [`Names::path`] has it for one that is read.
    pub fn path_in_a_macro(&self, path: &str) -> bool {
        let parts: Vec<&str> = path.split('/').collect();
        self.bodies.iter().any(|s| leads(s, &parts))
    }

    /// Whether a build script, given as its files, can put the name of the file `name` together from its strings and character
    /// literals, one after the other: the text of a `format!` with others, or with numbers, for the variables
    /// (`format!("{table}.csv")`), a `concat!` or a `+`, or a stem and an extension (`join("table").with_extension("csv")`),
    /// also of a string with another extension.
    pub fn put_together(script: &[&Names], name: &str) -> bool {
        let strings = script.iter().flat_map(|n| &n.strings).map(|(s, _)| last(s));
        put_together(strings.chain(script.iter().flat_map(|n| &n.chars).map(String::as_str)), name)
    }

    /// The names a private `use` in this file gives an include.
    pub fn aliases(&self) -> &BTreeSet<String> {
        &self.aliases
    }

    /// The names an include is called by in `code`: its own, those of `aliases`, and those a `use` gives it here. One
    /// exported under another name can be called from any file with any path. One among a macro's tokens can be called
    /// with any string here, whatever is next to it: how the macro takes its tokens apart isn't read. Not so a whole call
    /// written in the body of a `macro_rules!` ([`written_call`]) or in the brackets of a macro of [`WHOLE`].
    fn includes(&mut self, code: &[u8], tokens: &MacroTokens, aliases: &BTreeSet<String>) -> Vec<String> {
        let whole = LazyCell::new(|| whole_macros(code));
        mentions(code, aliases, |m| {
            let as_outside = |t: &Tokens| {
                if t.rules {
                    written_call(code, t.open, m.at, m.len)
                } else {
                    takes_whole(code, t.open, &whole) && whole_call(code, m.at, m.len)
                }
            };
            let inside = tokens.around(m.at).any(|t| !as_outside(t));
            self.reads |= inside;
            self.hands |= inside && m.call.is_none();
            let Some(Imported { public, alias }) = m.imported else { return false };
            let any = match alias {
                Some(alias) => public || alias.is_empty(),
                None => public && m.renamed,
            };
            if any {
                self.built.push(None);
            } else if let Some(alias) = alias {
                self.aliases.insert(alias.to_owned());
            }
            // Under an exported name any path counts already.
            !public
        })
    }

    /// Whether a `mod` here can declare `module`.
    pub fn mod_of(&self, module: &str) -> bool {
        self.mods.contains("$") || self.mods.contains(module)
    }

    /// Whether a path here can lead to `path`, a file that is gone, `/` between its parts and from any directory above
    /// it: a string whose parts end `path`'s (with a `..` past its start, one with `path`'s file name; what follows a
    /// `=`, as in `rerun-if-changed=`, counts too, and in a build script what follows the last `{...}`), the path of an
    /// include only when `path` isn't a Rust file and this doesn't read others, a path an include builds that can end in its
    /// name, or for a Rust file a `#[path]` that names a directory above it.
    pub fn path(&self, path: &str) -> bool {
        let name = path.rsplit('/').next().unwrap_or(path);
        let rust = name.rsplit_once('.').is_some_and(|(_, e)| e == "rs");
        let parts: Vec<&str> = path.split('/').collect();
        let ends = |s: &str| leads(s, &parts);
        let above = |s: &str| {
            let wrote = wrote(s);
            let dirs = &parts[..parts.len().saturating_sub(1)];
            match wrote.last() {
                None => true,
                Some(last) if wrote.contains(&"..") => dirs.contains(last),
                Some(_) => (1..=dirs.len()).any(|k| dirs[..k].ends_with(&wrote)),
            }
        };
        let after_eq = |s: &str| s.rsplit_once('=').is_some_and(|(_, v)| ends(v));
        // The text of a `format!`, whose last variable can be any directory or a part of its name: `{dir}/a.txt`, `v{n}-x/a.txt`.
        let after_variable = |s: &str| {
            let after = s.rsplit_once('}').filter(|_| self.reads).map(|(_, after)| after);
            after.is_some_and(|after| ends(after) || (after.contains('/') && path.ends_with(after)))
        };
        let strings = self.strings.iter().filter(|(_, included)| rust || self.reads || *included);
        strings.map(|(s, _)| s.as_str()).any(|s| ends(s) || after_eq(s) || after_variable(s))
            || (rust && self.dirs.iter().any(|d| above(d)))
            || (!self.files.is_empty() && self.files.contains(&normalize(path)))
            || self.built.iter().any(|end| match end.as_deref() {
                None => true,
                Some(end) => match end.rsplit(['/', '\\']).next() {
                    Some(last) if last.len() < end.len() => last.is_empty() || last == name,
                    _ => name.ends_with(end),
                },
            })
    }

    /// Whether this, as a build script, can write code that names a file of its crate.
    pub fn writes_code(&self) -> bool {
        self.writes_code
    }
}

/// Reads one Rust file: its comments blanked, strings kept, and its attributes, `cfg!`s and `mod` declarations found
/// outside strings. A file with no `cfg` that names one of [`FIXED`] has no cfg a target fixes, so only its `mod`
/// declarations matter: they are read line by line.
fn scan(text: &str) -> Source {
    if !fixed_cfgs(text) {
        return Source { mods: mod_lines(text), ..Source::default() };
    }
    let (clean, code) = lex(text.as_bytes());
    let mut scan = Source::default();
    // Each search below finds its offsets in order, so the line count moves forward from the last one.
    let mut counted = (0, 1);
    let mut line = |at: usize| {
        if at < counted.0 {
            counted = (0, 1);
        }
        counted = (at, clean[counted.0..at].iter().fold(counted.1, |n, &b| n + usize::from(b == b'\n')));
        counted.1
    };
    let slice = |from: usize, to: usize| String::from_utf8_lossy(&clean[from..to]);

    // The file's own inner attributes: those before its first item.
    let mut file_attrs = BTreeSet::new();
    let mut at = skip_space(&code, 0);
    while code[at..].starts_with(b"#![") {
        file_attrs.insert(at);
        at = skip_space(&code, close(&code, at + 2, b'[', b']'));
    }

    // Attributes: on what (a `mod`, an import, anything else) and which cfg.
    let mut mod_attrs: BTreeMap<usize, Vec<String>> = BTreeMap::new();
    let mut i = 0;
    while let Some(found) = find(&code, i, b"#") {
        i = found + 1;
        let inner = code.get(found + 1) == Some(&b'!');
        let open = found + 1 + usize::from(inner);
        if code.get(open) != Some(&b'[') {
            continue;
        }
        let end = close(&code, open, b'[', b']');
        let content = slice(open + 1, end.saturating_sub(1));
        let content = content.trim();
        let head = ident(content.as_bytes(), 0);
        let args = content[head.len()..].trim_start();
        let (is_cfg, is_cfg_attr) = (head == "cfg" && args.starts_with('('), head == "cfg_attr" && args.starts_with('('));
        let predicate = || args.strip_prefix('(').and_then(|a| a.strip_suffix(')')).unwrap_or("");
        if !inner {
            // The item the attribute run applies to.
            let mut item = skip_space(&code, end);
            while code[item..].starts_with(b"#[") {
                item = skip_space(&code, close(&code, item + 1, b'[', b']'));
            }
            let after_vis = skip_visibility(&code, item);
            if ident(&code, after_vis) == "mod" {
                mod_attrs.entry(after_vis).or_default().push(content.to_owned());
                if is_cfg {
                    continue;
                }
            }
            if is_cfg && (ident(&code, after_vis) == "use" || ident(&code, after_vis) == "extern") {
                continue;
            }
        }
        if is_cfg {
            let parsed = cfg::parse(predicate());
            if inner && file_attrs.contains(&found) {
                scan.file_cfgs.push(parsed.clone());
            }
            scan.uses.push(Use { line: line(found), gates: true, cfg: parsed, text: content.to_owned() });
        } else if is_cfg_attr {
            let parts = split_top(predicate());
            let lints =
                parts.iter().skip(1).all(|p| ["allow", "expect", "warn", "deny", "forbid"].contains(&ident(p.trim().as_bytes(), 0)));
            if !lints {
                let parsed = parts.first().and_then(|p| cfg::parse(p));
                scan.uses.push(Use { line: line(found), gates: false, cfg: parsed, text: content.to_owned() });
            }
        }
        i = end;
    }

    // `cfg!(...)`.
    let mut i = 0;
    while let Some(found) = find(&code, i, b"cfg!") {
        i = found + 4;
        if found > 0 && is_ident(code[found - 1]) {
            continue;
        }
        let open = skip_space(&code, found + 4);
        if code.get(open) != Some(&b'(') {
            continue;
        }
        let end = close(&code, open, b'(', b')');
        let predicate = slice(open + 1, end.saturating_sub(1));
        scan.uses.push(Use { line: line(found), gates: false, cfg: cfg::parse(&predicate), text: format!("cfg!({})", predicate.trim()) });
    }
    scan.uses.sort_by_key(|u| u.line);

    scan.mods = mod_decls(&code, &mod_attrs);
    scan
}

/// The `mod name;` declarations in code whose comments and strings are blank, with the attributes `attrs` has for
/// each by the offset of its `mod`.
fn mod_decls(code: &[u8], attrs: &BTreeMap<usize, Vec<String>>) -> Vec<Mod> {
    let mut mods = Vec::new();
    for (found, name, _) in self::mods(code).into_iter().filter(|(_, name, next)| !name.is_empty() && *next == Some(b';')) {
        let mut module = Mod { name: name.to_owned(), ..Mod::default() };
        for attr in attrs.get(&found).into_iter().flatten() {
            let head = ident(attr.as_bytes(), 0);
            let rest = attr[head.len()..].trim_start();
            if head == "cfg" && rest.starts_with('(') {
                module.cfgs.push(cfg::parse(rest.strip_prefix('(').and_then(|a| a.strip_suffix(')')).unwrap_or("")));
            } else if head == "path"
                && let Some(value) = rest.strip_prefix('=').map(str::trim)
            {
                module.path = value.strip_prefix('"').and_then(|v| v.strip_suffix('"')).map(str::to_owned);
            }
        }
        mods.push(module);
    }
    mods
}

/// Whether some `cfg(...)`, `cfg!(...)` or `cfg_attr(...)` in `text` names one of [`FIXED`], comments and strings
/// included. Searching each word through the whole file took most of the time on a large workspace; a cfg's arguments
/// are short.
fn fixed_cfgs(text: &str) -> bool {
    for (at, _) in text.match_indices("cfg") {
        let rest = text[at + 3..].trim_start_matches(|c: char| c.is_ascii_alphanumeric() || c == '_' || c == '!' || c.is_whitespace());
        if !rest.starts_with('(') {
            continue;
        }
        let mut depth = 0usize;
        let end = rest.bytes().take(4096).position(|b| {
            match b {
                b'(' => depth += 1,
                b')' => depth -= 1,
                _ => {}
            }
            depth == 0
        });
        let Some(end) = end else { return true };
        if FIXED.iter().any(|w| rest[..end].contains(w)) {
            return true;
        }
    }
    false
}

/// The `mod name;` declarations of a file that starts a line, each with a `#[path]` on the lines just before it.
fn mod_lines(text: &str) -> Vec<Mod> {
    let mut mods = Vec::new();
    for (at, _) in text.match_indices("mod ") {
        let start = text[..at].rfind('\n').map_or(0, |n| n + 1);
        let before = text[start..at].trim();
        if !(before.is_empty() || before == "pub" || (before.starts_with("pub(") && before.ends_with(')'))) {
            continue;
        }
        let rest = text[at + 4..].trim_start();
        let (name, len) = mod_name(rest.as_bytes(), 0);
        if name.is_empty() || !rest[len..].trim_start().starts_with(';') {
            continue;
        }
        let mut path = None;
        for above in text[..start].lines().rev().map(str::trim) {
            if !above.starts_with("#[") {
                break;
            }
            if let Some(rest) = above.strip_prefix("#[path") {
                path = rest.split('"').nth(1).map(str::to_owned);
            }
        }
        mods.push(Mod { name: name.to_owned(), cfgs: Vec::new(), path });
    }
    mods
}

/// Whether `b` is part of an identifier. One can have letters that aren't ASCII, whose every byte is 0x80 or more.
fn is_ident(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80
}

/// Rust's blanks that [`skip_space`] doesn't take for one, and that [`is_ident`] would take for a letter, as spaces: a
/// vertical tab, U+0085, U+200E, U+200F, U+2028 and U+2029.
pub(crate) fn blank_spaces(code: &mut [u8]) {
    for i in 0..code.len() {
        let len = match code[i..] {
            [0x0B, ..] => 1,
            [0xC2, 0x85, ..] => 2,
            [0xE2, 0x80, 0x8E | 0x8F | 0xA8 | 0xA9, ..] => 3,
            _ => continue,
        };
        code[i..i + len].fill(b' ');
    }
}

/// A module's name at `at`, a raw identifier (`r#type`) without its prefix, and how many bytes it takes.
pub(crate) fn mod_name(bytes: &[u8], at: usize) -> (&str, usize) {
    let name = ident(bytes, at);
    if name == "r" && bytes.get(at + 1) == Some(&b'#') {
        let raw = ident(bytes, at + 2);
        if !raw.is_empty() {
            return (raw, raw.len() + 2);
        }
    }
    (name, name.len())
}

/// The identifier at `at`, or `""`.
pub(crate) fn ident(bytes: &[u8], at: usize) -> &str {
    let end = bytes[at.min(bytes.len())..].iter().position(|&b| !is_ident(b)).map_or(bytes.len(), |n| at + n);
    std::str::from_utf8(&bytes[at.min(end)..end]).unwrap_or("")
}

pub(crate) fn skip_space(bytes: &[u8], mut at: usize) -> usize {
    while bytes.get(at).is_some_and(u8::is_ascii_whitespace) {
        at += 1;
    }
    at
}

/// Past `pub`, `pub(crate)` and the like.
fn skip_visibility(bytes: &[u8], at: usize) -> usize {
    if ident(bytes, at) != "pub" {
        return at;
    }
    let after = skip_space(bytes, at + 3);
    if bytes.get(after) == Some(&b'(') { skip_space(bytes, close(bytes, after, b'(', b')')) } else { after }
}

/// The parts of a path as written, without the `..`s it starts with and without `.`s.
fn wrote(path: &str) -> Vec<&str> {
    let mut wrote: Vec<&str> = path.split(['/', '\\']).filter(|p| !p.is_empty() && *p != ".").collect();
    let up = wrote.iter().take_while(|p| **p == "..").count();
    wrote.drain(..up);
    wrote
}

/// Whether a string whose parts end those of a file's path leads to it: past a `..` only the last one tells.
fn leads(string: &str, parts: &[&str]) -> bool {
    let wrote = wrote(string);
    if wrote.contains(&"..") { wrote.last() == parts.last() } else { !wrote.is_empty() && parts.ends_with(&wrote) }
}

/// What is after the last separator of a path.
pub(crate) fn last(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

/// Whether `name` is some of `strings` one after the other ([`Names::put_together`]), each the [`last`] part of one. A run of
/// digits can be a number, and a string is also what is around each `{...}` in it. The name as one whole string is none of
/// this, unless a `format!` can have it for its only variable.
pub(crate) fn put_together<'a>(strings: impl Iterator<Item = &'a str>, name: &str) -> bool {
    let split = name.rsplit_once('.').filter(|(stem, _)| !stem.is_empty());
    let is_rust = split.is_some_and(|(_, end)| end == "rs");
    let mut pieces = BTreeSet::new();
    let (mut whole, mut varies, mut after_variable) = (false, false, false);
    for string in strings {
        // With another extension: `with_extension`, or a `replace`.
        if let Some((stem, end)) = string.rsplit_once('.')
            && split.is_some_and(|(_, own)| own != end)
        {
            pieces.extend(Some(stem).filter(|s| name.contains(s)));
        }
        let mut rest = string;
        while let Some((text, after)) = rest.split_once('{').and_then(|(text, v)| Some((text, v.split_once('}')?.1))) {
            pieces.extend(Some(text).filter(|t| name.contains(t)));
            varies = true;
            rest = after;
        }
        // Many files have the name of a Rust file (`mod.rs`), so for one the string has to lead to it.
        whole |= rest.is_empty() && string.starts_with('{') && !is_rust;
        // The variable is the directory: `{dir}data.txt`.
        after_variable |= rest == name && rest.len() < string.len();
        pieces.extend(Some(rest).filter(|t| name.contains(t)));
    }
    pieces.remove("");
    // A stem and an extension, of one part or more (`with_extension("d.ts")`).
    pieces.insert(".");
    let is_number = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    let numbers = varies || !name.split('.').all(is_number);
    // Up to where in `name` the pieces so far can reach.
    let mut reach = BTreeSet::from([0]);
    for at in 0..name.len() {
        if reach.contains(&at) {
            let ends = (at + 1..=name.len()).filter(|&end| name.is_char_boundary(end) && (whole || end - at < name.len()));
            reach.extend(ends.filter(|&end| pieces.contains(&name[at..end]) || (numbers && is_number(&name[at..end]))));
        }
    }
    after_variable || reach.contains(&name.len())
}

/// Where `word` is in `code`, as a whole identifier.
pub(crate) fn words(code: &[u8], word: &str) -> Vec<usize> {
    let mut found = Vec::new();
    let mut i = 0;
    while let Some(at) = find(code, i, word.as_bytes()) {
        i = at + word.len();
        if (at == 0 || !is_ident(code[at - 1])) && code.get(i).is_none_or(|&b| !is_ident(b)) {
            found.push(at);
        }
    }
    found
}

/// Each `mod` in `code`: where it is, the name after it, and the byte after that. A macro's `mod $name` has no name and a `$`.
pub(crate) fn mods(code: &[u8]) -> Vec<(usize, &str, Option<u8>)> {
    let read = |at: usize| {
        let name_at = skip_space(code, at + 3);
        let (name, len) = mod_name(code, name_at);
        (at, name, code.get(skip_space(code, name_at + len)).copied())
    };
    words(code, "mod").into_iter().map(read).collect()
}

/// The macros that read a file at a path from where they are called.
const INCLUDES: [&str; 3] = ["include", "include_str", "include_bytes"];

/// A place in a file that has the name of an include.
pub(crate) struct Mention<'a> {
    pub(crate) at: usize,
    /// How long the name is.
    pub(crate) len: usize,
    /// Which of [`INCLUDES`] it is, unless only another file says so.
    pub(crate) include: Option<&'static str>,
    /// By a name that a `use` gave it.
    pub(crate) renamed: bool,
    /// Where the bracket of a call opens.
    pub(crate) call: Option<usize>,
    pub(crate) imported: Option<Imported<'a>>,
}

/// A `use` of an include.
#[derive(Clone, Copy)]
pub(crate) struct Imported<'a> {
    pub(crate) public: bool,
    /// The name after `as`, if there is one. Empty if it can't be read.
    pub(crate) alias: Option<&'a str>,
}

/// Shows `see` each place in `code` that has the name of an include: its own, one of `aliases` that other files give it, or one
/// that a `use` gives it here. `see` says whether to look for the alias of a `use` too. The names, in the order they were found.
pub(crate) fn mentions(code: &[u8], aliases: &BTreeSet<String>, mut see: impl FnMut(&Mention<'_>) -> bool) -> Vec<String> {
    let mut names: Vec<(String, Option<&'static str>)> = INCLUDES.map(|own| (own.to_owned(), Some(own))).into();
    names.extend(aliases.iter().filter(|a| !INCLUDES.contains(&a.as_str())).map(|a| (a.clone(), None)));
    let uses = Uses::of(code);
    let mut i = 0;
    while let Some((name, include)) = names.get(i).cloned() {
        for at in words(code, &name) {
            let after = skip_space(code, at + name.len());
            let open = skip_space(code, after + 1);
            let is_call = code.get(after) == Some(&b'!') && matches!(code.get(open), Some(b'(' | b'[' | b'{'));
            let alias = (ident(code, after) == "as").then(|| mod_name(code, skip_space(code, after + 2)).0);
            let imported = uses.public(code, at).map(|public| Imported { public, alias });
            let call = is_call.then_some(open);
            let follow = see(&Mention { at, len: name.len(), include, renamed: i >= INCLUDES.len(), call, imported });
            let alias = imported.and_then(|used| used.alias).filter(|a| follow && !a.is_empty());
            if let Some(alias) = alias.filter(|a| !names.iter().any(|(n, _)| n == a)) {
                names.push((alias.to_owned(), include));
            }
        }
        i += 1;
    }
    names.into_iter().map(|(name, _)| name).collect()
}

/// Where each `use` declaration of a file starts. `use<T>` is a bound (`impl X + use<T>`).
pub(crate) struct Uses(Vec<usize>);

impl Uses {
    pub(crate) fn of(code: &[u8]) -> Uses {
        let declares = |u: &usize| code.get(skip_space(code, u + 3)) != Some(&b'<');
        Uses(words(code, "use").into_iter().filter(declares).collect())
    }

    /// Whether `at` is in one, and if so whether it is `pub` (in any form).
    pub(crate) fn public(&self, code: &[u8], at: usize) -> Option<bool> {
        // The nearest one before it, if its `;` is after it.
        let start = self.0[..self.0.partition_point(|&u| u < at)].last().copied()?;
        use_of(code, start, at)
    }
}

/// Whether `at` is in the `use` declaration at `start`, and if so whether that is `pub`.
fn use_of(code: &[u8], start: usize, at: usize) -> Option<bool> {
    let mut depth = 0usize;
    for &b in &code[start..at] {
        match b {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth = depth.saturating_sub(1),
            b';' if depth == 0 => return None,
            _ => {}
        }
    }
    // `pub`, or `pub(crate)` and the like, just before it.
    let mut end = code[..start].iter().rposition(|b| !b.is_ascii_whitespace()).map_or(0, |p| p + 1);
    if end > 0 && code[end - 1] == b')' {
        let open = code[..end].iter().rposition(|&b| b == b'(').unwrap_or(0);
        end = code[..open].iter().rposition(|b| !b.is_ascii_whitespace()).map_or(0, |p| p + 1);
    }
    Some(code[..end].ends_with(b"pub") && (end == 3 || !is_ident(code[end - 4])))
}

/// Tokens that a macro gets: between the brackets at `open` and before `shut`.
pub(crate) struct Tokens {
    pub(crate) open: usize,
    pub(crate) shut: usize,
    /// The body of a `macro_rules!`.
    pub(crate) rules: bool,
    /// The nearest one that it is inside of.
    parent: Option<usize>,
}

/// All of a file, by where each opens.
pub(crate) struct MacroTokens(Vec<Tokens>);

impl MacroTokens {
    /// Those that `at` is inside of.
    pub(crate) fn around(&self, at: usize) -> impl Iterator<Item = &Tokens> {
        let last = self.0.partition_point(|t| t.open < at).checked_sub(1);
        std::iter::successors(last, |&i| self.0[i].parent).map(|i| &self.0[i]).filter(move |t| at < t.shut)
    }

    /// The ones whose bracket opens at `at`.
    pub(crate) fn opened(&self, at: usize) -> Option<&Tokens> {
        self.0.binary_search_by_key(&at, |t| t.open).ok().map(|i| &self.0[i])
    }
}

/// The macros of the standard library that hand on each argument as it is, so a call in one is made as it is written there.
const WHOLE: [&str; 22] = [
    "assert",
    "assert_eq",
    "assert_ne",
    "concat",
    "dbg",
    "debug_assert",
    "debug_assert_eq",
    "debug_assert_ne",
    "eprint",
    "eprintln",
    "format",
    "format_args",
    "matches",
    "panic",
    "print",
    "println",
    "todo",
    "unimplemented",
    "unreachable",
    "vec",
    "write",
    "writeln",
];

/// Those of [`WHOLE`] that `code` gives no other meaning. One whose name is anywhere without a `!` after it may be another
/// macro here: `macro_rules! vec`, `use other::vec`, `use other::x as vec`, `define!(vec)`.
fn whole_macros(code: &[u8]) -> BTreeSet<&'static str> {
    let is_called = |at: usize, name: &str| code.get(skip_space(code, at + name.len())) == Some(&b'!');
    WHOLE.into_iter().filter(|name| words(code, name).into_iter().all(|at| is_called(at, name))).collect()
}

/// Whether the brackets at `open` are those of a call of one of `whole`, by its name alone: `other::vec!` and `$vec!` can be
/// any macro.
fn takes_whole(code: &[u8], open: usize, whole: &BTreeSet<&str>) -> bool {
    let Some(before) = code[..open].trim_ascii_end().strip_suffix(b"!") else { return false };
    let before = before.trim_ascii_end();
    let start = before.iter().rposition(|&b| !is_ident(b)).map_or(0, |p| p + 1);
    let path = before[..start].trim_ascii_end();
    whole.contains(ident(before, start)) && !path.ends_with(b"::") && !path.ends_with(b"$")
}

/// Whether the include at `at`, `len` long, is a whole call (`include_str!(...)`) that the `macro_rules!` whose body opens
/// at `body` writes itself, so that the rule for a call outside a macro is enough.
///
/// Why that is sound: its name, its `!` and its brackets are all in the body, so each expansion makes this very call, and
/// a caller can only choose what a `$` in its argument stands for. [`Names::of`] takes such an argument for any path that
/// ends as it does, and for any path at all when it ends in a `$`. Two things could still change the call, and with either
/// it is no whole call here:
/// - Another macro gets it as tokens and takes it apart. One written in the body has tokens of its own ([`macro_tokens`]),
///   which count unless it is one of [`WHOLE`]. One whose `!` a caller gives needs a `$` just before a bracket around the
///   call (`$m $b (...)`), as a caller can't give half of a pair of brackets.
/// - Its argument calls a macro that isn't `concat!` or `env!`, whose text isn't in the call.
fn written_call(code: &[u8], body: usize, at: usize, len: usize) -> bool {
    if !whole_call(code, at, len) {
        return false;
    }
    // Each bracket around it, from the inside.
    let mut depth = 0usize;
    for i in (body + 1..at).rev() {
        match code[i] {
            b')' | b']' | b'}' => depth += 1,
            b'(' | b'[' | b'{' if depth > 0 => depth -= 1,
            b'(' | b'[' | b'{' => {
                let before = code[..i].trim_ascii_end();
                let name = before.iter().rposition(|&b| !is_ident(b)).map_or(0, |p| p + 1);
                // `$name (`, or a repetition, `$(...)* (`; the `(` of a repetition itself is no bracket of the call.
                let given = name < before.len() && before[..name].trim_ascii_end().ends_with(b"$");
                let repeated = matches!(before, [.., b'*' | b'+' | b'?']);
                if given || repeated {
                    return false;
                }
            }
            _ => {}
        }
    }
    true
}

/// Whether the include at `at`, `len` long, has its `!`, its brackets and all of its path there, but for what a `$` stands for.
fn whole_call(code: &[u8], at: usize, len: usize) -> bool {
    let bang = skip_space(code, at + len);
    let open = skip_space(code, bang + 1);
    let shut = match code.get(open) {
        Some(b'(') => b')',
        Some(b'[') => b']',
        Some(b'{') => b'}',
        _ => return false,
    };
    if code.get(bang) != Some(&b'!') {
        return false;
    }
    let args = &code[open..close(code, open, code[open], shut)];
    let known = |bang: usize| {
        let start = args[..bang].iter().rposition(|&b| !is_ident(b)).map_or(0, |p| p + 1);
        matches!(&args[start..bang], b"concat" | b"env")
    };
    args.iter().enumerate().filter(|&(_, &b)| b == b'!').all(|(bang, _)| known(bang))
}

/// Where a macro gets tokens in `code`, each between its brackets: what a `!` and a bracket start, whatever is before
/// them (`name!(...)`, `$($name)::+!(...)`), the body of a `macro_rules!`, and an attribute (`#[name(...)]`) but
/// `#[doc = ...]`, which only rustc reads.
pub(crate) fn macro_tokens(code: &[u8]) -> MacroTokens {
    let mut tokens: Vec<Tokens> = Vec::new();
    for (mark, &b) in code.iter().enumerate() {
        if b != b'!' && b != b'#' {
            continue;
        }
        let mut at = skip_space(code, mark + 1);
        let mut rules = false;
        if b == b'!' {
            let before = &code[..code[..mark].iter().rposition(|b| !b.is_ascii_whitespace()).map_or(0, |p| p + 1)];
            if before.ends_with(b"#") {
                continue;
            }
            if before.strip_suffix(b"macro_rules").is_some_and(|b| b.last().is_none_or(|&b| !is_ident(b))) {
                rules = true;
                // Its name, or the `$name` of a macro that writes it.
                at = skip_space(code, at + usize::from(code.get(at) == Some(&b'$')));
                at = skip_space(code, at + mod_name(code, at).1);
            }
        } else if b == b'#' {
            if code.get(at) == Some(&b'!') {
                at = skip_space(code, at + 1);
            }
            if code.get(at) != Some(&b'[') || ident(code, skip_space(code, at + 1)) == "doc" {
                continue;
            }
        } else {
            continue;
        }
        let shut = match code.get(at) {
            Some(b'(') => b')',
            Some(b'[') => b']',
            Some(b'{') => b'}',
            _ => continue,
        };
        // One that ends before here has nothing more inside.
        let mut parent = tokens.len().checked_sub(1);
        while let Some(i) = parent.filter(|&i| tokens[i].shut <= at) {
            parent = tokens[i].parent;
        }
        tokens.push(Tokens { open: at, shut: close(code, at, code[at], shut), rules, parent });
    }
    MacroTokens(tokens)
}

/// Where the string of each `path = "..."` in an attribute starts: its opening quote in `code`.
pub(crate) fn path_values(code: &[u8]) -> Vec<usize> {
    let mut found = Vec::new();
    for at in words(code, "path") {
        let eq = skip_space(code, at + 4);
        if code.get(eq) != Some(&b'=') || code.get(eq + 1) == Some(&b'=') {
            continue;
        }
        let mut quote = skip_space(code, eq + 1);
        if code.get(quote) == Some(&b'r') {
            quote += 1;
            while code.get(quote) == Some(&b'#') {
                quote += 1;
            }
        }
        if code.get(quote) != Some(&b'"') {
            continue;
        }
        // Inside `#[...]`, or a `cfg_attr(...)` there: back over brackets to the one that opens it.
        let mut depth = 0usize;
        let mut i = at;
        let attribute = loop {
            let Some(prev) = i.checked_sub(1) else { break false };
            i = prev;
            match code[i] {
                b')' | b']' | b'}' => depth += 1,
                b'(' if depth == 0 => {}
                b'[' if depth == 0 => break code[..i].ends_with(b"#") || code[..i].ends_with(b"#!"),
                b'{' | b';' if depth == 0 => break false,
                b'(' | b'[' | b'{' => depth -= 1,
                _ => {}
            }
        };
        if attribute {
            found.push(quote);
        }
    }
    found
}

fn find(bytes: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    let first = needle[0];
    let mut at = from;
    while let Some(n) = bytes.get(at..)?.iter().position(|&b| b == first) {
        at += n;
        if bytes[at..].starts_with(needle) {
            return Some(at);
        }
        at += 1;
    }
    None
}

/// Just past the bracket that closes the one at `at`, in code whose strings are blank.
pub(crate) fn close(bytes: &[u8], at: usize, open: u8, shut: u8) -> usize {
    let mut depth = 0usize;
    for (i, &b) in bytes.iter().enumerate().skip(at) {
        if b == open {
            depth += 1;
        } else if b == shut {
            depth -= 1;
            if depth == 0 {
                return i + 1;
            }
        }
    }
    bytes.len()
}

/// `a, b(c, d), e` as its top-level parts.
fn split_top(text: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let (mut depth, mut start, mut in_string) = (0i32, 0, false);
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if in_string => i += 1,
            b'"' => in_string = !in_string,
            b'(' if !in_string => depth += 1,
            b')' if !in_string => depth -= 1,
            b',' if !in_string && depth == 0 => {
                parts.push(&text[start..i]);
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    parts.push(&text[start..]);
    parts.into_iter().filter(|p| !p.trim().is_empty()).collect()
}

/// The file twice, each the same length with newlines kept: comments blank in both, and in the second the insides of
/// strings and character literals blank too, so a search of it finds only code.
pub(crate) fn lex(src: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let n = src.len();
    let mut clean = src.to_vec();
    let mut code = src.to_vec();
    let blank = |buf: &mut Vec<u8>, from: usize, to: usize| {
        for b in &mut buf[from..to] {
            if *b != b'\n' {
                *b = b' ';
            }
        }
    };
    let mut i = 0;
    while i < n {
        match src[i] {
            b'/' if src.get(i + 1) == Some(&b'/') => {
                let end = src[i..].iter().position(|&b| b == b'\n').map_or(n, |p| i + p);
                blank(&mut clean, i, end);
                blank(&mut code, i, end);
                i = end;
            }
            b'/' if src.get(i + 1) == Some(&b'*') => {
                let (mut depth, mut j) = (1, i + 2);
                while j < n && depth > 0 {
                    if src[j..].starts_with(b"/*") {
                        depth += 1;
                        j += 2;
                    } else if src[j..].starts_with(b"*/") {
                        depth -= 1;
                        j += 2;
                    } else {
                        j += 1;
                    }
                }
                blank(&mut clean, i, j);
                blank(&mut code, i, j);
                i = j;
            }
            b'"' => {
                // A raw string's `r#"` is seen at its quote, past the `r` and the hashes.
                let hashes = src[..i].iter().rev().take_while(|&&b| b == b'#').count();
                let r = i.checked_sub(hashes + 1).filter(|&r| src[r] == b'r' && raw_start(src, r));
                let end = if r.is_some() {
                    let mut end = n;
                    let mut j = i + 1;
                    while let Some(p) = src.get(j..).and_then(|s| s.iter().position(|&b| b == b'"')) {
                        j += p;
                        if src[j + 1..].iter().take(hashes).filter(|&&b| b == b'#').count() == hashes {
                            end = j;
                            break;
                        }
                        j += 1;
                    }
                    end
                } else {
                    let mut j = i + 1;
                    while j < n && src[j] != b'"' {
                        j += if src[j] == b'\\' { 2 } else { 1 };
                    }
                    j.min(n)
                };
                blank(&mut code, i + 1, end);
                i = (end + 1 + if r.is_some() { hashes } else { 0 }).min(n);
            }
            b'\'' => {
                // A character literal, or a lifetime or label, which is plain code.
                let len = if src.get(i + 1) == Some(&b'\\') {
                    src[i + 2..].iter().take(10).position(|&b| b == b'\'').map(|p| p + 3)
                } else {
                    let width = src.get(i + 1).map_or(1, |&b| match b {
                        0xF0.. => 4,
                        0xE0.. => 3,
                        0xC0.. => 2,
                        _ => 1,
                    });
                    (src.get(i + 1) != Some(&b'\'') && src.get(i + 1 + width) == Some(&b'\'')).then_some(width + 2)
                };
                match len {
                    Some(len) => {
                        blank(&mut code, i + 1, i + len - 1);
                        i += len;
                    }
                    None => i += 1,
                }
            }
            // Up to the next byte that can start a comment, a string or a character literal.
            _ => i += 1 + src[i + 1..].iter().position(|b| matches!(b, b'/' | b'"' | b'\'')).unwrap_or(n - i - 1),
        }
    }
    (clean, code)
}

/// Whether the `r` at `at` starts a raw string: `r"`, `r#"`, `br"`, `cr"`, not the end of a name.
pub(crate) fn raw_start(src: &[u8], at: usize) -> bool {
    let hashes = src[at + 1..].iter().take_while(|&&b| b == b'#').count();
    if src.get(at + 1 + hashes) != Some(&b'"') {
        return false;
    }
    match at.checked_sub(1).map(|p| src[p]) {
        None => true,
        Some(b'b' | b'c') => at.checked_sub(2).is_none_or(|p| !is_ident(src[p])),
        Some(b) => !is_ident(b),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cfg::{AARCH64_MACOS as MAC, X86_64_LINUX as LINUX};

    /// `core` used by `api`, `api` by `cli`; `kvm` and `plain` used by no one; `tests` uses `core` as a dev dependency.
    const LOCK: &str = r#"version = 4

[[package]]
name = "api"
version = "0.1.0"
dependencies = [
 "core",
]

[[package]]
name = "cli"
version = "0.1.0"
dependencies = [
 "api",
]

[[package]]
name = "core"
version = "0.1.0"

[[package]]
name = "kvm"
version = "0.1.0"
dependencies = [
 "core",
]

[[package]]
name = "plain"
version = "0.1.0"
"#;

    const PLAIN: &str = "[package]\nname = \"x\"\n";

    fn answer(crates: &[Crate<'_>], files: &[(&str, &str)]) -> BTreeMap<String, Vec<String>> {
        let mut paths: Vec<&str> = files.iter().map(|(p, _)| *p).collect();
        paths.extend(crates.iter().map(|c| -> &str { c.manifest_path() }));
        let mut read = |path: &str| files.iter().find(|(p, _)| *p == path).map(|(p, t)| Source::read(p, t));
        match platforms(LOCK, crates, &paths, &mut read, &MAC, &LINUX) {
            Platforms::Crates(found) => found,
            Platforms::Everything(why) => panic!("everything: {why}"),
        }
    }

    impl Crate<'_> {
        fn manifest_path(&self) -> &'static str {
            match self.name {
                "api" => "crates/api/Cargo.toml",
                "cli" => "apps/cli/Cargo.toml",
                "core" => "crates/core/Cargo.toml",
                "kvm" => "crates/kvm/Cargo.toml",
                _ => "crates/plain/Cargo.toml",
            }
        }
    }

    fn crates(core_manifest: &'static str) -> Vec<Crate<'static>> {
        vec![
            Crate { name: "api", dir: "crates/api", manifest: PLAIN },
            Crate { name: "cli", dir: "apps/cli", manifest: PLAIN },
            Crate { name: "core", dir: "crates/core", manifest: core_manifest },
            Crate { name: "kvm", dir: "crates/kvm", manifest: PLAIN },
            Crate { name: "plain", dir: "crates/plain", manifest: PLAIN },
        ]
    }

    fn names(found: &BTreeMap<String, Vec<String>>) -> Vec<&str> {
        found.keys().map(String::as_str).collect()
    }

    #[test]
    fn a_macos_cfg_puts_the_crate_and_its_users_in() {
        let files = [
            ("crates/core/src/lib.rs", "mod sys;\npub fn f() {}\n"),
            ("crates/core/src/sys.rs", "\n#[cfg(target_os = \"macos\")]\nfn mac() {}\n"),
            ("crates/plain/src/lib.rs", "#[cfg(unix)]\nfn f() {}\n#[cfg(feature = \"x\")]\nfn g() {}\n"),
        ];
        let found = answer(&crates(PLAIN), &files);
        assert_eq!(names(&found), ["api", "cli", "core", "kvm"]);
        assert_eq!(found["core"], ["crates/core/src/sys.rs:2 cfg(target_os = \"macos\")"]);
        assert_eq!(found["api"], ["uses core"]);
        assert_eq!(found["cli"], ["uses api"]);
    }

    #[test]
    fn code_left_out_on_the_target_doesnt_count() {
        let files = [
            // A crate that doesn't build on macOS: its aarch64 code is Linux's, and it doesn't take `core`'s in.
            ("crates/kvm/src/lib.rs", "#![cfg(target_os = \"linux\")]\n#[cfg(target_arch = \"aarch64\")]\nmod arm;\n"),
            ("crates/kvm/src/arm.rs", "#[cfg(target_arch = \"aarch64\")]\nfn f() {}\n"),
            ("crates/core/src/lib.rs", "#[cfg(target_os = \"macos\")]\nfn f() {}\n"),
            // A module only Linux compiles, with its own macOS-looking cfg, and Linux-only code.
            (
                "crates/plain/src/lib.rs",
                "#[cfg(target_os = \"linux\")]\nmod soft;\n#[cfg(target_os = \"linux\")]\nfn only_linux() {}\n#[cfg(target_os = \"macos\")]\nuse std::fs;\n",
            ),
            ("crates/plain/src/soft/mod.rs", "mod deep;\n"),
            ("crates/plain/src/soft/deep.rs", "#[cfg(target_arch = \"aarch64\")]\nfn f() {}\n"),
        ];
        let found = answer(&crates(PLAIN), &files);
        assert_eq!(names(&found), ["api", "cli", "core"], "{found:?}");
    }

    #[test]
    fn a_file_no_module_names_is_scanned() {
        let files =
            [("crates/plain/src/lib.rs", "fn f() {}\n"), ("crates/plain/src/stray.rs", "#[cfg(target_os = \"macos\")]\nfn f() {}\n")];
        assert_eq!(names(&answer(&crates(PLAIN), &files)), ["plain"]);
    }

    #[test]
    fn expressions_and_cfg_attr_count_when_they_differ() {
        let check = |text: &str| names(&answer(&crates(PLAIN), &[("crates/plain/src/lib.rs", text)])).contains(&"plain");
        assert!(check("fn f() -> bool { cfg!(target_os = \"linux\") }"));
        assert!(!check("fn f() -> bool { cfg!(unix) }"));
        assert!(!check("fn f() -> bool { my_cfg!(target_os = \"linux\") }"));
        assert!(check("#[cfg_attr(target_os = \"linux\", path = \"l.rs\")]\nmod m;"));
        assert!(!check("#[cfg_attr(target_os = \"linux\", allow(dead_code), expect(unused))]\nfn f() {}"));
        assert!(!check("// #[cfg(target_os = \"macos\")]\n/* cfg!(target_os = \"linux\") */ fn f() {}"));
        assert!(!check("const S: &str = \"#[cfg(target_os = \\\"macos\\\")]\";\nconst R: &str = r#\"cfg!(target_os = \"linux\")\"#;"));
        assert!(check("#[cfg(any(target_os = \"macos\", // a comment\n  target_os = \"ios\"))]\nfn f() {}"));
        assert!(check("#[cfg(target_os what)]\nfn f() {}"), "a cfg it can't read counts");
        assert!(!check("#[cfg(what is this)]\nfn f() {}"), "but not one no target fixes");
        assert!(check("fn f<'a>(x: &'a str) -> char { let c = '\"'; if cfg!(target_os = \"linux\") { 'x' } else { c } }"));
    }

    #[test]
    fn manifests_build_scripts_and_native_code_count() {
        let mac_dep = "[package]\nname = \"core\"\n\n[target.'cfg(target_os = \"macos\")'.dependencies]\nlibc = \"1\"\n";
        assert_eq!(answer(&crates(mac_dep), &[])["core"], ["crates/core/Cargo.toml [target.'cfg(target_os = \"macos\")'.dependencies]"]);
        for no in [
            "[target.'cfg(unix)'.dependencies]",
            "[target.'cfg(target_os = \"linux\")'.dependencies]",
            "[target.x86_64-unknown-linux-gnu.dependencies]",
        ] {
            assert!(answer(&crates(Box::leak(format!("{no}\nx = \"1\"\n").into_boxed_str())), &[]).is_empty(), "{no}");
        }
        assert!(!answer(&crates("[target.aarch64-apple-darwin.dependencies]\n"), &[]).is_empty());

        let build = [("crates/plain/build.rs", "fn main() { let os = std::env::var(\"CARGO_CFG_TARGET_OS\"); }")];
        assert_eq!(answer(&crates(PLAIN), &build)["plain"], ["crates/plain/build.rs is a build script that reads the target"]);
        let native = [("crates/plain/native/a.c", "#ifdef __APPLE__\n#endif\n"), ("crates/plain/native/b.c", "int x;\n")];
        assert_eq!(answer(&crates(PLAIN), &native)["plain"], ["crates/plain/native/a.c tests a platform macro"]);
        assert_eq!(names(&answer(&crates(PLAIN), &[("crates/plain/x/tool.swift", "")])), ["plain"]);
    }

    #[test]
    fn a_nested_package_and_an_unreadable_file() {
        let crates = crates(PLAIN);
        let files = [("crates/plain/fixture/src/lib.rs", "#[cfg(target_os = \"macos\")]\nfn f() {}\n")];
        let mut paths = vec!["crates/plain/fixture/Cargo.toml", "crates/plain/src/gone.rs"];
        paths.extend(files.iter().map(|(p, _)| *p));
        let mut read = |path: &str| files.iter().find(|(p, _)| *p == path).map(|(p, t)| Source::read(p, t));
        let Platforms::Crates(found) = platforms(LOCK, &crates, &paths, &mut read, &MAC, &LINUX) else { panic!("crates") };
        assert_eq!(found["plain"], ["crates/plain/src/gone.rs can't be read"], "the fixture is another package's");
        let mut none = |_: &str| None;
        assert!(matches!(platforms("nope", &crates, &[], &mut none, &MAC, &LINUX), Platforms::Everything(_)));
    }

    #[test]
    fn path_attributes_and_dev_dependencies() {
        let files = [
            ("crates/plain/src/lib.rs", "#[cfg(windows)]\n#[path = \"win/x.rs\"]\nmod x;\n"),
            ("crates/plain/src/win/x.rs", "#[cfg(target_arch = \"aarch64\")]\nfn f() {}\n"),
            ("crates/plain/tests/t.rs", "mod util;\n"),
            ("crates/plain/tests/util.rs", "fn f() {}\n"),
        ];
        assert!(answer(&crates(PLAIN), &files).is_empty(), "win/x.rs is Windows' only");
    }

    fn filters(crates: &[Crate<'_>], files: &[(&str, &str)]) -> BTreeMap<String, String> {
        let mut paths: Vec<&str> = files.iter().map(|(p, _)| *p).collect();
        paths.extend(crates.iter().map(|c| -> &str { c.manifest_path() }));
        let mut read = |path: &str| files.iter().find(|(p, _)| *p == path).map(|(p, t)| Source::read(p, t));
        tests(LOCK, crates, &paths, &mut read, &MAC, &LINUX).expect("can tell")
    }

    #[test]
    fn the_tests_that_differ_are_their_modules_and_targets_or_the_whole_crate() {
        let mac = "#[cfg(target_os = \"macos\")]\nfn mac() {}\n";
        let files = [
            ("crates/core/src/lib.rs", "mod sys;\nmod net;\nmod plain;\n"),
            ("crates/core/src/sys.rs", mac),
            ("crates/core/src/net/mod.rs", "mod unix;\n"),
            ("crates/core/src/net/unix.rs", mac),
            ("crates/core/src/plain.rs", "fn f() {}\n"),
            ("crates/core/tests/e2e.rs", mac),
            ("crates/core/src/bin/tool.rs", mac),
            ("crates/kvm/src/lib.rs", mac),
            ("crates/plain/src/main.rs", "mod os;\n"),
            ("crates/plain/src/os.rs", mac),
        ];
        let found = filters(&crates(PLAIN), &files);
        assert_eq!(
            found["core"],
            "(binary_id(=core) & test(/^(?:net::unix|sys)(?:::|$)/)) | binary_id(=core::bin/tool) | binary_id(=core::e2e)"
        );
        assert_eq!(found["kvm"], "binary_id(=kvm)", "its root file differs");
        assert_eq!(found["api"], "package(=api)", "it differs through core");
        assert_eq!(found["plain"], "(binary_id(=plain::bin/plain) & test(/^(?:os)(?:::|$)/))", "a binary's modules");
    }

    #[test]
    fn a_reason_beyond_the_crates_rust_takes_the_whole_crate() {
        let manifest = "[package]\nname = \"core\"\n[target.'cfg(target_os = \"macos\")'.dependencies]\nx = \"1\"\n";
        let files = [("crates/core/src/lib.rs", "mod sys;\n"), ("crates/core/src/sys.rs", "#[cfg(target_os = \"macos\")]\nfn f() {}\n")];
        assert_eq!(filters(&crates(manifest), &files)["core"], "package(=core)");
        let objc = [
            ("crates/plain/src/lib.rs", "mod a;\n"),
            ("crates/plain/src/a.rs", "#[cfg(target_os = \"macos\")]\nfn f() {}\n"),
            ("crates/plain/src/shim.m", ""),
        ];
        assert_eq!(filters(&crates(PLAIN), &objc)["plain"], "package(=plain)");
    }

    #[test]
    fn a_shared_test_module_is_named_from_the_test_that_reaches_it() {
        let mac = "#[cfg(target_os = \"macos\")]\nfn mac() {}\n";
        let files = [
            ("crates/plain/src/lib.rs", "fn f() {}\n"),
            ("crates/plain/tests/a.rs", "mod common;\n"),
            ("crates/plain/tests/b.rs", "mod common;\n"),
            ("crates/plain/tests/common/mod.rs", mac),
        ];
        assert_eq!(
            filters(&crates(PLAIN), &files)["plain"],
            "(binary_id(=plain::a) & test(/^(?:common)(?:::|$)/)) | (binary_id(=plain::b) & test(/^(?:common)(?:::|$)/))"
        );
    }

    #[test]
    fn a_path_attribute_module_keeps_its_declared_name() {
        let files = [
            ("crates/plain/src/lib.rs", "#[path = \"platform/darwin.rs\"]\nmod os;\n"),
            ("crates/plain/src/platform/darwin.rs", "#[cfg(target_os = \"macos\")]\nfn mac() {}\n"),
        ];
        assert_eq!(filters(&crates(PLAIN), &files)["plain"], "(binary_id(=plain) & test(/^(?:os)(?:::|$)/))");
    }

    #[test]
    fn a_library_and_a_binary_are_told_apart() {
        let mac = "#[cfg(target_os = \"macos\")]\nfn mac() {}\n";
        let files = [
            ("crates/plain/src/lib.rs", "mod a;\n"),
            ("crates/plain/src/a.rs", mac),
            ("crates/plain/src/main.rs", "mod cli;\n"),
            ("crates/plain/src/cli.rs", mac),
        ];
        assert_eq!(
            filters(&crates(PLAIN), &files)["plain"],
            "(binary_id(=plain) & test(/^(?:a)(?:::|$)/)) | (binary_id(=plain::bin/plain) & test(/^(?:cli)(?:::|$)/))"
        );
    }

    #[test]
    fn targets_the_manifest_names_take_their_names() {
        let mac = "#[cfg(target_os = \"macos\")]\nfn f() {}\n";
        let files = [("crates/core/src/core.rs", "mod a;\n"), ("crates/core/src/a.rs", mac)];
        let lib = "[package]\nname = \"core\"\n[lib]\npath = \"src/core.rs\"\ndoctest = false\n";
        assert_eq!(filters(&crates(lib), &files)["core"], "(binary_id(=core) & test(/^(?:a)(?:::|$)/))");
        let test = [("crates/core/src/lib.rs", "fn f() {}\n"), ("crates/core/it/main.rs", mac)];
        let manifest = "[package]\nname = \"core\"\n[[test]]\nname = \"it\"\npath = \"it/main.rs\"\n";
        assert_eq!(filters(&crates(manifest), &test)["core"], "binary_id(=core::it)");
        let nameless = "[package]\nname = \"core\"\n[[test]]\npath = \"it/main.rs\"\n";
        assert_eq!(filters(&crates(nameless), &test)["core"], "package(=core)", "a target it can't name");
    }

    #[test]
    fn a_raw_identifier_module_is_named_without_its_prefix() {
        let files =
            [("crates/plain/src/lib.rs", "mod r#type;\n"), ("crates/plain/src/type.rs", "#[cfg(target_os = \"macos\")]\nfn f() {}\n")];
        assert_eq!(filters(&crates(PLAIN), &files)["plain"], "(binary_id(=plain) & test(/^(?:type)(?:::|$)/))");
    }

    #[test]
    fn a_file_that_is_gone_is_named_by_a_mod_under_any_cfg_a_macro_or_a_path() {
        let named = |text: &str| {
            let names = Names::of(text);
            names.mod_of("x") || names.path("/w/a/gen/x.rs")
        };
        // Under a feature that is off, or a platform, or in an inline module: rustc doesn't read it, so this has to.
        assert!(named("#[cfg(feature = \"x\")]\nmod x;\n"));
        assert!(named("#[cfg(target_os = \"windows\")]\npub(crate) mod x ;\n"));
        assert!(named("mod inner {\n    mod r#x;\n}\n"));
        assert!(named("macro_rules! m {\n    ($n:ident) => {\n        mod $n;\n    };\n}\n"));
        assert!(named("macro_rules! m {\n    ($n:ident) => {\n        mod$n;\n    };\n}\n"));
        assert!(named("#[path = \"gen/x.rs\"]\nmod other;\n"));
        assert!(named("include!(\"x.rs\");\n"));
        assert!(named("include!(r\"..\\x.rs\");\n"));
        // Not: another module, an inline one, a comment, a name that only ends the same way.
        assert!(!named("mod y;\nmod xx;\nmod x {}\n// mod x;\n/* mod x; */\nfn x() {}\n"));
        assert!(!named("include!(\"yx.rs\");\nconst S: &str = \"mod x;\";\n"));
        assert!(!named("// include!(\"x.rs\");\n"));
        // A `mod.rs` goes by its directory's name.
        assert!(Names::of("mod x;\n").mod_of("x"));
    }

    #[test]
    fn a_path_leads_to_a_file_that_is_gone_from_any_crate_and_an_include_to_any_file() {
        let leads = |text: &str, path: &str| Names::of(text).path(path);
        // From another crate: the parts after the `..`s end the path.
        assert!(leads("#[path = \"../../a/src/shared.rs\"]\nmod shared;\n", "/w/a/src/shared.rs"));
        assert!(!leads("#[path = \"../../b/src/shared.rs\"]\nmod shared;\n", "/w/a/src/shared.rs"));
        assert!(leads("#[path = \"sub/../shared.rs\"]\nmod shared;\n", "/w/a/src/shared.rs"), "a `..` inside: the name only");
        // A file that isn't Rust only by an include, however it is built.
        assert!(leads("const A: &str = include_str!(\"data.txt\");\n", "/w/a/src/data.txt"));
        assert!(leads("const B: &[u8] = include_bytes! { \"../data.txt\" };\n", "/w/a/data.txt"));
        assert!(!leads("const C: &str = \"data.txt\";\n// include_str!(\"data.txt\")\n", "/w/a/src/data.txt"));
        assert!(leads("include_str!(concat!(\"da\", \"ta.txt\"))\n", "/w/a/src/data.txt"));
        assert!(leads("include_str!(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/data.txt\"))\n", "/w/a/data.txt"));
        assert!(!leads("include!(concat!(env!(\"OUT_DIR\"), \"/gen.rs\"))\n", "/w/a/src/data.txt"));
        assert!(leads("include_str!(concat!(\"data\", env!(\"EXT\")))\n", "/w/a/src/x.json"), "an end it can't read");
        assert!(leads("macro_rules! m {\n    ($p:literal) => {\n        include_str!($p)\n    };\n}\n", "/w/a/x.json"));
        assert!(leads(
            "macro_rules! m {\n    ($p:literal) => {\n        include_str!(\n            $p\n        )\n    };\n}\n",
            "/w/a/x.json"
        ));
        assert!(leads("const A: &str = include_str !\n(\"data.txt\");\n", "/w/a/src/data.txt"), "blanks before the `!`");
    }

    #[test]
    fn an_include_under_another_name_or_handed_to_a_macro_reads_its_path() {
        let leads = |text: &str, path: &str| Names::of(text).path(path);
        // A `use` gives it a name in this file.
        assert!(leads("use std::include_str as inc;\nconst A: &str = inc!(\"data.txt\");\n", "/w/a/src/data.txt"));
        let grouped = "use std::{concat, include_bytes as bytes};\nconst A: &[u8] = bytes!(concat!(\"da\", \"ta.txt\"));\n";
        assert!(leads(grouped, "/w/a/src/data.txt"));
        assert!(!leads("use std::include_str as inc;\nconst A: &str = inc!(\"a.txt\");\nconst B: &str = \"b.txt\";\n", "/w/b.txt"));
        assert!(!leads("use std::include_str;\nconst B: &str = \"b.txt\";\n", "/w/b.txt"), "under its own name");
        // Exported under another name, or that name used but not called: any path, from anywhere.
        assert!(leads("pub use std::include_str as text;\n", "/w/a/x.json"));
        assert!(leads("#[doc(hidden)]\npub(crate) use std::include_str as text;\n", "/w/a/x.json"));
        assert!(leads("use std::include_str as inc;\npub(crate) use inc;\n", "/w/a/x.json"));
        // A token for a macro: any string here, and any `concat!`.
        assert!(leads("call!(include_str, \"../data.txt\");\n", "/w/a/data.txt"));
        assert!(leads("call!(include_bytes, concat!(\"da\", \"ta.txt\"));\n", "/w/a/data.txt"));
        assert!(!leads("call!(include_str, \"../data.txt\");\n", "/w/a/notes.txt"));
        // Handed as a path, after any delimiter, or in a macro's arm.
        let path = "macro_rules! call {\n    ($($m:ident)::+ ; $p:expr) => { $($m)::+!($p) };\n}\ncall!(std::include_str; \"../../a/data.txt\");\n";
        assert!(leads(path, "/w/a/data.txt"));
        assert!(leads("call!(::core::include_bytes; \"../data.txt\");\n", "/w/a/data.txt"));
        assert!(leads("call! { x => include_str }\nconst S: &str = \"../data.txt\";\n", "/w/a/data.txt"));
        assert!(leads("call!(m: include; \"../data.txt\");\n", "/w/a/data.txt"));
        assert!(leads("use std::include_str as inc;\ncall!(inc; \"../data.txt\");\n", "/w/a/data.txt"));
        // Not a method, a field or a variable of that name.
        let other = "fn f(include: bool) {\n    b.include(\"x\");\n    S { include: true };\n    let n = concat!(\"a\", $x);\n}\n";
        assert!(!leads(other, "/w/a/x"));
        let outside = "fn f(include: bool) {\n    g(include);\n    h(b.include, include::X);\n}\nconst S: &str = \"x\";\n";
        assert!(!leads(outside, "/w/a/x"), "an argument of a function, a field, a module");
        assert!(leads("fn f() {\n    v![b.include];\n}\nconst S: &str = \"x\";\n", "/w/a/x"), "a macro's tokens can be anything");
        let after = "fn f() {}\nuse std::include_str as inc;\nconst A: &str = inc!(\"a.txt\");\nconst B: &str = \"b.txt\";\n";
        assert!(!leads(after, "/w/b.txt"), "a private `use` after an item");
        assert!(leads("fn f() {}\npub(crate) use std::include_str as inc;\n", "/w/b.txt"));
        assert!(!leads("fn republic() {}\nuse std::include_str as inc;\nconst B: &str = \"b.txt\";\n", "/w/b.txt"));
    }

    #[test]
    fn an_include_among_a_macros_tokens_counts_whatever_is_next_to_it() {
        let reads = |text: &str| Names::of(text).reads;
        for tokens in [
            "include_str!, \"x\"",
            "include_str! => \"x\"",
            "include_str ! \"x\"",
            "[include_str!] \"x\"",
            "::std::include_str!, \"x\"",
            "include_str :: \"x\"",
            "\"x\".include_str",
            "{include_str} \"x\"",
            "use include_str; \"x\"",
            "r#include_str \"x\"",
            "include_str\u{2028}\"x\"",
        ] {
            assert!(reads(&format!("call!({tokens});\n")), "{tokens}");
            assert!(reads(&format!("call ! /* c */ [{tokens}];\n")), "{tokens}");
            assert!(reads(&format!("m::appel\u{e9}!{{{tokens}}}\n")), "{tokens}");
            assert!(reads(&format!("#[m({tokens})]\nfn f() {{}}\n")), "{tokens}");
            assert!(reads(&format!("macro_rules! m {{\n    () => {{ {tokens} }};\n}}\n")), "{tokens}");
            assert!(reads(&format!("macro_rules! $m {{\n    () => {{ {tokens} }};\n}}\n")), "{tokens}");
            let alias = tokens.replace("include_str", "inc");
            assert!(reads(&format!("use std::include_str as inc;\ncall!({alias});\n")), "{alias}");
            assert!(reads(&format!("use std::include_str as r#inc;\ncall!({alias});\n")), "{alias}");
        }
        assert!(reads("macro_rules! m {\n    ($($m:ident)::+) => { $($m)::+!(include_str, \"x\") };\n}\n"));
        assert!(reads("fn it<T>(t: T) -> impl Sized + use<T> { t }\nconst S: &str = call!(include_str, \"x\");\n"));
        assert!(!reads("#[doc = include_str!(\"x.md\")]\nfn f() {}\n"), "rustc reads this one");
        assert!(!reads("fn f() {\n    a != (include);\n}\n"));
    }

    #[test]
    fn a_whole_include_that_a_macros_body_writes_names_what_its_argument_can_be() {
        let body =
            |body: &str| format!("macro_rules! m {{\n    ($n:literal, $p:literal) => {{ {body} }};\n}}\n\nconst S: &str = \"b.txt\";\n");
        let leads = |text: &str, path: &str| Names::of(&body(text)).path(path);
        // A path that is written: that file only, although the file has a `$` and other strings.
        for call in ["include_str!(\"a.txt\")", "X { $n: include_bytes ! [\"a.txt\"] }", "$(f($n, include_str!{\"a.txt\"});)*"] {
            assert!(leads(call, "/w/a.txt"), "{call}");
            assert!(!leads(call, "/w/b.txt") && !leads(call, "/w/x.json"), "{call}");
        }
        let alias = format!("use std::include_str as inc;\n{}", body("inc!(\"a.txt\")"));
        assert!(Names::of(&alias).path("/w/a.txt") && !Names::of(&alias).path("/w/b.txt"));
        // A `$` in it: any file that ends as it does, or any file.
        let suffix = "include_str!(concat!(\"../dir/\", $n, \".up.sql\"))";
        assert!(leads(suffix, "/w/dir/1.up.sql") && !leads(suffix, "/w/dir/1.json"));
        for call in ["include_str!($p)", "include_str!(concat!(\"dir/\", $n))", "include_str!(concat!(\"dir/\", $n, $p))"] {
            assert!(leads(call, "/w/dir/x.json"), "{call}");
        }
        // One that another macro can take apart, or whose path another macro has.
        for call in [
            "call!(include_str!(\"a.txt\"))",
            "f(call![x, (include_str!(\"a.txt\"))])",
            "#[m(include_str!(\"a.txt\"))] fn f() {}",
            "$n $p (include_str!(\"a.txt\"))",
            "$n $p {(include_str!(\"a.txt\"))}",
            "$n $($p)* (include_str!(\"a.txt\"))",
            "include_str!(path!())",
            "include_str!(concat ! (\"b\", \".txt\"))",
            "include_str $n (\"a.txt\")",
        ] {
            assert!(leads(call, "/w/b.txt"), "{call}");
        }
        assert!(Names::of(&format!("call! {{ {} }}", body("include_str!(\"a.txt\")"))).path("/w/b.txt"));
    }

    #[test]
    fn a_whole_include_in_a_standard_macro_is_read_as_one_outside_it() {
        let rules =
            |body: &str| format!("macro_rules! m {{\n    ($n:literal, $p:literal) => {{ {body} }};\n}}\nconst S: &str = \"b.txt\";\n");
        let plain =
            |body: &str| format!("fn f() {{ {body} }}\nmacro_rules! m {{ ($n:literal) => {{ $n }}; }}\nconst S: &str = \"b.txt\";\n");
        let leads = |text: &str, path: &str| Names::of(text).path(path);
        for call in [
            "assert_eq!(b\"x\", include_bytes!(concat!(\"../data/\", $n, \".bin\")));",
            "$( assert_eq ! [1, f(include_bytes!{concat!($p, \".bin\")})]; )+",
            "assert!(vec![include_bytes!(concat!($n, \".bin\"))].is_empty(), \"no\")",
        ] {
            let text = rules(call);
            assert!(leads(&text, "/w/data/x.bin"), "{call}");
            assert!(!leads(&text, "/w/a/old.rs") && !leads(&text, "/w/a/old.tar") && !leads(&text, "/w/b.txt"), "{call}");
        }
        for call in ["concat!(\"x\", include_str!(\"a.sh\"))", "println!(\"{}\", include_str!(\"a.sh\"))"] {
            for text in [rules(call), plain(call)] {
                assert!(leads(&text, "/w/a.sh") && !leads(&text, "/w/a.tar") && !leads(&text, "/w/b.txt"), "{text}");
            }
        }
        // An end that isn't written, a part of a call, or a macro that may be another one or is in one.
        for call in [
            "assert_eq!(1, include_bytes!($p))",
            "assert_eq!(1, include_bytes!(concat!(\"a/\", $p)))",
            "assert_eq!(1, include_bytes!(at!()))",
            "assert_eq!(1, include_bytes, \"a.bin\")",
            "assert_eq!(1, $n $p (include_bytes!(\"a.bin\")))",
            "call!(assert_eq!(1, include_bytes!(\"a.bin\")))",
            "assert_eq!(1, call!(include_bytes!(\"a.bin\")))",
            "$assert_eq!(include_bytes!(\"a.bin\"))",
            "other::assert_eq!(include_bytes!(\"a.bin\"))",
            "stringify!(include_bytes!(\"a.bin\"))",
        ] {
            assert!(leads(&rules(call), "/w/b.txt"), "{call}");
        }
        for other in [
            "macro_rules! assert_eq { ($i:ident ! $a:tt) => { $i!(\"b.txt\") }; }",
            "macro_rules! r#assert_eq { ($i:ident ! $a:tt) => { $i!(\"b.txt\") }; }",
            "use other::assert_eq;",
            "use other::{x as assert_eq};",
            "define!(assert_eq);",
        ] {
            let text = format!("{other}\n{}", rules("assert_eq!(include_bytes!(\"a.bin\"))"));
            assert!(leads(&text, "/w/b.txt"), "{other}");
        }
    }

    /// The blanks that a string of 20 MB leaves are passed over once, not once for each of them.
    #[test]
    fn a_long_run_of_blanks_takes_one_pass() {
        let mut code = vec![b' '; 20_000_000];
        code.extend_from_slice(b"call!(x)");
        assert_eq!(macro_tokens(&code).0.len(), 1);
    }

    /// An include's name put anywhere among random tokens that a macro gets is counted, and without it they are not.
    #[test]
    fn an_include_at_any_place_among_random_macro_tokens_counts() {
        const TOKENS: [&str; 30] = [
            "x",
            "use",
            "as",
            "pub",
            "doc",
            "mod",
            "macro_rules",
            "!",
            "::",
            ".",
            ",",
            ";",
            "=>",
            "=",
            "#",
            "$",
            "$p",
            "&",
            "<",
            ">",
            "'a",
            "'('",
            "'\"'",
            "\"s)\"",
            "r#\"]\"}\"#",
            "1",
            "\u{e9}t\u{e9}",
            "-",
            "?",
            "path",
        ];
        const GAPS: [&str; 5] = [" ", "\n", " /* ) */ ", " // }\n", "\t"];
        const NAMES: [&str; 6] = ["include", "include_str", "include_bytes", "inc", "r#inc", "\u{e9}inc"];
        const AROUND: [(&str, &str); 7] = [
            ("call!(", ");"),
            ("a::call! [", "];"),
            ("appel\u{e9} !{", "}"),
            ("macro_rules! m { () => {", "}; }"),
            ("macro_rules! m { ($($m:ident)::+) => { $($m)::+!(", ") }; }"),
            ("#[m(", ")] fn f() {}"),
            ("fn it<T>(t: T) -> impl Sized + use<T> { t } const X: &str = call!(", ");"),
        ];
        let aliases: BTreeSet<String> = ["inc", "\u{e9}inc"].map(str::to_owned).into();
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        let mut below = |n: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            usize::try_from(state % n as u64).unwrap()
        };
        for _ in 0..20_000 {
            let mut tokens: Vec<&str> = Vec::new();
            let mut open = Vec::new();
            for _ in 0..below(12) {
                match below(5) {
                    0 => {
                        let (from, to) = [("(", ")"), ("[", "]"), ("{", "}")][below(3)];
                        tokens.push(from);
                        open.push(to);
                    }
                    1 => tokens.extend(open.pop()),
                    _ => tokens.push(TOKENS[below(TOKENS.len())]),
                }
            }
            tokens.extend(open.into_iter().rev());
            let mut place = tokens.clone();
            let at = below(tokens.len() + 1);
            place.insert(at, NAMES[below(NAMES.len())]);
            let (before, after) = AROUND[below(AROUND.len())];
            // A whole call in the body of a `macro_rules!` is read as one outside it.
            if before.ends_with("() => {") && matches!(place[at + 1..], ["!", "(" | "[" | "{", ..]) {
                continue;
            }
            let mut text = |tokens: &[&str]| {
                let tokens = tokens.iter().flat_map(|t| [*t, GAPS[below(GAPS.len())]]).collect::<String>();
                format!("fn f() {{}}\n{before}{tokens}{after}\n")
            };
            let without = text(&tokens);
            assert!(!Names::of_crate(&without, &aliases).reads, "{without}");
            let with = text(&place);
            assert!(Names::of_crate(&with, &aliases).reads, "{with}");
        }
    }

    #[test]
    fn a_name_a_use_gives_an_include_counts_in_the_other_files_of_the_crate() {
        let aliases = |text: &str| Names::of(text).aliases().iter().cloned().collect::<Vec<_>>();
        assert_eq!(aliases("use std::{include_str as inc, include as r#in_};\npub use std::include_bytes as out;\n"), ["in_", "inc"]);
        assert_eq!(aliases("use std::include_str as inc;\nuse inc as again;\nuse std::include;\n"), ["again", "inc"]);
        let given: BTreeSet<String> = ["inc".to_owned()].into();
        let leads = |text: &str, path: &str| Names::of_crate(text, &given).path(path);
        assert!(leads("const A: &str = super::inc!(\"../data.txt\");\n", "/w/a/data.txt"));
        assert!(leads("use super::*;\nconst A: &str = inc!(concat!(\"da\", \"ta.txt\"));\n", "/w/a/data.txt"));
        assert!(leads("call!(inc!, \"../data.txt\");\n", "/w/a/data.txt"));
        assert!(leads("use super::inc as j;\nconst A: &str = j!(\"data.txt\");\n", "/w/a/data.txt"));
        assert!(leads("pub use super::inc;\n", "/w/a/data.txt"));
        assert!(!leads("use super::inc;\nconst A: &str = inc!(\"a.txt\");\nconst B: &str = \"b.txt\";\n", "/w/b.txt"));
    }

    #[test]
    #[expect(deprecated, reason = "the wrapper kept for callers of 0.3.7")]
    fn may_name_still_answers_as_it_did() {
        assert!(may_name("#[cfg(feature = \"x\")]\nmod x;\n", "x", "x.rs"));
        assert!(may_name("include!(r\"..\\x.rs\");\n", "y", "x.rs"));
        assert!(may_name("mod x;\n", "x", "mod.rs"));
        assert!(!may_name("mod y;\ninclude!(\"yx.rs\");\n// mod x;\n", "x", "x.rs"));
    }

    #[test]
    fn a_path_to_a_directory_leads_to_the_rust_files_below_it() {
        let leads = |text: &str, path: &str| Names::of(text).path(path);
        let inline = "#[path = \"../../a/src\"]\nmod x {\n    mod shared;\n}\n";
        assert!(leads(inline, "/w/a/src/shared.rs"));
        assert!(leads(inline, "/w/a/src/deep/shared.rs"));
        assert!(!leads(inline, "/w/b/src/shared.rs"));
        assert!(!leads(inline, "/w/a/src/data.txt"), "only a Rust file");
        assert!(leads("#[cfg_attr(unix, path = r\"../../a/src\")]\nmod x {\n    mod shared;\n}\n", "/w/a/src/shared.rs"));
        // Not a `path =` outside an attribute, nor a string elsewhere that names a directory.
        assert!(!leads("fn f() {\n    let path = \"../../a/src\";\n}\n", "/w/a/src/shared.rs"));
        assert!(!leads("const S: &str = \"../../a/src\";\n", "/w/a/src/shared.rs"));
    }

    #[test]
    fn a_build_script_or_a_manifest_reads_what_a_string_names() {
        let script = |text: &str, path: &str| Names::of(text).reading().path(path);
        let reads = "fn main() {\n    std::fs::read(\"../a/data.txt\").unwrap();\n}\n";
        assert!(script(reads, "/w/a/data.txt"));
        assert!(!Names::of(reads).path("/w/a/data.txt"), "not read by a file that isn't a build script");
        assert!(script("fn main() {\n    read(Path::new(\"..\").join(\"a\").join(\"data.txt\"));\n}\n", "/w/a/data.txt"));
        assert!(script("fn main() {\n    println!(\"cargo:rerun-if-changed=../a/data.txt\");\n}\n", "/w/a/data.txt"));
        assert!(!script(reads, "/w/a/notes.txt"));
        // From the manifest's directory, so `src/main.rs` is its own.
        let manifest = |text: &str, path: &str| Names::of_manifest(text, "/w/b").path(path);
        assert!(manifest("[lib]\npath = \"../a/src/shared.rs\"\n", "/w/a/src/shared.rs"));
        assert!(manifest("[[bin]]\nname = 'tool'\npath = '..\\a\\tool.rs'\n", "/w/a/tool.rs"));
        assert!(manifest("[package]\nbuild = \"../gen/build.rs\"\n", "/w/gen/build.rs"));
        assert!(manifest("bin = [{ name = \"t\", path = \"src/t.rs\" }]\n", "/w/b/src/t.rs"));
        assert!(manifest("[lib]\n\"path\" = \"../a/src/shared.rs\"\n", "/w/a/src/shared.rs"));
        assert!(manifest("package.'build' = '../gen/build.rs'\n", "/w/gen/build.rs"));
        assert!(!manifest("bin = [{ name = \"t\", path = \"src/t.rs\" }]\n", "/w/a/src/t.rs"));
        assert!(!manifest("[package]\nname = \"shared.rs\"\nreadme = \"README.md\"\ninclude = [\"t.rs\"]\n", "/w/b/README.md"));
        assert!(!manifest("[package]\nname = \"shared.rs\"\n", "/w/b/shared.rs"));
    }

    #[test]
    fn an_include_whose_path_isnt_written_there_may_name_any_file() {
        let leads =
            |path: &str| Names::of(&format!("const A: &str = include_str!({path});\nconst B: &str = \"b.txt\";\n")).path("/w/a/b.txt");
        for path in
            ["at!()", "env!(\"X\")", "concat!(env!(\"X\"), \"/b.txt\")", "concat!(\"../a/\", at!())", "\"\\x62.txt\"", "\"a/b.\\\n   txt\""]
        {
            assert!(leads(path), "{path}");
        }
        // Written there, or what a build made.
        for path in [
            "\"c.txt\"",
            "concat!(env!(\"X\"), \"/c.txt\")",
            "concat!(\"c/\", \"b.txt\")",
            "concat!(env!(\"OUT_DIR\"), \"/c.txt\")",
            "concat!(env!(\"out_dir\"), \"/c.txt\")",
            "env!(\"CARGO_BIN_EXE_b\")",
            "",
        ] {
            assert!(!leads(path), "{path}");
        }
        assert!(leads("concat!(env!(\"OUT_DIR\"), \"/../../a/b.txt\")"));
        // A build script can copy it there.
        assert!(leads("concat!(env!(\"OUT_DIR\"), \"/b.txt\")") && leads("concat!(env!(\"out_dir\"), \"/b.txt\")"));
        // The file's own `concat!` can make anything.
        let own = "macro_rules! concat { ($a:literal, $b:literal) => { $a }; }\nconst A: &str = include_str!(concat!(\"b.txt\", \"x\"));\n";
        assert!(Names::of(own).path("/w/a/b.txt"));
    }

    #[test]
    fn the_macros_around_a_place_are_those_whose_brackets_hold_it() {
        let parts = ["m!(", "m![", "macro_rules! r {", "#[m(", "(", ")", "]", "}", " x ", "#[doc(", "!"];
        let mut random = 7u64;
        let mut deepest = 0;
        for _ in 0..3000 {
            let mut code = String::new();
            for _ in 0..14 {
                random = random.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                code += parts[(random >> 33) as usize % parts.len()];
            }
            let tokens = macro_tokens(code.as_bytes());
            for at in 0..=code.len() {
                let mut around: Vec<usize> = tokens.around(at).map(|t| t.open).collect();
                around.reverse();
                let all: Vec<usize> = tokens.0.iter().filter(|t| t.open < at && at < t.shut).map(|t| t.open).collect();
                assert_eq!(around, all, "{at} in {code}");
                deepest = deepest.max(all.len());
            }
        }
        assert!(deepest > 3, "{deepest}");
        // One that ended is on nobody's way, or a file of many calls would take the square of their number.
        assert!(macro_tokens(b"a!() b![] c!{} d!()").0.iter().all(|t| t.parent.is_none()));
    }

    #[test]
    fn an_include_is_followed_through_the_names_that_a_use_gives_it() {
        let seen = |code: &str, given: &[&str], follow: bool| {
            let mut seen = Vec::new();
            let given = given.iter().map(|&g| g.to_owned()).collect();
            let names = mentions(code.as_bytes(), &given, |m| {
                let name = code[m.at..m.at + m.len].to_owned();
                seen.push((name, m.include, m.renamed, m.call.is_some(), m.imported.map(|i| (i.public, i.alias.map(str::to_owned)))));
                follow
            });
            (seen, names.into_iter().skip(INCLUDES.len()).collect::<Vec<_>>())
        };
        let code = "pub use std::include as a;\nuse a as r#b;\nb!(x);\nc! {}\n";
        let own = Some("include");
        let first = ("include".to_owned(), own, false, false, Some((true, Some("a".to_owned()))));
        let second = ("a".to_owned(), own, true, false, Some((false, Some("b".to_owned()))));
        let third = ("b".to_owned(), own, true, true, None);
        let (places, names) = seen(code, &[], true);
        assert_eq!(names, ["a", "b"]);
        // `b` is found where it is declared too, with nothing after it that tells more.
        let declared = ("b".to_owned(), own, true, false, Some((false, None)));
        assert_eq!(places[..2], [first.clone(), ("a".to_owned(), own, true, false, Some((true, None)))]);
        assert_eq!(places[2..], [second, declared, third]);
        // Not when `see` says so, and one that another file gives has no include to its name here.
        let given = ("c".to_owned(), None, true, true, None);
        assert_eq!(seen(code, &["c", "include"], false), (vec![first, given], vec!["c".to_owned()]));
    }

    #[test]
    fn a_macro_that_is_handed_an_include_can_have_the_path() {
        let hands = |text: &str| Names::of(text).hands();
        assert!(hands("m!(include_str);\n") && hands("m!(include_str!, 1);\n") && hands("use std::include_str as inc;\nm!(inc);\n"));
        assert!(!hands("vec![include_str!(\"a.txt\")];\n") && !hands("include_str!(\"a.txt\");\n"));
        let body = Names::of("macro_rules! m {\n    ($i:ident) => { $i!(\"../a/b.txt\") };\n}\nconst C: &str = \"c.txt\";\n");
        assert!(body.path_in_a_macro("/w/a/b.txt") && !body.path("/w/a/b.txt"));
        assert!(!body.path_in_a_macro("/w/a/c.txt") && !body.path_in_a_macro("/w/c/b.txt"));
    }

    #[test]
    fn a_build_script_can_put_a_name_together_from_its_strings() {
        let can = |code: &str| Names::put_together(&[&Names::of(&format!("fn main() {{\n    {code};\n}}\n"))], "a7.up.sql");
        for code in [
            "for n in [\"a7\"] { read(format!(\"d/{n}.up.sql\")) }",
            "for n in 0..9 { read(format!(\"d/a{n:?}.up.sql\")) }",
            "read(format!(\"{}.{}.sql\", \"a7\", \"up\"))",
            "read(format!(\"{}{}\", \"a7.\", \"up.sql\"))",
            "read(dir.join(\"a7.up\").with_extension(\"sql\"))",
            "read([\"d/a7.up\", \".sql\"].concat())",
            // More pieces, in whatever puts them one after the other.
            "read([\"d/a\", \"7.u\", \"p.sql\"].concat())",
            "read(concat!(\"d/a7\", \".up\", \".sql\"))",
            "read(\"d/a7\".to_owned() + \".up.sql\")",
            "for n in ['a', 'b'] { read(format!(\"d/{n}7.up.sql\")) }",
            "for n in [b'\\x61'] { read(format!(\"d/{}7.up.sql\", n as char)) }",
            "let n = format!(\"{}7\", \"a\"); read(format!(\"d/{n}.up.sql\"))",
            "for n in 0..9 { read(format!(\"d/a{n}\") + \".up.sql\") }",
            // Another extension.
            "read(Path::new(\"d/a7.up.txt\").with_extension(\"sql\"))",
            "read(\"d/a7.up.txt\".replace(\".txt\", \".sql\"))",
            "read(\"d/a7.up.txt\".replace(\"txt\", \"sql\"))",
            "read(format!(\"{d}/{}\", \"e/a7.up.sql\"))",
            "read(format!(\"{d}a7.up.sql\", d = \"d/\"))",
            "read(dir.join(\"a7\").with_extension(\"up.sql\"))",
        ] {
            assert!(can(code), "{code}");
        }
        for code in [
            // Nothing here is what the variable has to be.
            "for n in [\"b\"] { read(format!(\"d/{n}.up.sql\")) }",
            "for n in [\"a7\"] { read(format!(\"d/{n}.txt\")) }",
            "for n in [\"a7\"] { read(format!(\"{n}\")) }".replace("a7", "a").as_str(),
            "read(format!(\"{}.{}.sql\", \"a7\", x))",
            "read(dir.join(\"a7\").with_extension(\"sql\"))",
            "read(\"a7.up\")",
            "read(\"{a7.up.sql\")",
            // The whole name is no piece, nor is one with this extension its stem.
            "read(\"e/a7.up.sql\")",
            "read(\"e/a7.up.sql\"); f.ends_with(\".sql\")",
            "read([\"a\", \"7.up\"].concat())",
            "read(\"d/7.up.sql\" as &'a str)",
        ] {
            assert!(!can(code), "{code}");
        }
        let can = |code: &str, name: &str| Names::put_together(&[&Names::of(&format!("fn main() {{\n    {code};\n}}\n"))], name);
        // A Rust file: many have the same name.
        assert!(can("read(format!(\"src/{n}.rs\", n = \"gone\"))", "gone.rs"));
        assert!(!can("read(format!(\"{d}/{}\", \"src/a/mod.rs\"))", "mod.rs"));
        // Numbers alone are a name only when there is a variable.
        assert!(can("read(format!(\"d/{n}\"))", "77") && can("read(format!(\"d/7{n}\"))", "77") && !can("read(dir.join(\"x\"))", "77"));
        assert!(can("read(format!(\"d/{n}\"))", "1.2") && !can("read(dir.join(\"x\"))", "1.2"));
    }

    #[test]
    fn a_variable_in_a_build_script_can_be_any_directory_or_a_part_of_its_name() {
        let text = |path: &str| format!("fn main() {{\n    read(format!(\"{path}\"));\n}}\n");
        let script = |path: &str, gone: &str| Names::of(&text(path)).reading().path(gone);
        for path in ["{d}/data.txt", "{d}/t/data.txt", "x/v{n}/t/data.txt", "x{n}1/t/data.txt", "{d}/../y/data.txt"] {
            assert!(script(path, "/w/a/x1/t/data.txt"), "{path}");
        }
        assert!(script("v{n}-x/data.txt", "/w/a/v1-x/data.txt") && script("{d}/src/gone.rs", "/w/a/src/gone.rs"));
        for path in ["{d}/u/data.txt", "{n}u/data.txt", "{n}.txt", "{n}a.txt", "data.txt/{n}"] {
            assert!(!script(path, "/w/a/x1/t/data.txt"), "{path}");
        }
        // Elsewhere it is a path that the program opens when it runs.
        assert!(!Names::of(&text("{d}/src/lib.rs")).path("/w/a/src/lib.rs"));
    }

    #[test]
    fn a_build_script_writes_code_when_a_string_declares_or_reads_a_file() {
        let writes = |text: &str| Names::of(text).writes_code();
        assert!(writes("fn main() {\n    write(\"mod built;\");\n}\n"));
        assert!(writes("fn main() {\n    write(format!(\"#[path = \\\"{d}/src/built.rs\\\"] mod built;\"));\n}\n"));
        assert!(writes("fn main() {\n    write(\"include!(\\\"x.rs\\\");\");\n}\n"));
        assert!(!writes("fn main() {\n    cc::Build::new().include(\"vendor/include\").file(\"a.c\");\n    // mod x;\n}\n"));
    }
}
