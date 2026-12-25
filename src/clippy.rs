//! Clippy over every target and feature set of a repository in one plan, on one target directory, linting a crate once for all
//! the sets where it can't tell the difference. It runs cargo and reads files: unlike the rest of the library it needs the feature
//! `clippy`.
//!
//! For each set it reads cargo's unit graph (nothing is compiled), and keys each crate by what its lint depends on: the unit graph
//! below it (every dependency's version, features and profile), the source of it and of every path dependency, the locked commit or
//! checksum of every other one, the toolchain's and clippy's version, and the files and variables that configure them (`inputs`). A
//! crate is then linted in the first set that reaches its key and skipped in the later ones whose key is the same. A key that
//! passed before, in a stamp the caller's directory kept, is not linted again.
//!
//! A key holds the target, the `--cfg` names and the environment only for a crate that may tell them apart:
//!
//! - the names and the environment, when it or a path dependency has the name of a cfg or a variable of the set as a word;
//! - the target, when one of them has a word of a platform (`unix`, `windows`, `target_*`, a C type, `extern`, a module of `std` whose
//!   types have other sizes elsewhere, as lints go by size) or a `[target.*]` table. The cfgs of the target that don't start
//!   with `target_`, such as `panic`, are in every key. Only 64-bit x86 and Arm share keys: on others the primitive types are
//!   laid out differently;
//! - both, when anything below it is a build script, a procedural macro or a package from elsewhere, which isn't read to find out,
//!   and when the configuration has rustflags.
//!
//! A crate also has a key that holds only what its lint can see of the path dependencies (`interface`): not a comment, a `#[cfg(test)]`
//! module or the body of a plain function. So it isn't linted again when that is all that changed below it. This doesn't
//! say that what is below compiles, so it counts only when each dependency with another source than the stamp names is
//! itself a crate the set lints, as the same unit: then that is what fails.
//!
//! What can't be proven unchanged is linted. A crate above a build script or a procedural macro of the repository, which can read
//! anything, has no stamp. Nor has one that read something its key doesn't hold (`#[path]`, `include!`, a variable of the
//! machine): rustc lists what it read, so that is known after the lint, and no later set is answered from that lint either.
//!
//! The sets run in order, each as one `cargo clippy --no-deps` over its crates, so every unit their graphs have in common is built
//! once.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::{OsStr, OsString};
use std::io::{BufRead as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context as _, bail, ensure};
use serde_json::Value;

pub use sets::sets;

use crate::sha256;
use inputs::{Base, Sources, UnitRead, digest, feed, finish};

mod cfgflags;
mod inputs;
mod sets;

/// Part of every key: a change to how keys are made starts every stamp over.
const KEY_VERSION: &str = "one-unit-clippy-2";

/// One target and feature set.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Set {
    pub name: String,
    /// `None` for what cargo builds for by itself.
    pub target: Option<String>,
    pub features: Vec<String>,
    pub no_default_features: bool,
    pub profile: Option<String>,
    /// The `--cfg` names it is built with.
    pub cfg: Vec<String>,
    pub env: BTreeMap<String, String>,
    /// The directory of the workspace below the root's; empty for the root's own.
    pub workspace: String,
    /// The command that has `clippy`, such as `["cargo", "xwin"]`; empty for cargo.
    pub program: Vec<String>,
    /// Lint every crate in this set, whether or not an earlier one gave it the same key.
    pub exhaustive: bool,
    /// The crates to lint, by name; `None` for all of the workspace's.
    pub crates: Option<BTreeSet<String>>,
}

/// What the lints came to.
#[derive(Debug, Default)]
pub struct Report {
    /// The crates that failed, each with its set.
    pub failed: Vec<String>,
    /// Why there is no answer for some of it. Without this and `failed`, everything passed.
    pub unknown: Vec<String>,
    /// How many crates were linted in a set, passed before with the same inputs, and have the same inputs in an earlier set.
    pub linted: usize,
    pub reused: usize,
    pub same: usize,
    /// The files that rustc read for the crates that passed, now or when they were stamped.
    pub read: BTreeSet<PathBuf>,
    /// Cargo's messages about the artifacts and the build scripts of packages by path.
    pub messages: Vec<Value>,
    /// The directories of the crates each set answered for, by the set's name.
    pub crates: BTreeMap<String, BTreeSet<PathBuf>>,
    /// The targets the sets build for, with the ones that cargo's configuration names.
    pub targets: BTreeSet<String>,
}

/// A set with what cargo makes of it.
struct Resolved<'a> {
    set: &'a Set,
    dir: PathBuf,
    /// The `--config` arguments that carry the set's `cfg` (`cfgflags`).
    rustflags: Vec<String>,
}

fn process(program: impl AsRef<OsStr>) -> Command {
    Command::new(program)
}

fn rustc() -> OsString {
    std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into())
}

/// Nobody reading it doesn't change the answer.
fn say(line: &str) {
    drop(writeln!(std::io::stderr(), "{line}"));
}

impl Set {
    fn cargo(&self) -> OsString {
        self.program.first().map_or_else(|| std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()), OsString::from)
    }

    /// Its build options but the target.
    fn options(&self) -> Vec<String> {
        let mut options = Vec::new();
        if self.no_default_features {
            options.push("--no-default-features".to_owned());
        }
        if !self.features.is_empty() {
            options.extend(["--features".to_owned(), self.features.join(",")]);
        }
        if let Some(profile) = &self.profile {
            options.extend(["--profile".to_owned(), profile.clone()]);
        }
        options
    }

    /// What names the set in a diagnostic: its target, its build options and its cfgs.
    fn describe(&self) -> String {
        let options = if self.options().is_empty() { "default features".to_owned() } else { self.options().join(" ") };
        let cfg: Vec<String> = self.cfg.iter().flat_map(|cfg| [", --cfg ".to_owned(), cfg.clone()]).collect();
        format!("{}, {options}{}", self.target.as_deref().unwrap_or("host target"), cfg.concat())
    }
}

impl<'a> Resolved<'a> {
    /// Works out how the `cfg` reaches every unit the set builds; what can't be carried is an error.
    fn new(root: &Path, set: &'a Set) -> anyhow::Result<Self> {
        let dir = root.join(&set.workspace);
        ensure!(dir.join("Cargo.toml").is_file(), "there is no Cargo.toml in {}", dir.display());
        let given = cfgflags::config(&set.cargo(), &dir, &set.env, set.target.as_deref(), &set.cfg)?;
        let rustflags = given.into_iter().flat_map(|c| ["--config".to_owned(), c]).collect();
        Ok(Resolved { set, dir, rustflags })
    }

