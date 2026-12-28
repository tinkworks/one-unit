//! `one-unit rustdoc`: the lints `cargo doc` reports, for the crates a change reaches, without its output.
//!
//! `cargo doc --no-deps` renders every crate's HTML into one directory, and each rustdoc takes a lock on `target/doc/.lock`
//! while it merges its part of the shared search index: on a large workspace the crates wait for each other with the CPU
//! idle. The check needs the lints, not the HTML. So the cargo this starts has `RUSTDOC` naming this binary and
//! [`WRAP_ENV`] set, and for each crate [`wrap`] runs rustdoc itself:
//!
//! - **No output, so no lock.** `--output-format json --emit=dep-info=<file>`: every link and doc comment is checked, so
//!   every lint runs, and nothing is written but the dep-info.
//! - **Both lint sets.** Once as cargo asked and once more with `--document-private-items`, at the same time: the second
//!   lints the docs of private items too. A diagnostic both report is printed once.
//! - **Reuse.** A crate that passed is recorded, and answers at once while the record holds, even when a checkout made every
//!   mtime new, which is all cargo looks at.
//!
//! # When it may say "passed"
//!
//! Only when every documented target of every crate the change reaches (`affected`'s answer, with its limits), or of every
//! crate that was named, has *in this run* said one of:
//!
//! 1. **Linted now.** Both passes ended with 0, both read the same bytes of every file, and those are the bytes on disk after
//!    the passes.
//! 2. **Recorded.** An earlier run was such a pass, with the same rustdoc, the same arguments (features, `--cfg`s, lint levels
//!    and target are among them) and the same bytes of every crate it was given, and every file and environment variable that
//!    pass read is as it was then. So is what the crate's `reads` lists, and no file was added that rustc would now take for one
//!    of the crate's modules.
//!
//! And, with a base, only when each changed file is in a crate that was linted, and a changed source file was read by one of
//! the passes, or is gone and nothing may still name it (`repo::gone_but_named`; a crate whose file may is linted too). Anything else is "can't tell" (125) with its reason: a crate with nothing to document, a target that cargo left
//! out, a crate that doesn't compile below one of them, a file that changed while it was read, cargo or rustdoc ending some other
//! way. A lint that fails is 1, whatever else can't be told. What holds each part up:
//!
//! - **Cargo doesn't answer for rustdoc.** It would call a crate fresh by mtimes, and by what `cargo doc` did with the same
//!   flags, which is one pass and not two. So each run has a `--cfg` of its own in `RUSTDOCFLAGS` ([`RUN_CFG`], which the
//!   wrapper takes out again): cargo then starts the wrapper for every crate, every time, and each leaves a [`Report`]. Cargo has
//!   one fingerprint for both, so nothing piles up, and the next `cargo doc` renders again what was linted here. The pages of the
//!   last one stay until then: this cargo has a target directory of its own, and shares only the build directory.
//! - **No mtime says that a file is the same.** rustc's dep-info has the SHA-256 of each module as it was read. What a macro
//!   such as `include_str!` read is hashed only when the dep-info is written, so such a file also has to be older than the pass,
//!   by its ctime, which nobody can set back, with [`SETTLED`] for a clock that counts in seconds. If it isn't, the
//!   crate is linted once more, with the file's hash taken before.
//! - **No more than `cargo doc` would pass.** The output needs `RUSTC_BOOTSTRAP=1`, which would also let `#![feature]` through
//!   where rustc wouldn't, so there no feature is allowed ([`allows_features`]).
//! - **A report is one target's.** It counts for the package, the crate's name, its kind (a program or a library), the root file and
//!   the `--target` it was made for: two targets can share a file. Every report of a target must have passed, for each `--target`.
//!
//! # The environment
//!
//! What the toolchain reads (from the names in the binaries of 1.100.1 and cargo's documentation), and what becomes of it. The
//! wrapper sees what cargo gives it, so `[env]` in cargo's configuration is in this too.
//!
//! - **In the record's key** ([`in_key`]), set or not, because rustc, rustdoc or a macro can act on it and nothing in the dep-info
//!   says so:
//!   - every `RUST*`: `RUSTC_BOOTSTRAP`, `RUSTC_FORCE_RUSTC_VERSION`, `RUSTC_OVERRIDE_VERSION_STRING`, `RUST_MIN_STACK`,
//!     `RUSTUP_TOOLCHAIN`, `RUSTFLAGS`, the logs, and what a later version adds;
//!   - every `CARGO*`: the `CARGO_PKG_*` and other variables of the crate, profiles, configuration;
//!   - `SOURCE_DATE_EPOCH`, `SDKROOT` and every `*_DEPLOYMENT_TARGET`.
//! - **Out of the key**: `CARGO_MAKEFLAGS` (the job server's file descriptors), `RUST_RECURSION_COUNT` (how deep rustup is),
//!   `CARGO_TERM_*` (colors) and `*_TOKEN` (secrets, which change on their own).
//! - **Ours for cargo, and the user's again for rustdoc**, for the key and for a macro that reads one ([`OURS`]): `RUSTDOC`,
//!   `RUSTDOCFLAGS`, `CARGO_TARGET_DIR`, `CARGO_BUILD_BUILD_DIR`.
//! - **Removed for cargo**, as it goes before `RUSTDOCFLAGS`: `CARGO_ENCODED_RUSTDOCFLAGS`. Rustdoc gets it back too.
//! - **Not looked at by cargo then**, as those go first: `CARGO_BUILD_RUSTDOC`, `CARGO_BUILD_RUSTDOCFLAGS`,
//!   `CARGO_TARGET_<triple>_RUSTDOCFLAGS`, `CARGO_BUILD_TARGET_DIR`.
//! - **Cargo's alone, and in what it passes on**: the other `CARGO_*`, `RUSTC` and the wrappers reach rustdoc as arguments or as
//!   other bytes of the crates it is given. `CARGO_BUILD_TARGET` also widens the graph, as `--target` does; a `build.target` that the
//!   graph wasn't asked for is 125.
//! - **125**: `RUST_TARGET_PATH`, where rustc looks for target specifications that nothing lists, and a crate that reads
//!   `RUSTC_BOOTSTRAP` itself, unless it is `1` as in the passes. A specification given as `--target <file>.json` is in the key by
//!   its bytes.
//! - **Any other variable** is in the record if the crate reads it with `env!` or `option_env!`. One that a macro reads without
//!   telling rustc isn't, as with files. `PATH`, `TMPDIR`, the locale and the terminal change no lint.
//!
//! What it can't see: a file or variable that a macro reads without telling rustc, unless `reads` names it (cargo can't see it either), and a
//! whole directory swapped for another while a file in it is read by `include_str!`.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::hash::{BuildHasher, DefaultHasher, Hash, Hasher, RandomState};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

use anyhow::Context;
use serde_json::Value;

use crate::repo::{Documentable, Documents, Target};
use one_unit::sha256;

/// The environment variable that makes `one-unit` act as `rustdoc` for cargo, set only on the cargo it starts. It names the
/// directory of the run ([`RunDir`]).
pub(crate) const WRAP_ENV: &str = "ONE_UNIT_RUSTDOC_WRAPPER";

/// The `--cfg` that is different in each run. Only cargo sees it.
const RUN_CFG: &str = "one_unit_run";

/// Bumped when what a record means changes, so older ones are never read.
const RECORD_VERSION: &str = "3";

/// The variables that are different for the cargo this starts than for its user.
const OURS: [&str; 5] = ["RUSTDOC", "RUSTDOCFLAGS", "CARGO_ENCODED_RUSTDOCFLAGS", "CARGO_TARGET_DIR", "CARGO_BUILD_BUILD_DIR"];

