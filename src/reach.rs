//! Which crates of a workspace a change reaches, from the change's paths, `Cargo.lock` and where each package by path
//! is. No I/O: for a caller that reads a repository through an API and has no checkout, no cargo and no git.
//!
//! It answers from less than `one-unit affected`, which asks cargo for the resolved graph, so it answers wider, but for one
//! thing: it doesn't see the sources, so a crate that takes a changed file from another one's directory (`include_str!`,
//! `#[path]`, a symlink, a build script) is missing, unless its `reads` names the file.
//!
//! - `Cargo.lock` doesn't say which edges are dev-dependencies, so every edge is followed: a crate that uses a changed
//!   crate only in its tests is a dependent, and so are its users.
//! - It doesn't read the root `Cargo.toml`: a change to it reaches every crate.
//! - Nor a package's own `Cargo.toml`, which can turn on a feature of a dependency that others share: cargo builds that
//!   dependency once for the workspace, with the features of all its users, so the others change too. A change to one
//!   reaches every crate. (`affected` compares the features cargo resolves before and after, which needs cargo.)
//! - A changed path that no package by path holds, and no package reads, or a file that configures cargo, rustup or
//!   clippy for more than one crate, reaches every crate. A caller that knows a path can't affect a crate
//!   (documentation) leaves it out.
//! - `reads` in `[package.metadata.one-unit]` needs the manifests, which [`reach_reading`] takes: a changed path that a
//!   package reads, or a directory that holds a part of what it reads, reaches it, as in `affected`. [`reach`] doesn't
//!   know the lists, and any package may list any path, so it answers every crate for any change. With no checkout,
//!   nothing here follows a link, nor sees that a listed path doesn't exist (`affected`'s 125). A list in a form these
//!   scanners don't read, or a path that is absolute, leaves the repository or has a glob character, is every crate.
//!
//! [`reach_lints`] is for lints alone, and stops at a crate whose change its users can't see: a comment, a test, the body
//! of a plain function. It reads the changed crates' sources for that.
//!
//! [`Reach::Everything`] is `affected`'s exit 125: "can't tell", which is every crate, never none.

use std::collections::{BTreeMap, BTreeSet};

use crate::deps;
use crate::interface::File;

/// A package by path: its name in `Cargo.lock`, and its directory relative to the repository's root, with `/` between
/// the parts and no `/` at either end (`""` for a package at the root).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Package<'a> {
    pub name: &'a str,
    pub dir: &'a str,
}

/// What a change reaches.
#[derive(Debug, PartialEq, Eq)]
pub enum Reach {
    /// Packages by path, by name, each list sorted and without duplicates.
    Crates {
        /// Those with a changed file, or a changed locked package.
        changed: Vec<String>,
        /// Those that use a changed one, directly or not, and aren't changed themselves.
        dependents: Vec<String>,
    },
    /// Every crate, and why: the first thing that can't be narrowed.
    Everything(String),
}

/// Files that configure cargo, rustup or clippy for the directory they are in and all below it.
const CONFIG: [&str; 4] = ["rust-toolchain", "rust-toolchain.toml", "clippy.toml", ".clippy.toml"];

/// A package by path and the text of its `Cargo.toml`, for the `reads` it lists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Manifest<'a> {
    pub name: &'a str,
    pub text: &'a str,
}

/// Which crates the change to `changed` (paths relative to the root, as [`Package::dir`]) reaches. `lock` is the root
/// `Cargo.lock` after the change, and `old_lock` before it, when the change edits it: then only the packages that it
/// makes new or different are changed. A changed file that a package's `reads` names reaches that package too, as in
/// `one-unit affected`. Each package by path in `Cargo.lock` needs its manifest here; one that is missing, or whose
/// list can't be read or placed in the repository, is [`Reach::Everything`].
pub fn reach_reading(lock: &str, old_lock: Option<&str>, packages: &[Package<'_>], manifests: &[Manifest<'_>], changed: &[&str]) -> Reach {
    answer(lock, old_lock, packages, Some(manifests), None, changed)
}

/// The repository's files, for [`reach_lints`].
pub struct Sources<'a> {
    /// Every file after the change, as [`Package::dir`].
    pub paths: &'a [&'a str],
    /// A file's text before the change; `None` when it wasn't there or can't be read. Asked for changed Rust files only.
    pub old: &'a mut dyn FnMut(&str) -> Option<String>,
    /// A file's text after the change, as `old`. Asked for the Rust files of the crates with a changed one only.
    pub new: &'a mut dyn FnMut(&str) -> Option<String>,
}