    /// `selection` is `--workspace` or `-p` and a name for each crate.
    fn cargo_args(&self, selection: &[String]) -> Vec<String> {
        let mut argv = vec!["--locked".to_owned(), "--all-targets".to_owned()];
        argv.extend(selection.iter().cloned());
        argv.extend(self.set.options());
        if let Some(target) = &self.set.target {
            argv.extend(["--target".to_owned(), target.clone()]);
        }
        argv.extend(self.rustflags.iter().cloned());
        argv
    }

    /// `program` where and as the set runs it.
    fn command(&self, program: impl AsRef<OsStr>) -> Command {
        let mut cmd = process(program);
        cmd.envs(&self.set.env).current_dir(&self.dir).stdin(Stdio::null());
        cmd
    }

    /// What a tool says of itself.
    fn ask(&self, program: impl AsRef<OsStr>, args: &[&str]) -> anyhow::Result<String> {
        let what = format!("{} {}", program.as_ref().display(), args.join(" "));
        let out = self.command(program).args(args).output().with_context(|| format!("start `{what}`"))?;
        ensure!(out.status.success(), "`{what}` failed: {}", String::from_utf8_lossy(&out.stderr).trim_end());
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    /// Cargo's unit graph over `selection`.
    fn unit_graph(&self, selection: &[String]) -> anyhow::Result<Graph> {
        let mut cmd = self.command(self.set.cargo());
        cmd.arg("check").args(self.cargo_args(selection)).args(["-Zunstable-options", "--unit-graph"]);
        // `--unit-graph` is unstable; RUSTC_BOOTSTRAP lets a stable toolchain take it.
        let out = cmd.env("RUSTC_BOOTSTRAP", "1").output().context("start cargo")?;
        ensure!(out.status.success(), "cargo can't say what it builds: {}", String::from_utf8_lossy(&out.stderr).trim_end());
        let graph = serde_json::from_slice(&out.stdout).context("it isn't JSON").and_then(|v| parse_graph(&v));
        graph.context("cargo's unit graph can't be read")
    }
}

/// The units of cargo's `--unit-graph`, as much of each as can change a lint.
struct Unit {
    pkg: String,
    /// Its target's kind and name, as [`target_id`] has them.
    id: String,
    /// The file the target starts at.
    src: PathBuf,
    target: String,
    mode: String,
    profile: String,
    features: Vec<String>,
    /// Built for the machine's own platform, not the set's target: build scripts and procedural macros.
    host: bool,
    /// The target it is built for, if cargo was told one.
    platform: Option<String>,
    deps: Vec<(String, usize)>,
}

struct Graph {
    units: Vec<Unit>,
    roots: Vec<usize>,
}

/// What names a target of a package, the same in a unit graph and in cargo's messages.
fn target_id(target: Option<&Value>) -> String {
    let part = |k: &str| target.and_then(|t| t.get(k)).map_or_else(String::new, Value::to_string);
    format!("{}|{}", part("kind"), part("name"))
}

fn parse_graph(v: &Value) -> anyhow::Result<Graph> {
    let units = v.get("units").and_then(Value::as_array).context("a unit graph has `units`")?;
    let mut out = Vec::with_capacity(units.len());
    for unit in units {
        let text = |p: &str| unit.pointer(p).and_then(Value::as_str).unwrap_or_default().to_owned();
        let mut features: Vec<String> = unit
            .get("features")
            .and_then(Value::as_array)
            .map_or_else(Vec::new, |f| f.iter().filter_map(|f| f.as_str().map(str::to_owned)).collect());
        features.sort();
        let deps = unit.get("dependencies").and_then(Value::as_array).map_or_else(Vec::new, |d| {
            d.iter()
                .filter_map(|d| Some((d.get("extern_crate_name")?.as_str()?.to_owned(), usize::try_from(d.get("index")?.as_u64()?).ok()?)))
                .collect()
        });
        let target = unit.get("target").map_or_else(String::new, |t| {
            let part = |k: &str| t.get(k).map_or_else(String::new, Value::to_string);
            format!("{}|{}|{}|{}", part("kind"), part("crate_types"), part("name"), part("edition"))
        });
        out.push(Unit {
            pkg: text("/pkg_id"),
            id: target_id(unit.get("target")),
            src: PathBuf::from(text("/target/src_path")),
            target,
            mode: text("/mode"),
            // `split_debuginfo` defaults per target and changes no lint.
            profile: unit.get("profile").map_or_else(String::new, |p| {
                let mut p = p.clone();
                if let Some(fields) = p.as_object_mut() {
                    fields.remove("split_debuginfo");
                }
                p.to_string()
            }),
            features,
            host: unit.get("platform").is_none_or(Value::is_null),
            platform: unit.get("platform").and_then(Value::as_str).map(str::to_owned),
            deps,
        });
    }
    // Without `--target` no unit has a platform, and the ones for the target are the machine's too.
    if out.iter().all(|u: &Unit| u.platform.is_none()) {
        for u in &mut out {
            u.host = false;
        }
    }
    let roots = v
        .get("roots")
        .and_then(Value::as_array)
        .map_or_else(Vec::new, |r| r.iter().filter_map(|i| usize::try_from(i.as_u64()?).ok()).collect());
    if out.iter().any(|u| u.deps.iter().any(|(_, i)| *i >= out.len())) || roots.iter().any(|i| *i >= out.len()) {
        bail!("a unit graph names a unit it doesn't have");
    }
    Ok(Graph { units: out, roots })
}

/// A package's name and, for a path package, its directory, from a unit graph's `pkg_id`
/// (`path+file:///dir#1.0.0`, or `path+file:///dir#name@1.0.0` when the directory isn't the name). The directory is
/// a URL's path, so a space in it is `%20` and a `%` is `%25`.
fn package(id: &str) -> (String, Option<PathBuf>) {
    let Some((location, rest)) = id.rsplit_once('#') else { return (id.to_owned(), None) };
    let named = rest.split_once('@').map(|(name, _)| name.to_owned());
    if let Some(dir) = location.strip_prefix("path+file://") {
        let dir = PathBuf::from(percent_decoded(dir));
        let name = named.or_else(|| dir.file_name().map(|n| n.to_string_lossy().into_owned())).unwrap_or_default();
        (name, Some(dir))
    } else {
        // A git source can end in `?rev=...`.
        let url = location.split('?').next().unwrap_or(location);
        let name = named.or_else(|| url.rsplit('/').next().map(str::to_owned)).unwrap_or_default();
        (name, None)
    }
}

/// `text` with each `%XX` as its byte; a `%` that isn't followed by two hex digits stays as it is.
fn percent_decoded(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while let Some(&byte) = bytes.get(at) {
        let decoded = (byte == b'%')
            .then(|| bytes.get(at + 1..at + 3))
            .flatten()
            .and_then(|hex| u8::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok());
        if let Some(decoded) = decoded {
            out.push(decoded);
            at += 3;
        } else {
            out.push(byte);
            at += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

impl Graph {
    /// The crates it lints: the packages of its root units, by name, with their directory.
    fn members(&self) -> BTreeMap<String, PathBuf> {
        self.roots.iter().map(|r| package(&self.units[*r].pkg)).filter_map(|(name, dir)| Some((name, dir?))).collect()
    }

    /// The targets it is built for: cargo's `--target`, else the ones of its configuration, else the machine's.
    fn triples(&self, host: &str) -> BTreeSet<String> {
        let named: BTreeSet<String> = self.units.iter().filter_map(|u| u.platform.clone()).collect();
        if named.is_empty() { BTreeSet::from([host.to_owned()]) } else { named }
    }
}

/// A crate's key in one set.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Key {
    digest: String,
    /// The same, with only what a dependent's check can see of each path package below the crate; `None` when that is no less.
    seen: Option<String>,
    /// The path packages below the crate, by name.
    below: BTreeMap<String, Dependency>,
    /// Whether it holds the target, the cfgs and the environment, all of them.
    sensitive: bool,
    /// Why it can't hold all that the lint reads, so that no stamp says it passed.
    unprovable: Option<&'static str>,
}

/// A path package below a crate.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Dependency {
    /// Its whole source.
    digest: String,
    /// Whether the set lints it, and with that compiles it just as it is below any other crate: then what is wrong with it fails there.
    covered: bool,
}

/// What the keys of a set hold beside the crates' own.
struct Ground {
    base: Base,
    triples: BTreeSet<String>,
    /// The cfgs of the target that a crate without a platform's word can still tell; `None` when any crate can tell the target.
    neutral: Option<String>,
}

/// What a unit and everything below it come to.
#[derive(Clone, Copy)]
struct Below {
    hash: [u8; 32],
    /// The same with only what the unit sees of the path packages below it, and that with only what is seen of its own too.
    sees: [u8; 32],
    seen: [u8; 32],
    /// Whether it may tell the set's cfgs and environment, and the target, from others.
    sensitive: bool,
    platform: bool,
    unprovable: Option<&'static str>,
}

struct Walk<'a> {
    graph: &'a Graph,
    set: &'a Set,
    base: &'a Base,
    done: Vec<Option<Below>>,
}

impl Walk<'_> {
    fn unit(&mut self, i: usize, sources: &mut Sources) -> anyhow::Result<Below> {
        if let Some(done) = self.done[i] {
            return Ok(done);
        }
        let u = &self.graph.units[i];
        // The package's source, and all else but the packages below.
        let (mut own, mut ctx) = (digest(), digest());
        let mut own_seen = None;
        let (name, dir) = package(&u.pkg);
        let (mut sensitive, mut platform, mut unprovable) = (true, true, None);
        if let Some(dir) = dir {
            let source = sources.get(&dir)?;
            feed(&mut ctx, format!("path {name}"));
            own.update(&source.digest);
            // Only what is checked: code that was built runs. A build script says how the crate is compiled.
            let script = u.deps.iter().any(|(_, i)| self.graph.units[*i].mode == "run-custom-build");
            let test = self.base.opens || self.set.cfg.iter().any(|cfg| cfg.contains("test"));
            if u.mode == "check" && !u.host && u.id.contains("lib") && !u.id.contains("proc-macro") && !script && !test {
                own_seen = source.seen(&dir, &u.src).copied();
            }
            // These run, and can read anything.
            if u.mode == "run-custom-build" {
                unprovable = Some("a build script of the repository can read anything");
            } else if u.id.contains("proc-macro") {
                unprovable = Some("a procedural macro of the repository can read anything");
            } else {
                sensitive = source.sensitive(self.set);
                platform = source.platform();
            }
        } else {
            // A package from elsewhere can have another interface under another cfg, and isn't read to find out.
            feed(&mut ctx, &u.pkg);
            let version = u.pkg.rsplit(['#', '@']).next().unwrap_or_default();
            match self.base.locked(&name, version, &u.src) {
                Some(sources) => sources.iter().for_each(|source| feed(&mut ctx, source)),
                None => unprovable = Some("a dependency's source isn't pinned by Cargo.lock and downloaded by cargo"),
            }
        }
        for part in [&u.target, &u.mode, &u.profile, &u.features.join(",")] {
            feed(&mut ctx, part);
        }
        // Built for the target, which the key holds if it matters, or for the machine.
        feed(&mut ctx, if u.host { "host" } else { "target" });
        let mut deps = Vec::new();
        for (extern_name, index) in &u.deps {
            let below = self.unit(*index, sources)?;
            sensitive |= below.sensitive;
            platform |= below.platform;
            unprovable = unprovable.or(below.unprovable);
            deps.push((extern_name, below.hash, below.seen));
        }
        deps.sort();
        let (own, ctx) = (finish(own), finish(ctx));
        let whole = |own: &[u8; 32], seen: bool| {
            let mut whole = digest();
            whole.update(&ctx);
            whole.update(own);
            for (extern_name, hash, below) in &deps {
                feed(&mut whole, extern_name);
                whole.update(if seen { below } else { hash });
            }
            finish(whole)
        };
        let sees = whole(&own, true);
        let shown = own_seen.map_or(sees, |own| whole(&own, true));
        let below = Below { hash: whole(&own, false), sees, seen: shown, sensitive, platform, unprovable };
        self.done[i] = Some(below);
        Ok(below)
    }
}

