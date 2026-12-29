//! Runs one test, or lints one crate, and says whether it passed.

// The library has no such need.
#[cfg(not(unix))]
compile_error!("the one-unit command needs a Unix system, such as Linux or macOS");

mod affected;
mod check;
mod depinfo;
mod flags;
mod leak;
mod list;
mod prepush;
mod proc;
mod range;
mod readers;
mod repo;
mod run;
mod rustdoc;
mod stress;
mod unit;

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::hash::{BuildHasher, Hasher, RandomState};
use std::io::{BufRead, BufReader, PipeReader, Write};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, ExitStatus, Output, Stdio};
use std::str::FromStr;
use std::sync::{Mutex, PoisonError};
use std::time::Instant;

use anyhow::Context;
use clap::error::ErrorKind;
use clap::{CommandFactory, Parser, Subcommand};

use affected::Krate;
use depinfo::Artifact;
use one_unit::clippy;
use one_unit::deps::Features;
use range::Range;
use readers::{Readers, Sources};
use repo::Workspace;
use unit::{Extra, Tally, Tests, Unit, Verdict};

#[derive(Parser)]
#[command(
    name = "one-unit",
    version,
    about,
    after_help = "Exit codes: 0 passed, 1 failed, 2 bad usage, 125 can't tell (no such test, crate or feature, it \
                  didn't build, `affected` has nothing to vouch for, or `--range` has no answer). \
                  `git bisect run` skips a commit on 125."
)]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run one test or several, named as nextest prints them: `one-unit test app::e2e serves_http`.
    Test {
        /// `crate`, `crate::test_target` or `crate::bin/name`. Or `-`, to read the tests from stdin, one `unit name` a
        /// line: `cargo nextest list -T oneline | one-unit test -`. Left out with `--stress` or `--leak-check`, which run
        /// the whole workspace.
        #[arg(required_unless_present_any = ["stress", "leak_check"], conflicts_with_all = ["stress", "leak_check"])]
        unit: Option<Source>,
        /// The test's full path, such as `stats::tests::parses_durations`. Several run in one process.
        #[arg(conflicts_with_all = ["stress", "leak_check"])]
        names: Vec<String>,
        /// How many units of a list to run at the same time [default: one for each core, and fewer on Linux when free
        /// memory is short].
        #[arg(long, value_name = "N", conflicts_with_all = ["range", "stress", "leak_check"])]
        jobs: Option<NonZeroUsize>,
        /// Find the commit that broke it: run it at `good`, then at each first-parent commit up to `bad` (`HEAD` if left
        /// out), in a worktree of its own, until one fails.
        #[arg(long, value_name = "GOOD..BAD", conflicts_with_all = ["stress", "leak_check"])]
        range: Option<Range>,
        /// Run the tests on a host overloaded on purpose, so load flakes show here: the whole workspace, twice, under a
        /// burner. Takes cargo arguments after `--`; `STRESS_FACTOR`, `NEXTEST_FACTOR`, `STRESS_RUNS` and `STRESS_TIMEOUT`
        /// tune it.
        #[arg(long, conflicts_with = "leak_check")]
        stress: bool,
        /// Run the tests of the whole workspace and fail if they leave files in the temp directories or processes
        /// behind. Takes cargo arguments after `--`; `--prefix` narrows what counts as left behind.
        #[arg(long)]
        leak_check: bool,
        /// What a leftover in the temp directories is named [default: any new entry]. Repeatable.
        #[arg(long, value_name = "PREFIX", requires = "leak_check")]
        prefix: Vec<String>,
        /// More arguments for cargo, such as `--features postgres`. After another `--`, flags for the test harness, such
        /// as `--nocapture`.
        #[arg(last = true)]
        cargo: Vec<OsString>,
    },
    /// The gates to pass before a push: format, clippy, dependency policy and the tests.
    Check {
        /// Leave out the tests.
        #[arg(long)]
        no_test: bool,
        /// Make room first: no incremental output or debuginfo, fewer jobs, and fail before a build fills the disk.
        #[arg(long)]
        low_disk: bool,
    },
    /// Lint every target of one crate; a warning fails. Or, with `--affected`, the crates a change reaches, in every target and
    /// feature set the repository names.
    Clippy {
        #[arg(required_unless_present = "affected", conflicts_with = "affected")]
        package: Option<String>,
        /// Lint the crates that changed since this commit, branch or tag, and the ones that use them, in each of the sets in
        /// `[[workspace.metadata.one-unit.clippy.sets]]`. A crate is linted once for all the sets where it can't tell the
        /// difference, and not again until its inputs change.
        #[arg(long, value_name = "BASE")]
        affected: Option<String>,
        /// As for `affected`: a path that can't affect any crate. Repeatable.
        #[arg(long, value_name = "PATH", value_parser = clap::builder::NonEmptyStringValueParser::new(), requires = "affected")]
        ignore: Vec<String>,
        /// More arguments for cargo. A set has its own, so not with `--affected`.
        #[arg(last = true, conflicts_with = "affected")]
        cargo: Vec<OsString>,
    },
    /// Build one crate's docs; a warning, such as a broken link, fails.
    Doc {
        package: String,
        #[arg(last = true)]
        cargo: Vec<OsString>,
    },
    /// Lint the docs of the crates a change reaches (the changed ones and the ones that use them), or of the `--package`s:
    /// a broken link or invalid HTML fails, as in `cargo doc`, but nothing is rendered and no crate waits for another's
    /// lock on `target/doc`. Each crate is linted as cargo asks and again with `--document-private-items`, and a crate that
    /// passed isn't linted again until what it reads changes. A changed file that this doesn't cover, or a crate it can't lint,
    /// is 125.
    Rustdoc {
        /// A commit, branch or tag; the change is everything since its merge base with HEAD, and the working tree.
        #[arg(required_unless_present = "package", conflicts_with = "package")]
        base: Option<String>,
        /// Lint these crates, whatever changed. Repeatable.
        #[arg(long, short, value_name = "CRATE")]
        package: Vec<String>,
        /// As for `affected`: a path that can't affect any crate. Repeatable.
        #[arg(long, value_name = "PATH", value_parser = clap::builder::NonEmptyStringValueParser::new(), requires = "base")]
        ignore: Vec<String>,
        /// More arguments for cargo, such as `--target aarch64-apple-darwin` or `--no-default-features`.
        #[arg(last = true)]
        cargo: Vec<OsString>,
    },
    /// Type-check one crate with one feature and no default features.
    Feature {
        package: String,
        feature: String,
        #[arg(last = true)]
        cargo: Vec<OsString>,
    },
    /// Check what a change touched: clippy its crates and the crates that use them, then test its crates.
    Affected {
        /// A commit, branch or tag; the change is everything since its merge base with HEAD, and the
        /// working tree.
        base: String,
        /// A file, or everything under a directory, that can't affect any crate: a path from the git
        /// top level, in no crate, in one cargo doesn't load, or of a source file nothing compiles. Repeatable. Adds to
        /// `ignore` in the root `Cargo.toml`, see the README.
        #[arg(long, value_name = "PATH", value_parser = clap::builder::NonEmptyStringValueParser::new())]
        ignore: Vec<String>,
        /// Turn on every feature of every crate, for the graph, clippy and the tests.
        #[arg(long)]
        all_features: bool,
        /// Run the tests with `cargo nextest run`, only those this nextest filterset matches: `-E <EXPR>`. A filterset that
        /// matches no test, or that nextest rejects, is 125.
        #[arg(long, value_name = "EXPR", value_parser = clap::builder::NonEmptyStringValueParser::new())]
        filterset: Option<String>,
        /// Print the crates it would lint and test, one a line with the reason, and build nothing. No answer about the change:
        /// 0 is a plan, and 125 one that is known not to end in a pass, or none.
        #[arg(long)]
        plan: bool,
    },
    /// Run named checks and report each one, in the order given, with its output and how long it took.
    Run {
        /// Run them at the same time; without it, one after another.
        #[arg(long)]
        parallel: bool,
        /// `name=command`, each command a string for the shell, such as `lint=cargo clippy`.
        #[arg(value_name = "NAME=COMMAND", required = true)]
        checks: Vec<String>,
    },
    /// The local gate: the steps a change needs, fastest first, stopping at the first failure.
    Prepush {
        /// Only the quick steps, still change-aware.
        #[arg(long, conflicts_with = "all")]
        quick: bool,
        /// Every step, whatever changed.
        #[arg(long)]
        all: bool,
        /// Print the steps it would run, and run nothing.
        #[arg(long)]
        plan: bool,
        /// What the change is against [default: the `base` in the config, else origin/main].
        #[arg(long, value_name = "REF")]
        base: Option<String>,
    },
    /// The steps a change needs, one a line, and run nothing.
    Plan {
        /// What the change is against [default: the `base` in the config, else origin/main].
        #[arg(long, value_name = "REF")]
        base: Option<String>,
    },
    /// Git hooks.
    Hook {
        #[command(subcommand)]
        command: HookCmd,
    },
}

#[derive(Subcommand)]
enum HookCmd {
    /// Point git at .githooks/ and put the pre-push hook there.
    Install {
        /// Replace a hook that is there and different.
        #[arg(long)]
        force: bool,
        /// What the hook runs, if not `one-unit` from PATH.
        #[arg(long, value_name = "PATH")]
        binary: Option<String>,
    },
}

/// Where the tests are named: on the command line, with their unit, or on stdin.
#[derive(Clone)]
enum Source {
    Stdin,
    Unit(Unit),
}

impl FromStr for Source {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        if s == "-" { Ok(Self::Stdin) } else { s.parse().map(Self::Unit) }
    }
}