/// The environment of the real rustdoc: what cargo gave the wrapper, with the user's own values of [`OURS`].
type Environment = BTreeMap<OsString, OsString>;

/// How long before a pass a file must have been left alone to count as not touched since: more than the second that some file
/// systems count in.
const SETTLED: Duration = Duration::from_secs(3);

/// What one documented target came to. A wrapper that can't even say this leaves no report, and fails.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Report {
    /// The package's directory and the target's root file, canonical.
    pub(crate) package: PathBuf,
    pub(crate) src: PathBuf,
    pub(crate) crate_name: String,
    pub(crate) program: bool,
    /// What `--target` said, if anything.
    pub(crate) triple: Option<String>,
    pub(crate) outcome: Outcome,
    /// Every file rustdoc read for it, absolute. Empty unless it passed.
    pub(crate) read: Vec<PathBuf>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    Passed,
    Failed,
    Unsettled,
}

impl Outcome {
    const fn name(self) -> &'static str {
        match self {
            Self::Passed => "passed",
            Self::Failed => "failed",
            Self::Unsettled => "unsettled",
        }
    }
}

/// The directory a run and its wrappers talk through: `run.json` for them, and a report from each. Gone when this is dropped.
struct RunDir(PathBuf);

impl Drop for RunDir {
    fn drop(&mut self) {
        drop(std::fs::remove_dir_all(&self.0));
    }
}

/// Runs `cargo doc --no-deps` on `packages` with `extra` cargo arguments, as above: whether cargo passed, and the reports.
pub(crate) fn run(packages: &[String], extra: &[OsString], documents: &Documents) -> anyhow::Result<(bool, Vec<Report>)> {
    let exe = std::env::current_exe().context("can't tell, can't find one-unit's own path")?;
    let nonce = format!("{:016x}", RandomState::new().build_hasher().finish());
    let ours = documents.target.join("one-unit-rustdoc");
    let dir = RunDir(ours.join(format!("run-{nonce}")));
    std::fs::create_dir_all(&dir.0).with_context(|| format!("can't tell, can't create {}", dir.0.display()))?;
    let reads: BTreeMap<String, &Vec<String>> =
        documents.packages.iter().filter(|p| !p.reads.is_empty()).map(|p| (p.dir.display().to_string(), &p.reads)).collect();
    let mut environment = BTreeMap::new();
    for name in OURS {
        let value = std::env::var_os(name).map(OsString::into_string);
        environment.insert(name, value.transpose().map_err(|_| anyhow::anyhow!("can't tell, {name} isn't UTF-8"))?);
    }
    let told = serde_json::json!({ "environment": environment, "reads": reads });
    std::fs::write(dir.0.join("run.json"), told.to_string()).context("can't tell, can't write to the target directory")?;

    let mut cmd = crate::cargo();
    cmd.args(["doc", "--no-deps", "--keep-going"]);
    for package in packages {
        cmd.args(["-p", package]);
    }
    cmd.args(extra).env("RUSTDOC", exe).env(WRAP_ENV, &dir.0);
    // Cargo reads this one first, and then not ours.
    cmd.env_remove("CARGO_ENCODED_RUSTDOCFLAGS").env("RUSTDOCFLAGS", format!("-D warnings --cfg {RUN_CFG}=\"{nonce}\""));
    // Cargo removes the pages of a crate before it starts rustdoc: not the user's. What it builds for them is shared.
    cmd.env("CARGO_TARGET_DIR", ours.join("target")).env("CARGO_BUILD_BUILD_DIR", &documents.build);
    let passed = cmd.stdin(Stdio::null()).status().context("start cargo")?.success();

    let mut reports = Vec::new();
    for entry in std::fs::read_dir(&dir.0).context("can't tell, can't read the reports")? {
        let path = entry?.path();
        if path.extension().is_some_and(|e| e == "report") {
            let text = std::fs::read_to_string(&path).context("can't tell, can't read a report")?;
            reports.push(Report::read(&text).context("can't tell, a report isn't one")?);
        }
    }
    Ok((passed, reports))
}

/// The answer for `packages` from what cargo and the wrappers said: whether every lint passed, or why that can't be told.
pub(crate) fn verdict(cargo_passed: bool, reports: &[Report], packages: &[&Documentable]) -> Result<bool, String> {
    if reports.iter().any(|r| r.outcome == Outcome::Failed) {
        return Ok(false);
    }
    if !cargo_passed {
        return Err("cargo failed, and not on a doc lint: see above".to_owned());
    }
    // Every `--target` that cargo was given, by argument, variable or configuration.
    let host_only = |r: &&Report| packages.iter().any(|p| p.targets.iter().any(|t| t.host_only && r.is_of(p, t)));
    let triples: BTreeSet<Option<&str>> = reports.iter().filter(|r| !host_only(r)).map(|r| r.triple.as_deref()).collect();
    let mut reasons = Vec::new();
    for package in packages {
        if package.targets.is_empty() {
            reasons.push(format!("cargo documents nothing of {}", package.name));
        }
        for target in &package.targets {
            let label = &target.label;
            let of_it: Vec<&Report> = reports.iter().filter(|r| r.is_of(package, target)).collect();
            // A binary and an example can be alike in all that a report has, and then there are two.
            let alike = package
                .targets
                .iter()
                .filter(|t| Target { label: String::new(), ..(*t).clone() } == Target { label: String::new(), ..target.clone() });
            let alike = alike.count();
            let wanted = if target.host_only { of_it.iter().map(|r| r.triple.as_deref()).collect() } else { triples.clone() };
            if of_it.is_empty() || wanted.iter().any(|triple| of_it.iter().filter(|r| r.triple.as_deref() == *triple).count() < alike) {
                reasons.push(format!("cargo didn't document {label} of {} (a feature it requires is off?)", package.name));
            } else if of_it.iter().any(|r| r.outcome != Outcome::Passed) {
                reasons.push(format!("files of {label} changed while it was linted"));
            }
        }
    }
    if reasons.is_empty() { Ok(true) } else { Err(reasons.join("; ")) }
}

impl Report {
    fn is_of(&self, package: &Documentable, target: &Target) -> bool {
        self.package == package.dir && self.src == target.src && self.crate_name == target.crate_name && self.program == target.program
    }

    fn read(text: &str) -> Option<Self> {
        let value: Value = serde_json::from_str(text).ok()?;
        let text = |key: &str| value[key].as_str().map(str::to_owned);
        Some(Self {
            package: text("package")?.into(),
            src: text("src")?.into(),
            crate_name: text("crate")?,
            program: value["program"].as_bool()?,
            triple: text("triple"),
            outcome: [Outcome::Passed, Outcome::Failed, Outcome::Unsettled].into_iter().find(|o| value["outcome"] == o.name())?,
            read: value["read"].as_array()?.iter().map(|f| f.as_str().map(PathBuf::from)).collect::<Option<_>>()?,
        })
    }

    fn text(&self) -> String {
        serde_json::json!({
            "package": self.package,
            "src": self.src,
            "crate": self.crate_name,
            "program": self.program,
            "triple": self.triple,
            "outcome": self.outcome.name(),
            "read": self.read,
        })
        .to_string()
    }
}