/// The path packages below the units `roots`, those of the package `pkg`. `None` when two have the same name.
fn dependencies(
    graph: &Graph,
    pkg: &str,
    sources: &mut Sources,
    wanted: &dyn Fn(&str) -> bool,
) -> anyhow::Result<Option<BTreeMap<String, Dependency>>> {
    let mut next: Vec<usize> = graph.roots.iter().copied().filter(|r| graph.units[*r].pkg == pkg).collect();
    let (mut seen, mut dirs) = (BTreeSet::new(), BTreeMap::new());
    let mut out = BTreeMap::new();
    while let Some(i) = next.pop() {
        if !seen.insert(i) {
            continue;
        }
        let unit = &graph.units[i];
        next.extend(unit.deps.iter().map(|(_, i)| *i));
        let (name, Some(dir)) = package(&unit.pkg) else { continue };
        if unit.pkg == pkg {
            continue;
        }
        let digest = sha256::text(&sources.get(&dir)?.digest);
        let covered = wanted(&name) && graph.roots.contains(&i);
        let known = out.entry(name.clone()).or_insert(Dependency { digest, covered });
        known.covered &= covered;
        if dirs.entry(name).or_insert_with(|| dir.clone()) != &dir {
            return Ok(None);
        }
    }
    Ok(Some(out))
}