fn main() -> ExitCode {
    // cargo runs this binary as `rustdoc` for `one-unit rustdoc`: before the command line is read as ours.
    if let Some(code) = rustdoc::wrapper() {
        return ExitCode::from(code);
    }
    let start = Instant::now();
    match run(Cli::parse().command) {
        Ok(Answered::Verdict(verdict, what)) => {
            say(&format!("{verdict}: {what} ({:.2} s)", start.elapsed().as_secs_f64()));
            ExitCode::from(verdict.code())
        }
        Ok(Answered::Planned(what)) => {
            say(&format!("{PLANNED}: {what} ({:.2} s)", start.elapsed().as_secs_f64()));
            ExitCode::SUCCESS
        }
        Ok(Answered::Code(code)) => ExitCode::from(code),
        Err(e) => {
            say(&format!("{e:#}"));
            ExitCode::from(Verdict::Unknown("").code())
        }
    }
}

/// What a command came to: a verdict to print, or an exit code it has reported itself.
enum Answered {
    Verdict(Verdict, String),
    /// What would run, and nothing did. Not a verdict, so nothing can take it for a pass.
    Planned(String),
    Code(u8),
}

/// How the answer of `affected --plan` starts.
const PLANNED: &str = "planned, nothing was checked";

impl From<(Verdict, String)> for Answered {
    fn from((verdict, what): (Verdict, String)) -> Self {
        Self::Verdict(verdict, what)
    }
}

/// Nobody reading it doesn't change the answer, so this doesn't panic as `eprintln!` does.
pub(crate) fn say(line: &str) {
    drop(writeln!(std::io::stderr(), "one-unit: {line}"));
}

fn run(command: Cmd) -> anyhow::Result<Answered> {
    match command {
        Cmd::Test { unit, names, jobs, range, cargo, stress, leak_check, prefix } => {
            let extra = Extra::read(cargo).unwrap_or_else(|e| misuse(ErrorKind::ValueValidation, e));
            if stress {
                return stress::run(&extra.cargo).map(Answered::from);
            }
            if leak_check {
                return leak::run(&extra, &prefix).map(Answered::from);
            }
            let names: BTreeSet<String> = names.into_iter().collect();
            let tests = match unit {
                Some(Source::Stdin) if names.is_empty() && range.is_none() => read_stdin()?,
                Some(Source::Stdin) => {
                    misuse(ErrorKind::ArgumentConflict, "`-` reads the tests from stdin, so it takes no name and no --range")
                }
                Some(Source::Unit(_)) if names.is_empty() => misuse(ErrorKind::MissingRequiredArgument, "name at least one test"),
                Some(Source::Unit(unit)) => Tests::from([(unit, names)]),
                None => misuse(ErrorKind::MissingRequiredArgument, "name a unit, or use --stress or --leak-check"),
            };
            let Some(range) = range else { return list::run(&tests, &extra, jobs).map(Answered::from) };
            let Some((unit, names)) = tests.first_key_value().filter(|(_, names)| names.len() == 1) else {
                misuse(ErrorKind::ArgumentConflict, "--range takes one test");
            };
            refuse_paths(&extra.cargo);
            walk(&list::title(unit, names), || test_command(unit, names, &extra), &range).map(Answered::from)
        }
        Cmd::Check { no_test, low_disk } => check::run(!no_test, low_disk).map(Answered::from),
        Cmd::Clippy { affected: Some(base), ignore, .. } => clippy_affected(&base, &ignore).map(Answered::from),
        Cmd::Clippy { package, cargo: extra, .. } => {
            let package = package.context("clippy needs a crate")?;
            let mut cmd = cargo();
            cmd.args(["clippy", "--all-targets", "-p", &package]).args(extra).args(["--", "-D", "warnings"]);
            Ok((check(cmd, &package)?, format!("clippy {package}")).into())
        }
        Cmd::Doc { package, cargo: extra } => {
            let mut cmd = cargo();
            cmd.args(["doc", "--no-deps", "-p", &package]).args(extra).env("RUSTDOCFLAGS", "-D warnings");
            let mut verdict = check(cmd, &package)?;
            // Cargo passes a crate with nothing to document.
            if verdict == Verdict::Passed
                && let Some(id) = package_id(&package)?
            {
                let nothing = repo::documents()?.packages.iter().any(|p| p.id == id && p.targets.is_empty());
                verdict = if nothing { Verdict::Unknown("cargo documents nothing of it") } else { verdict };
            }
            Ok((verdict, format!("doc {package}")).into())
        }
        Cmd::Rustdoc { base, package, ignore, cargo: extra } => doc_lints(base.as_deref(), package, &ignore, &extra).map(Answered::from),
        Cmd::Feature { package, feature, cargo: extra } => {
            let mut cmd = cargo();
            cmd.args(["check", "--no-default-features", "-p", &package, "--features", &feature]).args(extra);
            Ok((check(cmd, &package)?, format!("feature {package}/{feature}")).into())
        }
        Cmd::Affected { base, ignore, all_features, filterset, plan } => affected(&base, &ignore, all_features, filterset.as_deref(), plan),
        Cmd::Run { parallel, checks } => {
            let checks = run::parse(&checks).unwrap_or_else(|e| misuse(ErrorKind::ValueValidation, e));
            Ok(Answered::Code(run::all(parallel, &checks)?))
        }
        Cmd::Prepush { quick, all, plan, base } => {
            let mode = if all {
                prepush::Mode::All
            } else if quick {
                prepush::Mode::Quick
            } else {
                prepush::Mode::Normal
            };
            gate()?.gate(mode, base.as_deref(), plan).map(Answered::from)
        }
        Cmd::Plan { base } => gate()?.gate(prepush::Mode::Normal, base.as_deref(), true).map(Answered::from),
        Cmd::Hook { command: HookCmd::Install { force, binary } } => prepush::hook_install(force, binary.as_deref()).map(Answered::from),
    }
}

/// The gate's steps and settings, from this workspace's manifest.
fn gate() -> anyhow::Result<prepush::Prepush> {
    let (root, metadata) = repo::workspace_metadata()?;
    prepush::Prepush::read(&metadata, &root)?
        .context("can't tell, no prepush steps: [workspace.metadata.one-unit.prepush] in Cargo.toml, with a `step` list (see the README)")
}

/// The cargo that started us (`cargo run`), else the one on `PATH`.
pub(crate) fn cargo() -> Command {
    Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()))
}

pub(crate) fn test_command(unit: &Unit, names: &BTreeSet<String>, extra: &Extra) -> Command {
    let mut cmd = cargo();
    // Cargo takes one name itself. With ours there it refuses one among the user's arguments, which would be one more test
    // to run and could stand in for a named one that is missing.
    cmd.arg("test").args(unit.cargo_args()).args(names.first()).args(&extra.cargo);
    cmd.args(["--", "--exact"]).args(names.iter().skip(1)).args(&extra.harness);
    cmd
}

/// Runs one test and passes its output through, reading the harness's own count: a name that
/// matches nothing exits 0 in cargo, and must not pass here. The second part is whether cargo succeeded.
pub(crate) fn stream(mut cmd: Command) -> anyhow::Result<(Tally, bool)> {
    let mut child = cmd.stdout(Stdio::piped()).spawn().context("start cargo")?;
    let mut tally = Tally::default();
    let mut out = std::io::stdout().lock();
    for line in BufReader::new(child.stdout.take().context("cargo's output")?).split(b'\n') {
        let line = line?;
        tally.read(&String::from_utf8_lossy(&line));
        // Nobody reading it doesn't change the answer, and cargo still has to finish.
        drop(out.write_all(&line).and_then(|()| out.write_all(b"\n")));
    }
    Ok((tally, child.wait()?.success()))
}

/// Runs cargo without stdin and returns its output, passing it through as it comes if `live`. The tests can't tell the two
/// apart.
///
/// It ends when cargo does, and not when the pipes close: a process that a test left behind can hold them open for good.
/// When cargo has ended, all that it and the tests wrote is in the pipes, and the mark goes in behind it.
pub(crate) fn output(mut cmd: Command, live: bool) -> anyhow::Result<Output> {
    let (out, mut out_end) = std::io::pipe()?;
    let (err, mut err_end) = std::io::pipe()?;
    cmd.stdin(Stdio::null()).stdout(out_end.try_clone()?).stderr(err_end.try_clone()?);
    let mut child = cmd.spawn().context("start cargo")?;
    // No test can know it. It is short enough to go in whole, whoever else writes.
    let mark = format!("one-unit-{:016x}\n", RandomState::new().build_hasher().finish());
    let mark = mark.as_bytes();
    let (status, stdout, stderr) = std::thread::scope(|scope| {
        let stdout = scope.spawn(|| read_to(mark, out, live.then(std::io::stdout)));
        let stderr = scope.spawn(|| read_to(mark, err, live.then(std::io::stderr)));
        let status = child.wait();
        // Before anything can return: the readers wait for it.
        for end in [&mut out_end, &mut err_end] {
            // What a test started can have made the pipe non-blocking, and then a full one is an error. On any other, the
            // reader is gone.
            while end.write_all(mark).is_err_and(|e| e.kind() == std::io::ErrorKind::WouldBlock) {
                std::thread::yield_now();
            }
        }
        (status, stdout.join(), stderr.join())
    });
    let read = |bytes: std::thread::Result<std::io::Result<Vec<u8>>>| {
        bytes.map_err(|_| anyhow::anyhow!("a thread panicked"))?.context("read cargo's output")
    };
    Ok(Output { status: status?, stdout: read(stdout)?, stderr: read(stderr)? })
}