/// What `one-unit` does when cargo runs it as `rustdoc`; `None` when it isn't ([`WRAP_ENV`] is not set).
pub(crate) fn wrapper() -> Option<u8> {
    let run = PathBuf::from(std::env::var_os(WRAP_ENV)?);
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let code = told(&run).and_then(|told| {
        let env = &environment(std::env::vars_os(), &told);
        if args.iter().any(|a| a == "--crate-name") {
            let text = args.iter().map(|a| a.to_str().map(str::to_owned)).collect::<Option<Vec<_>>>();
            return wrap(env, &text.context("an argument for rustdoc isn't UTF-8")?, &run, &told);
        }
        // `rustdoc -vV`, and anything this doesn't know: the real one, as it was asked.
        Ok(real(env, &args).status().context("start rustdoc")?.code().unwrap_or(2))
    });
    Some(match code {
        Ok(code) => u8::try_from(code).unwrap_or(1),
        Err(error) => {
            crate::say(&format!("{error:#}"));
            2
        }
    })
}

fn told(run: &Path) -> anyhow::Result<Value> {
    let text = std::fs::read_to_string(run.join("run.json")).context("can't read what the run is")?;
    serde_json::from_str(&text).context("can't read what the run is")
}

/// `vars` without this wrapper's, so nothing that rustdoc starts is a wrapper too, and with the user's own [`OURS`].
fn environment(vars: impl Iterator<Item = (OsString, OsString)>, told: &Value) -> Environment {
    let mut env: Environment = vars.filter(|(name, _)| name != WRAP_ENV && !OURS.iter().any(|ours| name == ours)).collect();
    env.extend(OURS.iter().filter_map(|name| Some(((*name).into(), told["environment"][*name].as_str()?.into()))));
    env
}

fn value<'a>(env: &'a Environment, name: &str) -> Option<&'a OsString> {
    env.get(std::ffi::OsStr::new(name))
}

/// The real rustdoc, in `env`.
fn real(env: &Environment, args: &[OsString]) -> Command {
    let mut cmd = Command::new(value(env, "RUSTDOC").map_or_else(|| "rustdoc".into(), Clone::clone));
    cmd.args(args).env_clear().envs(env).stdin(Stdio::null());
    cmd
}

/// Whether a variable is in a record's key: the list is in this module's docs.
fn in_key(name: &str) -> bool {
    let alone = ["CARGO_MAKEFLAGS", "RUST_RECURSION_COUNT"].contains(&name) || name.starts_with("CARGO_TERM_") || name.ends_with("_TOKEN");
    let read = ["RUST", "CARGO"].iter().any(|start| name.starts_with(start)) || name.ends_with("_DEPLOYMENT_TARGET");
    !alone && (read || ["SOURCE_DATE_EPOCH", "SDKROOT"].contains(&name))
}

/// Whether rustc lets `#![feature]` through in this crate, by its `-vV` and `RUSTC_BOOTSTRAP`: `1` or the crate's name in a list
/// allows it, `-1` forbids it, and with anything else it is the toolchain's to say.
fn allows_features(version: &str, bootstrap: Option<&str>, crate_name: &str) -> bool {
    match bootstrap {
        Some(value) if value == "1" || value.split(',').any(|name| name == crate_name) => true,
        Some("-1") => false,
        _ => ["-nightly", "-dev"].iter().any(|channel| version.lines().next().is_some_and(|line| line.contains(channel))),
    }
}

/// How one `rustdoc` ended.
struct Pass {
    code: i32,
    stdout: String,
    stderr: String,
}

/// One crate: its lints in both sets, or the record that it passed. Reports which.
fn wrap(env: &Environment, args: &[String], run: &Path, told: &Value) -> anyhow::Result<i32> {
    let args = &without_run(args);
    let version = real(env, &["-vV".into()]).output().context("start rustdoc")?;
    anyhow::ensure!(version.status.success(), "rustdoc doesn't say its version");
    let version = String::from_utf8_lossy(&version.stdout);
    anyhow::ensure!(value(env, "RUST_TARGET_PATH").is_none(), "RUST_TARGET_PATH is set, and what rustc reads there can't be told");
    let key = key(args, &version, env);
    // Beside the run, so that `cargo clean` takes the records with it.
    let cache = run.parent().context("the run has no directory")?;

    let root = root_file(args).context("cargo named no file to document")?;
    let src = Path::new(root).canonicalize().with_context(|| format!("can't find {root}"))?;
    let here = std::env::current_dir().context("no current directory")?;
    let package = std::env::var("CARGO_MANIFEST_DIR").context("cargo named no package")?;
    // As the run wrote it: canonical.
    let package = Path::new(&package).canonicalize().context("can't find the package")?;
    let crate_name = given(args, "--crate-name").next().context("cargo named no crate")?;
    let report = |outcome: Outcome, files: &[String]| {
        let report = Report {
            package: package.clone(),
            src: src.clone(),
            crate_name: crate_name.to_owned(),
            program: given(args, "--crate-type").any(|kind| kind == "bin"),
            triple: given(args, "--target").next().map(str::to_owned),
            outcome,
            read: files.iter().map(|f| here.join(f)).collect(),
        };
        std::fs::write(run.join(format!("{key}.report")), report.text()).context("can't write the report")
    };
    let listed: Vec<PathBuf> = told["reads"][&*package.to_string_lossy()]
        .as_array()
        .map_or(&[][..], Vec::as_slice)
        .iter()
        .filter_map(|path| Some(package.join(path.as_str()?)))
        .collect();

    let record = cache.join(&key);
    if let Some(files) = fresh(&record, &listed, env) {
        report(Outcome::Passed, &files)?;
        return Ok(0);
    }

    let bootstrap = value(env, "RUSTC_BOOTSTRAP").and_then(|value| value.to_str());
    let stable = !allows_features(&version, bootstrap, crate_name);
    let mut before = None;
    // A second time for a file that may have changed while it was read: now what it held before is known.
    for _ in 0..2 {
        let listed_before = listing(&listed);
        let start = SystemTime::now();
        let (passes, depfiles) = both(env, args, &run.join(&key), stable)?;
        let passes: Vec<&Pass> = passes.iter().collect();
        let (stdout, stderr) = merge(&passes);
        let code = passes.iter().map(|p| p.code).find(|c| *c != 0).unwrap_or(0);
        if code != 0 {
            print!("{stdout}");
            eprint!("{stderr}");
            // Another code is rustdoc itself that broke, and that says nothing of the crate.
            if passes.iter().any(|p| p.code == 1) {
                report(Outcome::Failed, &[])?;
            }
            return Ok(code);
        }
        let mut seen = Seen::default();
        for depfile in &depfiles {
            seen.read(&std::fs::read_to_string(depfile).context("can't read rustdoc's dep-info")?);
        }
        let reads_bootstrap = seen.env.contains_key("RUSTC_BOOTSTRAP") && bootstrap != Some("1");
        anyhow::ensure!(!reads_bootstrap, "{crate_name} reads RUSTC_BOOTSTRAP, which is 1 here and not for cargo doc");
        let now = Disk::read(&seen, root);
        if seen.settled(&now, before.as_ref(), start) && listing(&listed) == listed_before {
            print!("{stdout}");
            eprint!("{stderr}");
            // A record that can't be written only means the next run lints this crate again.
            drop(write_record(&record, &seen, &now, &listed_before));
            report(Outcome::Passed, &seen.files.keys().cloned().collect::<Vec<_>>())?;
            return Ok(0);
        }
        before = Some(now);
    }
    report(Outcome::Unsettled, &[])?;
    Ok(0)
}