/// The key in `set` of each crate that `graph` lints and that is `wanted`, by name.
fn crate_keys(
    graph: &Graph,
    set: &Set,
    sources: &mut Sources,
    ground: &Ground,
    wanted: &dyn Fn(&str) -> bool,
) -> anyhow::Result<BTreeMap<String, Key>> {
    let base = &ground.base;
    let mut walk = Walk { graph, set, base, done: vec![None; graph.units.len()] };
    let mut roots: BTreeMap<&str, Vec<Below>> = BTreeMap::new();
    for &root in &graph.roots {
        let pkg = &graph.units[root].pkg;
        if wanted(&package(pkg).0) {
            roots.entry(pkg).or_default().push(walk.unit(root, sources)?);
        }
    }
    let mut keys = BTreeMap::new();
    for (pkg, units) in roots {
        let (name, dir) = package(pkg);
        let dir = dir.with_context(|| format!("{name} is linted and is no path package"))?;
        let all = set.exhaustive || base.sensitive;
        let sensitive = all || units.iter().any(|u| u.sensitive);
        let neutral = ground.neutral.as_ref().filter(|_| !all && !units.iter().any(|u| u.platform));
        let unprovable = base
            .unprovable
            .or_else(|| units.iter().find_map(|u| u.unprovable))
            .or(sources.get(&dir)?.cargo_lints.then_some(inputs::READS_METADATA));
        let mut ctx = digest();
        feed(&mut ctx, KEY_VERSION);
        ctx.update(&base.digest);
        ctx.update(base.clippy(&dir)?);
        if let Some(cfgs) = neutral {
            feed(&mut ctx, "any target");
            feed(&mut ctx, cfgs);
        } else {
            feed(&mut ctx, "target");
            ground.triples.iter().for_each(|triple| feed(&mut ctx, triple));
        }
        feed(&mut ctx, if sensitive { "sensitive" } else { "any cfg" });
        if sensitive {
            feed(&mut ctx, set.cfg.join(","));
            for (k, v) in &set.env {
                feed(&mut ctx, k);
                feed(&mut ctx, v);
            }
        }
        let ctx = finish(ctx);
        let key = |what: &str, of: fn(&Below) -> [u8; 32]| {
            let mut hashes: Vec<[u8; 32]> = units.iter().map(of).collect();
            hashes.sort_unstable();
            let mut key = digest();
            feed(&mut key, what);
            key.update(&ctx);
            for hash in &hashes {
                key.update(hash);
            }
            sha256::text(&finish(key))
        };
        let below = dependencies(graph, pkg, sources, wanted)?;
        let seen = (below.is_some() && units.iter().any(|u| u.sees != u.hash)).then(|| key("seen", |u| u.sees));
        let below = below.unwrap_or_default();
        let sensitive = sensitive && neutral.is_none();
        keys.insert(name, Key { digest: key("whole", |u| u.hash), seen, below, sensitive, unprovable });
    }
    Ok(keys)
}

/// The cfgs in what `rustc --print cfg` says of a target that a crate can tell without a platform's word: neither `unix`, `windows`
/// nor `target_*` (`inputs`). `None` for a target whose primitive types can have another size or alignment than on the others.
fn neutral(printed: &str) -> Option<String> {
    let has = |line: &str| printed.lines().any(|l| l == line);
    let alike = has(r#"target_pointer_width="64""#)
        && has(r#"target_endian="little""#)
        && (has(r#"target_arch="x86_64""#) || has(r#"target_arch="aarch64""#));
    let kept = printed.lines().filter(|l| !matches!(*l, "unix" | "windows") && !l.starts_with("target_"));
    alike.then(|| kept.collect::<Vec<_>>().join("\n"))
}

/// What a set's lint read of each unit, by package and target.
type Read = HashMap<(String, String), UnitRead>;

/// What was read for the crate `name`: the files, by package and path below its directory, of it and of the path packages
/// below it. Or why it can't have a stamp although it passed: something was read that its key doesn't hold, or cargo didn't say.
fn read_for(graph: &Graph, name: &str, read: &Read) -> Result<BTreeSet<(String, PathBuf)>, String> {
    let mut seen = BTreeSet::new();
    let mut next: Vec<usize> = graph.roots.iter().copied().filter(|r| package(&graph.units[*r].pkg).0 == name).collect();
    let mut files = BTreeSet::new();
    while let Some(i) = next.pop() {
        if !seen.insert(i) {
            continue;
        }
        let unit = &graph.units[i];
        next.extend(unit.deps.iter().map(|(_, i)| *i));
        let (package, dir) = package(&unit.pkg);
        // A crate above a build script has no stamp anyway.
        let Some(dir) = dir.filter(|_| unit.mode != "run-custom-build") else { continue };
        let Some(read) = read.get(&(unit.pkg.clone(), unit.id.clone())) else {
            return Err(format!("cargo didn't say what `{package}` read"));
        };
        if let Some(what) = &read.outside {
            return Err(format!("`{package}` read {what}"));
        }
        let dir = dir.canonicalize().unwrap_or(dir);
        files.extend(read.files.iter().filter_map(|f| Some((package.clone(), f.strip_prefix(&dir).ok()?.to_owned()))));
    }
    Ok(files)
}

/// What one set does.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Plan {
    /// Crates to lint here, with their keys.
    lint: BTreeMap<String, String>,
    /// Crates a stamp says passed already, with the stamp's text.
    reused: BTreeMap<String, String>,
    /// Crates that have the same key as one an earlier set lints (or reuses): crate and set.
    same: Vec<(String, String)>,
}

/// Assigns each crate to the first set that reaches its key. `keys` holds each set's crates' keys, in the sets' order; `passed` gives
/// the text of a key's stamp.
fn assign(sets: &[&Set], keys: &[BTreeMap<String, Key>], passed: &dyn Fn(&Key) -> Option<String>) -> Vec<Plan> {
    let mut first: HashMap<&str, &str> = HashMap::new();
    let mut plans = Vec::new();
    for (set, keys) in sets.iter().zip(keys) {
        let mut plan = Plan::default();
        for (name, key) in keys {
            if let Some(earlier) = first.get(key.digest.as_str()).filter(|_| !set.exhaustive) {
                plan.same.push((name.clone(), (*earlier).to_owned()));
                continue;
            }
            first.entry(&key.digest).or_insert(&set.name);
            match key.unprovable.map_or_else(|| passed(key), |_| None) {
                Some(text) => drop(plan.reused.insert(name.clone(), text)),
                None => drop(plan.lint.insert(name.clone(), key.digest.clone())),
            }
        }
        plans.push(plan);
    }
    plans
}

/// The most stamps a directory keeps; the ones used longest ago go first ([`prune`]).
const MAX_STAMPS: usize = 10_000;

/// The text of a key's stamp, a file named by it, if there is one. Its modification time then says that a run used it now.
fn stamped(dir: Option<&Path>, key: &str) -> Option<String> {
    let path = dir?.join(key);
    let text = std::fs::read_to_string(&path).ok()?;
    if let Ok(file) = std::fs::File::options().append(true).open(&path) {
        drop(file.set_modified(std::time::SystemTime::now()));
    }
    Some(text)
}

/// The text of the stamp that says `key` passed: the one with all of its inputs, or else the one with what its lint sees of them.
fn passed(dir: Option<&Path>, key: &Key) -> Option<String> {
    stamped(dir, &key.digest).or_else(|| answers(&stamped(dir, key.seen.as_deref()?)?, &key.below))
}

/// What a stamp for [`Key::seen`] says, if it counts: each package below has the source it had, or is covered. The files such a
/// package read then are left out, as it may not read them now, and its own lint says what it does.
fn answers(text: &str, below: &BTreeMap<String, Dependency>) -> Option<String> {
    let sources: HashMap<&str, &str> = text.lines().filter_map(|line| line.strip_prefix(':')?.split_once('\t')).collect();
    let changed = |name: &str| below.get(name).is_some_and(|now| sources.get(name) != Some(&now.digest.as_str()));
    if below.iter().any(|(name, now)| !now.covered && changed(name)) {
        return None;
    }
    let files = text.lines().filter(|line| !line.starts_with(':') && line.split_once('\t').is_some_and(|(name, _)| !changed(name)));
    Some(files.flat_map(|line| [line, "\n"]).collect())
}

/// The packages below a crate, for the text of its stamp for [`Key::seen`]. No package's name has a `:`.
fn below_text(below: &BTreeMap<String, Dependency>) -> String {
    below.iter().flat_map(|(name, now)| [":", name, "\t", &now.digest, "\n"]).collect()
}

/// Writes a stamp whole or not at all: another run can read it, or write the same one, at any time. Best effort: without it the crate
/// is linted again.
fn write_stamp(dir: &Path, key: &str, text: &str) -> bool {
    let whole = dir.join(format!("{key}.{}", std::process::id()));
    let written =
        std::fs::create_dir_all(dir).and_then(|()| std::fs::write(&whole, text)).and_then(|()| std::fs::rename(&whole, dir.join(key)));
    if written.is_err() {
        drop(std::fs::remove_file(&whole));
    }
    written.is_ok()
}

/// Removes the stamps beyond `max`, the least recently used first (the name breaks a tie). Best effort: a stamp that
/// stays only costs a file.
fn prune(dir: &Path, max: usize) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut stamps: Vec<(std::time::SystemTime, OsString)> =
        entries.filter_map(Result::ok).filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.file_name()))).collect();
    stamps.sort();
    for (_, name) in stamps.iter().take(stamps.len().saturating_sub(max)) {
        drop(std::fs::remove_file(dir.join(name)));
    }
}