fn read_to(mark: &[u8], pipe: PipeReader, mut live: Option<impl Write>) -> std::io::Result<Vec<u8>> {
    let mut pipe = BufReader::new(pipe);
    let mut all = Vec::new();
    loop {
        let start = all.len();
        let n = pipe.read_until(b'\n', &mut all)?;
        // Its line can begin with the end of an output that has no newline.
        let end = all.ends_with(mark);
        if end {
            all.truncate(all.len() - mark.len());
        }
        if let Some(to) = &mut live {
            // Nobody reading it doesn't change the answer.
            drop(to.write_all(&all[start..]).and_then(|()| to.flush()));
        }
        if end || n == 0 {
            return Ok(all);
        }
    }
}

/// Prints each command's whole output, with nothing in between.
pub(crate) fn show(outputs: &[Output]) {
    let mut stdout = std::io::stdout().lock();
    for out in outputs {
        // Nobody reading it doesn't change the answer.
        drop(std::io::stderr().write_all(&out.stderr));
        drop(stdout.write_all(&out.stdout).and_then(|()| stdout.flush()));
    }
}

fn misuse(kind: ErrorKind, why: impl std::fmt::Display) -> ! {
    Cli::command().error(kind, why).exit()
}

fn read_stdin() -> anyhow::Result<Tests> {
    let list = std::io::read_to_string(std::io::stdin()).context("can't tell, can't read the tests from stdin")?;
    let tests = unit::read_list(&list).unwrap_or_else(|e| misuse(ErrorKind::ValueValidation, e));
    anyhow::ensure!(!tests.is_empty(), "can't tell, stdin names no test");
    Ok(tests)
}

/// Bad usage with `--range`: these would have every commit test the same tree, or build into the same folder as it.
fn refuse_paths(extra: &[OsString]) {
    let flags = ["--manifest-path", "--target-dir"];
    let given = |flag: &&str| extra.iter().any(|arg| arg.to_string_lossy().split('=').next() == Some(flag));
    if let Some(flag) = flags.iter().find(|flag| given(flag)) {
        let why = format!("{flag} can't go with --range, which has its own directories: start one-unit in the directory you want instead");
        misuse(ErrorKind::ArgumentConflict, why);
    }
}

/// Runs the test at each commit of the range, oldest first, up to the first that fails. Only that one's output is shown.
fn walk(what: &str, command: impl Fn() -> Command, range: &Range) -> anyhow::Result<(Verdict, String)> {
    let commits = repo::commits(range)?;
    let prefix = repo::prefix()?;
    // Not the checkout's own: an old commit's binary would replace the current one.
    let tree = repo::Worktree::new(&repo::target_dir()?.join("one-unit-range"))?;
    let mut seen = Vec::new();
    for commit in commits {
        let start = Instant::now();
        tree.check_out(&commit.sha)?;
        let dir = tree.dir.join(&prefix);
        let verdict = if dir.is_dir() {
            let mut cmd = command();
            for var in repo::GIT_ENV {
                cmd.env_remove(var);
            }
            // Both: a `build.build-dir` in the user's configuration would take part of it elsewhere.
            cmd.env("CARGO_TARGET_DIR", &tree.build).env("CARGO_BUILD_BUILD_DIR", &tree.build);
            let out = cmd.current_dir(dir).output().context("start cargo")?;
            let verdict = Tally::of(&out.stdout).verdict(out.status.success(), 1);
            if verdict == Verdict::Failed {
                show(&[out]);
            }
            verdict
        } else {
            Verdict::Unknown("it doesn't have this directory")
        };
        say(&format!("{} {verdict} ({:.2} s) {}", commit.short, start.elapsed().as_secs_f64(), commit.subject));
        let failed = verdict == Verdict::Failed;
        seen.push((commit.short, verdict));
        if failed {
            break;
        }
    }
    range::summary(what, &seen)
}

/// Runs a check that fails by exit code. Only a failure costs the second question: is there such a
/// crate at all? A feature that cargo will refuse is told before it runs.
fn check(mut cmd: Command, package: &str) -> anyhow::Result<Verdict> {
    if let Some(feature) = unknown_feature(&cmd) {
        say(&format!("no package that cargo would give the feature `{feature}` has it"));
        return Ok(Verdict::Unknown(NO_FEATURE));
    }
    if cmd.status().context("start cargo")?.success() {
        return Ok(Verdict::Passed);
    }
    Ok(if package_id(package)?.is_some() { Verdict::Failed } else { Verdict::Unknown(NO_CRATE) })
}

/// A feature that `cmd` asks for and that no package it selects has, such as at a commit from before the feature was added,
/// from the manifests and not from what cargo prints (`flags`). None when each one is there, or that can't be told.
fn unknown_feature(cmd: &Command) -> Option<String> {
    let asked = flags::Asked::read(cmd.get_args())?;
    if asked.features.is_empty() {
        return None;
    }
    let cwd = std::env::current_dir().and_then(std::fs::canonicalize).ok()?;
    let manifest = asked.manifest_path.as_deref().map(|path| cwd.join(path));
    let current = manifest.as_deref().and_then(|m| m.parent()).unwrap_or(&cwd).to_owned();
    let metadata = |deps: bool| {
        let mut meta = cargo();
        meta.args(["metadata", "--format-version", "1"]).args((!deps).then_some("--no-deps"));
        meta.args(asked.manifest_path.iter().flat_map(|path| ["--manifest-path", path.as_str()]));
        let out = meta.stdin(Stdio::null()).stderr(Stdio::null()).output().ok()?;
        out.status.success().then(|| serde_json::from_slice(&out.stdout).ok()).flatten()
    };
    flags::missing(&asked, &metadata(false)?, &current, || metadata(true))
}

const NO_FEATURE: &str = "no such feature";
const NO_CRATE: &str = "no such crate, or the workspace doesn't load";

/// What cargo calls the package that `-p` names, if there is one.
fn package_id(package: &str) -> anyhow::Result<Option<String>> {
    let out = cargo().args(["pkgid", "-p", package]).stdin(Stdio::null()).stderr(Stdio::null()).output().context("start cargo")?;
    Ok(out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim_end().to_owned()))
}

/// What cargo made, now or before.
#[derive(Default)]
struct Built {
    artifacts: Vec<Artifact>,
    /// The build scripts that ran, as [`depinfo::script`] reads them.
    scripts: Vec<(String, [PathBuf; 2])>,
}

/// Runs cargo and returns what it compiled, now or before. The user sees what they would without the JSON: what cargo
/// says on stderr, and on stdout what a macro printed.
fn compile(mut cmd: Command) -> anyhow::Result<(ExitStatus, Built)> {
    let mut child = cmd.stdout(Stdio::piped()).spawn().context("start cargo")?;
    let read = |child: &mut Child| -> anyhow::Result<Built> {
        let mut built = Built::default();
        for line in BufReader::new(child.stdout.take().context("cargo's output")?).split(b'\n') {
            let mut line = line?;
            match serde_json::from_slice::<serde_json::Value>(&line) {
                Ok(message) if message["reason"].is_string() => {
                    built.artifacts.extend(depinfo::artifact(&message));
                    built.scripts.extend(depinfo::script(&message));
                }
                _ => {
                    line.push(b'\n');
                    // Nobody reading it doesn't change the answer, and cargo still has to finish.
                    drop(std::io::stdout().write_all(&line));
                }
            }
        }
        Ok(built)
    };
    match read(&mut child) {
        Ok(built) => Ok((child.wait()?, built)),
        Err(e) => {
            // Not left running after we are gone.
            drop(child.kill());
            drop(child.wait());
            Err(e)
        }
    }
}

/// Clippy for these crates, or their tests: under nextest, those that the filterset matches.
fn step<'a>(verb: &str, crates: impl IntoIterator<Item = &'a Krate>, all_features: bool, filterset: Option<&str>) -> Command {
    let mut cmd = cargo();
    let nextest = filterset.filter(|_| verb == "test");
    cmd.args(match (verb, nextest) {
        ("clippy", _) => &["clippy", "--all-targets"][..],
        (_, None) => &["test", "--no-fail-fast"],
        (_, Some(_)) => &["nextest", "run", "--no-fail-fast"],
    });
    cmd.args(all_features.then_some("--all-features"));
    cmd.args(crates.into_iter().flat_map(|k| ["-p", &k.id]));
    if verb == "clippy" {
        // Not `--no-deps`: cargo would then reuse what it built of a crate without linting it.
        cmd.args(["--message-format", "json-render-diagnostics", "--", "-D", "warnings"]);
    }
    if let Some(expr) = nextest {
        // Its default lets a filterset that matches nothing pass.
        cmd.args(["--no-tests=fail", "-E", expr]);
    }
    cmd
}

/// Whether a step passed. Cargo that never got to compile is not a crate that failed, nor is a nextest that is missing or
/// that the filterset left nothing to run.
fn passed(verb: &str, status: ExitStatus, filterset: Option<&str>) -> anyhow::Result<bool> {
    if !status.success() {
        // `cargo clippy` starts another cargo, and exits with 255 when that one is killed.
        let killed = status.code().is_none() || (verb == "clippy" && status.code() == Some(255));
        anyhow::ensure!(!killed, "can't tell, cargo was killed ({verb})");
        if verb == "clippy" {
            let clippy = cargo().args(["clippy", "--version"]).stdout(Stdio::null()).stderr(Stdio::null()).status()?;
            anyhow::ensure!(clippy.success(), "can't tell, clippy isn't installed");
        }
        if verb == "test" && filterset.is_some() {
            let nextest = cargo().args(["nextest", "--version"]).stdout(Stdio::null()).stderr(Stdio::null()).status()?;
            anyhow::ensure!(nextest.success(), "can't tell, cargo-nextest isn't installed");
            // nextest's exit code for "no tests to run".
            anyhow::ensure!(status.code() != Some(4), "can't tell, the filterset matches no test");
            // Its exit code for a filterset it rejects: a syntax error, but also a `binary()` or `package()` that this commit
            // doesn't have. The code can't tell them apart.
            anyhow::ensure!(status.code() != Some(94), "can't tell, nextest rejects the filterset");
        }
    }
    Ok(status.success())
}