/// Both passes at the same time, or one if cargo's arguments already ask for the private items, and the dep-info of each.
fn both(env: &Environment, args: &[String], scratch: &Path, stable: bool) -> anyhow::Result<(Vec<Pass>, Vec<PathBuf>)> {
    let private = args.iter().any(|a| a == "--document-private-items");
    let kinds = if private { &[false][..] } else { &[false, true] };
    let passes = std::thread::scope(|scope| {
        let started: Vec<_> = kinds
            .iter()
            .map(|&private| {
                let out = scratch.with_extension(if private { "private" } else { "plain" });
                scope.spawn(move || one_pass(env, args, &out, private, stable))
            })
            .collect();
        started.into_iter().map(|t| t.join().unwrap_or_else(|_| Err(anyhow::anyhow!("a rustdoc thread panicked")))).collect::<Vec<_>>()
    });
    let passes: Vec<(Pass, PathBuf)> = passes.into_iter().collect::<anyhow::Result<_>>()?;
    Ok(passes.into_iter().unzip())
}

/// cargo's arguments without [`RUN_CFG`].
fn without_run(args: &[String]) -> Vec<String> {
    let ours = |arg: &String| arg.strip_prefix(RUN_CFG).is_some_and(|rest| rest.starts_with('='));
    let drop = |i: usize| ours(&args[i]) || (args[i] == "--cfg" && args.get(i + 1).is_some_and(ours));
    (0..args.len()).filter(|&i| !drop(i)).map(|i| args[i].clone()).collect()
}

/// The values given for a flag, as `--flag value` or `--flag=value`.
fn given<'a>(args: &'a [String], flag: &str) -> impl Iterator<Item = &'a str> {
    args.iter().enumerate().filter_map(move |(i, arg)| {
        let rest = arg.strip_prefix(flag)?;
        if rest.is_empty() { args.get(i + 1).map(String::as_str) } else { rest.strip_prefix('=') }
    })
}

/// The target's root file: cargo puts it behind the crate's name.
fn root_file(args: &[String]) -> Option<&str> {
    let at = args.iter().position(|a| a == "--crate-name")?;
    args.get(at.checked_add(2)?).map(String::as_str).filter(|root| !root.starts_with('-'))
}

/// rustdoc's arguments for one pass: cargo's, with the output elsewhere and nothing rendered.
fn pass_args(args: &[String], out: &Path, private: bool, stable: bool) -> Vec<String> {
    let mut given = Vec::with_capacity(args.len() + 8);
    let mut skip = false;
    for arg in args {
        if std::mem::take(&mut skip) {
            continue;
        }
        if arg == "-o" || arg == "--out-dir" {
            skip = true;
        } else {
            given.push(arg.clone());
        }
    }
    given.extend(["-Zunstable-options", "--output-format", "json"].map(str::to_owned));
    // With only dep-info to emit, rustdoc still checks everything and writes nothing else.
    given.push(format!("--emit=dep-info={}", depfile(out).display()));
    given.push("-Zchecksum-hash-algorithm=sha256".to_owned());
    if stable {
        given.push("-Zallow-features=".to_owned());
    }
    given.extend(["-o".to_owned(), out.display().to_string()]);
    if private {
        given.push("--document-private-items".to_owned());
    }
    given
}

fn depfile(out: &Path) -> PathBuf {
    let mut name = out.as_os_str().to_owned();
    name.push(".d");
    name.into()
}

fn one_pass(env: &Environment, args: &[String], out: &Path, private: bool, stable: bool) -> anyhow::Result<(Pass, PathBuf)> {
    let given: Vec<OsString> = pass_args(args, out, private, stable).into_iter().map(OsString::from).collect();
    // Flags that aren't stable, on the stable toolchain the repository pins.
    let ended = real(env, &given).env("RUSTC_BOOTSTRAP", "1").output().context("start rustdoc")?;
    // It can't hash an included file with a space in its name, and says so; `Seen` does without.
    let stderr = String::from_utf8_lossy(&ended.stderr);
    let stderr = stderr.lines().filter(|line| !line.contains("failed to compute checksum, omitting it from dep-info"));
    let pass = Pass {
        // 2, as for this wrapper: killed, which is no answer.
        code: ended.status.code().unwrap_or(2),
        stdout: String::from_utf8_lossy(&ended.stdout).into_owned(),
        stderr: stderr.flat_map(|line| [line, "\n"]).collect(),
    };
    Ok((pass, depfile(out)))
}

/// What a diagnostic is, for printing it once: its lint, its message and where it points. The passes can word its notes
/// differently, not its message. The place alone isn't enough: where rustdoc can't map a doc attribute's text to the source,
/// such as with `\u{5b}` in it, each lint in it points at the whole attribute.
fn identity(line: &str) -> Option<String> {
    let diagnostic: Value = serde_json::from_str(line).ok()?;
    let message = diagnostic.get("message")?.as_str()?;
    diagnostic.get("level")?;
    let code = diagnostic.pointer("/code/code").and_then(Value::as_str).unwrap_or("");
    let spans = diagnostic.get("spans").and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
    let primary: Vec<String> = spans
        .iter()
        .filter(|s| s.get("is_primary").and_then(Value::as_bool).unwrap_or(false))
        .map(|s| format!("{}:{}:{}", s["file_name"].as_str().unwrap_or(""), s["byte_start"], s["byte_end"]))
        .collect();
    Some(format!("{code}\0{message}\0{}", primary.join(",")))
}

/// Whether `line` is rustc's closing count (`aborting due to 3 previous errors`, `5 warnings emitted`), which the merged
/// output says once.
fn is_count(line: &str) -> bool {
    let Ok(diagnostic) = serde_json::from_str::<Value>(line) else { return false };
    let spans = diagnostic.get("spans").and_then(Value::as_array).is_some_and(Vec::is_empty);
    let message = diagnostic.get("message").and_then(Value::as_str).unwrap_or("");
    spans
        && diagnostic.pointer("/code/code").is_none_or(Value::is_null)
        && (message.starts_with("aborting due to ") || message.ends_with(" emitted"))
}

/// The passes' output as one: each line once, the first pass's first, and one count of the errors at the end. A diagnostic
/// is there as often as in the pass that has it most: two that are alike in all but their notes are still two.
fn merge(passes: &[&Pass]) -> (String, String) {
    let mut seen = BTreeSet::new();
    let mut stdout = String::new();
    for line in passes.iter().flat_map(|p| p.stdout.lines()) {
        if seen.insert(line.to_owned()) {
            stdout.push_str(line);
            stdout.push('\n');
        }
    }
    let mut stderr = String::new();
    let mut errors = 0_usize;
    let mut printed: BTreeMap<String, usize> = BTreeMap::new();
    for pass in passes {
        let mut in_pass: BTreeMap<String, usize> = BTreeMap::new();
        for line in pass.stderr.lines().filter(|line| !is_count(line)) {
            let new = match identity(line) {
                Some(what) => {
                    let nth = in_pass.entry(what.clone()).or_default();
                    *nth += 1;
                    let printed = printed.entry(what).or_default();
                    let new = *nth > *printed;
                    *printed = (*printed).max(*nth);
                    new
                }
                None => seen.insert(line.to_owned()),
            };
            if new {
                if serde_json::from_str::<Value>(line).is_ok_and(|d| d.get("level").and_then(Value::as_str) == Some("error")) {
                    errors += 1;
                }
                stderr.push_str(line);
                stderr.push('\n');
            }
        }
    }
    if errors > 0 {
        let message = format!("aborting due to {errors} previous error{}", if errors == 1 { "" } else { "s" });
        let count = serde_json::json!({
            "$message_type": "diagnostic",
            "message": message,
            "code": null,
            "level": "error",
            "spans": [],
            "children": [],
            "rendered": format!("error: {message}\n\n"),
        });
        stderr.push_str(&count.to_string());
        stderr.push('\n');
    }
    (stdout, stderr)
}