/// A stamp's text: a line for each file that was read, its package and its path there. A name with a line break in it is left out,
/// and then nothing says that it was read.
fn stamp_text(files: &BTreeSet<(String, PathBuf)>) -> String {
    let line = |(package, file): &(String, PathBuf)| Some(format!("{package}\t{}\n", file.to_str().filter(|f| !f.contains('\n'))?));
    files.iter().filter_map(line).collect()
}

/// The files a stamp's text names, where the packages of `graph` are now.
fn stamp_files<'t>(text: &'t str, dirs: &'t BTreeMap<String, PathBuf>) -> impl Iterator<Item = PathBuf> + 't {
    let named = text.lines().filter_map(|line| line.split_once('\t'));
    let files = named.filter_map(|(package, file)| Some(dirs.get(package)?.join(file)));
    files.flat_map(|file| [file.canonicalize().ok(), Some(file)]).flatten()
}

/// Stamps the crates of `plan`, which passed, when their keys held all that was linted: `after` is their keys in `graph` made again
/// once cargo had passed (a file edited while it ran is not what the key says was linted), and `read` what rustc read. The keys that
/// say nothing about another set with the same key.
fn stamp(plan: &Plan, after: &BTreeMap<String, Key>, graph: &Graph, read: &Read, stamps: Option<&Path>) -> Vec<String> {
    let mut unproven = Vec::new();
    let mut wrote = false;
    for (name, key) in &plan.lint {
        let Some(of) = after.get(name).filter(|k| k.digest == *key) else {
            say(&format!("   {name}: changed while it was linted, so it will be linted again"));
            unproven.push(key.clone());
            continue;
        };
        let files = read_for(graph, name, read);
        // What was read outside was the same for a set with the same target, cfgs and environment.
        if files.is_err() && !of.sensitive {
            unproven.push(key.clone());
        }
        match of.unprovable.map_or(files, |why| Err(why.to_owned())) {
            Err(why) => say(&format!("   {name}: linted every time: {why}")),
            Ok(files) => {
                let (Some(dir), text) = (stamps, stamp_text(&files)) else { continue };
                wrote |= write_stamp(dir, key, &text);
                if let Some(seen) = &of.seen {
                    wrote |= write_stamp(dir, seen, &format!("{}{text}", below_text(&of.below)));
                }
            }
        }
    }
    // Once, not for each stamp: it reads the whole directory.
    if let Some(dir) = stamps.filter(|_| wrote) {
        prune(dir, MAX_STAMPS);
    }
    unproven
}

/// Cargo's arguments that ask for `names`.
fn select(names: &BTreeSet<String>, members: &Members) -> Vec<String> {
    if names.len() == members.len() {
        return vec!["--workspace".to_owned()];
    }
    names.iter().flat_map(|n| ["-p".to_owned(), n.clone()]).collect()
}

/// What one `cargo clippy` came to.
#[derive(Default)]
struct Linted {
    passed: bool,
    /// The crates that had an error.
    failed: BTreeSet<String>,
    /// Whether the target's standard library isn't there, which says nothing of a crate.
    no_std: bool,
    /// What cargo has of each path package's target, built now or before: its package, target and first file.
    artifacts: Vec<(String, String, PathBuf)>,
    messages: Vec<Value>,
}

impl Linted {
    /// What each unit read, by the dep-info rustc wrote beside its artifact (`lib<name>-<hash>.rmeta`, `<name>-<hash>.d`).
    fn read(&self, set: &Set, base: &Base, sources: &mut Sources) -> anyhow::Result<Read> {
        let mut out = Read::new();
        for (pkg, id, file) in &self.artifacts {
            let Some(dir) = package(pkg).1 else { continue };
            let stem = file.file_stem().map_or_default(|s| s.to_string_lossy().into_owned());
            let dep_info = file.with_file_name(format!("{}.d", stem.strip_prefix("lib").unwrap_or(&stem)));
            let read = match std::fs::read_to_string(&dep_info) {
                Ok(text) => base.read(&dir, &*sources.get(&dir)?, set, &text),
                Err(_) => UnitRead { outside: Some("something: rustc's list of it is missing".to_owned()), ..UnitRead::default() },
            };
            // A library and its tests are one target.
            let known = out.entry((pkg.clone(), id.clone())).or_default();
            known.outside = known.outside.take().or(read.outside);
            known.files.extend(read.files);
        }
        Ok(out)
    }
}