/// `text` as one word of a shell, so that the line it is in can be pasted back.
pub(crate) fn quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// A path for a message: one that isn't UTF-8 is quoted as git does, so that it says which file it is.
pub(crate) fn path_text(path: &Path) -> String {
    if let Some(text) = path.to_str() {
        return text.to_owned();
    }
    let mut text = String::from("\"");
    for &byte in path.as_os_str().as_encoded_bytes() {
        match byte {
            b'"' | b'\\' => text.extend(['\\', byte.into()]),
            b' '..=b'~' => text.push(byte.into()),
            7..=13 => text.extend(['\\', b"abtnvfr"[usize::from(byte - 7)].into()]),
            _ => text.push_str(&format!("\\{byte:03o}")),
        }
    }
    text + "\""
}

/// `text` without what ends a line or moves the cursor: a file can have any name, and one crate has one line.
fn one_line(text: &str) -> String {
    text.chars().flat_map(|c| if c.is_control() { c.escape_default().collect() } else { vec![c] }).collect()
}

fn names<'a>(crates: impl IntoIterator<Item = &'a Krate>) -> String {
    crates.into_iter().map(|k| k.name.as_str()).collect::<Vec<_>>().join(", ")
}

/// The features of every package in a build of the whole workspace, at the merge base and now.
fn features_around(workspace: &Workspace, top: &Path, merge_base: &str, files: &[PathBuf]) -> anyhow::Result<(Features, Features)> {
    std::thread::scope(|scope| {
        let now = scope.spawn(|| workspace.features(None));
        let before = workspace.features_before(top, merge_base, files);
        Ok((before?, now.join().map_err(|_| anyhow::anyhow!("reading the features panicked"))??))
    })
}

/// The members that use a package whose features changed, and that the tests in the first steps aren't run for.
struct Shared<'a> {
    workspace: &'a Workspace,
    /// The features now, in a build of the whole workspace.
    whole: Features,
    /// The packages whose features changed.
    moved: BTreeSet<usize>,
    crates: BTreeSet<Krate>,
    /// What [`Shared::others`] said, by what it was asked for: each time is a run of cargo.
    asked: Mutex<BTreeMap<BTreeSet<Krate>, BTreeSet<usize>>>,
}

impl<'a> Shared<'a> {
    /// `None` if there is no such member. `tested` are the crates that the first steps test.
    fn find(workspace: &'a Workspace, (before, whole): (Features, Features), tested: &[Krate]) -> Option<Self> {
        let nodes = &workspace.nodes;
        let moved = affected::refeatured(nodes, &whole, &before);
        let mut crates = affected::who_uses(nodes, &moved);
        crates.retain(|k| !tested.contains(k));
        if crates.is_empty() {
            return None;
        }
        say(&format!("features changed of {}, used by {}", names(moved.iter().map(|&i| &nodes[i].krate)), names(&crates)));
        Some(Self { workspace, whole, moved, crates, asked: Mutex::default() })
    }

    /// The packages that a step for `crates` builds with other features than the whole workspace does.
    fn others(&self, crates: &BTreeSet<Krate>) -> anyhow::Result<BTreeSet<usize>> {
        let asked = || self.asked.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(others) = asked().get(crates) {
            return Ok(others.clone());
        }
        let features = self.workspace.features(Some(crates)).context("can't tell")?;
        let others = affected::refeatured(&self.workspace.nodes, &features, &self.whole);
        asked().insert(crates.clone(), others.clone());
        Ok(others)
    }

    /// [`Shared::step`] for each of `done`, with what they ask cargo for asked at the same time.
    fn steps(&self, done: [&[Krate]; 2]) -> anyhow::Result<[BTreeSet<Krate>; 2]> {
        let mut ask = BTreeSet::new();
        for done in done {
            let done: BTreeSet<Krate> = done.iter().cloned().collect();
            let left = &self.crates - &done;
            if left.len() < self.crates.len() {
                ask.insert(done);
            }
            ask.insert(left);
        }
        ask.retain(|crates| !crates.is_empty());
        std::thread::scope(|scope| {
            for crates in &ask {
                // One that fails is asked again below, if a step needs it, and says why there.
                scope.spawn(|| drop(self.others(crates)));
            }
        });
        Ok([self.step(done[0])?, self.step(done[1])?])
    }

    /// What to run a step for that was run for `done`. With who else asks for the features, if anybody is left to run it for.
    fn step(&self, done: &[Krate]) -> anyhow::Result<BTreeSet<Krate>> {
        let done = done.iter().cloned().collect();
        let mut crates = &self.crates - &done;
        if crates.len() < self.crates.len() && !self.others(&done)?.is_disjoint(&self.moved) {
            crates.clone_from(&self.crates);
        }
        if !crates.is_empty() {
            // Alone they would pass without the feature that the change turned on.
            crates.extend(affected::who_uses(&self.workspace.nodes, &(&self.others(&crates)? & &self.moved)));
        }
        Ok(crates)
    }
}

/// Clippy, then test, the members in `shared`. `steps` have passed. With the others whose tests ran too, for their features.
fn recheck(
    shared: &Shared<'_>,
    steps: &[(&str, Vec<Krate>); 2],
    filterset: Option<&str>,
) -> anyhow::Result<(Verdict, String, BTreeSet<Krate>)> {
    let nodes = &shared.workspace.nodes;
    let (mut helpers, mut tested) = (BTreeSet::new(), BTreeSet::new());
    for (verb, done) in steps {
        let mut crates = shared.step(done)?;
        if crates.is_empty() {
            continue;
        }
        loop {
            let mut cmd = step(verb, &crates, shared.workspace.all_features, filterset);
            let status = if *verb == "clippy" { compile(cmd)?.0 } else { cmd.status().context("start cargo")? };
            if passed(verb, status, filterset)? {
                break;
            }
            // One of them can use a feature that only some other crate asks for. That isn't the change's fault, so it has to fail
            // with that crate too.
            let more = &affected::who_uses(nodes, &shared.others(&crates)?) - &crates;
            if more.is_empty() {
                return Ok((Verdict::Failed, format!("{verb} {}", names(&crates)), tested));
            }
            say(&format!("{verb} again with {}, for the features of the whole workspace", names(&more)));
            crates.extend(more);
        }
        let more = &crates - &shared.crates;
        if *verb == "test" {
            tested.clone_from(&more);
        }
        helpers.extend(more);
    }
    let with = if helpers.is_empty() { String::new() } else { format!(" (built with {})", names(&helpers)) };
    Ok((Verdict::Passed, format!("clippy and test {}{with}", names(&shared.crates)), tested))
}

/// `path` past its symlinks, if it is there.
fn real(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| repo::normal(path))
}

/// Whether cargo watches one of `files` for the build script of the package in `dir`, by what that `printed`. None if that can't
/// be read, or if it says nothing and one of the files below the package may be none of those that cargo would put in it.
fn watches(dir: &Path, printed: &[PathBuf; 2], files: &[&Path]) -> Option<bool> {
    let text = printed.iter().find_map(|f| std::fs::read(f).ok())?;
    let text = String::from_utf8_lossy(&text);
    let Some(watched) = depinfo::watched(&text) else {
        let below: Vec<PathBuf> = files.iter().map(|f| real(f)).filter(|f| f.starts_with(dir)).collect();
        // It leaves out a package below this one, and what the manifest says.
        let manifest = std::fs::read_to_string(dir.join("Cargo.toml")).unwrap_or_default();
        let all = !["include", "exclude", "\\"].iter().any(|key| manifest.contains(key));
        let inner = |f: &PathBuf| f.ancestors().skip(1).take_while(|d| *d != dir).any(|d| d.join("Cargo.toml").exists());
        let sure = below.iter().any(|f| all && !inner(f));
        return if sure || below.is_empty() { Some(sure) } else { None };
    };
    let watched: Vec<PathBuf> = watched.iter().map(|path| real(&dir.join(path))).collect();
    Some(files.iter().map(|f| real(f)).any(|file| watched.iter().any(|w| file.starts_with(w))))
}

/// Whether a change to `files` can have given a package other features, when only `checked` of so many `members` were looked at.
fn can_refeature(files: &[PathBuf], checked: usize, members: usize) -> bool {
    checked < members && files.iter().any(|f| f.ends_with("Cargo.toml") || f.ends_with("Cargo.lock"))
}

/// The change since a base, and what it touches.
struct Change {
    top: PathBuf,
    workspace: Workspace,
    merge_base: String,
    files: Vec<PathBuf>,
    lists: affected::Lists,
    plan: affected::Plan,
    /// The deleted files that a Rust file may still name.
    gone: repo::Gone,
    /// Who reads one of the files that are still there from another crate, or through a symlink.
    readers: Readers,
    /// What [`Change::features`] is to say, if it was read ahead.
    ahead: RefCell<Option<anyhow::Result<(Features, Features)>>>,
}