/// [`reach_reading`] for `cargo check`, `cargo clippy` and nothing that runs: a dependent is in only when a crate it uses,
/// directly or not, changed in a way its users can see. **A dependent's tests run the bodies this leaves out**, so
/// what to test is [`reach_reading`]'s answer. Every changed crate is in, as there.
///
/// A crate's users can't see its change when all of it is in Rust files that were there before and still are, and each
/// is the same but for comments, blank space, `#[cfg(test)]` modules and the bodies of plain functions (not `const`, `async`,
/// generic, `#[inline]`, returning `impl Trait`, or with an `impl` or an unknown macro inside). They can when
///
/// - the crate has a build script, or it or a crate that uses it is a proc macro or has build dependencies: its code runs
///   while others are compiled;
/// - a package from elsewhere uses it, whose manifest isn't here;
/// - a file of the crate can't be read, or tells where it is (`line!`), takes in Rust source (`include!`), gives a standard
///   macro's name to another, or turns on an unstable feature, outside a `#[cfg(test)]` module;
/// - a package's `reads` names the file.
///
/// Beyond what [`reach_reading`] can't see, it doesn't know what another crate's macro does with this one: one that asks for
/// its line, reads a source file, or comes in by `use other::*` under the name of a standard one.
pub fn reach_lints(
    lock: &str,
    old_lock: Option<&str>,
    packages: &[Package<'_>],
    manifests: &[Manifest<'_>],
    sources: &mut Sources<'_>,
    changed: &[&str],
) -> Reach {
    answer(lock, old_lock, packages, Some(manifests), Some(sources), changed)
}

/// Whether the users of a crate, in `dir` with this manifest, may see a change that is in its Rust files' bodies alone.
fn whole_crate_matters(dir: &str, manifest: &str, sources: &mut Sources<'_>) -> bool {
    // `build = "gen.rs"`, `[build-dependencies]`, or the word anywhere else, which is only wider.
    if manifest.contains("build") || runs_in_builds(manifest) {
        return true;
    }
    sources.paths.iter().filter(|path| within(path, dir)).any(|path| {
        let name = path[dir.len()..].trim_start_matches('/');
        let rust = is_rust(name);
        name == "build.rs" || rust && (sources.new)(path).is_none_or(|text| File::read(&text).is_none_or(|f| f.whole_crate_matters()))
    })
}

/// Whether a package with this manifest may run code it uses while crates are compiled: a proc macro, or a build script
/// with dependencies. A key can be written with escapes.
fn runs_in_builds(manifest: &str) -> bool {
    ["build-dependencies", "build_dependencies", "proc-macro", "proc_macro", "\\u", "\\U", "\\x"].iter().any(|key| manifest.contains(key))
}

/// Whether a changed Rust file is the same to the crates that use its crate.
fn unseen(path: &str, sources: &mut Sources<'_>) -> bool {
    let (Some(old), Some(new)) = ((sources.old)(path), (sources.new)(path)) else { return false };
    let (Some(old), Some(new)) = (File::read(&old), File::read(&new)) else { return false };
    !old.whole_crate_matters() && old.interface() == new.interface()
}

/// [`reach_reading`] without the manifests. It doesn't know the `reads` of any package, and any of them may list any
/// changed path, so a change is [`Reach::Everything`]; only no change is no crate.
#[deprecated(since = "0.3.8", note = "it can't narrow a change without the `reads` lists: pass each `Cargo.toml` to `reach_reading`")]
pub fn reach(lock: &str, old_lock: Option<&str>, packages: &[Package<'_>], changed: &[&str]) -> Reach {
    match answer(lock, old_lock, packages, None, None, changed) {
        Reach::Crates { .. } if !changed.is_empty() => {
            Reach::Everything("no package's `reads` is known, and any may list a changed path: `reach_reading` takes them".into())
        }
        answer => answer,
    }
}

fn answer(
    lock: &str,
    old_lock: Option<&str>,
    packages: &[Package<'_>],
    manifests: Option<&[Manifest<'_>]>,
    mut sources: Option<&mut Sources<'_>>,
    changed: &[&str],
) -> Reach {
    let everything = |why: String| Reach::Everything(why);
    let Some(graph) = deps::graph(lock) else { return everything("Cargo.lock can't be read".into()) };
    let by_path: Vec<usize> = (0..graph.len()).filter(|&i| graph[i].package.source.is_none()).collect();
    let mut dirs = BTreeMap::new();
    for &i in &by_path {
        let name = graph[i].package.name.as_str();
        let mut placed = packages.iter().filter(|p| p.name == name);
        match (placed.next(), placed.next()) {
            (Some(package), None) => dirs.insert(i, package.dir),
            (None, _) => return everything(format!("no directory for the package `{name}`")),
            (Some(_), Some(_)) => return everything(format!("two directories for the package `{name}`")),
        };
    }

    // Each path a package reads, from the repository's root.
    let mut reads = Vec::new();
    for (&i, &dir) in manifests.map_or(&BTreeMap::new(), |_| &dirs) {
        let name = graph[i].package.name.as_str();
        let mut found = manifests.into_iter().flatten().filter(|m| m.name == name);
        let manifest = match (found.next(), found.next()) {
            (Some(manifest), None) => manifest,
            (None, _) => return everything(format!("no Cargo.toml for the package `{name}`")),
            (Some(_), Some(_)) => return everything(format!("two Cargo.toml for the package `{name}`")),
        };
        let Some(paths) = deps::reads(manifest.text) else { return everything(format!("the `reads` of `{name}` can't be read")) };
        for path in paths {
            let Some(at) = place(dir, &path) else { return everything(format!("`reads` of `{name}` names {path}, which can't be placed")) };
            reads.push((i, at));
        }
    }

    let mut touched = BTreeSet::new();
    // Those with a change that their users may not see, once per file; all others in `touched` changed for all to see.
    let mut quiet = BTreeSet::new();
    for &path in changed {
        if path == "Cargo.toml" {
            return everything("the root Cargo.toml changed".into());
        }
        if path.strip_suffix("Cargo.toml").is_some_and(|dir| dirs.values().any(|d| *d == dir.trim_end_matches('/'))) {
            return everything(format!("{path} changed, and features unify across the workspace"));
        }
        // As in `affected`: a crate that reads the path, or a part of it (git names a submodule whole), and only reading
        // all of it covers it.
        let read = reads.iter().any(|(_, at)| within(path, at));
        touched.extend(reads.iter().filter(|(_, at)| within(path, at) || within(at, path)).map(|&(i, _)| i));
        if path == "Cargo.lock" {
            let narrowed = old_lock.and_then(|old| deps::changed_packages(old, lock));
            let Some(packages) = narrowed else { return everything("Cargo.lock changed in a way that can't be narrowed".into()) };
            for package in packages {
                let same = |u: &deps::Uses| u.package == package;
                let Some(i) = graph.iter().position(same) else { return everything(format!("`{}` isn't in Cargo.lock", package.name)) };
                touched.insert(i);
            }
            continue;
        }
        let owner = owner(&dirs, path);
        if let Some(dir) = config_dir(path)
            && !owner.is_some_and(|o| dirs.iter().all(|(&i, d)| i == o || !within(d, dir)) && within(dir, dirs[&o]))
        {
            return everything(format!("{path} configures more than one crate"));
        }
        // A directory, such as a submodule, holds every package below it.
        let below: Vec<usize> = dirs.iter().filter(|(_, d)| within(d, path) && **d != path).map(|(&i, _)| i).collect();
        match owner {
            Some(o) if !read && below.is_empty() && is_rust(path) && sources.as_mut().is_some_and(|s| unseen(path, s)) => {
                quiet.insert(o);
                continue;
            }
            Some(o) => touched.insert(o),
            None if below.is_empty() && !read => return everything(format!("{path} is in no crate")),
            None => false,
        };
        touched.extend(below);
    }

    quiet.retain(|i| !touched.contains(i));
    for &i in &quiet {
        let Some(sources) = sources.as_mut() else { break };
        let text = |i: usize| manifests.into_iter().flatten().find(|m| m.name == graph[i].package.name).map(|m| m.text);
        let runs = |&user: &usize| !dirs.contains_key(&user) || text(user).is_none_or(runs_in_builds);
        if users_of(&graph, &BTreeSet::from([i])).iter().any(runs)
            || text(i).is_none_or(|text| whole_crate_matters(dirs[&i], text, sources))
        {
            touched.insert(i);
        }
    }

    let users = users_of(&graph, &touched);
    touched.extend(quiet);
    let names = |set: &BTreeSet<usize>| -> Vec<String> {
        let names: BTreeSet<&str> = set.iter().filter(|i| dirs.contains_key(i)).map(|&i| graph[i].package.name.as_str()).collect();
        names.into_iter().map(str::to_owned).collect()
    };
    let changed = names(&touched);
    let dependents: Vec<String> = names(&users).into_iter().filter(|name| !changed.contains(name)).collect();
    Reach::Crates { changed, dependents }
}

/// Where `path`, as a package in `dir` writes it in `reads`, is from the repository's root. `None` for what `affected` doesn't
/// read as a path in the repository (an absolute path, one that leaves it, a glob, which it takes for a name that has
/// to exist): only a checkout can tell.
fn place(dir: &str, path: &str) -> Option<String> {
    if path.starts_with('/') || path.contains(['*', '?', '[', '{', '\\']) {
        return None;
    }
    let mut at: Vec<&str> = dir.split('/').filter(|part| !part.is_empty()).collect();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => drop(at.pop()?),
            part => at.push(part),
        }
    }
    Some(at.join("/"))
}

fn is_rust(path: &str) -> bool {
    path.rsplit_once('.').is_some_and(|(_, end)| end == "rs")
}

/// Whether `path` is `dir` or below it.
fn within(path: &str, dir: &str) -> bool {
    dir.is_empty() || path == dir || path.strip_prefix(dir).is_some_and(|rest| rest.starts_with('/'))
}

/// The package by path whose directory is the deepest one that holds `path`.
fn owner(dirs: &BTreeMap<usize, &str>, path: &str) -> Option<usize> {
    dirs.iter().filter(|(_, d)| within(path, d)).max_by_key(|(_, d)| if d.is_empty() { 0 } else { d.split('/').count() }).map(|(&i, _)| i)
}

/// The directory a configuration file applies to, if `path` is one: `.cargo/` anywhere, or one of [`CONFIG`].
fn config_dir(path: &str) -> Option<&str> {
    let (dir, name) = path.rsplit_once('/').unwrap_or(("", path));
    if CONFIG.contains(&name) {
        return Some(dir);
    }
    if path.starts_with(".cargo/") {
        return Some("");
    }
    path.find("/.cargo/").map(|at| &path[..at])
}

/// The packages that use one of `used`, directly or not.
fn users_of(graph: &[deps::Uses], used: &BTreeSet<usize>) -> BTreeSet<usize> {
    let mut users = vec![Vec::new(); graph.len()];
    for (user, uses) in graph.iter().enumerate() {
        for dependency in &uses.dependencies {
            for to in resolve(graph, dependency) {
                users[to].push(user);
            }
        }
    }
    let mut found = BTreeSet::new();
    let mut queue: Vec<usize> = used.iter().copied().collect();
    while let Some(at) = queue.pop() {
        for &user in &users[at] {
            if found.insert(user) {
                queue.push(user);
            }
        }
    }
    found
}

/// The packages a dependency entry can name. Cargo writes the version and source only when the name alone is ambiguous;
/// an entry it can't tell apart names every package that fits, which only widens the answer.
pub(crate) fn resolve<'a>(graph: &'a [deps::Uses], entry: &'a str) -> impl Iterator<Item = usize> + 'a {
    let mut parts = entry.splitn(3, ' ');
    let (name, version) = (parts.next().unwrap_or_default(), parts.next());
    (0..graph.len()).filter(move |&i| graph[i].package.name == name && version.is_none_or(|v| graph[i].package.version == v))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A workspace: `core` at `crates/core`, `db` and `web` use it, `app` uses `web`, `tool` uses nothing; `serde` from
    /// the registry is used by `core`.
    const LOCK: &str = r#"# This file is automatically @generated by Cargo.
# It is not intended for manual editing.
version = 4

[[package]]
name = "app"
version = "0.1.0"
dependencies = [
 "web",
]

[[package]]
name = "core"
version = "0.1.0"
dependencies = [
 "serde",
]

[[package]]
name = "db"
version = "0.1.0"
dependencies = [
 "core",
]

[[package]]
name = "serde"
version = "1.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "aa"

[[package]]
name = "tool"
version = "0.1.0"

[[package]]
name = "web"
version = "0.1.0"
dependencies = [
 "core",
 "serde",
]
"#;

    const PACKAGES: [Package<'static>; 5] = [
        Package { name: "app", dir: "apps/app" },
        Package { name: "core", dir: "crates/core" },
        Package { name: "db", dir: "crates/db" },
        Package { name: "tool", dir: "tools/tool" },
        Package { name: "web", dir: "crates/web" },
    ];

    fn crates(changed: &[&str], dependents: &[&str]) -> Reach {
        let owned = |list: &[&str]| list.iter().map(|s| (*s).to_owned()).collect();
        Reach::Crates { changed: owned(changed), dependents: owned(dependents) }
    }

    fn everything(reach: &Reach) -> bool {
        matches!(reach, Reach::Everything(_))
    }

    #[test]
    fn a_change_reaches_its_crate_and_every_user_of_it() {
        assert_eq!(unread(LOCK, None, &PACKAGES, &["crates/core/src/lib.rs"]), crates(&["core"], &["app", "db", "web"]));
        assert_eq!(unread(LOCK, None, &PACKAGES, &["crates/web/src/lib.rs"]), crates(&["web"], &["app"]));
        assert_eq!(unread(LOCK, None, &PACKAGES, &["apps/app/src/main.rs", "tools/tool/x"]), crates(&["app", "tool"], &[]));
        assert_eq!(unread(LOCK, None, &PACKAGES, &["crates/core/a", "crates/web/b"]), crates(&["core", "web"], &["app", "db"]));
        assert_eq!(unread(LOCK, None, &PACKAGES, &[]), crates(&[], &[]));
    }

    /// A manifest for each package of [`PACKAGES`], and `reads` for those named.
    fn manifests(reads: &[(&'static str, &'static str)]) -> Vec<(&'static str, String)> {
        PACKAGES
            .iter()
            .map(|p| {
                let list = reads
                    .iter()
                    .find(|(name, _)| *name == p.name)
                    .map(|(_, list)| format!("\n[package.metadata.one-unit]\nreads = {list}\n"));
                (p.name, format!("[package]\nname = \"{}\"\n{}", p.name, list.unwrap_or_default()))
            })
            .collect()
    }

    fn reading(reads: &[(&'static str, &'static str)], changed: &[&str]) -> Reach {
        let texts = manifests(reads);
        let manifests: Vec<Manifest<'_>> = texts.iter().map(|(name, text)| Manifest { name, text }).collect();
        reach_reading(LOCK, None, &PACKAGES, &manifests, changed)
    }

    /// [`reach_reading`] with a manifest for each package of [`PACKAGES`], none of which reads anything.
    fn unread(lock: &str, old_lock: Option<&str>, packages: &[Package<'_>], changed: &[&str]) -> Reach {
        let texts = manifests(&[]);
        let manifests: Vec<Manifest<'_>> = texts.iter().map(|(name, text)| Manifest { name, text }).collect();
        reach_reading(lock, old_lock, packages, &manifests, changed)
    }

    #[test]
    fn a_file_another_crate_reads_reaches_it() {
        // `tool` uses nothing, and its tests read the cases of `core`.
        let reads = [("tool", r#"["../../crates/core/tests/cases"]"#)];
        let change = ["crates/core/tests/cases/one.json"];
        assert_eq!(reading(&reads, &change), crates(&["core", "tool"], &["app", "db", "web"]));
        #[expect(deprecated, reason = "what it answers without the lists")]
        let blind = reach(LOCK, None, &PACKAGES, &change);
        assert!(everything(&blind), "reach alone doesn't know the list, so it can't leave tool out: {blind:?}");
    }

    #[test]
    #[expect(deprecated, reason = "what it answers without the lists")]
    fn reach_without_the_lists_is_every_crate_for_any_change() {
        for path in ["crates/core/src/lib.rs", "apps/app/src/main.rs", "crates/core/tests/cases/one.json", "contract/x.json"] {
            assert!(everything(&reach(LOCK, None, &PACKAGES, &[path])), "{path}");
        }
        let new = LOCK.replace("version = \"1.0.0\"", "version = \"1.0.1\"").replace("checksum = \"aa\"", "checksum = \"bb\"");
        assert!(everything(&reach(&new, Some(LOCK), &PACKAGES, &["Cargo.lock"])), "a crate may read Cargo.lock");
        assert_eq!(reach(LOCK, None, &PACKAGES, &[]), crates(&[], &[]), "no change reaches nothing");
        assert!(everything(&reach("not a lockfile", None, &PACKAGES, &[])));
        assert!(everything(&reach(LOCK, None, &PACKAGES[1..], &[])), "app has no directory");
    }

    #[test]
    fn a_read_names_a_file_or_all_below_a_directory() {
        let change = ["crates/core/tests/cases/one.json"];
        // `..`, `.` and an empty part, a directory with `/` at its end, the file itself, a directory above it.
        for list in [
            r#"["./../.././crates/core/tests/cases/"]"#,
            r#"["../..//crates/core/tests/cases/one.json"]"#,
            r#"["../../crates"]"#,
            r#"["../../crates/x/../core/tests"]"#,
            r#"["../..", "../../x"]"#,
            "[\n # the cases\n '../../crates/core', # literal\n]",
        ] {
            assert_eq!(reading(&[("tool", list)], &change), crates(&["core", "tool"], &["app", "db", "web"]), "{list}");
        }
        for list in [r#"["../../crates/core/tests/case"]"#, r#"["../../crates/core/tests/cases/one.json.bak"]"#, "[]"] {
            assert_eq!(reading(&[("tool", list)], &change), crates(&["core"], &["app", "db", "web"]), "{list}");
        }
    }

    #[test]
    fn a_read_in_no_crate_covers_it_and_a_part_of_a_directory_does_not() {
        let reads = [("tool", r#"["../../contract"]"#)];
        assert_eq!(reading(&reads, &["contract/cases/x.json"]), crates(&["tool"], &[]));
        assert!(everything(&reading(&reads, &["docs/x.md"])), "nobody reads it");
        // A submodule that git names whole, of which `tool` reads a part.
        let reads = [("tool", r#"["../../vendor/cases"]"#)];
        assert!(everything(&reading(&reads, &["vendor"])));
        assert_eq!(reading(&reads, &["vendor/cases/x.json"]), crates(&["tool"], &[]));
        let part = [("tool", r#"["../../crates/core/sub/a"]"#)];
        assert_eq!(reading(&part, &["crates/core/sub"]), crates(&["core", "tool"], &["app", "db", "web"]));
        // Reading a crate's file doesn't excuse a file that configures more than one.
        assert!(everything(&reading(&[("tool", r#"["../../crates"]"#)], &["crates/clippy.toml"])));
    }

    #[test]
    fn a_narrowed_lockfile_reaches_who_reads_it() {
        let new = LOCK.replace("version = \"1.0.0\"", "version = \"1.0.1\"").replace("checksum = \"aa\"", "checksum = \"bb\"");
        let texts = manifests(&[("tool", r#"["../../Cargo.lock"]"#)]);
        let manifests: Vec<Manifest<'_>> = texts.iter().map(|(name, text)| Manifest { name, text }).collect();
        let answer = reach_reading(&new, Some(LOCK), &PACKAGES, &manifests, &["Cargo.lock"]);
        assert_eq!(answer, crates(&["tool"], &["app", "core", "db", "web"]));
    }

    #[test]
    fn a_list_that_cant_be_read_or_placed_is_every_crate() {
        let change = ["crates/core/src/lib.rs"];
        for list in [
            r#"["/crates/core"]"#,
            r#"["../../../elsewhere"]"#,
            r#"["../../crates/*/tests"]"#,
            r#"["../../crates/core/tests/case?"]"#,
            r#"["../../crates/[a-z]"]"#,
            r#"["../../crates\\core"]"#,
            r#"[""]"#,
            r#""../../crates""#,
            r#"["a" "b"]"#,
            r#"["a",, "b"]"#,
            r#"["a"] x"#,
            r#"["a"#,
        ] {
            assert!(everything(&reading(&[("tool", list)], &change)), "{list}");
        }
        let texts = manifests(&[]);
        let all: Vec<Manifest<'_>> = texts.iter().map(|(name, text)| Manifest { name, text }).collect();
        assert!(everything(&reach_reading(LOCK, None, &PACKAGES, &all[1..], &change)), "app has no manifest");
        let twice = [all.as_slice(), &all[..1]].concat();
        assert!(everything(&reach_reading(LOCK, None, &PACKAGES, &twice, &change)));
        let odd = [Manifest { name: "app", text: "[package.metadata]\none-unit.reads = [\"x\"]\n" }];
        assert!(everything(&reach_reading(LOCK, None, &PACKAGES, &[&odd[..], &all[1..]].concat(), &change)));
        assert_eq!(reach_reading(LOCK, None, &PACKAGES, &all, &change), crates(&["core"], &["app", "db", "web"]), "no lists");
    }

    #[test]
    fn a_name_that_starts_like_a_directory_is_not_in_it() {
        assert!(everything(&unread(LOCK, None, &PACKAGES, &["crates/core2/src/lib.rs"])));
        assert!(everything(&unread(LOCK, None, &PACKAGES, &["crates/corefile"])));
    }

    #[test]
    fn a_directory_that_holds_packages_reaches_them() {
        assert_eq!(unread(LOCK, None, &PACKAGES, &["crates"]), crates(&["core", "db", "web"], &["app"]));
    }

    #[test]
    fn what_cant_be_told_is_every_crate() {
        // A package's manifest can turn on features of a dependency `app` shares: that changes how `app` builds.
        for path in [
            "Cargo.toml",
            "Cargo.lock",
            "README.md",
            ".cargo/config.toml",
            "rust-toolchain.toml",
            "crates/clippy.toml",
            "tools/tool/Cargo.toml",
        ] {
            assert!(everything(&unread(LOCK, None, &PACKAGES, &[path])), "{path}");
        }
        assert!(everything(&unread("not a lockfile", None, &PACKAGES, &["crates/core/a"])));
        assert!(everything(&unread(LOCK, None, &PACKAGES[1..], &["crates/core/a"])), "app has no directory");
        let twice = [PACKAGES.as_slice(), &[Package { name: "core", dir: "else" }]].concat();
        assert!(everything(&unread(LOCK, None, &twice, &["crates/core/a"])));
    }

    #[test]
    fn configuration_of_one_crate_is_that_crates() {
        assert_eq!(unread(LOCK, None, &PACKAGES, &["crates/web/clippy.toml"]), crates(&["web"], &["app"]));
        assert_eq!(unread(LOCK, None, &PACKAGES, &["tools/tool/.cargo/config.toml"]), crates(&["tool"], &[]));
    }

    #[test]
    fn a_narrowed_lockfile_reaches_the_users_of_what_it_changed() {
        let new = LOCK.replace("version = \"1.0.0\"", "version = \"1.0.1\"").replace("checksum = \"aa\"", "checksum = \"bb\"");
        assert_eq!(unread(&new, Some(LOCK), &PACKAGES, &["Cargo.lock"]), crates(&[], &["app", "core", "db", "web"]));
        let added = format!("{LOCK}\n[[package]]\nname = \"extra\"\nversion = \"0.1.0\"\n");
        assert!(everything(&unread(&added, Some(LOCK), &PACKAGES, &["Cargo.lock"])), "a new package by path has no directory");
    }

    #[test]
    fn an_entry_with_a_version_names_only_that_version() {
        let two = LOCK.replace(" \"serde\",", " \"serde 1.0.0\",")
            + "\n[[package]]\nname = \"serde\"\nversion = \"2.0.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\nchecksum = \"cc\"\n";
        let graph = deps::graph(&two).expect("a lockfile");
        let serde2 = graph.iter().position(|u| u.package.version == "2.0.0").expect("serde 2");
        assert!(users_of(&graph, &BTreeSet::from([serde2])).is_empty(), "core and web name serde 1.0.0");
    }

    /// [`reach_lints`] for a change to `crates/core/src/lib.rs`, with `more` files beside it and `keys` added to the
    /// manifest of the package named.
    fn lints(old: &str, new: &str, more: &[(&str, &str)], keys: (&str, &str), changed: &[&str]) -> Reach {
        let mut texts = manifests(&[]);
        for (_, text) in texts.iter_mut().filter(|(name, _)| *name == keys.0) {
            text.push_str(keys.1);
        }
        let manifests: Vec<Manifest<'_>> = texts.iter().map(|(name, text)| Manifest { name, text }).collect();
        let lib = "crates/core/src/lib.rs";
        let paths: Vec<&str> = more.iter().map(|(path, _)| *path).chain([lib]).collect();
        let read = |lib_text: &str, path: &str| {
            if path == lib { Some(lib_text.to_owned()) } else { more.iter().find(|(p, _)| *p == path).map(|(_, text)| (*text).to_owned()) }
        };
        let mut sources = Sources { paths: &paths, old: &mut |path| read(old, path), new: &mut |path| read(new, path) };
        reach_lints(LOCK, None, &PACKAGES, &manifests, &mut sources, changed)
    }

    const LIB: [&str; 1] = ["crates/core/src/lib.rs"];

    #[test]
    fn lints_stop_at_a_crate_whose_users_cant_see_its_change() {
        let alone = crates(&["core"], &[]);
        let users = crates(&["core"], &["app", "db", "web"]);
        assert_eq!(lints("fn f() {}", "fn f() {} // c", &[], ("", ""), &LIB), alone);
        assert_eq!(lints("fn f() { a(); }", "fn f() { b(); }", &[], ("", ""), &LIB), alone);
        assert_eq!(lints("fn f() {}", "fn f(a: u8) {}", &[], ("", ""), &LIB), users);
        // One that its users see, beside one that they don't, in either order.
        let other = [("crates/web/src/lib.rs", "")];
        assert_eq!(
            lints("fn f() {}", "fn f() {} // c", &other, ("", ""), &[LIB[0], "crates/web/page.html"]),
            crates(&["core", "web"], &["app"])
        );
        for changed in [[LIB[0], "crates/core/page.html"], ["crates/core/page.html", LIB[0]]] {
            assert_eq!(lints("fn f() {}", "fn f() {} // c", &[], ("", ""), &changed), users);
        }
        // A crate below a changed one stays in, as changed, when its own change is unseen.
        assert_eq!(
            lints("fn f() {}", "fn f(a: u8) {}", &other, ("", ""), &[LIB[0], "crates/web/src/lib.rs"]),
            crates(&["core", "web"], &["app", "db"])
        );
    }

    #[test]
    fn lints_go_on_when_an_unseen_change_may_still_count() {
        let users = crates(&["core"], &["app", "db", "web"]);
        let (old, new) = ("fn f() {}", "fn f() {} // c");
        for keys in [
            ("core", "[build-dependencies]\n"),
            ("core", "[lib]\nproc-macro = true\n"),
            ("db", "[lib]\nproc-macro = true\n"),
            ("app", "[target.'cfg(unix)'.build-dependencies]\n"),
        ] {
            assert_eq!(lints(old, new, &[], keys, &LIB), users, "{keys:?}");
        }
        assert!(runs_in_builds("[lib]\n\"proc\\u002dmacro\" = true\n"), "a key with an escape");
        assert_eq!(lints(old, new, &[], ("tool", "[build-dependencies]\n"), &LIB), crates(&["core"], &[]), "tool doesn't use core");
        for file in [
            ("crates/core/build.rs", "fn main() {}"),
            ("crates/core/src/a.rs", "pub const L: u32 = line!();"),
            ("crates/core/src/a.rs", "not \" rust"),
        ] {
            assert_eq!(lints(old, new, &[file], ("", ""), &LIB), users, "{file:?}");
        }
        assert_eq!(lints(old, new, &[("crates/web/build.rs", "")], ("", ""), &LIB), crates(&["core"], &[]));
        assert_eq!(lints(old, new, &[], ("", ""), &["crates/core/src/gone.rs"]), users, "no text before and after");
        assert_eq!(lints("const L: u32 = line!();", "const L: u32 = line!(); // c", &[], ("", ""), &LIB), users);
        assert!(everything(&lints(old, new, &[], ("", ""), &["Cargo.toml", LIB[0]])));
        let read = "\n[package.metadata.one-unit]\nreads = [\"../../crates/core/src\"]\n";
        assert_eq!(lints(old, new, &[], ("tool", read), &LIB), crates(&["core", "tool"], &["app", "db", "web"]));
    }

    #[test]
    fn a_package_from_elsewhere_that_uses_a_changed_one_may_run_it() {
        // `[patch]` can put a package by path below one from the registry, which may be a proc macro.
        let lock = LOCK.replace("checksum = \"aa\"\n", "checksum = \"aa\"\ndependencies = [\n \"tool\",\n]\n");
        let texts = manifests(&[]);
        let manifests: Vec<Manifest<'_>> = texts.iter().map(|(name, text)| Manifest { name, text }).collect();
        let path = "tools/tool/src/lib.rs";
        let mut sources = Sources { paths: &[path], old: &mut |_| Some("fn f() {}".into()), new: &mut |_| Some("fn f() {} // c".into()) };
        let answer = reach_lints(&lock, None, &PACKAGES, &manifests, &mut sources, &[path]);
        assert_eq!(answer, crates(&["tool"], &["app", "core", "db", "web"]));
    }
}