/// Runs `cargo clippy` over `selection` for the set; its diagnostics go to stderr with the crate and the set named. Cargo takes a crate
/// it has linted as fresh although a `clippy.toml` was added, so clippy is also given `configuration` as a cfg nothing reads:
/// cargo lints again when clippy's own arguments change.
fn lint(of: &Resolved<'_>, selection: &[String], configuration: &[u8; 32]) -> anyhow::Result<Linted> {
    let set = of.set;
    let mut cmd = of.command(set.cargo());
    cmd.args(set.program.get(1..).unwrap_or_default()).arg("clippy").args(of.cargo_args(selection));
    cmd.args(["--keep-going", "--message-format=json", "--no-deps", "--", "-D", "warnings"]);
    cmd.args(["--cfg".to_owned(), format!("one_unit_configuration=\"{}\"", sha256::text(configuration))]);
    let mut child = cmd.stdout(Stdio::piped()).spawn().context("start cargo")?;
    let mut linted = Linted::default();
    // A library and its tests say the same.
    let mut shown = BTreeSet::new();
    let describe = set.describe();
    for line in std::io::BufReader::new(child.stdout.take().context("cargo's output")?).split(b'\n') {
        let Ok(message) = serde_json::from_slice::<Value>(&line?) else { continue };
        let pkg = message["package_id"].as_str().unwrap_or_default().to_owned();
        let (name, dir) = package(&pkg);
        match message["reason"].as_str() {
            Some("compiler-message") => {}
            Some(reason @ ("compiler-artifact" | "build-script-executed")) if dir.is_some() => {
                if reason == "compiler-artifact" {
                    let file = message["filenames"][0].as_str().unwrap_or_default();
                    linted.artifacts.push((pkg, target_id(message.get("target")), PathBuf::from(file)));
                }
                linted.messages.push(message);
                continue;
            }
            _ => continue,
        }
        let message = &message["message"];
        let (level, text) = (message["level"].as_str().unwrap_or_default(), message["message"].as_str().unwrap_or_default());
        let no_std = ["core", "std"].iter().any(|krate| text == format!("can't find crate for `{krate}`"));
        linted.no_std |= no_std;
        if level.starts_with("error") && !no_std {
            linted.failed.insert(name.clone());
        }
        let summary = level == "failure-note" || text.starts_with("aborting due to ");
        if let Some(rendered) = message["rendered"].as_str().filter(|r| !summary && shown.insert((name.clone(), (*r).to_owned()))) {
            say(&format!("{}\n   = one-unit: in crate `{name}`, set `{}` ({describe})\n", rendered.trim_end(), set.name));
        }
    }
    linted.passed = child.wait().context("wait for cargo clippy")?.success();
    if linted.no_std {
        // Nothing of such a set is an answer: what fails there can fail for that.
        linted.failed.clear();
    }
    Ok(linted)
}

/// `run` for each of `sets` at the same time.
fn at_once<T: Send>(sets: &[Resolved<'_>], run: impl Fn(usize, &Resolved<'_>) -> anyhow::Result<T> + Sync) -> anyhow::Result<Vec<T>> {
    let run = &run;
    std::thread::scope(|scope| {
        let running: Vec<_> = sets
            .iter()
            .enumerate()
            .map(|(i, set)| scope.spawn(move || run(i, set).with_context(|| format!("the set `{}`", set.set.name))))
            .collect();
        running.into_iter().map(|t| t.join().unwrap_or_else(|_| Err(anyhow::anyhow!("a thread panicked")))).collect()
    })
}

/// What the tools of a set say of themselves and of its workspace.
struct Tools {
    rustc: String,
    clippy: String,
    members: Members,
}

impl Tools {
    fn new(of: &Resolved<'_>) -> anyhow::Result<Self> {
        let (cargo, rustc) = (of.set.cargo(), rustc());
        let [rustc, clippy, metadata] = std::thread::scope(|scope| {
            let rustc = scope.spawn(|| of.ask(&rustc, &["-vV"]));
            let clippy = scope.spawn(|| of.ask(&cargo, &["clippy", "-V"]));
            let metadata = of.ask(&cargo, &["metadata", "--format-version", "1", "--no-deps"]);
            let panicked = |_| Err(anyhow::anyhow!("a thread panicked"));
            anyhow::Ok([rustc.join().unwrap_or_else(panicked)?, clippy.join().unwrap_or_else(panicked)?, metadata?])
        })?;
        let members = serde_json::from_str(&metadata).ok().as_ref().and_then(members).context("cargo metadata printed something else")?;
        Ok(Tools { rustc, clippy, members })
    }
}

/// What the keys of a set hold beside the crates' own: the toolchain, the target and the configuration.
fn ground(of: &Resolved<'_>, graph: &Graph, tools: &Tools) -> anyhow::Result<Ground> {
    let host = tools.rustc.lines().find_map(|l| l.strip_prefix("host: ")).context("rustc names no host")?;
    let triples = graph.triples(host);
    let neutral = match triples.first().filter(|_| triples.len() == 1) {
        Some(triple) => neutral(&of.ask(rustc(), &["--print", "cfg", "--target", triple])?),
        None => None,
    };
    let toolchain = format!("{}{}", tools.rustc, tools.clippy);
    let base = Base::new(&of.dir, of.set, &toolchain, &graph.members().into_values().collect())?;
    Ok(Ground { base, triples, neutral })
}

/// A member of a set's workspace, by its manifest: what it can be asked for.
struct Member {
    features: BTreeSet<String>,
    /// Its dependencies, by the names it uses them by.
    dependencies: BTreeSet<String>,
}

type Members = BTreeMap<String, Member>;

fn members(metadata: &Value) -> Option<Members> {
    let name = |v: &Value| Some(v["name"].as_str()?.to_owned());
    let member = |package: &Value| {
        let features = package["features"].as_object()?.keys().cloned().collect();
        let listed = package["dependencies"].as_array()?.iter();
        let dependencies = listed.map(|dep| dep["rename"].as_str().map(str::to_owned).or_else(|| name(dep))).collect::<Option<_>>()?;
        Some((name(package)?, Member { features, dependencies }))
    };
    metadata["packages"].as_array()?.iter().map(member).collect()
}

/// The crates cargo is asked for, to lint `crates`: it takes a feature only for a package it is asked to build that has it, or for
/// `package/feature` that is the package or uses it, so those are linted too.
fn asked<'a>(set: &Set, crates: impl IntoIterator<Item = &'a String>, members: &Members) -> BTreeSet<String> {
    let mut names: BTreeSet<String> = crates.into_iter().filter(|name| members.contains_key(*name)).cloned().collect();
    if names.is_empty() {
        return names;
    }
    for feature in &set.features {
        let has = |name: &String, member: &Member| match feature.split_once('/') {
            Some((package, _)) => {
                let package = package.trim_end_matches('?');
                if members.contains_key(package) { name == package } else { member.dependencies.contains(package) }
            }
            None => member.features.contains(feature),
        };
        names.extend(members.iter().filter(|(name, member)| has(name, member)).map(|(name, _)| name.clone()));
    }
    names
}