/// 128 bits of two `SipHash` runs over `bytes`: a cache key, never a defense. A collision costs a crate its lint once, and the
/// two runs differ in their first byte.
fn digest(bytes: &[u8]) -> String {
    let run = |salt: u8| {
        let mut hasher = DefaultHasher::new();
        salt.hash(&mut hasher);
        bytes.hash(&mut hasher);
        hasher.finish()
    };
    format!("{:016x}{:016x}", run(0), run(1))
}

/// The digest of a file's bytes, or `None` when it can't be read.
fn hash_file(path: &Path) -> Option<String> {
    std::fs::read(path).ok().map(|bytes| digest(&bytes))
}

/// The key of a crate's passing record: the toolchain and this version, rustdoc's arguments but where it writes and where
/// it looks (`-o`, `-L`), for each `--extern` the crate's name and the bytes of the file it names, since cargo's file
/// names say which build it is, not what it holds, the bytes of a target's specification, and the environment's part.
fn key(args: &[String], toolchain: &str, env: &Environment) -> String {
    let mut all = Vec::new();
    let mut part = |text: &str| {
        all.extend_from_slice(text.as_bytes());
        all.push(0);
    };
    part(RECORD_VERSION);
    part(env!("CARGO_PKG_VERSION"));
    part(toolchain);
    for (name, value) in env.iter().filter(|(name, _)| in_key(&name.to_string_lossy())) {
        part(&name.to_string_lossy());
        part(&digest(value.as_encoded_bytes()));
    }
    for target in given(args, "--target").filter(|target| Path::new(target).extension().is_some_and(|e| e == "json")) {
        part(&hash_file(Path::new(target)).unwrap_or_else(|| "missing".to_owned()));
    }
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "-o" | "--out-dir" | "-L" => {
                rest.next();
            }
            "--extern" => {
                let given = rest.next().map_or("", String::as_str);
                match given.split_once('=') {
                    Some((name, path)) => {
                        part(name);
                        part(&hash_file(Path::new(path)).unwrap_or_else(|| "missing".to_owned()));
                    }
                    None => part(given),
                }
            }
            joined if joined.starts_with("-L") || (joined.starts_with("-o") && joined.len() > 2) => {}
            other => part(other),
        }
    }
    digest(&all)
}

/// What the passes say they read.
#[derive(Debug, Default, PartialEq, Eq)]
struct Seen {
    /// Each file, with every SHA-256 that rustc gave for it: none for an included file with a space in its name.
    files: BTreeMap<String, BTreeSet<String>>,
    /// Each environment variable, with its value or `null`.
    env: BTreeMap<String, Value>,
}

/// What those files are on disk.
struct Disk {
    /// Each with its SHA-256. One that can't be read is missing here.
    files: BTreeMap<String, String>,
    /// The files that a macro may have read: those named in a string, and all that aren't Rust.
    included: BTreeSet<String>,
    /// Where rustc would look for a module besides where it found it (`m.rs`, `m/mod.rs`), and whether a file is there.
    others: BTreeMap<String, bool>,
}

impl Disk {
    fn read(seen: &Seen, root: &str) -> Self {
        let (mut files, mut names) = (BTreeMap::new(), BTreeSet::new());
        for file in seen.files.keys() {
            let Ok(bytes) = std::fs::read(file) else { continue };
            names.extend(named(&String::from_utf8_lossy(&bytes)));
            files.insert(file.clone(), sha256::hex(&bytes));
        }
        let is_rust = |file: &str| Path::new(file).extension().is_some_and(|e| e == "rs");
        let by_name = |file: &str| Path::new(file).file_name().is_some_and(|name| names.contains(&*name.to_string_lossy()));
        let included = seen.files.keys().filter(|f| !is_rust(f) || by_name(f)).cloned().collect();
        let others = seen.files.keys().filter(|f| *f != root).filter_map(|f| other_place(f)).filter(|f| !seen.files.contains_key(f));
        Self { files, included, others: others.map(|f| (f.clone(), Path::new(&f).symlink_metadata().is_ok())).collect() }
    }
}

impl Seen {
    /// Adds a Makefile dep-info as rustc writes it: `target: file file ...` (a space in a name as `\ `), a line `file:` for
    /// each, `# env-dep:NAME=value` for each variable the crate read (without `=value` when it was not set), and
    /// `# checksum:sha256=<digest> file_len:<n> <file>`.
    fn read(&mut self, text: &str) {
        let mut listed = false;
        for line in text.lines() {
            if let Some(var) = line.strip_prefix("# env-dep:") {
                match var.split_once('=') {
                    Some((name, value)) => self.env.insert(unescaped(name), Value::from(unescaped(value))),
                    None => self.env.insert(unescaped(var), Value::Null),
                };
            } else if let Some(sum) = line.strip_prefix("# checksum:sha256=") {
                if let [digest, _, file] = sum.splitn(3, ' ').collect::<Vec<_>>()[..] {
                    self.files.entry(file.replace("\\ ", " ")).or_default().insert(digest.to_owned());
                }
            } else if !listed && let Some((_, deps)) = line.split_once(": ") {
                listed = true;
                let mut current = String::new();
                let mut chars = deps.chars().peekable();
                while let Some(c) = chars.next() {
                    match c {
                        '\\' if chars.peek() == Some(&' ') => {
                            current.push(' ');
                            chars.next();
                        }
                        ' ' if !current.is_empty() => drop(self.files.entry(std::mem::take(&mut current)).or_default()),
                        ' ' => {}
                        c => current.push(c),
                    }
                }
                if !current.is_empty() {
                    self.files.entry(current).or_default();
                }
            }
        }
    }

    /// Whether the passes that began at `start` read what is on disk `now`. `before` is what was there before them, if known.
    fn settled(&self, now: &Disk, before: Option<&Disk>, start: SystemTime) -> bool {
        let as_before = |file: &String| before.is_some_and(|b| b.files.get(file) == now.files.get(file));
        let same = |(file, sums): (&String, &BTreeSet<String>)| {
            let Some(digest) = now.files.get(file) else { return false };
            sums.iter().all(|sum| sum == digest)
                && (!(now.included.contains(file) || sums.is_empty()) || as_before(file) || untouched(Path::new(file), start))
        };
        // With a file in both places rustc fails, unless a `#[path]` named one of them. So either it is new, or it was there.
        let place = |(file, there): (&String, &bool)| !there || before.is_some_and(|b| b.others.get(file) == Some(&true));
        !self.files.is_empty() && self.files.iter().all(same) && now.others.iter().all(place)
    }
}

/// A variable as it is, from how rustc writes it: with `\\n`, `\\r` and `\\\\` for a line end, a return and a backslash.
fn unescaped(text: &str) -> String {
    let mut chars = text.chars();
    let mut plain = String::with_capacity(text.len());
    while let Some(c) = chars.next() {
        plain.push(match c {
            '\\' => match chars.next() {
                Some('n') => '\n',
                Some('r') => '\r',
                Some(other) => other,
                None => c,
            },
            c => c,
        });
    }
    plain
}

/// Whether neither the file nor a link to it was written, replaced or given other times since a while before `start`.
fn untouched(file: &Path, start: SystemTime) -> bool {
    let times = [std::fs::metadata(file), std::fs::symlink_metadata(file)].map(|m| m.ok().map(|m| m.ctime().max(m.mtime())));
    times.iter().all(|time| time.is_some_and(|time| long_before(time, start)))
}