impl Change {
    /// In the graph with all features if `all_features`, for this platform and `platforms`. With `ahead`, the features that the
    /// change can have moved are read beside the sources, for who needs them next.
    fn since(base: &str, ignore: &[String], all_features: bool, platforms: &[String], ahead: bool) -> anyhow::Result<Self> {
        let top = PathBuf::from(repo::git(Path::new("."), &["rev-parse", "--show-toplevel"])?.trim_end().to_owned()).canonicalize()?;
        // Git walks the whole checkout for the untracked files and again for the ignored ones, so that goes on beside the rest.
        let (workspace, merge_base, files, listed) = std::thread::scope(|scope| {
            let panicked = |_| anyhow::anyhow!("listing the files panicked");
            let listing = scope.spawn(|| anyhow::Ok((repo::tracked(&top)?, repo::ignored(&top)?)));
            let untracked = scope.spawn(|| repo::untracked(&top, "."));
            // Before git compares: resolving can rewrite `Cargo.lock`, which is then a change, or make it.
            let workspace = repo::workspace(&top, all_features, platforms)?;
            let merge_base = repo::merge_base(&top, base)?;
            let lock = if workspace.root.starts_with(&top) { repo::untracked(&workspace.root, "Cargo.lock")? } else { Vec::new() };
            let files = repo::changed(&top, &merge_base, || Ok([untracked.join().map_err(panicked)??, lock].concat()))?;
            let (tracked, ignored) = listing.join().map_err(panicked)??;
            let listed = repo::Listed::new(&top, tracked, &files, ignored);
            anyhow::Ok((workspace, merge_base, files, listed))
        })?;
        let (root, nodes) = (&workspace.root, &workspace.nodes);
        anyhow::ensure!(!files.is_empty(), "can't tell, nothing changed since the merge base of {base}");
        let lists = repo::lists(&top, &merge_base, &workspace, &files, ignore)?;
        let narrowed = repo::narrow(&top, &merge_base, root, nodes, &files);
        let mut plan = affected::plan(root, nodes, &files, &narrowed, &repo::manifest_dirs(&top, &files), &lists);
        let kept: Vec<&Path> = files.iter().map(PathBuf::as_path).filter(|f| !lists.ignore.iter().any(|i| f.starts_with(i))).collect();
        let (there, deleted): (Vec<&Path>, Vec<&Path>) = kept.iter().partition(|f| f.symlink_metadata().is_ok());
        let ahead = ahead && can_refeature(&files, plan.changed.len(), plan.members);
        // None of these needs another's answer, and each takes long in a large repository.
        let (features, scans) = std::thread::scope(|scope| {
            let panicked = |_| anyhow::anyhow!("reading the sources panicked");
            let features = ahead.then(|| scope.spawn(|| features_around(&workspace, &top, &merge_base, &files)));
            let scans = Sources::read(&top, &workspace, &listed, &kept).and_then(|sources| {
                std::thread::scope(|scope| {
                    let gone = scope.spawn(|| repo::gone_but_named(&top, &kept, &files, &listed, &sources));
                    // Who names a deleted file tells by failing: its build, or a test that opens the file.
                    let namers = scope.spawn(|| sources.readers(&deleted, true));
                    let readers = sources.readers(&there, false);
                    Ok((gone.join().map_err(panicked)??, readers?, namers.join().map_err(panicked)??))
                })
            });
            let features = features.map(|f| f.join().unwrap_or_else(|_| Err(anyhow::anyhow!("reading the features panicked"))));
            (features, scans)
        });
        let (mut gone, mut readers, namers) = scans?;
        plan.add_namers(nodes, &gone.by);
        readers.links.retain(|f| !lists.ignore.iter().any(|i| f.starts_with(i)));
        plan.add_readers(nodes, &readers);
        plan.add_readers(nodes, &namers);
        readers.through.extend(namers.through);
        gone.named.extend(namers.compiles.into_iter().chain(namers.scripts).chain(namers.handed).map(|(_, file)| file));
        Ok(Self { top, workspace, merge_base, files, lists, plan, gone, readers, ahead: RefCell::new(features) })
    }

    /// The changed file that is at `path`, or the one with a string that leads to a changed file.
    fn changed_at(&self, path: &Path) -> Option<PathBuf> {
        let is_changed = |f: &PathBuf| self.files.binary_search(f).is_ok() && !self.lists.ignore.iter().any(|i| f.starts_with(i));
        let places = [Some(repo::normal(path)), path.canonicalize().ok()];
        places.into_iter().flatten().find(|f| is_changed(f) || self.readers.through.contains(f))
    }

    /// The linted members that read a changed file and that the plan doesn't test: rustc says so, or their build script does,
    /// whatever made up the path. One that can't be asked counts too.
    fn found_out(&self, built: &Built) -> BTreeSet<Krate> {
        let root = &self.workspace.root;
        let files: Vec<&Path> = self.files.iter().map(|f| &**f).filter(|f| !self.lists.ignore.iter().any(|i| f.starts_with(i))).collect();
        let member = |id: &str| self.workspace.nodes.iter().find(|n| n.member && n.krate.id == id).map(|n| n.krate.clone());
        let mut known = BTreeMap::new();
        let mut found = BTreeSet::new();
        for artifact in &built.artifacts {
            let Some(krate) = member(&artifact.package).filter(|k| !self.plan.changed.contains(k) && !found.contains(k)) else { continue };
            let mut read = repo::reads(root, artifact);
            if read.is_empty() {
                found.insert(krate);
                continue;
            }
            // Clippy names the root manifest among the sources of every crate, so that says nothing of one that can't read it.
            let may = self.readers.may.iter().any(|&i| self.workspace.nodes[i].krate == krate);
            read.retain(|f| may || *f != root.join("Cargo.toml"));
            if read.drain(..).any(|f| *known.entry(f).or_insert_with_key(|f| self.changed_at(f).is_some())) {
                found.insert(krate);
            }
        }
        for (id, printed) in &built.scripts {
            let node = self.workspace.nodes.iter().find(|n| n.member && n.krate.id == *id && !self.plan.changed.contains(&n.krate));
            let Some((dir, krate)) = node.and_then(|n| Some((n.dir.as_deref()?, &n.krate))) else { continue };
            if watches(dir, printed, &files).unwrap_or(true) {
                found.insert(krate.clone());
            }
        }
        found
    }

    /// Adds the members that [`Change::found_out`] finds in `built`, clippy's, to the tests, and runs clippy for who uses them.
    /// Which crates it ran for, if that failed.
    fn promote(
        &self,
        steps: &mut [(&str, Vec<Krate>); 2],
        built: &mut Built,
        filterset: Option<&str>,
    ) -> anyhow::Result<Option<BTreeSet<Krate>>> {
        let found = self.found_out(built);
        if found.is_empty() {
            return Ok(None);
        }
        say(&format!("read a changed file, or may have, so tested too: {}", names(&found)));
        let nodes = &self.workspace.nodes;
        let at = (0..nodes.len()).filter(|&i| found.contains(&nodes[i].krate)).collect();
        let [(verb, linted), (_, tested)] = steps;
        tested.extend(found);
        tested.sort();
        let users = &affected::who_uses(nodes, &at) - &linted.iter().cloned().collect();
        if users.is_empty() {
            return Ok(None);
        }
        let (status, more) = compile(step(verb, &users, self.workspace.all_features, filterset))?;
        if !passed(verb, status, filterset)? {
            return Ok(Some(users));
        }
        built.artifacts.extend(more.artifacts);
        built.scripts.extend(more.scripts);
        linted.extend(users);
        linted.sort();
        Ok(None)
    }

    /// Why a crate that names a changed file of another isn't vouched for by the steps, which passed.
    fn unseen(&self, built: &Built, hint: &str) -> Vec<String> {
        let nodes = &self.workspace.nodes;
        let mut reasons = Vec::new();
        for node in nodes.iter().filter(|n| !n.member) {
            let own = built.artifacts.iter().filter(|a| a.package == node.krate.id);
            let mut read = own.flat_map(|a| repo::reads(&self.workspace.root, a)).filter_map(|f| self.changed_at(&f));
            if let Some(file) = read.find(|f| !self.plan.path_crates.contains(f)) {
                reasons.push(format!("nothing runs the tests of {}, which read {}", node.krate.name, self.shown(&[&file])));
            }
        }
        let foreign = |node: usize, file: &Path| nodes[node].member && affected::owner(nodes, file) != Some(node);
        let mut compiled: BTreeMap<usize, BTreeSet<PathBuf>> = BTreeMap::new();
        let names = self.readers.compiles.iter().map(|at| (at, false));
        let handed = self.readers.handed.iter().filter(|at| !self.readers.compiles.contains(at)).map(|at| (at, true));
        for ((node, file), handed) in names.chain(handed).filter(|((node, file), _)| foreign(*node, file)) {
            let sources = compiled.entry(*node).or_insert_with(|| {
                let own = built.artifacts.iter().filter(|a| a.package == nodes[*node].krate.id);
                own.flat_map(|a| repo::reads(&self.workspace.root, a)).map(|f| real(&f)).collect()
            });
            if !sources.contains(&real(file)) {
                let (file, name) = (self.shown(&[file]), &nodes[*node].krate.name);
                reasons.push(if handed {
                    format!(
                        "{file} changed and {name} hands it to a macro that didn't tell rustc of it, so cargo may have the old expansion"
                    )
                } else {
                    format!("{file} changed and {name} names it, but didn't compile it{hint}")
                });
            }
        }
        for (node, file) in self.readers.scripts.iter().filter(|(node, file)| foreign(*node, file)) {
            let Some(dir) = &nodes[*node].dir else { continue };
            let mut printed = built.scripts.iter().filter(|(id, _)| *id == nodes[*node].krate.id).peekable();
            if printed.peek().is_none() || !printed.all(|(_, at)| watches(dir, at, &[file]) == Some(true)) {
                let name = &nodes[*node].krate.name;
                let why = "names it without `cargo::rerun-if-changed`, so cargo may not have run it again";
                reasons.push(format!("{} changed and the build script of {name} {why}", self.shown(&[file])));
            }
        }
        reasons
    }