/// What cargo makes of a set before anything is compiled.
struct Known<'a> {
    members: &'a Members,
    /// The crates it is asked for, and the graph and the ground for these.
    selection: BTreeSet<String>,
    graph: Graph,
    ground: Ground,
}

/// `None` for a set with none of the crates that it should lint.
fn know<'a>(of: &Resolved<'_>, tools: &'a Tools) -> anyhow::Result<Option<Known<'a>>> {
    let members = &tools.members;
    let selection = asked(of.set, of.set.crates.as_ref().map_or_else(|| members.keys().collect(), Vec::from_iter), members);
    if selection.is_empty() {
        return Ok(None);
    }
    let graph = of.unit_graph(&select(&selection, members))?;
    let ground = ground(of, &graph, tools)?;
    Ok(Some(Known { members, selection, graph, ground }))
}

/// Lints the crates of each of `sets`, in their order, in the workspace at `root`: see the module's comment. `stamps` is a directory of the
/// caller's that says what passed before. What it does and the diagnostics go to stderr. An error is a set that can't be read,
/// before anything was linted.
pub fn run(root: &Path, sets: &[Set], stamps: Option<&Path>) -> anyhow::Result<Report> {
    ensure!(!sets.is_empty(), "no sets");
    let of: Vec<Resolved<'_>> = sets
        .iter()
        .map(|set| Resolved::new(root, set).with_context(|| format!("the set `{}`", set.name)))
        .collect::<anyhow::Result<_>>()?;
    // Resolving compiles nothing.
    // The tools are a workspace's, unless the set's own variables pick others.
    let same_tools = |a: &Set, b: &Set| (&a.workspace, &a.env, &a.program) == (&b.workspace, &b.env, &b.program);
    let first = |set: &Set| sets.iter().position(|other| same_tools(set, other));
    let tools = at_once(&of, |i, of| if first(of.set) == Some(i) { Tools::new(of).map(Some) } else { Ok(None) })?;
    let known = at_once(&of, |_, of| know(of, first(of.set).and_then(|i| tools[i].as_ref()).context("its tools")?))?;
    let mut sources = Sources::new(
        known.iter().flatten().flat_map(|known| &known.graph.units).filter_map(|u| package(&u.pkg).1),
        of.iter().map(|of| inputs::target_dir(&of.dir, of.set)),
    );
    let mut keys = Vec::new();
    for (set, known) in sets.iter().zip(&known) {
        let wanted = |name: &str| set.crates.as_ref().is_none_or(|c| c.contains(name));
        keys.push(match known {
            Some(known) => crate_keys(&known.graph, set, &mut sources, &known.ground, &wanted)?,
            None => BTreeMap::new(),
        });
    }
    let wanted: BTreeSet<&String> = sets.iter().filter_map(|set| set.crates.as_ref()).flatten().collect();
    let missing: Vec<&str> = wanted.into_iter().filter(|name| !keys.iter().any(|k| k.contains_key(*name))).map(String::as_str).collect();
    ensure!(missing.is_empty(), "no set lints {}", missing.join(", "));

    let plans = assign(&sets.iter().collect::<Vec<_>>(), &keys, &|key| passed(stamps, key));
    let mut report = Report::default();
    // The keys whose lint passed here without saying so for another set with the same key.
    let mut unproven: BTreeSet<String> = BTreeSet::new();
    for (i, mut plan) in plans.into_iter().enumerate() {
        let (of, set, keys, Some(known)) = (&of[i], &sets[i], &keys[i], &known[i]) else { continue };
        let (again, same) = std::mem::take(&mut plan.same).into_iter().partition(|(name, _)| unproven.contains(&keys[name].digest));
        plan.same = same;
        plan.lint.extend(Vec::from_iter(again).into_iter().map(|(name, _): (String, String)| (name.clone(), keys[&name].digest.clone())));
        report.count(set, keys, known, &plan);
        if plan.lint.is_empty() {
            continue;
        }
        let narrowed = narrower(of, known, &plan, &mut sources)?;
        let (selection, graph) = narrowed.as_ref().map_or((&known.selection, &known.graph), |(names, graph)| (names, graph));
        let ground = &known.ground;
        let result = lint(of, &select(selection, known.members), &ground.base.configuration())?;
        if result.passed {
            // What was hashed before cargo ran may not be what it read: hash it all again.
            sources.forget();
            let ground = Ground { base: ground.base.again(set)?, triples: ground.triples.clone(), neutral: ground.neutral.clone() };
            let after = crate_keys(graph, set, &mut sources, &ground, &|name| plan.lint.contains_key(name))?;
            let read = result.read(set, &ground.base, &mut sources)?;
            unproven.extend(stamp(&plan, &after, graph, &read, stamps));
            report.read.extend(read.into_values().flat_map(|unit| unit.files));
            report.messages.extend(result.messages);
        } else if result.failed.is_empty() {
            let why = match &set.target {
                Some(target) if result.no_std => format!("the standard library of {target} isn't installed (rustup target add {target})"),
                _ => "cargo clippy ended without an answer".to_owned(),
            };
            report.unknown.push(format!("set `{}`: {why}", set.name));
        } else {
            report.failed.extend(result.failed.into_iter().map(|name| format!("{name} (set `{}`)", set.name)));
        }
    }
    Ok(report)
}

/// The crates of `plan` alone, with their graph, when that gives each the key it has among all that the set was asked for. Cargo
/// resolves features for the crates it is asked about, so with fewer of them one can get other features, and then its key isn't what
/// would be linted.
fn narrower(of: &Resolved<'_>, known: &Known<'_>, plan: &Plan, sources: &mut Sources) -> anyhow::Result<Option<(BTreeSet<String>, Graph)>> {
    let names = asked(of.set, plan.lint.keys(), known.members);
    if names == known.selection {
        return Ok(None);
    }
    let graph = of.unit_graph(&select(&names, known.members))?;
    let keys = crate_keys(&graph, of.set, sources, &known.ground, &|name| plan.lint.contains_key(name))?;
    let alike = plan.lint.iter().all(|(name, key)| keys.get(name).is_some_and(|k| k.digest == *key));
    Ok(alike.then_some((names, graph)))
}