/// Whether `time`, in whole seconds as the coarsest file systems count, is certainly before `start`.
fn long_before(time: i64, start: SystemTime) -> bool {
    let limit = start.checked_sub(SETTLED).and_then(|limit| limit.duration_since(SystemTime::UNIX_EPOCH).ok());
    limit.and_then(|limit| i64::try_from(limit.as_secs()).ok()).is_some_and(|limit| time < limit)
}

/// The file names at the end of a string in Rust code, such as `"../x/y.rs"`: what a macro or a `#[path]` may read.
pub(crate) fn named(text: &str) -> BTreeSet<String> {
    let ends = text.match_indices(".rs\"").map(|(at, end)| &text[..at + end.len() - 1]);
    ends.filter_map(|text| Some(text[text.rfind(['/', '"', '\\', '\n'])? + 1..].to_owned())).collect()
}

/// Where else rustc looks for the module in `file`.
fn other_place(file: &str) -> Option<String> {
    let path = Path::new(file);
    let other = if path.file_name()? == "mod.rs" {
        path.parent()?.with_extension("rs")
    } else if path.extension()? == "rs" {
        path.with_extension("").join("mod.rs")
    } else {
        return None;
    };
    other.to_str().map(str::to_owned)
}

/// The digest of everything at and below these paths: names, links and bytes.
fn listing(paths: &[PathBuf]) -> String {
    let mut all = String::new();
    let mut queue: Vec<PathBuf> = paths.to_vec();
    while let Some(path) = queue.pop() {
        // A link in a directory isn't followed, as in `affected`; the path that is listed is.
        let is_link = !paths.contains(&path) && path.is_symlink();
        let what = if is_link {
            std::fs::read_link(&path).map_or_default(|to| to.display().to_string())
        } else if let Ok(entries) = std::fs::read_dir(&path) {
            let mut below: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
            below.sort();
            queue.extend(below);
            "directory".to_owned()
        } else {
            hash_file(&path).unwrap_or_else(|| "missing".to_owned())
        };
        all.push_str(&format!("{}\0{what}\0", path.display()));
    }
    digest(all.as_bytes())
}

/// Writes what a pass that settled read, with what it held.
fn write_record(path: &Path, seen: &Seen, now: &Disk, listed: &str) -> anyhow::Result<()> {
    let absent: Vec<&String> = now.others.iter().filter(|(_, there)| !**there).map(|(file, _)| file).collect();
    let record = serde_json::json!({ "files": now.files, "env": seen.env, "absent": absent, "listed": listed });
    let temp = path.with_extension(format!("{}.tmp", std::process::id()));
    std::fs::write(&temp, record.to_string()).context("write the record")?;
    std::fs::rename(&temp, path).context("keep the record")
}