    /// These files from the git top level, for a message.
    fn shown(&self, files: &[&Path]) -> String {
        files.iter().map(|f| path_text(f.strip_prefix(&self.top).unwrap_or(f))).collect::<Vec<_>>().join(", ")
    }

    /// Why no changed file belongs to a crate.
    fn nothing(&self) -> anyhow::Error {
        let wide: Vec<_> = self.plan.workspace_wide.iter().map(PathBuf::as_path).collect();
        let is_ignored = |f: &&Path| !wide.contains(f) && self.lists.ignore.iter().any(|i| f.starts_with(i));
        let ignored: Vec<_> = self.files.iter().map(PathBuf::as_path).filter(is_ignored).collect();
        let why = [("workspace-wide", wide), ("ignored", ignored)].into_iter().filter(|(_, files)| !files.is_empty());
        let why = why.map(|(what, files)| format!(" ({what}: {})", self.shown(&files))).collect::<Vec<_>>().concat();
        anyhow::anyhow!("can't tell, no changed file belongs to a crate{why}")
    }

    /// Whether the change can have given a package other features, when only `checked` members were looked at.
    fn can_refeature(&self, checked: usize) -> bool {
        can_refeature(&self.files, checked, self.plan.members)
    }

    fn features(&self) -> anyhow::Result<(Features, Features)> {
        let ahead = self.ahead.take();
        ahead.unwrap_or_else(|| features_around(&self.workspace, &self.top, &self.merge_base, &self.files))
    }

    /// Why members that aren't in `checked` can break although their files didn't change: a changed manifest can move a package that
    /// others use too, and with no lockfile in git at the merge base nothing shows which.
    fn unlocked(&self, checked: &BTreeSet<Krate>) -> Option<String> {
        let (root, nodes) = (&self.workspace.root, &self.workspace.nodes);
        // `--ignore` can't speak for the manifest of a crate that cargo loaded. A deleted one may have been a member's.
        let loaded = |f: &Path| f.parent().is_some_and(|dir| dir == root || nodes.iter().any(|n| n.dir.as_deref() == Some(dir)));
        let ignored = |f: &Path| self.lists.ignore.iter().any(|i| f.starts_with(i));
        let manifests: Vec<&Path> = self.files.iter().map(PathBuf::as_path).filter(|f| f.ends_with("Cargo.toml")).collect();
        let manifests: Vec<&Path> = manifests.into_iter().filter(|f| loaded(f) || !ignored(f)).collect();
        if manifests.is_empty() {
            return None;
        }
        // A package by path has one version, the one that is there.
        let movable = (0..nodes.len()).filter(|&i| nodes[i].source.is_some()).collect();
        let left = &affected::who_uses(nodes, &movable) - checked;
        let lock = root.join("Cargo.lock");
        if left.is_empty() || repo::before(&self.top, &self.merge_base, &lock).is_some() {
            return None;
        }
        Some(format!(
            "{} changed and git has no {} at the merge base to show which packages that moved, so it can break {}",
            self.shown(&manifests),
            self.shown(&[&lock]),
            names(&left)
        ))
    }

    /// Who is left to check for changed features after `steps`, or why that can't be told.
    fn shared(&self, steps: &[(&str, Vec<Krate>); 2]) -> Result<Option<Shared<'_>>, String> {
        let tested = &steps[1].1;
        // Nothing else changes the features of a package. If every member changed, nobody is left to find.
        if !self.can_refeature(tested.len()) {
            return Ok(None);
        }
        self.features().map(|features| Shared::find(&self.workspace, features, tested)).map_err(|e| blind(&e))
    }

    /// Why steps that pass don't vouch for the change, as far as it shows before anything is built: a file that no step covers,
    /// then one that is gone and may still be named.
    fn uncovered(&self) -> [Option<String>; 2] {
        let unchecked = self.plan.unchecked();
        let named: Vec<&Path> = self.gone.named.iter().map(PathBuf::as_path).filter(|f| !unchecked.contains(f)).collect();
        let hint = if self.workspace.all_features { "" } else { " (try --all-features)" };
        [
            (!unchecked.is_empty()).then(|| format!("{} changed and no step covers it", self.shown(&unchecked))),
            (!named.is_empty()).then(|| format!("{} {}{hint}", self.shown(&named), repo::GONE)),
        ]
    }

    /// Prints what `affected` starts with, `steps` and then who shares a changed feature, each crate with its reason. `what` is the
    /// command.
    fn print_plan(&self, what: &str, steps: &[(&str, Vec<Krate>); 2]) -> anyhow::Result<Answered> {
        let nodes = &self.workspace.nodes;
        let mut lines = Vec::new();
        let (mut linted, mut tested) = (BTreeSet::new(), BTreeSet::new());
        let mut add = |[lint, test]: [&BTreeSet<Krate>; 2], why: &dyn Fn(&Krate) -> String| {
            let verb = |k: &Krate| match (lint.contains(k), test.contains(k)) {
                (true, true) => "clippy and test",
                (true, false) => "clippy",
                _ => "test",
            };
            // The tested ones first, as the answer of a run has them.
            let (first, rest): (BTreeSet<&Krate>, BTreeSet<&Krate>) = lint.union(test).partition(|k| test.contains(k));
            lines.extend(first.into_iter().chain(rest).map(|k| format!("{} {}: {}\n", verb(k), k.name, one_line(&why(k)))));
            linted.extend(lint.iter().cloned());
            tested.extend(test.iter().cloned());
        };
        let [lint, test] = [0, 1].map(|i| steps[i].1.iter().cloned().collect());
        add([&lint, &test], &|k| self.plan.why.get(k).map_or_else(String::new, |why| why.text(|f| self.shown(&[f]))));
        let shared = self.shared(steps);
        let mut late = None;
        if let Ok(Some(shared)) = &shared {
            let ways = affected::ways(nodes, &shared.moved);
            let why = |k: &Krate| {
                let at = nodes.iter().position(|n| n.krate == *k);
                match at.and_then(|at| ways.get(&at)).filter(|_| shared.crates.contains(k)) {
                    Some(way) => format!("{}; {} has other features now", way.text(nodes), nodes[way.of].krate.name),
                    None if shared.crates.contains(k) => "it has other features now".to_owned(),
                    None => "built along, for the features it asks for".to_owned(),
                }
            };
            match shared.steps([&steps[0].1, &steps[1].1]) {
                Ok([lint, test]) => add([&lint, &test], &why),
                // A run gets here after its first steps, and ends with this.
                Err(e) => late = Some(format!("the features of a part of the workspace can't be read: {:#}", e.root_cause())),
            }
        }
        if lines.is_empty() && late.is_none() {
            return Err(self.nothing());
        }
        // Nobody reading it doesn't change the answer.
        drop(std::io::stdout().write_all(lines.concat().as_bytes()));
        say("only a build tells the rest: it can fail, add crates (one that turns out to read a changed file is tested, and who uses it \
             is linted), or end in 125 (such as for a changed source file that nothing compiles)");
        let count = format!("{what}: clippy {}, test {}, of {} crates", linted.len(), tested.len(), self.plan.members);
        // As a run counts them.
        let rechecked = shared.as_ref().ok().and_then(Option::as_ref).into_iter().flat_map(|shared| &shared.crates);
        let unlocked = self.unlocked(&steps[1].1.iter().chain(rechecked).cloned().collect());
        let reasons: Vec<String> = self.uncovered().into_iter().flatten().chain(unlocked).chain(shared.err()).chain(late).collect();
        anyhow::ensure!(reasons.is_empty(), "can't tell, {} ({PLANNED}: {count})", reasons.join("; "));
        Ok(Answered::Planned(count))
    }

    /// What linting the docs of `linted` doesn't vouch for, although it passed.
    fn undocumented(&self, linted: &[Krate], documents: &repo::Documents, reports: &[rustdoc::Report]) -> anyhow::Result<Vec<String>> {
        let mut reasons = Vec::new();
        let unchecked = self.plan.unchecked();
        if !unchecked.is_empty() {
            reasons.push(format!("{} changed and no step covers it", self.shown(&unchecked)));
        }

        let read: BTreeSet<PathBuf> = reports.iter().flat_map(|r| &r.read).filter_map(|f| f.canonicalize().ok()).collect();
        let sources = self.plan.sources.iter().filter(|f| !unchecked.contains(&f.as_path()));
        let named: Vec<&Path> = self.gone.named.iter().map(PathBuf::as_path).filter(|f| !unchecked.contains(f)).collect();
        if !named.is_empty() {
            reasons.push(format!("{} {} (try -- --all-features)", self.shown(&named), repo::GONE));
        }
        // Any other one that is gone has nothing left to document.
        let unread: Vec<&Path> = sources.filter(|f| f.canonicalize().is_ok_and(|f| !read.contains(&f))).map(PathBuf::as_path).collect();
        if !unread.is_empty() {
            let texts = read.iter().filter_map(|f| std::fs::read_to_string(f).ok());
            let named = texts.flat_map(|text| rustdoc::named(&text)).collect();
            // The deepest one owns it: a crate can be in the `tests/` of another.
            let owner = |f: &Path| documents.packages.iter().filter(|p| f.starts_with(&p.dir)).max_by_key(|p| p.dir.components().count());
            let never = |f: &&Path| owner(f).is_some_and(|p| p.never_documents(f, &named));
            let unread: Vec<&Path> = unread.into_iter().filter(|f| !never(f)).collect();
            if !unread.is_empty() {
                reasons.push(format!("{} changed and no documented crate read it (try -- --all-features)", self.shown(&unread)));
            }
        }

        reasons.extend(self.unlocked(&linted.iter().cloned().collect()));
        if self.can_refeature(linted.len()) {
            let nodes = &self.workspace.nodes;
            match self.features() {
                Ok((before, now)) => {
                    let moved = affected::refeatured(nodes, &now, &before);
                    let mut shared = affected::who_uses(nodes, &moved);
                    shared.retain(|k| !linted.contains(k));
                    if !shared.is_empty() {
                        let moved = names(moved.iter().map(|&i| &nodes[i].krate));
                        reasons.push(format!("features changed of {moved}, used by {}, which this didn't lint", names(&shared)));
                    }
                }
                Err(e) => reasons.push(blind(&e)),
            }
        }
        if repo::changed_files(&self.top, &self.merge_base)? != self.files {
            reasons.push("files were added to the change, or taken from it, while it was linted".to_owned());
        }
        Ok(reasons)
    }
}