impl Report {
    /// Counts what `set` does, and says it.
    fn count(&mut self, set: &Set, keys: &BTreeMap<String, Key>, known: &Known<'_>, plan: &Plan) {
        let real = |(name, dir): (String, PathBuf)| Some((name, dir.canonicalize().ok()?));
        let linted = known.graph.members().into_iter().filter(|(name, _)| keys.contains_key(name));
        self.crates.insert(set.name.clone(), linted.filter_map(real).map(|(_, dir)| dir).collect());
        let dirs: BTreeMap<String, PathBuf> =
            known.graph.units.iter().map(|u| package(&u.pkg)).filter_map(|(name, dir)| real((name, dir?))).collect();
        self.read.extend(plan.reused.values().flat_map(|text| stamp_files(text, &dirs)));
        self.targets.extend(known.ground.triples.iter().cloned());
        let [linted, reused, same] = [plan.lint.len(), plan.reused.len(), plan.same.len()];
        self.linted += linted;
        self.reused += reused;
        self.same += same;
        say(&format!(
            "one-unit: clippy set `{}` ({}): {linted} to lint, {reused} passed before with these inputs, {same} the same as in an earlier set",
            set.name,
            set.describe(),
        ));
        for (name, earlier) in &plan.same {
            say(&format!("   {name}: same inputs as in set `{earlier}`"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(digest: &str, unprovable: Option<&'static str>) -> Key {
        Key { digest: digest.to_owned(), seen: None, below: BTreeMap::new(), sensitive: false, unprovable }
    }

    #[test]
    fn a_stamp_for_what_is_seen_counts_when_what_changed_is_linted_too() {
        let below = |of: &[(&str, &str, bool)]| -> BTreeMap<String, Dependency> {
            of.iter().map(|&(name, digest, covered)| (name.to_owned(), Dependency { digest: digest.to_owned(), covered })).collect()
        };
        let text = below_text(&below(&[("a", "1", false), ("b", "2", false)])) + "app\tsrc/lib.rs\na\tsrc/lib.rs\nb\tsrc/lib.rs\n";
        let all = Some("app\tsrc/lib.rs\na\tsrc/lib.rs\nb\tsrc/lib.rs\n");
        assert_eq!(answers(&text, &below(&[("a", "1", false), ("b", "2", false)])).as_deref(), all);
        assert_eq!(answers(&text, &below(&[("a", "3", false), ("b", "2", true)])), None, "nothing says that `a` still compiles");
        let without = Some("app\tsrc/lib.rs\nb\tsrc/lib.rs\n");
        assert_eq!(answers(&text, &below(&[("a", "3", true), ("b", "2", false)])).as_deref(), without, "`a` may not read it now");
        assert_eq!(answers(&text, &below(&[("a", "1", false), ("c", "2", false)])), None, "one the stamp doesn't name");
    }

    #[test]
    fn a_crate_is_linted_in_the_first_set_that_has_its_key() {
        let set = |name: &str, exhaustive| Set { name: name.into(), exhaustive, ..Set::default() };
        let sets = [set("a", false), set("b", false), set("all", true)];
        let keys = [
            BTreeMap::from([("app".into(), key("1", None)), ("old".into(), key("2", None)), ("script".into(), key("3", Some("why")))]),
            BTreeMap::from([("app".into(), key("1", None)), ("old".into(), key("4", None))]),
            BTreeMap::from([("app".into(), key("1", None))]),
        ];
        let passed = |key: &Key| ["2", "3"].contains(&key.digest.as_str()).then(String::new);
        let plans = assign(&sets.iter().collect::<Vec<_>>(), &keys, &passed);
        let lint = |names: &[(&str, &str)]| names.iter().map(|(n, k)| ((*n).to_owned(), (*k).to_owned())).collect::<BTreeMap<_, _>>();
        // A stamp can't answer for `script`, whatever it says.
        assert_eq!(plans[0].lint, lint(&[("app", "1"), ("script", "3")]));
        assert_eq!(plans[0].reused, lint(&[("old", "")]));
        assert_eq!((&plans[1].lint, &plans[1].same), (&lint(&[("old", "4")]), &vec![("app".to_owned(), "a".to_owned())]));
        assert_eq!(plans[2].lint, lint(&[("app", "1")]), "an exhaustive set lints what another did");
    }

    #[test]
    fn a_package_has_its_name_and_its_decoded_directory() {
        for (id, name, dir) in [
            ("path+file:///w/app#0.1.0", "app", Some("/w/app")),
            ("path+file:///w/dir#app@0.1.0", "app", Some("/w/dir")),
            ("path+file:///w/a%20b%25/x#0.1.0", "x", Some("/w/a b%/x")),
            ("path+file:///w/100%/x#0.1.0", "x", Some("/w/100%/x")),
            ("registry+https://example.com/index#serde@1.0.0", "serde", None),
            ("git+https://example.com/x/dep?rev=a#1.0.0", "dep", None),
        ] {
            assert_eq!(package(id), (name.to_owned(), dir.map(PathBuf::from)), "{id}");
        }
    }

    #[test]
    fn a_unit_graph_that_makes_no_sense_is_an_error() {
        for bad in [
            serde_json::json!({}),
            serde_json::json!({"units": [], "roots": [0]}),
            serde_json::json!({"units": [{"pkg_id": "a", "dependencies": [{"extern_crate_name": "b", "index": 1}]}], "roots": [0]}),
        ] {
            assert!(parse_graph(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn only_targets_with_the_same_primitive_types_share_a_key() {
        let cfgs = |arch: &str, width: &str| {
            format!(
                "panic=\"unwind\"\ntarget_arch=\"{arch}\"\ntarget_endian=\"little\"\ntarget_os=\"x\"\ntarget_pointer_width=\"{width}\"\nunix"
            )
        };
        assert_eq!(neutral(&cfgs("x86_64", "64")).as_deref(), Some("panic=\"unwind\""));
        assert_eq!(neutral(&cfgs("x86_64", "64")), neutral(&cfgs("aarch64", "64").replace("unix", "windows")));
        assert_ne!(neutral(&cfgs("x86_64", "64")), neutral(&cfgs("x86_64", "64").replace("unwind", "abort")));
        for (arch, width) in [("x86", "32"), ("x86_64", "32"), ("riscv64", "64")] {
            assert_eq!(neutral(&cfgs(arch, width)), None, "{arch} {width}");
        }
    }

    #[test]
    fn a_stamp_names_the_files_from_their_packages_directory() {
        let files = BTreeSet::from([("app".to_owned(), "src/a b.rs".into()), ("app".to_owned(), "src/a\nb.rs".into())]);
        let text = stamp_text(&files);
        assert_eq!(text, "app\tsrc/a b.rs\n");
        let dirs = BTreeMap::from([("app".to_owned(), PathBuf::from("/moved/app"))]);
        assert_eq!(stamp_files(&text, &dirs).collect::<Vec<_>>(), [Path::new("/moved/app/src/a b.rs")]);
        assert_eq!(stamp_files("gone\tsrc/lib.rs\nno tab", &dirs).count(), 0);
    }
}