/// The files the record names, if there is one and everything in it is as it was.
fn fresh(path: &Path, listed: &[PathBuf], env: &Environment) -> Option<Vec<String>> {
    let record: Value = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    let files = record["files"].as_object()?;
    let same = |(file, digest): (&String, &Value)| std::fs::read(file).is_ok_and(|bytes| *digest == *sha256::hex(&bytes));
    let set = |(name, held): (&String, &Value)| value(env, name) == held.as_str().map(OsString::from).as_ref();
    let holds = !files.is_empty()
        && record["absent"].as_array()?.iter().all(|f| f.as_str().is_some_and(|f| Path::new(f).symlink_metadata().is_err()))
        && record["env"].as_object()?.iter().all(set)
        && files.iter().all(same)
        && record["listed"] == *listing(listed);
    holds.then(|| files.keys().cloned().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn diagnostic(level: &str, code: &str, start: u32, message: &str) -> String {
        serde_json::json!({
            "message": message,
            "code": {"code": code, "explanation": null},
            "level": level,
            "spans": [{"file_name": "src/lib.rs", "byte_start": start, "byte_end": start + 3, "is_primary": true}],
            "children": [],
            "rendered": format!("{level}: {message}\n"),
        })
        .to_string()
    }

    fn pass_with(code: i32, lines: &[String]) -> Pass {
        Pass { code, stdout: String::new(), stderr: lines.iter().flat_map(|l| [l.as_str(), "\n"]).collect() }
    }

    #[test]
    fn a_diagnostic_both_passes_report_is_printed_once_and_a_private_only_one_is_kept() {
        let link = diagnostic("error", "rustdoc::private_intra_doc_links", 10, "links to private item `A`");
        // What rustdoc does: the same message with another note.
        let link_private = link.replace(r#""children":[]"#, r#""children":[{"message":"resolves only because you passed"}]"#);
        assert_ne!(link, link_private);
        let html = diagnostic("error", "rustdoc::invalid_html_tags", 40, "unclosed HTML tag `b`");
        let count = r#"{"message":"aborting due to 1 previous error","code":null,"level":"error","spans":[],"children":[],"rendered":"x"}"#;
        let plain = pass_with(1, &[link.clone(), count.to_owned()]);
        let private = pass_with(1, &[link_private, html.clone(), count.to_owned()]);
        let (_, stderr) = merge(&[&plain, &private]);
        let lines: Vec<&str> = stderr.lines().collect();
        assert_eq!(lines.len(), 3, "{stderr}");
        assert_eq!(lines[0], link, "the first pass's wording stays");
        assert_eq!(lines[1], html);
        assert!(lines[2].contains("aborting due to 2 previous errors"), "{}", lines[2]);
    }

    #[test]
    fn two_lints_at_one_place_or_one_lint_in_two_places_are_two_diagnostics() {
        let a = diagnostic("error", "rustdoc::bare_urls", 1, "a");
        let b = diagnostic("error", "rustdoc::bare_urls", 9, "a");
        let c = diagnostic("error", "rustdoc::invalid_html_tags", 1, "a");
        let (_, stderr) = merge(&[&pass_with(1, &[a, b, c])]);
        assert_eq!(stderr.lines().count(), 4, "{stderr}");
    }

    #[test]
    fn one_lint_twice_at_one_place_is_two_diagnostics_and_each_is_printed_once() {
        let one = diagnostic("error", "rustdoc::broken_intra_doc_links", 1, "unresolved link to `one`");
        let two = diagnostic("error", "rustdoc::broken_intra_doc_links", 1, "unresolved link to `two`");
        // The same link on another line of the attribute: only the note says which.
        let again = one.replace(r#""children":[]"#, r#""children":[{"message":"appears in this line"}]"#);
        assert_ne!(one, again);
        let plain = pass_with(1, &[one.clone(), two.clone()]);
        let private = pass_with(1, &[two.clone(), one.clone(), again.clone()]);
        let (_, stderr) = merge(&[&plain, &private]);
        let lines: Vec<&str> = stderr.lines().collect();
        assert_eq!(lines[..3], [&one, &two, &again], "{stderr}");
        assert!(lines[3].contains("aborting due to 3 previous errors"), "{stderr}");
        assert_eq!(lines.len(), 4, "{stderr}");
    }

    #[test]
    fn a_clean_run_says_nothing_and_lines_that_are_not_diagnostics_pass_once() {
        let note = r#"{"artifact":"a.json","emit":"metadata"}"#.to_owned();
        let (_, stderr) = merge(&[&pass_with(0, std::slice::from_ref(&note)), &pass_with(0, std::slice::from_ref(&note))]);
        assert_eq!(stderr, format!("{note}\n"));
        assert_eq!(merge(&[&pass_with(0, &[])]), (String::new(), String::new()));
    }

    #[test]
    fn a_pass_writes_nothing_and_checks_everything() {
        let args: Vec<String> =
            ["--edition=2024", "--crate-name", "a", "src/lib.rs", "-o", "/t/doc", "-L", "dependency=/t/deps", "--cfg", "x"]
                .map(str::to_owned)
                .to_vec();
        let plain = pass_args(&args, Path::new("/t/run/k.plain"), false, true);
        assert_eq!(plain.iter().filter(|a| *a == "-o").count(), 1);
        assert!(!plain.contains(&"/t/doc".to_owned()), "{plain:?}");
        assert!(plain.contains(&"--emit=dep-info=/t/run/k.plain.d".to_owned()) && plain.contains(&"json".to_owned()), "{plain:?}");
        assert!(!plain.contains(&"--document-private-items".to_owned()));
        assert!(plain.contains(&"dependency=/t/deps".to_owned()), "-L stays, the dependencies are looked for there");
        assert!(plain.contains(&"-Zallow-features=".to_owned()), "`#![feature]` fails on stable, as in cargo doc");
        let private = pass_args(&args, Path::new("/t/run/k.private"), true, false);
        assert!(private.contains(&"--document-private-items".to_owned()), "{private:?}");
        assert!(!private.iter().any(|a| a.starts_with("-Zallow-features")), "a nightly has its features: {private:?}");
    }

    #[test]
    fn rustdoc_never_sees_the_flag_of_the_run() {
        let args =
            |cfg: &[&str]| [&["--crate-name", "a", "src/lib.rs"][..], cfg].concat().into_iter().map(str::to_owned).collect::<Vec<_>>();
        let run = args(&["-D", "warnings", "--cfg", "one_unit_run=\"1f\"", "--cfg", "x"]);
        assert_eq!(without_run(&run), args(&["-D", "warnings", "--cfg", "x"]));
        assert_eq!(root_file(&run), Some("src/lib.rs"));
        assert_eq!(root_file(&args(&[])[..2]), None);
    }

    #[test]
    fn the_key_follows_what_rustdoc_reads_not_where_it_writes_or_looks() {
        let args = |out: &str, deps: &str| -> Vec<String> {
            ["--crate-name", "a", "-o", out, "-L", deps, "--extern", "b=/t/deps/libb.rmeta", "--cfg", "x"].map(str::to_owned).to_vec()
        };
        let base = key(&args("/t/doc", "dependency=/t/deps"), "rustdoc 1", &Environment::new());
        assert_eq!(base, key(&args("/u/doc", "dependency=/u/deps"), "rustdoc 1", &Environment::new()));
        assert_ne!(base, key(&args("/t/doc", "dependency=/t/deps"), "rustdoc 2", &Environment::new()), "the toolchain");
        let mut cfg = args("/t/doc", "dependency=/t/deps");
        cfg.pop();
        cfg.push("y".to_owned());
        assert_ne!(base, key(&cfg, "rustdoc 1", &Environment::new()), "a flag");
        // What a dependency holds, and a record's life, are `tests/cli.rs`'s: they need files.
    }

    #[test]
    fn the_key_has_what_the_toolchain_reads_from_the_environment() {
        let args = ["--crate-name", "a"].map(str::to_owned);
        let key = |name: &str, value: &str| key(&args, "rustdoc 1", &Environment::from([(name.into(), value.into())]));
        let none = key("HOME", "/h");
        for name in [
            "RUSTC_BOOTSTRAP",
            "RUSTC_FORCE_RUSTC_VERSION",
            "RUST_NEW",
            "CARGO_PKG_VERSION",
            "SOURCE_DATE_EPOCH",
            "SDKROOT",
            "MACOSX_DEPLOYMENT_TARGET",
        ] {
            assert_ne!(key(name, ""), none, "{name} is set");
            assert_ne!(key(name, "1"), key(name, "2"), "{name}");
        }
        for name in ["CARGO_MAKEFLAGS", "RUST_RECURSION_COUNT", "CARGO_TERM_COLOR", "CARGO_REGISTRY_TOKEN", "PATH"] {
            assert_eq!(key(name, "1"), none, "{name}");
        }
    }

    #[test]
    fn rustdoc_gets_the_users_own_variables_back() {
        let vars = [
            (WRAP_ENV, "/run"),
            ("RUSTDOC", "/one-unit"),
            ("RUSTDOCFLAGS", "--cfg one_unit_run"),
            ("CARGO_TARGET_DIR", "/ours"),
            ("X", "x"),
        ];
        let told = serde_json::json!({ "environment": { "RUSTDOC": null, "CARGO_TARGET_DIR": "/t", "CARGO_ENCODED_RUSTDOCFLAGS": "-Dx" } });
        let env = environment(vars.into_iter().map(|(name, value)| (name.into(), value.into())), &told);
        let expected = [("CARGO_TARGET_DIR", "/t"), ("CARGO_ENCODED_RUSTDOCFLAGS", "-Dx"), ("X", "x")];
        assert_eq!(env, expected.into_iter().map(|(name, value)| (name.into(), value.into())).collect());
    }

    /// As rustc 1.100.1 does, stable and nightly.
    #[test]
    fn features_are_allowed_where_rustc_allows_them() {
        let (stable, nightly) = ("rustdoc 1.100.1 (0 2026-12-01)\nrelease: 1.100.1", "rustdoc 1.102.0-nightly (0 2026-12-11)");
        for (bootstrap, on_stable, on_nightly) in [
            (None, false, true),
            (Some("1"), true, true),
            (Some("a"), true, true),
            (Some("x,a"), true, true),
            (Some("0"), false, true),
            (Some("other"), false, true),
            (Some(""), false, true),
            (Some("-1"), false, false),
        ] {
            assert_eq!(allows_features(stable, bootstrap, "a"), on_stable, "{bootstrap:?}");
            assert_eq!(allows_features(nightly, bootstrap, "a"), on_nightly, "{bootstrap:?}");
        }
        assert!(!allows_features("rustdoc 1.101.0-beta.2 (0 2026-12-01)", None, "a"));
    }

    #[test]
    fn a_variable_is_read_as_it_is() {
        let mut seen = Seen::default();
        seen.read("# env-dep:A=one\\ntwo\n# env-dep:B=one\\\\ntwo\n");
        assert_eq!(seen.env.get("A"), Some(&Value::from("one\ntwo")));
        assert_eq!(seen.env.get("B"), Some(&Value::from("one\\ntwo")));
    }

    #[test]
    fn dep_info_names_the_files_and_variables_a_crate_read_and_their_hashes() {
        let text = "/t/a.json: src/lib.rs src/my\\ mod.rs\n\nsrc/lib.rs:\nsrc/my\\ mod.rs:\n# env-dep:CARGO_PKG_NAME=a\n\
                    # env-dep:UNSET_ONE\n# checksum:sha256=1f file_len:7 src/lib.rs\n";
        let mut seen = Seen::default();
        seen.read(text);
        // The other pass read other bytes.
        seen.read("/t/b.json: src/lib.rs\n\n# checksum:sha256=2f file_len:7 src/lib.rs\n# checksum:sha256=3f file_len:7 src/my\\ mod.rs\n");
        let sums = |sums: &[&str]| sums.iter().map(|s| (*s).to_owned()).collect::<BTreeSet<_>>();
        assert_eq!(seen.files, BTreeMap::from([("src/lib.rs".into(), sums(&["1f", "2f"])), ("src/my mod.rs".into(), sums(&["3f"]))]));
        assert_eq!(seen.env.get("CARGO_PKG_NAME"), Some(&Value::from("a")));
        assert_eq!(seen.env.get("UNSET_ONE"), Some(&Value::Null));
    }

    /// Files that aren't there, so none is untouched: only what rustc said, or what was there before, vouches for one.
    #[test]
    fn a_pass_settles_only_on_the_bytes_it_read() {
        let map = |of: &[(&str, &str)]| of.iter().map(|(a, b)| ((*a).to_owned(), (*b).to_owned())).collect::<BTreeMap<_, _>>();
        let seen = |of: &[(&str, &[&str])]| Seen {
            files: of.iter().map(|(file, sums)| ((*file).to_owned(), sums.iter().map(|s| (*s).to_owned()).collect())).collect(),
            env: BTreeMap::new(),
        };
        let disk = |files: &[(&str, &str)], included: &[&str], others: &[(&str, bool)]| Disk {
            files: map(files),
            included: included.iter().map(|f| (*f).to_owned()).collect(),
            others: others.iter().map(|(f, there)| ((*f).to_owned(), *there)).collect(),
        };
        let start = SystemTime::now();
        let one = seen(&[("no/lib.rs", &["1"])]);
        assert!(one.settled(&disk(&[("no/lib.rs", "1")], &[], &[]), None, start));
        assert!(!one.settled(&disk(&[("no/lib.rs", "2")], &[], &[]), None, start), "changed after it was read");
        assert!(!one.settled(&disk(&[], &[], &[]), None, start), "gone");
        assert!(!seen(&[("no/lib.rs", &["1", "2"])]).settled(&disk(&[("no/lib.rs", "2")], &[], &[]), None, start), "between the passes");
        assert!(!Seen::default().settled(&disk(&[], &[], &[]), None, start), "nothing was read");
        // An included file is hashed after it was read, so its hash alone says nothing.
        let included = disk(&[("no/a.md", "1")], &["no/a.md"], &[]);
        for sums in [&["1"][..], &[]] {
            let seen = seen(&[("no/a.md", sums)]);
            assert!(!seen.settled(&included, None, start));
            assert!(seen.settled(&included, Some(&included), start));
            assert!(!seen.settled(&included, Some(&disk(&[("no/a.md", "0")], &[], &[])), start));
        }
        // A second file for a module: new, or there all along.
        let twice = disk(&[("no/lib.rs", "1")], &[], &[("no/lib/mod.rs", true)]);
        assert!(!one.settled(&twice, None, start));
        assert!(one.settled(&twice, Some(&twice), start));
    }

    #[test]
    fn a_time_just_before_the_pass_does_not_count_as_before_it() {
        // Written at 100.9 s, on a file system that says 100, and the pass began at 100.5 s.
        let start = SystemTime::UNIX_EPOCH + Duration::from_millis(100_500);
        for (time, before) in [(200, false), (101, false), (100, false), (98, false), (96, true)] {
            assert_eq!(long_before(time, start), before, "{time}");
        }
    }

    #[test]
    fn a_string_that_ends_in_a_rust_file_names_it() {
        let names = named("#[path = \"../tests/shared.rs\"] mod s; include!(concat!(env!(\"OUT_DIR\"), \"/gen.rs\")); \"x.rs\" see y.rs\"");
        assert_eq!(names.into_iter().collect::<Vec<_>>(), [" see y.rs", "gen.rs", "shared.rs", "x.rs"].map(str::to_owned).to_vec());
        assert_eq!(other_place("a/src/m.rs").as_deref(), Some("a/src/m/mod.rs"));
        assert_eq!(other_place("a/src/m/mod.rs").as_deref(), Some("a/src/m.rs"));
        assert_eq!(other_place("a/README.md"), None);
    }

    #[test]
    fn it_passes_only_when_every_documented_target_said_so() {
        use Outcome::{Failed, Passed, Unsettled};
        let target = |label: &str, src: &str| Target {
            label: label.into(),
            crate_name: label.split(' ').next_back().unwrap().into(),
            program: !label.starts_with("lib"),
            host_only: false,
            src: src.into(),
        };
        let package = |name: &str, targets: Vec<Target>| Documentable {
            id: name.into(),
            name: name.into(),
            dir: Path::new("/w").join(name),
            reads: vec![],
            targets,
            others: vec![],
        };
        let report = |package: &str, label: &str, triple: Option<&str>, outcome: Outcome| Report {
            package: Path::new("/w").join(package),
            src: "/w/a/src/lib.rs".into(),
            crate_name: label.split(' ').next_back().unwrap().into(),
            program: !label.starts_with("lib"),
            triple: triple.map(str::to_owned),
            outcome,
            read: vec!["/w/x.rs".into()],
        };
        // One file for both, and for another package's library.
        let file = "/w/a/src/lib.rs";
        let (a, t) = (package("a", vec![target("lib a", file), target("bin b", file)]), package("t", vec![]));
        let (lib, bin) = (|outcome| report("a", "lib a", None, outcome), |outcome| report("a", "bin b", None, outcome));
        assert_eq!(verdict(true, &[lib(Passed), bin(Passed)], &[&a]), Ok(true));
        assert!(verdict(true, &[lib(Passed)], &[&a]).unwrap_err().contains("cargo didn't document bin b of a"));
        assert!(
            verdict(true, &[lib(Passed), report("a", "bin a", None, Passed)], &[&a]).unwrap_err().contains("bin b of a"),
            "another kind"
        );
        assert!(
            verdict(true, &[lib(Passed), report("z", "bin b", None, Passed)], &[&a]).unwrap_err().contains("bin b of a"),
            "another package"
        );
        for reports in [[lib(Passed), bin(Unsettled)], [bin(Unsettled), lib(Passed)], [lib(Unsettled), bin(Passed)]] {
            assert!(verdict(true, &reports, &[&a]).unwrap_err().contains("changed while it was linted"), "{reports:?}");
        }
        assert!(verdict(true, &[lib(Passed), bin(Passed)], &[&a, &t]).unwrap_err().contains("cargo documents nothing of t"));
        assert!(verdict(false, &[lib(Passed), bin(Passed)], &[&a]).unwrap_err().contains("not on a doc lint"));
        assert_eq!(verdict(false, &[lib(Failed)], &[&a, &t]), Ok(false), "a failure is one, whatever else");

        // Two `--target`s: each target for each, but a proc macro only once.
        let mut mac = target("lib mac", file);
        mac.host_only = true;
        let (one, mac) = (package("a", vec![target("lib a", file)]), package("mac", vec![mac]));
        let on = |triple, outcome| report("a", "lib a", Some(triple), outcome);
        let host = report("mac", "lib mac", None, Passed);
        assert_eq!(verdict(true, &[on("x", Passed), on("y", Passed), host], &[&one, &mac]), Ok(true));
        for reports in [[on("x", Passed), on("y", Unsettled)], [on("y", Unsettled), on("x", Passed)]] {
            assert!(verdict(true, &reports, &[&one]).is_err(), "{reports:?}");
        }
        let both = package("a", vec![target("lib a", file), target("bin b", file)]);
        assert!(verdict(true, &[on("x", Passed), on("y", Passed), report("a", "bin b", Some("x"), Passed)], &[&both]).is_err());
        // A binary and an example that a report can't tell apart.
        let twins = package("a", vec![target("bin b", file), target("example b", file)]);
        assert!(verdict(true, &[bin(Passed)], &[&twins]).is_err());
        assert_eq!(verdict(true, &[bin(Passed), bin(Passed)], &[&twins]), Ok(true));

        for outcome in [Passed, Failed, Unsettled] {
            for report in [lib(outcome), on("x", outcome)] {
                assert_eq!(Report::read(&report.text()), Some(report));
            }
        }
        assert_eq!(Report::read("{}"), None);
    }
}