fn blind(why: &anyhow::Error) -> String {
    format!("the features before the change can't be read, so it can break a crate that only shares a dependency: {why:#}")
}

/// The doc lints of `package`s, or of the crates a change since `base` reaches: the changed ones and the ones that use them, as
/// `affected` finds them. When it may pass is in `rustdoc`.
fn doc_lints(base: Option<&str>, package: Vec<String>, ignore: &[String], extra: &[OsString]) -> anyhow::Result<(Verdict, String)> {
    // A feature or a platform that cargo is asked for can make a crate a dependent. Any feature counts as all of them.
    let given: Vec<String> = extra.iter().map(|arg| arg.to_string_lossy().into_owned()).collect();
    let features = given.iter().any(|arg| arg == "--all-features" || arg.starts_with("--features") || arg.starts_with("-F"));
    let mut platforms: Vec<String> = given.iter().filter_map(|arg| arg.strip_prefix("--target=")).map(str::to_owned).collect();
    platforms.extend(given.windows(2).filter(|two| two[0] == "--target").map(|two| two[1].clone()));
    platforms.extend(std::env::var("CARGO_BUILD_TARGET"));
    let change = base.map(|base| Change::since(base, ignore, features, &platforms, false)).transpose()?;
    let crates = match &change {
        Some(Change { plan, .. }) => [&plan.changed[..], &plan.dependents].concat(),
        // As `-p` takes it, until cargo has read the workspace.
        None => package.into_iter().map(|name| Krate { id: name.clone(), name }).collect(),
    };
    if let (Some(change), true) = (&change, crates.is_empty()) {
        return Err(change.nothing());
    }
    let what = format!("rustdoc {}", names(&crates));
    let documents = repo::documents()?;
    let (passed, reports) = rustdoc::run(&crates.iter().map(|k| k.id.clone()).collect::<Vec<_>>(), extra, &documents)?;

    let mut packages = Vec::new();
    for krate in &crates {
        let id = if change.is_some() { Some(krate.id.clone()) } else { package_id(&krate.id)? };
        let Some(id) = id else { return Ok((Verdict::Unknown(NO_CRATE), what)) };
        let found = documents.packages.iter().find(|p| p.id == id);
        packages.push(found.with_context(|| format!("can't tell, {} isn't a member of this workspace", krate.name))?);
    }
    let reasons = match (rustdoc::verdict(passed, &reports, &packages), &change) {
        (Ok(false), _) => return Ok((Verdict::Failed, what)),
        (Err(why), _) => vec![why],
        (Ok(true), None) => Vec::new(),
        (Ok(true), Some(change)) => {
            let mut reasons = change.undocumented(&crates, &documents, &reports)?;
            // From `build.target` in a configuration file.
            let known = |triple: &String| *triple == change.workspace.host || platforms.contains(triple);
            let others: BTreeSet<&str> =
                reports.iter().filter_map(|r| r.triple.as_ref()).filter(|t| !known(t)).map(String::as_str).collect();
            if !others.is_empty() {
                let others = others.into_iter().collect::<Vec<_>>().join(", ");
                reasons.push(format!("cargo documents for {others}, where other crates can be dependents (name it with -- --target)"));
            }
            reasons
        }
    };
    anyhow::ensure!(reasons.is_empty(), "can't tell, {} ({what})", reasons.join("; "));
    Ok((Verdict::Passed, what))
}

/// Lints the crates a change since `base` reaches in each of the workspace's sets (`one_unit::clippy`). A set in another workspace has no
/// graph here to say who uses what, so all its crates are asked for, and the ones whose inputs passed before aren't linted again. So
/// are all of this one's when the change can reach any of them: by a configuration file, or by the features of a dependency. And so are
/// they in a set with a `cfg` or an `env`: the graph here is read without these, and a `[target.'cfg(..)'.dependencies]` table can make a
/// crate a dependent only with them.
fn clippy_affected(base: &str, ignore: &[String]) -> anyhow::Result<(Verdict, String)> {
    let (root, metadata) = repo::workspace_metadata()?;
    let mut sets = clippy::sets(&metadata).context("can't tell")?;
    let mut platforms: Vec<String> = sets.iter().filter_map(|set| set.target.clone()).collect();
    platforms.extend(std::env::var("CARGO_BUILD_TARGET"));
    // Any feature counts as all of them.
    let change = Change::since(base, ignore, sets.iter().any(|set| !set.features.is_empty()), &platforms, false)?;
    let Change { workspace, lists, plan, .. } = &change;
    let shown = |files: &BTreeSet<PathBuf>| change.shown(&files.iter().map(PathBuf::as_path).collect::<Vec<_>>());
    if !lists.edited.is_empty() {
        say(&format!("this change edits the list in {}, so it excuses no file yet", shown(&lists.edited)));
    }

    let reached: BTreeSet<Krate> = plan.changed.iter().chain(&plan.dependents).cloned().collect();
    let whole = !plan.workspace_wide.is_empty() || change.can_refeature(reached.len());
    let members: BTreeSet<Krate> = workspace.nodes.iter().filter(|n| n.member).map(|n| n.krate.clone()).collect();
    let crates = if whole { members.clone() } else { reached };
    let elsewhere = |set: &clippy::Set| !set.workspace.is_empty();
    if crates.is_empty() && !sets.iter().any(elsewhere) {
        return Err(change.nothing());
    }
    for set in sets.iter_mut().filter(|set| !elsewhere(set)) {
        let asked = if set.cfg.is_empty() && set.env.is_empty() { &crates } else { &members };
        set.crates = Some(asked.iter().map(|k| k.name.clone()).collect());
    }
    let report = clippy::run(&root, &sets, Some(&repo::target_dir()?.join("one-unit-clippy"))).context("can't tell")?;

    // The crates of the other workspaces, which this one's graph doesn't have.
    let others: BTreeSet<&PathBuf> =
        sets.iter().filter(|set| elsewhere(set)).filter_map(|set| report.crates.get(&set.name)).flatten().collect();
    let theirs = |file: &Path| {
        let holds = |dir: &&Path| others.contains(&dir.to_path_buf()) || dir.join("Cargo.toml").is_file();
        file.ancestors().skip(1).find(holds).is_some_and(|dir| others.contains(&dir.to_path_buf()))
    };
    if crates.is_empty() && !change.files.iter().any(|f| theirs(f)) {
        return Err(change.nothing());
    }
    let counts = format!("{} linted, {} passed before, {} the same as in an earlier set", report.linted, report.reused, report.same);
    let which = if crates.is_empty() { "other workspaces".to_owned() } else { names(&crates) };
    let what = format!(
        "clippy --affected {base}: {which} in {} ({counts})",
        if sets.len() == 1 { "1 set".to_owned() } else { format!("{} sets", sets.len()) }
    );
    if !report.failed.is_empty() {
        return Ok((Verdict::Failed, format!("clippy --affected {base}: {}", report.failed.join(", "))));
    }

    let mut reasons = report.unknown.clone();
    // The other workspaces' sets compile these crates, but lint only their own.
    if !crates.is_empty() && sets.iter().all(elsewhere) {
        reasons.push(format!("no set is for the workspace of {}", names(&crates)));
    }
    // Every member was asked for, by a key that holds the configuration.
    let unchecked: Vec<&Path> = plan.unchecked().into_iter().filter(|f| !plan.workspace_wide.iter().any(|w| w == f)).collect();
    let (covered, uncovered): (Vec<&Path>, Vec<&Path>) = unchecked.iter().partition(|f| theirs(f));
    if !uncovered.is_empty() {
        reasons.push(format!("{} changed and no set covers it", change.shown(&uncovered)));
    }
    let built = Built {
        artifacts: report.messages.iter().filter_map(depinfo::artifact).collect(),
        scripts: report.messages.iter().filter_map(depinfo::script).collect(),
    };
    let sources: Vec<PathBuf> = plan.sources.iter().chain(&change.readers.links).cloned().collect();
    let mut unread = repo::unread(&workspace.root, &sources, &built.artifacts.iter().collect::<Vec<_>>());
    unread.extend(covered.into_iter().filter(|f| f.extension().is_some_and(|e| e == "rs") && f.exists()).map(Path::to_owned));
    unread.retain(|f| !report.read.contains(f) && !uncovered.contains(&f.as_path()));
    if !unread.is_empty() && report.unknown.is_empty() {
        reasons.push(format!("{} changed and no set compiled it", shown(&unread)));
    }
    let named: BTreeSet<PathBuf> = change.gone.named.iter().filter(|f| !uncovered.contains(&f.as_path())).cloned().collect();
    if !named.is_empty() {
        reasons.push(format!("{} {}", shown(&named), repo::GONE));
    }
    reasons.extend(change.unseen(&built, " in any set"));
    let found = change.found_out(&built);
    let nodes = &workspace.nodes;
    let at = (0..nodes.len()).filter(|&i| found.contains(&nodes[i].krate)).collect();
    let left = &(&affected::who_uses(nodes, &at) | &found) - &crates;
    if !left.is_empty() {
        reasons.push(format!("{} read a changed file, or may have, and {} wasn't linted", names(&found), names(&left)));
    }
    let known = |triple: &&String| **triple == workspace.host || platforms.contains(triple);
    let foreign: Vec<&str> = report.targets.iter().filter(|t| !known(t)).map(String::as_str).collect();
    if !foreign.is_empty() {
        reasons
            .push(format!("cargo builds for {}, where other crates can be dependents (name it as a set's `target`)", foreign.join(", ")));
    }
    if repo::changed_files(&change.top, &change.merge_base)? != change.files {
        reasons.push("files were added to the change, or taken from it, while it was linted".to_owned());
    }
    anyhow::ensure!(reasons.is_empty(), "can't tell, {} ({what})", reasons.join("; "));
    Ok((Verdict::Passed, what))
}

/// What `affected` did. A break that only a dependent's tests see is not found, so it says whose tests nothing ran.
fn summary(what: &str, mut ran: Vec<String>, linted: &[Krate], tested: &BTreeSet<Krate>) -> String {
    let skipped: Vec<&Krate> = linted.iter().filter(|k| !tested.contains(k)).collect();
    if !skipped.is_empty() {
        ran.push(format!("tests not run: {}", names(skipped)));
    }
    format!("{what}: {}", ran.join("; "))
}

/// Clippy the changed crates and their dependents, then test the changed ones; the first step to fail ends it. Only then the
/// members that a changed feature reaches, so that nothing which is there for them can hide a failure.
/// A passing run still says so when a changed file is one that no step covers, or a source file that nothing compiled.
/// With `plan_only` it prints the crates it starts with, and builds nothing.
fn affected(base: &str, ignore: &[String], all_features: bool, filterset: Option<&str>, plan_only: bool) -> anyhow::Result<Answered> {
    let change = Change::since(base, ignore, all_features, &[], plan_only)?;
    let Change { workspace, lists, plan, .. } = &change;
    let root = &workspace.root;
    let filter = filterset.map_or_else(String::new, |expr| format!(" --filterset {}", quoted(expr)));
    let what = format!("affected {base}{}{filter}", if all_features { " --all-features" } else { "" });

    let shown = |files: &[&Path]| change.shown(files);
    if !lists.edited.is_empty() {
        let manifests = shown(&lists.edited.iter().map(PathBuf::as_path).collect::<Vec<_>>());
        say(&format!("this change edits the list in {manifests}, so it excuses no file yet"));
    }
    if !plan.outside.is_empty() {
        eprintln!("one-unit: not in any crate: {}", shown(&plan.outside.iter().map(PathBuf::as_path).collect::<Vec<_>>()));
    }

    let mut steps = plan.steps();
    if plan_only {
        return change.print_plan(&what, &steps);
    }
    // A symlink's own path has to be read, as the file it leads to has to.
    let sources: Vec<PathBuf> = plan.sources.iter().chain(&change.readers.links).cloned().collect();
    let mut built = Built::default();
    let (mut unread, mut untested) = (BTreeSet::new(), BTreeSet::new());
    for i in 0..steps.len() {
        let (verb, crates) = &steps[i].clone();
        if crates.is_empty() {
            continue;
        }
        let mut cmd = step(verb, crates, all_features, filterset);
        let status = if *verb == "clippy" {
            let (status, more) = compile(cmd)?;
            built = more;
            if status.success() {
                if let Some(users) = change.promote(&mut steps, &mut built, filterset)? {
                    return Ok((Verdict::Failed, format!("{what}: {verb} {}", names(&users))).into());
                }
                unread = repo::unread(root, &sources, &built.artifacts.iter().collect::<Vec<_>>());
            }
            status
        } else if !all_features && steps[0].1.len() > crates.len() && built.artifacts.iter().any(|a| !a.features.is_empty()) {
            // Clippy ran with the dependents, and so with the features they ask for. The tests run without.
            // `cargo test`'s build even under nextest: it is the one nextest makes, and the one whose messages are read here.
            let mut no_run = step(verb, crates, all_features, None);
            no_run.args(["--no-run", "--message-format", "json-render-diagnostics"]);
            let (status, Built { artifacts: made, .. }) = compile(no_run)?;
            if status.success() {
                // Named: a file that clippy read with other features than the tests have, and that no test read.
                let other = |a: &&Artifact| !a.no_tests && made.iter().any(|b| a.package == b.package && a.features != b.features);
                let others = repo::unread(root, &sources, &built.artifacts.iter().filter(other).collect::<Vec<_>>());
                untested = repo::unread(root, &sources, &made.iter().collect::<Vec<_>>());
                untested.retain(|file| !others.contains(file));
                cmd.status().context("start cargo")?
            } else {
                status
            }
        } else {
            cmd.status().context("start cargo")?
        };
        if !passed(verb, status, filterset)? {
            return Ok((Verdict::Failed, format!("{what}: {verb} {}", names(crates))).into());
        }
    }

    let (mut ran, mut helped, mut blind) = (Vec::new(), BTreeSet::new(), None);
    let [(_, crates), (_, tested)] = &steps;
    if !tested.is_empty() {
        ran.push(format!("clippy and test {}", names(tested)));
    }
    if crates.len() > tested.len() {
        ran.push(format!("clippy {}", names(crates.iter().filter(|k| !tested.contains(k)))));
    }
    let mut checked: BTreeSet<Krate> = tested.iter().cloned().collect();
    match change.shared(&steps) {
        Ok(Some(shared)) => match recheck(&shared, &steps, filterset)? {
            (Verdict::Passed, which, helpers) => {
                helped = helpers;
                ran.push(format!("for changed features {which}"));
                checked.extend(shared.crates);
            }
            (verdict, which, _) => return Ok((verdict, format!("{what}: {which}")).into()),
        },
        Ok(None) => {}
        Err(why) => blind = Some(why),
    }
    if ran.is_empty() {
        return Err(change.nothing());
    }
    let ran = summary(&what, ran, crates, &(&checked | &helped));
    let unchecked = plan.unchecked();
    let untested: Vec<&Path> = untested.difference(&unread).map(PathBuf::as_path).filter(|f| !unchecked.contains(f)).collect();
    let unread: Vec<&Path> = unread.iter().map(PathBuf::as_path).filter(|f| !unchecked.contains(f)).collect();
    let [uncovered, named] = change.uncovered();
    let mut reasons = Vec::from_iter(uncovered);
    if !unread.is_empty() {
        let hint = if all_features { "" } else { " (try --all-features)" };
        reasons.push(format!("{} changed and nothing compiled it{hint}", shown(&unread)));
    }
    reasons.extend(named);
    reasons.extend(change.unseen(&built, if all_features { "" } else { " (try --all-features)" }));
    if !untested.is_empty() {
        let why = "changed and the tests ran without it, behind a feature only a dependent turns on (try --all-features)";
        reasons.push(format!("{} {why}", shown(&untested)));
    }
    reasons.extend(change.unlocked(&checked));
    reasons.extend(blind);
    anyhow::ensure!(reasons.is_empty(), "can't tell, {} ({ran})", reasons.join("; "));
    Ok((Verdict::Passed, ran).into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(cmd: &Command) -> Vec<String> {
        cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect()
    }

    #[test]
    fn a_filterset_is_quoted_for_a_shell() {
        assert_eq!(quoted("test(a)"), "'test(a)'");
        assert_eq!(quoted("test(it's)"), r"'test(it'\''s)'");
        assert_eq!(quoted(""), "''");
    }

    #[test]
    fn a_path_that_isnt_utf8_is_quoted_as_git_does() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        let text = |path: &[u8]| path_text(Path::new(OsStr::from_bytes(path)));
        assert_eq!(text("a b/é\"\\\n".as_bytes()), "a b/é\"\\\n");
        // What git 2 prints for this name.
        assert_eq!(text(b"a b/\xff\xc3\xa9\"\\\x07\x08\t\n\x0b\x0c\r\x01\x7f"), r#""a b/\377\303\251\"\\\a\b\t\n\v\f\r\001\177""#);
    }

    #[test]
    fn a_reason_is_one_line_whatever_a_file_is_called() {
        assert_eq!(one_line("a/x\nclippy b: \u{1b}[2K é changed"), "a/x\\nclippy b: \\u{1b}[2K é changed");
    }

    #[test]
    fn the_filterset_goes_to_nextest_after_the_crates() {
        let crates = [Krate { name: "a".into(), id: "path+file:///a#0.1.0".into() }, Krate { name: "b".into(), id: "b@0.1.0".into() }];
        let ids = ["-p", "path+file:///a#0.1.0", "-p", "b@0.1.0"];
        // Without one, what it ran before.
        assert_eq!(args(&step("test", &crates, false, None)), [&["test", "--no-fail-fast"][..], &ids].concat());
        assert_eq!(args(&step("test", &crates, true, None)), [&["test", "--no-fail-fast", "--all-features"][..], &ids].concat());
        let expr = "not (binary(e2e) & test(/^release_/))";
        assert_eq!(
            args(&step("test", &crates, true, Some(expr))),
            [&["nextest", "run", "--no-fail-fast", "--all-features"][..], &ids, &["--no-tests=fail", "-E", expr]].concat()
        );
        // Clippy has no tests to filter.
        assert_eq!(args(&step("clippy", &crates, false, Some(expr))), args(&step("clippy", &crates, false, None)));
    }
}
