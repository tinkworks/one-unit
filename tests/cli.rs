//! Runs the built binary on `tests/fixture`, and in git repositories made under `CARGO_TARGET_TMPDIR`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// `program` without the caller's settings of cargo and rustc, which would decide what a fixture's build says: a test sets
/// those it is about. `CARGO` stays, and rustup's own variables: they say which cargo it is, not how it builds.
fn without_settings(program: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut cmd = Command::new(program);
    for (name, _) in std::env::vars_os() {
        let text = name.to_string_lossy();
        if text.starts_with("CARGO_") || (text.starts_with("RUST") && !text.starts_with("RUSTUP_")) {
            cmd.env_remove(name);
        }
    }
    cmd
}

fn cargo() -> Command {
    without_settings(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()))
}

/// The built one-unit, for a run that starts cargo.
fn tool() -> Command {
    without_settings(env!("CARGO_BIN_EXE_one-unit"))
}

fn fixture(args: &[&str]) -> Command {
    let mut cmd = tool();
    cmd.args(args)
        .current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixture"))
        .env("CARGO_TARGET_DIR", concat!(env!("CARGO_TARGET_TMPDIR"), "/fixture"));
    cmd
}

/// The exit code, and the last line the tool wrote.
fn one_unit(args: &[&str]) -> (Option<i32>, String) {
    let out = fixture(args).output().expect("run one-unit");
    let stderr = String::from_utf8_lossy(&out.stderr);
    (out.status.code(), stderr.lines().last().unwrap_or_default().to_owned())
}

#[test]
fn test_tells_passed_failed_and_never_ran_apart() {
    for (unit, name, code, says) in [
        ("fixture", "tests::passes", 0, "passed"),
        ("fixture::other", "counts_for_itself", 0, "passed"),
        ("fixture::other", "fails", 1, "FAILED"),
        ("fixture::other", "aborts", 1, "FAILED"),
        ("fixture::other", "ignored", 125, "the test is ignored"),
        ("fixture::other", "no_such_test", 125, "no test has that exact name"),
        ("fixture::no_such_target", "fails", 125, "target doesn't exist"),
        ("no-such-crate", "fails", 125, "target doesn't exist"),
    ] {
        let (got, line) = one_unit(&["test", unit, name]);
        assert_eq!(got, Some(code), "{unit} {name}: {line}");
        assert!(line.contains(says), "{unit} {name}: {line}");
    }
}

#[test]
fn one_test_alone_streams_and_gets_one_line() {
    for (args, code, says) in [
        (&["test", "fixture", "tests::passes"][..], 0, "one-unit: passed: fixture tests::passes ("),
        (&["test", "fixture::other", "fails"], 1, "one-unit: FAILED: fixture::other fails ("),
        // Without `--exact` this would run `tests::passes`.
        (
            &["test", "fixture", "tests::pass", "--", "--", "--nocapture"],
            125,
            "one-unit: can't tell, no test has that exact name: fixture tests::pass (",
        ),
        (&["test", "fixture", "tests::passes", "--", "--", "--nocapture"], 0, "one-unit: passed: fixture tests::passes ("),
        (&["test", "fixture", "tests::passes", "--", "--", "--exact"], 0, "one-unit: passed: fixture tests::passes ("),
    ] {
        let out = fixture(args).output().expect("run one-unit");
        let (stdout, stderr) = (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert_eq!(out.status.code(), Some(code), "{args:?}: {stderr}");
        assert!(last(&stderr).starts_with(says), "{args:?}: {stderr}");
        assert_eq!(stderr.matches("one-unit: ").count(), 1, "{args:?}: {stderr}");
        assert_eq!(stdout.matches("\nrunning ").count(), 1, "{args:?}: {stdout}");
    }
}

#[test]
fn checks_fail_on_the_crate_and_not_on_its_absence() {
    assert_eq!(one_unit(&["clippy", "fixture"]).0, Some(0));
    assert_eq!(one_unit(&["doc", "fixture"]).0, Some(0));
    assert_eq!(one_unit(&["feature", "fixture", "broken"]).0, Some(1));
    assert_eq!(one_unit(&["clippy", "fixture", "--", "--features", "broken"]).0, Some(1));
    assert_eq!(one_unit(&["clippy", "no-such-crate"]).0, Some(125));
}

/// A feature that doesn't exist is no answer, not a failure: under `git bisect run` a commit from before the feature is to be
/// skipped (125), and a failing commit (1) would be named as the bad one. It is told from the manifests before cargo runs, so a
/// crate whose own `compile_error!` says the same words still fails, and cargo's colors change nothing.
#[test]
fn an_unknown_feature_is_no_answer_for_every_command() {
    let ws = Ws::new("unknown-feature");
    ws.write("base/Cargo.toml", "[package]\nname = \"base\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n[features]\nbf = []\n");
    let app = "[package]\nname = \"app\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n[features]\ntrap = []\n\n[dependencies]\n\
               base = { path = \"../base\" }\nlone = { path = \"../lone\", optional = true }\n";
    ws.write("app/Cargo.toml", app);
    let trap = "#[cfg(feature = \"trap\")]\ncompile_error!(\"the package 'app' does not contain this feature: std\");\n";
    let uses = "pub fn run() -> u32 {\n    base::answer()\n}\n\n#[cfg(feature = \"lone\")]\nuse lone as _;\n";
    ws.write("app/src/lib.rs", &format!("{trap}\n{uses}\n#[test]\nfn runs() {{}}\n"));
    ws.lock();
    for name in ["feature", "clippy", "doc", "test"] {
        for (feature, more, env, want) in [
            ("nosuch", &[][..], None, 125),
            ("nosuch", &[], Some("always"), 125),
            ("nosuch,nosuch2", &[], None, 125),
            ("nosuch", &["-p", "base"], None, 125),
            ("nosuch", &["--workspace"], None, 125),
            ("base/nosuch", &[], None, 125),
            ("dep:lone", &[], None, 125),
            ("default", &[], None, 125),
            ("lone", &[], None, 0),
            ("base/bf", &[], None, 0),
            // A test that doesn't build has no answer.
            ("trap", &[], None, if name == "test" { 125 } else { 1 }),
            ("trap", &[], Some("always"), if name == "test" { 125 } else { 1 }),
        ] {
            let mut args = match name {
                "feature" => vec![name, "app", feature, "--"],
                "test" => vec![name, "app", "runs", "--", "--features", feature],
                _ => vec![name, "app", "--", "--features", feature],
            };
            args.extend(more);
            let color = env.map(|c| ("CARGO_TERM_COLOR", c));
            let (got, err) = ws.one_unit(".", &args, color.as_slice());
            assert_eq!(got, Some(want), "{args:?} {env:?}: {err}");
            if want == 125 && name != "test" {
                assert!(last(&err).contains("no such feature"), "{args:?}: {err}");
            }
        }
    }
    // A feature that is there and breaks the build is still a failure.
    assert_eq!(one_unit(&["feature", "fixture", "broken"]).0, Some(1));
}

#[test]
fn bad_usage_is_not_a_verdict() {
    assert_eq!(one_unit(&["test", "rb::what/ever", "x"]).0, Some(2));
}

/// A git workspace of `base`, `app` (uses `base`) and `lone`, under `CARGO_TARGET_TMPDIR`, with one
/// commit on `main`. Its own git config, target dir and cargo home, so tests neither see the user's config nor wait for
/// each other's lock on the package cache. Nothing in them is downloaded.
struct Ws {
    root: PathBuf,
    /// The git top level.
    dir: PathBuf,
    /// Where the workspace is, below `dir`.
    sub: &'static str,
    target: PathBuf,
    /// Whether `affected` has to leave every file as it was.
    untouched: bool,
}

impl Ws {
    fn new(name: &str) -> Self {
        Self::below(name, "")
    }

    /// The same workspace, `sub` below the git top level.
    fn below(name: &str, sub: &'static str) -> Self {
        let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join("affected").join(name);
        drop(fs::remove_dir_all(&root));
        let ws = Self { dir: root.join("ws"), target: root.join("target"), sub, root, untouched: false };
        let manifest = |name: &str, deps: &str| {
            format!("[package]\nname = \"{name}\"\nversion = \"0.0.0\"\nedition = \"2024\"\nlicense = \"MIT\"\n\n[dependencies]\n{deps}")
        };
        ws.write("Cargo.toml", "[workspace]\nmembers = [\"base\", \"app\", \"lone\"]\nresolver = \"3\"\n");
        ws.write("base/Cargo.toml", &manifest("base", ""));
        ws.write("base/src/lib.rs", "pub fn answer() -> u32 {\n    42\n}\n\n#[test]\nfn adds() {\n    assert_eq!(2 + 2, 4);\n}\n");
        ws.write("app/Cargo.toml", &manifest("app", "base = { path = \"../base\" }\n"));
        ws.write("app/src/lib.rs", "pub fn run() -> u32 {\n    base::answer()\n}\n");
        ws.write("app/README.md", "app\n");
        ws.write("lone/Cargo.toml", &manifest("lone", ""));
        ws.write("lone/src/lib.rs", "");
        ws.write(".gitignore", "*.log\n");
        ws.git(&["init", "--quiet", "--initial-branch=main"]);
        ws.lock();
        ws.commit("first");
        ws
    }

    /// `path` is in the workspace; a path starting with `/` is from the git top level.
    fn write(&self, path: &str, text: &str) {
        let path = match path.strip_prefix('/') {
            Some(top) => self.dir.join(top),
            None => self.dir.join(self.sub).join(path),
        };
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    /// Git as the tests want it: nothing from the user's or the environment's configuration.
    fn git(&self, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(args)
            .current_dir(&self.dir)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .output()
            .expect("run git");
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap()
    }

    /// Writes `Cargo.lock` now, so that running `affected` doesn't change it.
    fn lock(&self) {
        let status = cargo()
            .arg("generate-lockfile")
            .current_dir(self.dir.join(self.sub))
            .env("CARGO_HOME", self.root.join("cargo-home"))
            .env("CARGO_NET_OFFLINE", "true")
            .status()
            .expect("run cargo");
        assert!(status.success(), "cargo generate-lockfile");
    }

    fn commit(&self, message: &str) {
        self.git(&["add", "--all"]);
        self.git(&["commit", "--quiet", "--message", message]);
    }

    /// Back to the commit: no staged, unstaged or untracked change.
    fn reset(&self) {
        self.git(&["reset", "--quiet", "--hard"]);
        self.git(&["clean", "--quiet", "-fd"]);
    }

    /// The exit code and all of stderr.
    fn affected(&self, args: &[&str]) -> (Option<i32>, String) {
        self.affected_in(".", args)
    }

    fn affected_in(&self, cwd: &str, args: &[&str]) -> (Option<i32>, String) {
        self.affected_with(cwd, args, &[])
    }

    fn affected_with(&self, cwd: &str, args: &[&str], env: &[(&str, &str)]) -> (Option<i32>, String) {
        let plain = args;
        let args = [&["affected"], args].concat();
        if !self.untouched {
            let answer = self.one_unit(cwd, &args, env);
            self.agrees_with_its_plan(cwd, plain, env, &answer);
            return answer;
        }
        // Cargo brings the checkout's own lockfile up to date first, as any command of it does.
        let mut cargo = cargo();
        cargo.args(["metadata", "--format-version", "1"]).current_dir(self.dir.join(cwd)).env("CARGO_HOME", self.root.join("cargo-home"));
        cargo.output().expect("run cargo");
        let before = self.files();
        let answer = self.one_unit(cwd, &args, env);
        self.agrees_with_its_plan(cwd, plain, env, &answer);
        let after = self.files();
        let changed: Vec<_> = before.iter().filter(|(path, text)| after.get(*path) != Some(text)).map(|(path, _)| path).collect();
        let new: Vec<_> = after.keys().filter(|path| !before.contains_key(*path)).collect();
        assert!(changed.is_empty() && new.is_empty(), "changed or gone: {changed:?}, new: {new:?}\n{}", answer.1);
        answer
    }

    /// The exit code, stdout and stderr of `affected --plan`.
    fn plan(&self, cwd: &str, args: &[&str], env: &[(&str, &str)]) -> (Option<i32>, String, String) {
        let out = self.command(cwd, &[&["affected", "--plan"], args].concat(), env).output().expect("run one-unit");
        (out.status.code(), String::from_utf8(out.stdout).unwrap(), String::from_utf8(out.stderr).unwrap())
    }

    /// What `--plan` says beside the answer of the same run without it. So each test of `affected` is one of the plan too, but
    /// for those that change the environment: they count calls, or put something in cargo's place.
    fn agrees_with_its_plan(&self, cwd: &str, args: &[&str], env: &[(&str, &str)], (code, err): &(Option<i32>, String)) {
        if !env.is_empty() || *code == Some(2) {
            return;
        }
        let (planned, out, says) = self.plan(cwd, args, env);
        let at = || format!("{args:?}\nplan {planned:?}: {out}{says}\nrun {code:?}: {err}");
        assert!(!says.contains("passed") && !says.contains("FAILED"), "{}", at());
        let time = |line: &str| line.rsplit_once(" (").filter(|(_, t)| t.ends_with(" s)")).map_or(line, |(line, _)| line).to_owned();
        let (answer, plan) = (time(last(err)), time(last(&says)));
        if out.is_empty() {
            assert_eq!((planned, *code, &plan), (Some(125), Some(125), &answer), "{}", at());
            return;
        }
        let lists = lists_of(&out);
        // Only a build could tell these.
        let grew = err.contains("so tested too: ") || err.contains("for the features of the whole workspace");
        let reasons = plan.split_once("can't tell, ").map_or("", |(_, rest)| rest.split(" (planned, ").next().unwrap());
        assert_eq!(planned, Some(if reasons.is_empty() { 0 } else { 125 }), "{}", at());
        if let Some(rest) = answer.strip_prefix("one-unit: FAILED: ") {
            let (verb, crates) = rest.rsplit_once(": ").unwrap().1.split_once(' ').unwrap();
            assert!(grew || crates.split(", ").all(|k| lists[verb].contains(k)), "{}", at());
            return;
        }
        assert!(reasons.split("; ").all(|reason| answer.contains(reason)), "{}", at());
        if *code == Some(0) {
            assert_eq!(planned, Some(0), "{}", at());
        } else if reasons.is_empty() {
            let late = ["compile", "old expansion", "tests ran without it", "rerun-if-changed", "nothing runs the tests of", "filterset"];
            assert!(late.iter().any(|why| answer.contains(why)), "the plan could have said so: {}", at());
        }
        let Some((_, ran)) = answer.rsplit_once(": clippy") else { return };
        let mut run = BTreeMap::from([("clippy", BTreeSet::new()), ("test", BTreeSet::new())]);
        for part in format!("clippy{ran}").trim_end_matches(')').split("; ").filter(|part| !part.starts_with("tests not run: ")) {
            let part = part.trim_start_matches("for changed features ").split(" (built with ").next().unwrap();
            let (tested, crates) = match part.strip_prefix("clippy and test ") {
                Some(crates) => (true, crates),
                None => (false, part.strip_prefix("clippy ").unwrap()),
            };
            for verb in ["clippy", "test"].into_iter().filter(|verb| tested || *verb == "clippy") {
                run.get_mut(verb).unwrap().extend(crates.split(", ").map(str::to_owned));
            }
        }
        for (verb, crates) in &run {
            let same = if grew { lists[verb].is_subset(crates) } else { answer.contains("built with") || lists[verb] == *crates };
            assert!(same, "{verb} {crates:?}: {}", at());
        }
    }

    /// Every file of the checkout and around it, with its content, and what git says about them. Not what a build writes, nor
    /// what the tests do.
    fn files(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut files = BTreeMap::from([("git status".into(), self.git(&["status", "--porcelain"]).into_bytes())]);
        let mut dirs = vec![self.root.clone()];
        while let Some(dir) = dirs.pop() {
            for entry in fs::read_dir(dir).unwrap() {
                let (path, name) = entry.map(|e| (e.path(), e.file_name())).unwrap();
                if [".git", "cargo-home", "target", "target-all", "temp", "calls", "ran"].iter().any(|not| name == *not) {
                    continue;
                }
                let content = if path.is_symlink() {
                    fs::read_link(&path).unwrap().into_os_string().into_encoded_bytes()
                } else if path.is_dir() {
                    dirs.push(path.clone());
                    Vec::new()
                } else {
                    fs::read(&path).unwrap()
                };
                files.insert(path, content);
            }
        }
        files
    }

    fn one_unit(&self, cwd: &str, args: &[&str], env: &[(&str, &str)]) -> (Option<i32>, String) {
        let out = self.command(cwd, args, env).output().expect("run one-unit");
        (out.status.code(), String::from_utf8_lossy(&out.stderr).into_owned())
    }

    fn command(&self, cwd: &str, args: &[&str], env: &[(&str, &str)]) -> Command {
        let mut cmd = tool();
        cmd.args(args)
            .current_dir(self.dir.join(cwd))
            .env("CARGO_TARGET_DIR", &self.target)
            .env("CARGO_HOME", self.root.join("cargo-home"))
            .env("GIT_CEILING_DIRECTORIES", &self.root)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .envs(env.iter().copied());
        // Run under nextest, this process has its NEXTEST_PROFILE, run id and so on; the nextest `affected` starts in the
        // workspace under test is its own run, with that workspace's profiles.
        for (name, _) in std::env::vars_os().filter(|(name, _)| name.to_string_lossy().starts_with("NEXTEST")) {
            cmd.env_remove(name);
        }
        cmd
    }
}

/// The crates that each step has in the lines of a plan.
fn lists_of(plan: &str) -> BTreeMap<&'static str, BTreeSet<String>> {
    let mut lists = BTreeMap::from([("clippy", BTreeSet::new()), ("test", BTreeSet::new())]);
    for line in plan.lines() {
        let (what, why) = line.split_once(": ").unwrap();
        assert!(!why.is_empty(), "{line}");
        let (verbs, name) = what.rsplit_once(' ').unwrap();
        for verb in verbs.split(" and ") {
            lists.get_mut(verb).unwrap().insert(name.to_owned());
        }
    }
    lists
}

fn last(stderr: &str) -> &str {
    stderr.lines().last().unwrap_or_default()
}

#[test]
fn affected_runs_the_changed_crates_and_their_dependents() {
    let ws = Ws::new("passes");
    let main = ["main"];

    // Unstaged, from a subdirectory.
    ws.write("base/src/lib.rs", "pub fn answer() -> u32 {\n    43\n}\n\n#[test]\nfn adds() {\n    assert_eq!(2 + 2, 4);\n}\n");
    let (code, err) = ws.affected_in("base/src", &main);
    assert_eq!(code, Some(0), "{err}");
    assert!(last(&err).starts_with("one-unit: passed: affected main: clippy and test base; clippy app; tests not run: app ("), "{err}");

    // Staged, and a crate nobody uses: nothing to check after its tests.
    ws.reset();
    ws.write("app/src/lib.rs", "pub fn run() -> u32 {\n    base::answer() + 1\n}\n");
    ws.git(&["add", "app"]);
    let (code, err) = ws.affected(&main);
    assert_eq!(code, Some(0), "{err}");
    assert!(last(&err).starts_with("one-unit: passed: affected main: clippy and test app ("), "{err}");

    // Untracked counts; ignored doesn't.
    ws.reset();
    ws.write("lone/NOTES.md", "new\n");
    ws.write("base/debug.log", "ignored\n");
    let (code, err) = ws.affected(&main);
    assert_eq!(code, Some(0), "{err}");
    assert!(last(&err).starts_with("one-unit: passed: affected main: clippy and test lone ("), "{err}");

    // A rename counts as both paths.
    ws.reset();
    ws.git(&["mv", "app/README.md", "lone/README.md"]);
    let (code, err) = ws.affected(&main);
    assert_eq!(code, Some(0), "{err}");
    assert!(last(&err).starts_with("one-unit: passed: affected main: clippy and test app, lone ("), "{err}");

    // Committed changes count from the merge base: what `main` gained since is not ours.
    ws.reset();
    ws.git(&["checkout", "--quiet", "-b", "feature"]);
    ws.write("lone/src/lib.rs", "// x\n");
    ws.commit("on feature");
    ws.git(&["checkout", "--quiet", "main"]);
    ws.write("app/src/lib.rs", "pub fn run() -> u32 {\n    base::answer() + 2\n}\n");
    ws.commit("on main");
    ws.git(&["checkout", "--quiet", "feature"]);
    let (code, err) = ws.affected(&main);
    assert_eq!(code, Some(0), "{err}");
    assert!(last(&err).starts_with("one-unit: passed: affected main: clippy and test lone ("), "{err}");
}

#[test]
fn affected_says_whose_tests_did_not_run() {
    let ws = Ws::new("untested-dependents");
    // A test of `app` that the change breaks: nothing runs it, and the pass says so.
    ws.write("app/tests/a.rs", "#[test]\nfn answer() {\n    assert_eq!(base::answer(), 42);\n}\n");
    ws.git(&["add", "app"]);
    ws.git(&["commit", "-qm", "a test of base in app"]);
    ws.write("base/src/lib.rs", "pub fn answer() -> u32 {\n    43\n}\n\n#[test]\nfn adds() {\n    assert_eq!(2 + 2, 4);\n}\n");
    let (code, err) = ws.affected(&["HEAD"]);
    assert_eq!(code, Some(0), "{err}");
    assert!(last(&err).starts_with("one-unit: passed: affected HEAD: clippy and test base; clippy app; tests not run: app ("), "{err}");
}

#[test]
fn affected_fails_on_the_step_that_failed() {
    let ws = Ws::new("fails");
    let lib = |body: &str| format!("{body}\n\n#[test]\nfn adds() {{\n    assert_eq!(2 + 2, 4);\n}}\n");

    ws.write("base/src/lib.rs", &lib("pub fn answer() -> u32 {\n    42\n}\n\n#[test]\nfn breaks() {\n    panic!()\n}"));
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(1), "{err}");
    assert_eq!(last(&err).split(" (").next(), Some("one-unit: FAILED: affected main: test base"), "{err}");

    ws.write("base/src/lib.rs", "pub fn answer( {");
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(1), "a changed crate that doesn't build: {err}");
    assert!(last(&err).starts_with("one-unit: FAILED: affected main: clippy base, app ("), "{err}");

    // Both fail: clippy is named, as it runs first.
    ws.write("base/src/lib.rs", &lib("pub fn answered() -> u32 {\n    42\n}\n\n#[test]\nfn breaks() {\n    panic!()\n}"));
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(1), "{err}");
    assert!(last(&err).starts_with("one-unit: FAILED: affected main: clippy base, app ("), "{err}");

    // Its own tests pass; what uses it doesn't build.
    ws.write("base/src/lib.rs", &lib("pub fn answered() -> u32 {\n    42\n}"));
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(1), "{err}");
    assert!(last(&err).starts_with("one-unit: FAILED: affected main: clippy base, app ("), "{err}");
}

#[test]
fn affected_cant_tell_without_a_base_or_a_change() {
    let ws = Ws::new("unknown");

    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(125), "nothing changed: {err}");
    assert!(last(&err).contains("nothing changed"), "{err}");

    ws.write("README.md", "outside every crate\n");
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(125), "{err}");
    assert!(err.contains("not in any crate: README.md"), "{err}");
    assert!(last(&err).contains("no changed file belongs to a crate"), "{err}");

    ws.write("lone/src/lib.rs", "// x\n");
    for base in ["no-such-base", "--output=x"] {
        let (code, err) = ws.affected(&["--", base]);
        assert_eq!(code, Some(125), "{base}: {err}");
    }

    ws.git(&["checkout", "--quiet", "--orphan", "unrelated"]);
    ws.commit("unrelated");
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(125), "no merge base: {err}");

    ws.write("Cargo.toml", "[workspace\n");
    let (code, err) = ws.affected(&["unrelated"]);
    assert_eq!(code, Some(125), "the workspace doesn't load: {err}");
}

#[test]
fn affected_cant_tell_outside_a_git_repository() {
    let ws = Ws::new("no-repo");
    // The tests' directory sits inside this repository's: git must not look above the workspace.
    fs::remove_dir_all(ws.dir.join(".git")).unwrap();
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(125), "{err}");
    assert!(err.contains("not a git repository"), "{err}");
}

#[test]
fn affected_wont_vouch_for_what_a_workspace_wide_file_could_break() {
    let ws = Ws::new("wide");
    ws.write("Cargo.toml", "[workspace]\nmembers = [\"base\", \"app\", \"lone\"]\nresolver = \"3\"\n\n[profile.dev]\ndebug = 1\n");
    ws.write("clippy.toml", "");
    ws.write("lone/src/lib.rs", "// x\n");
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(125), "{err}");
    assert!(last(&err).contains("Cargo.toml") && last(&err).contains("clippy.toml"), "{err}");

    // A step that fails is still a failure.
    ws.write("lone/src/lib.rs", "pub fn f( {");
    assert_eq!(ws.affected(&["main"]).0, Some(1));

    // Every member changed: nothing is left unchecked.
    ws.write("lone/src/lib.rs", "// x\n");
    ws.write("base/src/lib.rs", "// x\n");
    ws.write("app/src/lib.rs", "// x\n");
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(0), "{err}");
}

const LIB_TESTED: &str = "pub fn answer() -> u32 {\n    42\n}\n\n#[test]\nfn adds() {\n    assert_eq!(2 + 2, 4);\n}\n";

impl Ws {
    /// `app` now uses `vendor/mid`, a path crate outside the workspace, which uses `base`.
    fn with_vendor(&self) {
        let manifest = |name: &str, deps: &str| {
            format!("[package]\nname = \"{name}\"\nversion = \"0.0.0\"\nedition = \"2024\"\nlicense = \"MIT\"\n\n[dependencies]\n{deps}")
        };
        self.write("Cargo.toml", "[workspace]\nmembers = [\"base\", \"app\", \"lone\"]\nexclude = [\"vendor/mid\"]\nresolver = \"3\"\n");
        self.write("vendor/mid/Cargo.toml", &manifest("mid", "base = { path = \"../../base\" }\n"));
        self.write("vendor/mid/src/lib.rs", "pub fn mid() -> u32 {\n    base::answer()\n}\n");
        self.write("app/Cargo.toml", &manifest("app", "mid = { path = \"../vendor/mid\" }\n"));
        self.write("app/src/lib.rs", "pub fn run() -> u32 {\n    mid::mid()\n}\n");
        self.lock();
        self.commit("vendor");
    }
}

#[test]
fn affected_follows_the_resolved_graph() {
    let ws = Ws::new("graph");
    ws.with_vendor();

    // `base` -> `mid` (not a member) -> `app`.
    ws.write("base/src/lib.rs", &LIB_TESTED.replace("answer", "answered"));
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(1), "{err}");
    assert!(last(&err).starts_with("one-unit: FAILED: affected main: clippy base, app ("), "{err}");

    // A change to `mid` itself is checked through `app`, and is not vouched for: no step runs its tests.
    ws.reset();
    ws.write("vendor/mid/src/lib.rs", "pub fn mid() -> u32 {\n    base::answer() + 1\n}\n");
    ws.write("lone/src/lib.rs", "// x\n");
    for ignore in [&["--ignore", "vendor/mid"][..], &[]] {
        let (code, err) = ws.affected(&[&["main"], ignore].concat());
        assert_eq!(code, Some(125), "{err}");
        assert!(last(&err).contains("vendor/mid/src/lib.rs") && last(&err).contains("clippy and test lone; clippy app"), "{err}");
    }
    ws.write("vendor/mid/src/lib.rs", "pub fn mid() -> u32 {\n    base::answered()\n}\n");
    assert_eq!(ws.affected(&["main"]).0, Some(1), "app doesn't build");

    // Through `[patch]`: `app` names a registry version of `base`, and gets the member.
    let ws = Ws::new("patch");
    ws.write(
        "Cargo.toml",
        "[workspace]\nmembers = [\"base\", \"app\", \"lone\"]\nresolver = \"3\"\n\n[patch.crates-io]\nbase = { path = \"base\" }\n",
    );
    ws.write("app/Cargo.toml", "[package]\nname = \"app\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n[dependencies]\nbase = \"0.0.0\"\n");
    ws.lock();
    ws.commit("patch");
    ws.write("base/src/lib.rs", &LIB_TESTED.replace("answer", "answered"));
    let (code, err) = ws.affected_with(".", &["main"], &[("CARGO_NET_OFFLINE", "true")]);
    assert_eq!(code, Some(1), "{err}");
    assert!(last(&err).starts_with("one-unit: FAILED: affected main: clippy base, app ("), "{err}");
}

#[test]
fn affected_wont_pass_a_changed_file_no_step_covers() {
    // The workspace is `rust/`, below the git top level, where files print from.
    let ws = Ws::below("outside", "rust");
    ws.write("lone/src/lib.rs", "// x\n");
    ws.write("/docs/guide.md", "new\n");
    ws.write("/scripts/run.sh", "new\n");
    let (code, err) = ws.affected_in("rust", &["main"]);
    assert_eq!(code, Some(125), "{err}");
    assert!(last(&err).contains("docs/guide.md, scripts/run.sh"), "{err}");
    assert!(last(&err).contains("clippy and test lone"), "{err}");

    // `--ignore` is by whole path components, repeatable, and for files in no crate only.
    for (ignore, code) in [
        (&["--ignore", "docs", "--ignore", "scripts/run.sh"][..], 0),
        (&["--ignore", "docs", "--ignore", "scripts/run"], 125),
        (&["--ignore", "doc", "--ignore", "scripts"], 125),
        (&["--ignore", "rust/lone/src/lib.rs", "--ignore", "docs", "--ignore", "scripts"], 0),
    ] {
        let (got, err) = ws.affected_in("rust", &[&["main"], ignore].concat());
        assert_eq!(got, Some(code), "{ignore:?}: {err}");
    }
    assert_eq!(ws.affected_in("rust", &["main", "--ignore", ""]).0, Some(2));

    // Not to a workspace-wide file.
    ws.write("Cargo.toml", "[workspace]\nmembers = [\"base\", \"app\", \"lone\"]\nresolver = \"3\"\n\n[profile.dev]\ndebug = 1\n");
    let (code, err) = ws.affected_in("rust", &["main", "--ignore", "docs", "--ignore", "scripts", "--ignore", "rust"]);
    assert_eq!(code, Some(125), "{err}");
    assert!(last(&err).contains("rust/Cargo.toml"), "{err}");
}

/// Commits a file named with bytes that aren't UTF-8 without writing it: the index takes any bytes, so this runs where the
/// file system doesn't (macOS). The checkout lacks the file, and git lists it as deleted.
#[cfg(unix)]
fn commit_odd_name(ws: &Ws, dir: &str) {
    commit_odd(ws, dir, b".txt");
}

/// [`commit_odd_name`], with this after the odd byte.
#[cfg(unix)]
fn commit_odd(ws: &Ws, dir: &str, rest: &[u8]) {
    use std::ffi::OsStr;
    use std::io::Write;
    use std::os::unix::ffi::OsStrExt;
    let git = |args: &[&OsStr], input: &[u8]| {
        let mut child = Command::new("git")
            .args(args)
            .current_dir(&ws.dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("run git");
        child.stdin.take().unwrap().write_all(input).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "git {args:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    let blob = git(&["hash-object", "-w", "--stdin"].map(OsStr::new), b"x\n");
    let mut cacheinfo = format!("100644,{blob},{dir}/odd").into_bytes();
    cacheinfo.push(b'\xff');
    cacheinfo.extend_from_slice(rest);
    git(&[OsStr::new("update-index"), OsStr::new("--add"), OsStr::new("--cacheinfo"), OsStr::from_bytes(&cacheinfo)], b"");
    git(&["commit", "--quiet", "--message", "odd"].map(OsStr::new), b"");
}

#[cfg(unix)]
#[test]
fn affected_reads_a_path_that_isnt_utf8() {
    // In no crate: ignored like any other such path, or a named 125, never a bare one.
    let ws = Ws::new("odd-outside");
    commit_odd_name(&ws, "docs");
    let (code, err) = ws.affected(&["main", "--ignore", "docs"]);
    assert_eq!(code, Some(125), "{err}");
    assert!(!err.contains("isn't UTF-8"), "{err}");
    ws.write("lone/src/lib.rs", "// x\n");
    let (code, err) = ws.affected(&["main", "--ignore", "docs"]);
    assert_eq!(code, Some(0), "{err}");
    assert!(last(&err).starts_with("one-unit: passed: affected main: clippy and test lone ("), "{err}");
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(125), "{err}");
    // Named as git does.
    assert!(last(&err).contains(r#"can't tell, "docs/odd\377.txt" changed and no step covers it"#), "{err}");

    // In a crate: a change to it, never dropped.
    let ws = Ws::new("odd-inside");
    commit_odd_name(&ws, "lone");
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(0), "{err}");
    assert!(last(&err).starts_with("one-unit: passed: affected main: clippy and test lone ("), "{err}");
}

/// The features before the change are read from a copy with what the change removed: a file whose name isn't UTF-8, where the disk
/// takes one (not macOS), and a link that leads to such a name, which any disk takes.
#[cfg(unix)]
#[test]
fn affected_reads_the_old_features_beside_a_path_that_isnt_utf8() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    let passes = |ws: &Ws| {
        ws.write("base/Cargo.toml", &uses("base", "dep", ""));
        let (code, err) = ws.affected(&["main"]);
        assert_eq!(code, Some(0), "{err}");
        assert!(last(&err).contains("for changed features clippy and test app, lone ("), "{err}");
    };
    let ws = Ws::with_shared("odd-features");
    commit_odd_name(&ws, "base");
    passes(&ws);

    let ws = Ws::with_shared("odd-link");
    let link = ws.dir.join("base/link");
    std::os::unix::fs::symlink(OsStr::from_bytes(b"odd\xff.txt"), &link).unwrap();
    ws.commit("link");
    fs::remove_file(link).unwrap();
    passes(&ws);

    // A crate there could have asked for a feature. Where the disk takes the name, it is put back.
    if cfg!(target_os = "macos") {
        let ws = Ws::with_shared("odd-manifest");
        commit_odd(&ws, "base", b"/Cargo.toml");
        ws.write("base/Cargo.toml", &uses("base", "dep", ""));
        let (code, err) = ws.affected(&["main"]);
        assert_eq!(code, Some(125), "{err}");
        assert!(last(&err).contains("this disk can't hold a manifest whose path isn't UTF-8"), "{err}");
    }
}

/// The table with this list, for the root manifest (`workspace`) or a crate's (`package`).
fn lists(of: &str, list: &str) -> String {
    format!("\n[{of}.metadata.one-unit]\n{list}\n")
}

impl Ws {
    /// The workspace is `rust/`. `base` reads `contract/now`, which is a link to `v1`, and the root manifest ignores all of
    /// `contract`, `docs` and `rust/notes`, and `CLAUDE.md`, a link to `AGENTS.md`. `lone` uses a crate from elsewhere, whose list
    /// is wrong here.
    #[cfg(unix)]
    fn with_lists(name: &str) -> Self {
        let ws = Self::below(name, "rust");
        ws.add("Cargo.toml", &lists("workspace", "ignore = [\"../contract\", \"../docs\", \"notes\", \"../CLAUDE.md\"]"));
        ws.add("base/Cargo.toml", &lists("package", "reads = [\"../../contract/now\"]"));
        ws.dep("1.0.0");
        ws.write("/../dep/Cargo.toml", &package("dep", &lists("package", "reads = [\"gone\"]")));
        ws.add("lone/Cargo.toml", "dep = { path = \"../../../dep\" }\n");
        ws.lock();
        for file in ["/contract/v1/a.json", "/contract/v2/a.json", "/docs/a.md", "notes/a.md", "/AGENTS.md"] {
            ws.write(file, "1\n");
        }
        std::os::unix::fs::symlink("v1", ws.dir.join("contract/now")).unwrap();
        std::os::unix::fs::symlink("AGENTS.md", ws.dir.join("CLAUDE.md")).unwrap();
        ws.commit("lists");
        ws
    }

    /// Adds `text` at the end of a file in the workspace.
    fn add(&self, path: &str, text: &str) {
        let old = fs::read_to_string(self.dir.join(self.sub).join(path)).unwrap();
        self.write(path, &format!("{old}{text}"));
    }
}

#[cfg(unix)]
#[test]
fn affected_goes_by_the_lists_in_the_manifests() {
    let ws = Ws::with_lists("lists");

    // Each is relative to its manifest, `reads` goes before `ignore`, and `--ignore` adds to the list.
    for file in ["/contract/v1/new.json", "/contract/v2/a.json", "/docs/a.md", "notes/a.md", "/scripts/run.sh"] {
        ws.write(file, "2\n");
    }
    let (code, err) = ws.affected_in("rust", &["main", "--ignore", "scripts"]);
    assert_eq!(code, Some(0), "{err}");
    assert!(last(&err).starts_with("one-unit: passed: affected main: clippy and test base; clippy app; tests not run: app ("), "{err}");

    // Where the link leads is read too. What the change itself removes can still be in `ignore`.
    ws.reset();
    fs::remove_file(ws.dir.join("contract/now")).unwrap();
    std::os::unix::fs::symlink("v2", ws.dir.join("contract/now")).unwrap();
    fs::remove_dir_all(ws.dir.join("docs")).unwrap();
    let (code, err) = ws.affected_in("rust", &["main"]);
    assert_eq!(code, Some(0), "{err}");
    assert!(last(&err).starts_with("one-unit: passed: affected main: clippy and test base; clippy app; tests not run: app ("), "{err}");

    // Nothing ran. `ignore` names a link, and not what it leads to.
    ws.reset();
    ws.write("/docs/a.md", "2\n");
    ws.write("/AGENTS.md", "2\n");
    let (code, err) = ws.affected_in("rust", &["main"]);
    assert_eq!(code, Some(125), "{err}");
    assert_eq!(last(&err), "one-unit: can't tell, no changed file belongs to a crate (ignored: docs/a.md)");
    assert!(err.contains("not in any crate: AGENTS.md"), "{err}");
}

#[cfg(unix)]
#[test]
fn affected_wont_let_a_list_excuse_the_change_that_edits_it() {
    let ws = Ws::with_lists("edited-lists");

    // `lone` runs, and reads the file. Whether another crate does, the list that is new can't say.
    ws.write("/data/a.json", "1\n");
    ws.add("lone/Cargo.toml", &lists("package", "reads = [\"../../data\"]"));
    let (code, err) = ws.affected_in("rust", &["main"]);
    assert_eq!(code, Some(125), "{err}");
    let says = "one-unit: can't tell, data/a.json changed and no step covers it (affected main: clippy and test lone)";
    assert_eq!(last(&err), says);
    assert!(err.contains("this change edits the list in rust/lone/Cargo.toml"), "{err}");

    // Every crate is checked, so the root manifest is. The file that its list newly names isn't.
    ws.reset();
    ws.write("/data/a.json", "1\n");
    let root = fs::read_to_string(ws.dir.join("rust/Cargo.toml")).unwrap();
    ws.write("Cargo.toml", &root.replace("\"notes\"", "\"notes\", \"../data\""));
    for file in ["base/a.md", "app/a.md", "lone/a.md"] {
        ws.write(file, "");
    }
    let (code, err) = ws.affected_in("rust", &["main"]);
    assert_eq!(code, Some(125), "{err}");
    assert!(last(&err).starts_with("one-unit: can't tell, data/a.json changed and no step covers it (affected main:"), "{err}");

    // An edit to another part of the manifest is no edit of the list.
    ws.write("Cargo.toml", &format!("{root}\n[profile.release]\ndebug = 1\n"));
    fs::remove_dir_all(ws.dir.join("data")).unwrap();
    ws.write("/docs/a.md", "2\n");
    let (code, err) = ws.affected_in("rust", &["main"]);
    assert_eq!(code, Some(0), "{err}");
}

#[cfg(unix)]
#[test]
fn affected_cant_tell_with_a_list_that_is_wrong() {
    let ws = Ws::with_lists("wrong-lists");
    let root = fs::read_to_string(ws.dir.join("rust/Cargo.toml")).unwrap();
    for (of, list, says) in [
        ("workspace", "ignores = []", "`ignores` below `one-unit` in rust/Cargo.toml means nothing"),
        ("package", "ignore = [\"src\"]", "`ignore` below `one-unit` in rust/lone/Cargo.toml means nothing"),
        ("workspace", "ignore = \"../docs\"", "`ignore` below `one-unit` in rust/Cargo.toml isn't a list of paths"),
        ("package", "reads = [\"../../docs\", \"\"]", "`reads` below `one-unit` in rust/lone/Cargo.toml isn't a list of paths"),
        ("workspace", "ignore = [\"docs\"]", "`ignore` in rust/Cargo.toml names docs, which doesn't exist"),
        // Where upper and lower case are the same, it would lead there, and no changed file would be below it.
        ("package", "reads = [\"../../Docs\"]", "`reads` in rust/lone/Cargo.toml names ../../Docs, which doesn't exist"),
        ("workspace", "ignore = [\"../..\"]", "`ignore` in rust/Cargo.toml names ../.., which is outside the repository"),
        ("package", "reads = [\"/\"]", "`reads` in rust/lone/Cargo.toml names /, which is outside the repository"),
    ] {
        ws.reset();
        if of == "workspace" {
            ws.write("Cargo.toml", &root.replace(&root[root.find("ignore").unwrap()..], list));
        } else {
            ws.add("lone/Cargo.toml", &lists(of, list));
        }
        let (code, err) = ws.affected_in("rust", &["main"]);
        assert_eq!(code, Some(125), "{list}: {err}");
        assert!(last(&err).contains(says), "{list}: {err}");
    }
    ws.reset();
    ws.write("Cargo.toml", &root.replace(&root[root.find("[workspace.metadata").unwrap()..], "[workspace.metadata]\none-unit = []\n"));
    let (code, err) = ws.affected_in("rust", &["main"]);
    assert_eq!(code, Some(125), "{err}");
    assert!(last(&err).contains("`one-unit` in rust/Cargo.toml isn't a table"), "{err}");

    // In a crate that the change doesn't touch, and whose file it removes: the list would be wrong for every change after it.
    ws.reset();
    fs::remove_dir_all(ws.dir.join("contract")).unwrap();
    ws.write("lone/src/lib.rs", "// x\n");
    let (code, err) = ws.affected_in("rust", &["main"]);
    assert_eq!(code, Some(125), "{err}");
    assert!(last(&err).contains("`reads` in rust/base/Cargo.toml names ../../contract/now, which doesn't exist"), "{err}");
}

#[test]
fn affected_reads_configuration_wherever_cargo_does() {
    let ws = Ws::below("config", "rust");
    for (file, code) in [
        ("/.cargo/config.toml", 125),
        ("/rust-toolchain.toml", 125),
        ("/clippy.toml", 125),
        // In no member's directory, or in one that holds more than one.
        ("/rust/scripts/.cargo/config.toml", 125),
        ("/rust/clippy.toml", 125),
        // Inside exactly one member: its crate, as always.
        ("/rust/base/clippy.toml", 0),
        ("/rust/base/.cargo/config.toml", 0),
        ("/rust/app/rust-toolchain.toml", 0),
    ] {
        ws.reset();
        ws.write("lone/src/lib.rs", "// x\n");
        ws.write(file, "");
        let (got, err) = ws.affected_in("rust", &["main"]);
        assert_eq!(got, Some(code), "{file}: {err}");
        if code == 125 {
            assert!(last(&err).contains(file.trim_start_matches('/')), "{file}: {err}");
        }
    }
}

impl Ws {
    /// Writes the library `dep`, a path crate that isn't in the repository: only `Cargo.lock` shows its version.
    fn dep(&self, version: &str) {
        let dir = self.root.join("dep");
        fs::create_dir_all(dir.join("src")).unwrap();
        let manifest = format!("[package]\nname = \"dep\"\nversion = \"{version}\"\nedition = \"2024\"\n\n[features]\nmore = []\n");
        fs::write(dir.join("Cargo.toml"), manifest).unwrap();
        fs::write(
            dir.join("src/lib.rs"),
            "pub const VERSION: &str = env!(\"CARGO_PKG_VERSION\");\npub fn more() -> bool {\n    cfg!(feature = \"more\")\n}\n",
        )
        .unwrap();
    }
}

#[test]
fn affected_narrows_the_lock_file_to_the_crates_that_use_what_changed() {
    let ws = Ws::new("lock");
    let manifest = |name: &str, deps: &str| format!("[package]\nname = \"{name}\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n{deps}");
    let lone = manifest("lone", "[dependencies]\ndep = { path = \"../../dep\" }\n");
    ws.dep("1.0.0");
    ws.write("lone/Cargo.toml", &lone);
    ws.write("lone/src/lib.rs", "#[test]\nfn old_enough() {\n    assert!(dep::VERSION < \"2\");\n}\n");
    ws.lock();
    ws.commit("dep");

    // `Cargo.lock` is the only change, and cargo writes it while `affected` runs.
    ws.dep("1.0.1");
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(0), "{err}");
    assert!(last(&err).starts_with("one-unit: passed: affected main: clippy and test lone ("), "{err}");

    // Its tests ran. Committed on a branch, it is the same change.
    ws.dep("2.0.0");
    ws.git(&["switch", "--quiet", "--create", "bump"]);
    ws.lock();
    ws.commit("dep 2");
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(1), "{err}");
    assert!(last(&err).starts_with("one-unit: FAILED: affected main: test lone ("), "{err}");
    ws.git(&["switch", "--quiet", "main"]);

    // A new edge in a member is a change to that member.
    ws.dep("1.0.0");
    ws.reset();
    ws.write("lone/Cargo.toml", &format!("{lone}base = {{ path = \"../base\" }}\n"));
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(0), "{err}");
    assert!(last(&err).starts_with("one-unit: passed: affected main: clippy and test lone ("), "{err}");

    // A package that isn't in this platform's graph: what used it can't be told, or checked.
    ws.reset();
    ws.write("lone/Cargo.toml", &manifest("lone", "[target.'cfg(any())'.dependencies]\ndep = { path = \"../../dep\" }\n"));
    ws.write("lone/src/lib.rs", "");
    ws.lock();
    ws.commit("another platform's");
    ws.dep("1.0.1");
    ws.write("lone/src/lib.rs", "// x\n");
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(125), "{err}");
    assert!(last(&err).contains("can't tell, Cargo.lock changed and no step covers it"), "{err}");

    // No old one to compare with.
    ws.reset();
    ws.git(&["rm", "--quiet", "--cached", "Cargo.lock"]);
    ws.git(&["commit", "--quiet", "--message", "no lock file"]);
    ws.write("lone/src/lib.rs", "// x\n");
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(125), "{err}");
    assert!(last(&err).contains("can't tell, Cargo.lock changed and no step covers it"), "{err}");
}

#[test]
fn affected_compiles_code_behind_a_feature_only_when_told_to() {
    let ws = Ws::new("features");
    ws.dep("1.0.0");
    ws.write(
        "lone/Cargo.toml",
        "[package]\nname = \"lone\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n[dependencies]\n\
         dep = { path = \"../../dep\", optional = true }\n",
    );
    let gated = "#[cfg(feature = \"dep\")]\n#[test]\nfn old_enough() {\n    assert!(dep::VERSION < \"2\");\n}\n";
    ws.write("lone/src/lib.rs", gated);
    ws.lock();
    ws.commit("optional");

    ws.write("lone/src/lib.rs", "#[cfg(feature = \"dep\")]\ncompile_error!(\"broken\");\n");
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(0), "{err}");
    let (code, err) = ws.affected(&["main", "--all-features"]);
    assert_eq!(code, Some(1), "{err}");
    assert!(last(&err).starts_with("one-unit: FAILED: affected main --all-features: clippy lone ("), "{err}");

    // What only that code uses is in the graph then, and its tests run.
    ws.reset();
    ws.dep("1.0.1");
    ws.lock();
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(125), "{err}");
    let (code, err) = ws.affected(&["main", "--all-features"]);
    assert_eq!(code, Some(0), "{err}");
    assert!(last(&err).starts_with("one-unit: passed: affected main --all-features: clippy and test lone ("), "{err}");
    ws.dep("2.0.0");
    let (code, err) = ws.affected(&["main", "--all-features"]);
    assert_eq!(code, Some(1), "{err}");
    assert!(last(&err).starts_with("one-unit: FAILED: affected main --all-features: test lone ("), "{err}");
}

#[test]
fn affected_wont_pass_a_deleted_file_that_a_mod_behind_a_feature_still_names() {
    let ws = Ws::new("deleted-mod");
    ws.write("lone/Cargo.toml", "[package]\nname = \"lone\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n[features]\nx = []\n");
    ws.write("lone/src/lib.rs", "#[cfg(feature = \"x\")]\nmod x;\n");
    ws.write("lone/src/x.rs", "pub fn x() {}\n");
    ws.write("lone/src/notes.rs", "pub fn notes() {}\n");
    ws.lock();
    ws.commit("gated");

    // Nothing compiled the `mod`, and `cargo build --features x` is broken.
    fs::remove_file(ws.dir.join("lone/src/x.rs")).unwrap();
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(125), "{err}");
    assert!(last(&err).contains("lone/src/x.rs is gone and a `mod`"), "{err}");
    assert!(last(&err).contains("clippy and test lone"), "{err}");
    let (code, err) = ws.affected(&["main", "--all-features"]);
    assert_eq!(code, Some(1), "{err}");

    // A macro of another file writes the `mod`, with no space before its `$`.
    ws.write("lone/src/lib.rs", "#[macro_use]\nmod m;\n#[cfg(feature = \"x\")]\nm!(x);\n");
    ws.write("lone/src/m.rs", "#[allow(unused_macros)]\nmacro_rules! m {\n    ($n:ident) => {\n        mod$n;\n    };\n}\n");
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(125), "{err}");
    assert!(last(&err).contains("lone/src/x.rs is gone and a `mod`"), "{err}");
    fs::remove_file(ws.dir.join("lone/src/m.rs")).unwrap();

    // Gone with its `mod`, or never named by one: nothing is left to compile, as before.
    ws.write("lone/src/lib.rs", "");
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(0), "{err}");
    ws.reset();
    fs::remove_file(ws.dir.join("lone/src/notes.rs")).unwrap();
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(0), "{err}");
    assert!(last(&err).starts_with("one-unit: passed: affected main: clippy and test lone ("), "{err}");
}

#[test]
fn affected_builds_the_crate_that_names_a_deleted_file_of_another_with_a_path() {
    let ws = Ws::new("deleted-path");
    ws.write("base/src/shared.rs", "pub fn shared() {}\n");
    ws.write("lone/src/lib.rs", "#[path = \"../../base/src/shared.rs\"]\nmod shared;\n");
    ws.commit("shared");

    // Only `base` changed, and `cargo check -p lone` is broken.
    fs::remove_file(ws.dir.join("base/src/shared.rs")).unwrap();
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(1), "{err}");
    assert!(last(&err).starts_with("one-unit: FAILED: affected main: clippy base, lone, app"), "{err}");

    // Behind a feature that is off, `lone` builds and still names it.
    ws.reset();
    ws.write("lone/Cargo.toml", "[package]\nname = \"lone\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n[features]\nx = []\n");
    ws.write("lone/src/lib.rs", "#[cfg(feature = \"x\")]\n#[path = \"../../base/src/shared.rs\"]\nmod shared;\n");
    ws.lock();
    ws.commit("gated");
    fs::remove_file(ws.dir.join("base/src/shared.rs")).unwrap();
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(125), "{err}");
    assert!(last(&err).contains("base/src/shared.rs is gone and a `mod`"), "{err}");
    assert!(last(&err).contains("clippy and test base, lone; clippy app; tests not run: app)"), "{err}");
}

#[test]
fn affected_wont_pass_a_deleted_file_that_an_include_behind_a_feature_still_reads() {
    let ws = Ws::new("deleted-include");
    ws.write("lone/Cargo.toml", "[package]\nname = \"lone\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n[features]\nx = []\n");
    let reads = "#[cfg(feature = \"x\")]\npub const A: &str = include_str!(\"data.txt\");\n\
                 #[cfg(feature = \"x\")]\npub const B: &[u8] = include_bytes!(concat!(\"spl\", \"it.bin\"));\n\
                 pub const C: &str = \"notes.txt\";\n";
    ws.write("lone/src/lib.rs", reads);
    ws.write("lone/src/data.txt", "data\n");
    ws.write("lone/src/split.bin", "bin\n");
    ws.write("lone/src/notes.txt", "notes\n");
    ws.lock();
    ws.commit("reads");

    // Not a Rust file, and only `--features x` reads it.
    fs::remove_file(ws.dir.join("lone/src/data.txt")).unwrap();
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(125), "{err}");
    assert!(last(&err).contains("lone/src/data.txt is gone"), "{err}");
    let (code, err) = ws.affected(&["main", "--all-features"]);
    assert_eq!(code, Some(1), "{err}");
    ws.reset();

    // A name that `concat!` puts together.
    fs::remove_file(ws.dir.join("lone/src/split.bin")).unwrap();
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(125), "{err}");
    assert!(last(&err).contains("lone/src/split.bin is gone"), "{err}");
    ws.reset();

    // A string that isn't the path of an include names no file that isn't Rust.
    fs::remove_file(ws.dir.join("lone/src/notes.txt")).unwrap();
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(0), "{err}");
}

#[test]
fn affected_wont_pass_a_deleted_file_that_generated_or_ignored_code_may_name() {
    let ws = Ws::new("deleted-generated");
    ws.write("lone/Cargo.toml", "[package]\nname = \"lone\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n[features]\nx = []\n");
    ws.write("lone/src/lib.rs", "mod ignored;\n#[cfg(feature = \"x\")]\ninclude!(concat!(env!(\"OUT_DIR\"), \"/mods.rs\"));\n");
    let build = "fn main() {\n    let out = std::env::var(\"OUT_DIR\").unwrap();\n    \
                 std::fs::write(format!(\"{out}/mods.rs\"), \"mod built;\").unwrap();\n}\n";
    ws.write("lone/build.rs", build);
    ws.write("lone/src/built.rs", "pub fn built() {}\n");
    ws.write("lone/src/gated.rs", "pub fn gated() {}\n");
    ws.write("lone/.gitignore", "src/ignored.rs\n");
    ws.write("lone/src/ignored.rs", "#[cfg(feature = \"x\")]\nmod gated;\n");
    ws.lock();
    ws.commit("generated");

    // The build script writes the `mod` that `include!` reads.
    fs::remove_file(ws.dir.join("lone/src/built.rs")).unwrap();
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(125), "{err}");
    assert!(last(&err).contains("lone/src/built.rs is gone"), "{err}");
    ws.reset();

    // Git ignores the file that holds the `mod`, and cargo compiles it.
    fs::remove_file(ws.dir.join("lone/src/gated.rs")).unwrap();
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(125), "{err}");
    assert!(last(&err).contains("lone/src/gated.rs is gone"), "{err}");
    ws.reset();

    // A deletion outside the crate with the build script passes.
    ws.write("base/src/old.rs", "");
    ws.commit("old");
    fs::remove_file(ws.dir.join("base/src/old.rs")).unwrap();
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(0), "{err}");
}

#[test]
fn affected_wont_pass_a_deleted_file_that_a_macro_includes_on_another_line() {
    let ws = Ws::new("deleted-macro-include");
    ws.write("base/data.txt", "data\n");
    // rustfmt leaves a `macro_rules!` body as it is: the include and its `$p` on lines of their own.
    ws.write(
        "lone/src/text.rs",
        "macro_rules! text {\n    ($p:literal) => {\n        include_str!(\n            $p\n        )\n    };\n}\n",
    );
    ws.write("lone/src/lib.rs", "#[macro_use]\nmod text;\n\npub const T: &str = text!(\"../../base/data.txt\");\n");
    ws.commit("macro");

    // `cargo check -p lone` is broken: a fail or no answer, never a pass.
    fs::remove_file(ws.dir.join("base/data.txt")).unwrap();
    let (code, err) = ws.affected(&["main"]);
    assert!(matches!(code, Some(1 | 125)), "{code:?}: {err}");
    assert!(last(&err).contains("lone"), "{err}");
}

/// A deletion that breaks `lone` (or `app`), whose own files didn't change: `affected` lints it and fails, or can't tell (125)
/// when it can't find the caller, never passes.
fn breaks(ws: &Ws, gone: &str, code: i32) {
    fs::remove_file(ws.dir.join(gone)).unwrap();
    let (answer, err) = ws.affected(&["main"]);
    assert_eq!(answer, Some(code), "{err}");
    if code == 1 {
        assert!(last(&err).starts_with("one-unit: FAILED: affected main: clippy base, ") && last(&err).contains("lone"), "{err}");
    } else {
        assert!(last(&err).contains(&format!("{gone} is gone")), "{err}");
    }
    ws.reset();
}

#[test]
fn affected_wont_pass_a_deleted_file_that_an_include_under_another_name_reads() {
    let ws = Ws::new("deleted-alias");
    ws.write("base/data.txt", "data\n");
    ws.write("lone/src/lib.rs", "use std::include_str as inc;\n\npub const T: &str = inc!(concat!(\"../../base/da\", \"ta.txt\"));\n");
    ws.commit("alias");
    breaks(&ws, "base/data.txt", 1);

    // Re-exported, and called from a crate that has no include of its own: `app`, whose string leads there, is linted.
    ws.write("base/src/lib.rs", "pub use std::include_str as text;\n");
    ws.write("app/src/lib.rs", "pub const T: &str = base::text!(\"../../lone/data.txt\");\n");
    ws.write("lone/src/lib.rs", "");
    ws.write("lone/data.txt", "data\n");
    ws.commit("re-exported");
    fs::remove_file(ws.dir.join("lone/data.txt")).unwrap();
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(1), "{err}");
    assert!(last(&err).starts_with("one-unit: FAILED: affected main: clippy app, lone, base ("), "{err}");
    ws.reset();

    // A macro that takes the include as a token.
    ws.write("lone/src/lib.rs", "macro_rules! call {\n    ($m:ident, $p:literal) => {\n        $m!($p)\n    };\n}\n\npub const T: &str = call!(include_str, \"../../base/data.txt\");\n");
    ws.write("app/src/lib.rs", "");
    ws.write("base/src/lib.rs", "");
    ws.commit("token");
    breaks(&ws, "base/data.txt", 1);

    // An unrelated file is no 125, beside an include under another name.
    ws.write("lone/src/lib.rs", "use std::include_str as inc;\n\npub const T: &str = inc!(\"../../base/data.txt\");\n");
    ws.write("base/notes.txt", "notes\n");
    ws.commit("notes");
    fs::remove_file(ws.dir.join("base/notes.txt")).unwrap();
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(0), "{err}");
}

/// What `lone`'s sources can be so that it builds, and doesn't without `base/data.txt`: `affected` lints it and fails on each.
fn breaks_each(ws: &Ws, cases: &[(&str, &[(&str, &str)])]) {
    ws.write("base/data.txt", "data\n");
    let mut wrong = Vec::new();
    for (what, files) in cases {
        for (path, text) in *files {
            ws.write(path, text);
        }
        ws.commit(what);
        assert!(ws.check_all(), "{what} doesn't build");
        fs::remove_file(ws.dir.join("base/data.txt")).unwrap();
        let (code, err) = ws.affected(&["main"]);
        if code != Some(1) || !last(&err).contains("lone") {
            wrong.push(format!("{what}: {code:?} {}", last(&err)));
        }
        ws.reset();
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn affected_wont_pass_a_deleted_file_when_an_include_is_anywhere_among_a_macros_tokens() {
    let ws = Ws::new("deleted-token");
    let call = |takes: &str, calls: &str, tokens: &str| {
        format!("macro_rules! call {{\n    ({takes}) => {{\n        {calls}\n    }};\n}}\n\npub const T: &str = call!({tokens});\n")
    };
    let path = "\"../../base/data.txt\"";
    let with = |tokens: &str| tokens.replace("PATH", path);
    let texts = [
        ("a path", call("$($m:ident)::+ ; $p:expr", "$($m)::+!($p)", &with("std::include_str; PATH"))),
        ("a path from the root", call("$(::$m:ident)+ ; $p:expr", "$(::$m)+!($p)", &with("::core::include_str; PATH"))),
        ("an arrow before", call("$p:literal => $m:ident", "$m!($p)", &with("PATH => include_str"))),
        ("a colon before", call("m: $m:ident, $p:literal", "$m!($p)", &with("m: include_str, PATH"))),
        ("braces", call("{$m:ident} $p:literal", "$m!($p)", &with("{include_str} PATH"))),
        ("a blank", call("$m:ident $p:literal", "$m!($p)", &with("include_str PATH"))),
        ("its bang and a comma", call("$m:ident !, $p:literal", "$m!($p)", &with("include_str!, PATH"))),
        ("its bang and an arrow", call("$m:ident ! => $p:literal", "$m!($p)", &with("include_str! => PATH"))),
        ("its bang as a token", call("$m:ident $b:tt $p:literal", "$m $b ($p)", &with("include_str ! PATH"))),
        ("its bang in brackets", call("[$m:ident !] $p:literal", "$m!($p)", &with("[include_str!] PATH"))),
        ("a path and its bang", call("$(::$m:ident)+ !, $p:literal", "$(::$m)+!($p)", &with("::std::include_str!, PATH"))),
        (
            "an alias and its bang",
            format!("use std::include_str as inc;\n\n{}", call("$m:ident !, $p:literal", "$m!($p)", &with("inc!, PATH"))),
        ),
        ("two colons after", call("$m:ident :: $p:literal", "$m!($p)", &with("include_str :: PATH"))),
        ("a dot before", call("$p:literal . $m:ident", "$m!($p)", &with("PATH.include_str"))),
        (
            "a call by a path that a macro is given",
            format!(
                "#[macro_export]\nmacro_rules! run {{\n    ($m:ident, $p:literal) => {{\n        $m!($p)\n    }};\n}}\n\n{}",
                call("$p:literal, $($m:ident)::+", "$($m)::+!(include_str, $p)", &with("PATH, run"))
            ),
        ),
        ("a bang from the caller", call("$b:tt $p:literal", "include_str $b ($p)", &with("! PATH"))),
        (
            "a bound that captures",
            format!(
                "pub fn it<T>(t: T) -> impl Sized + use<T> {{\n    t\n}}\n\n{}",
                call("$m:ident, $p:literal", "$m!($p)", &with("include_str, PATH"))
            ),
        ),
        (
            "a macro whose name isn't ASCII",
            call("$m:ident, $p:literal", "$m!($p)", &with("include_str, PATH")).replace("call", "appel\u{e9}"),
        ),
    ];
    let files: Vec<_> = texts.iter().map(|(what, text)| (*what, [("lone/src/lib.rs", text.as_str())])).collect();
    breaks_each(&ws, &files.iter().map(|(what, files)| (*what, &files[..])).collect::<Vec<_>>());
}

#[test]
fn affected_reads_a_whole_include_in_a_macros_body_as_one_outside_it() {
    let ws = Ws::new("deleted-macro-body");
    let lib = |body: &str, args: &str| {
        format!("macro_rules! m {{\n    ($n:literal) => {{\n        ({body}, $n)\n    }};\n}}\n\npub const T: (&str, &str) = m!({args});\n")
    };
    let written = lib("include_str!(\"../../base/data.txt\")", "\"notes.txt\"");
    let suffix = lib("include_str!(concat!(\"../../base/\", $n, \".txt\"))", "\"data\"");
    let end = lib("include_str!(concat!(\"../../base/\", $n))", "\"data.txt\"");
    let whole = lib("include_str!($n)", "\"../../base/data.txt\"");
    let at = |text| [("lone/src/lib.rs", text)];
    let [written, suffix, end, whole] = [&written, &suffix, &end, &whole].map(String::as_str);
    breaks_each(
        &ws,
        &[
            ("a path that is written", &at(written)),
            ("a `$` before the end", &at(suffix)),
            ("a `$` at the end", &at(end)),
            ("a `$` alone", &at(whole)),
        ],
    );

    // Another file: the first two can't lead to it, the others can.
    for (text, gone, code) in [
        (written, "base/notes.txt", 0),
        (suffix, "base/notes.json", 0),
        (suffix, "base/notes.txt", 125),
        (end, "base/notes.json", 125),
        (whole, "base/notes.json", 125),
    ] {
        ws.write("lone/src/lib.rs", text);
        ws.write("base/notes.txt", "notes\n");
        ws.write("base/notes.json", "{}\n");
        ws.write("base/case.txt", &format!("{gone} {text}"));
        ws.commit("notes");
        fs::remove_file(ws.dir.join(gone)).unwrap();
        let (answer, err) = ws.affected(&["main"]);
        assert_eq!(answer, Some(code), "{gone} {text}\n{err}");
        ws.reset();
    }
}

#[test]
fn affected_reads_an_include_in_a_standard_macro_in_a_macros_body_by_its_end() {
    let ws = Ws::new("deleted-macro-assert");
    let lib = |path: &str, arg: &str| {
        format!(
            "#[test]\nfn tables() {{\n    macro_rules! check {{\n        ($($name:literal),+) => {{ $( assert_eq!(b\"x\\n\", include_bytes!({path})); )+ }};\n    }}\n    check!({arg});\n}}\n"
        )
    };
    let end = lib("concat!(\"../../base/\", $name, \".bin\")", "\"x\"");
    let open = lib("concat!(\"../../base/\", $name)", "\"x.bin\"");
    for (text, gone, code) in [
        (&end, "base/old.rs", 0),
        (&end, "base/old.tar", 0),
        (&end, "base/old.bin", 125),
        (&open, "base/old.rs", 125),
        (&open, "base/old.tar", 125),
    ] {
        ws.write("lone/src/lib.rs", text);
        ws.write("base/x.bin", "x\n");
        ws.write(gone, "");
        ws.write("base/case.txt", &format!("{gone} {text}"));
        ws.commit("old");
        fs::remove_file(ws.dir.join(gone)).unwrap();
        let (answer, err) = ws.affected(&["main"]);
        assert_eq!(answer, Some(code), "{gone} {text}\n{err}");
        ws.reset();
    }
}

#[test]
fn affected_wont_pass_a_deleted_file_that_another_file_of_the_crate_reads_by_a_private_name() {
    let ws = Ws::new("deleted-private-alias");
    let lib = "use std::include_str as inc;\n\npub mod m;\n\npub const L: &str = inc!(\"lib.rs\");\n";
    let at = |m| [("lone/src/lib.rs", lib), ("lone/src/m.rs", m)];
    breaks_each(
        &ws,
        &[
            ("by its path", &at("pub const T: &str = super::inc!(\"../../base/data.txt\");\n")),
            ("by a glob", &at("use super::*;\n\npub const T: &str = inc!(\"../../base/data.txt\");\n")),
            // Neither `include` nor the file's name is in `m.rs`.
            ("with a path in parts", &at("pub const T: &str = super::inc!(concat!(\"../../base/da\", \"ta.txt\"));\n")),
            ("by a third name", &at("use super::inc as j;\n\npub const T: &str = j!(concat!(\"../../base/da\", \"ta.txt\"));\n")),
        ],
    );

    // It is no name of an include in another crate, and another file is no 125.
    ws.write(
        "app/src/lib.rs",
        "macro_rules! inc {\n    ($p:literal) => {\n        $p\n    };\n}\n\npub const T: &str = inc!(\"notes.txt\");\n",
    );
    ws.write("base/notes.txt", "notes\n");
    ws.commit("notes");
    fs::remove_file(ws.dir.join("base/notes.txt")).unwrap();
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(0), "{err}");
}

#[test]
fn affected_wont_pass_a_deleted_file_that_a_path_to_its_directory_reaches() {
    let ws = Ws::new("deleted-dir-path");
    ws.write("base/src/shared.rs", "pub fn shared() {}\n");
    ws.write("lone/src/lib.rs", "#[path = \"../../base/src\"]\nmod x {\n    mod shared;\n}\n");
    ws.commit("dir");
    breaks(&ws, "base/src/shared.rs", 1);

    // Through `cfg_attr`.
    ws.write("lone/src/lib.rs", "#[cfg_attr(all(), path = \"../../base/src\")]\nmod x {\n    mod shared;\n}\n");
    ws.commit("cfg_attr");
    breaks(&ws, "base/src/shared.rs", 1);
}

#[cfg(unix)]
#[test]
fn affected_wont_pass_a_deleted_file_that_a_symlink_leads_to() {
    let ws = Ws::new("deleted-symlink");
    ws.write("base/src/shared.rs", "pub fn shared() {}\n");
    ws.write("lone/src/lib.rs", "mod shared;\n");
    std::os::unix::fs::symlink("../../base/src/shared.rs", ws.dir.join("lone/src/shared.rs")).unwrap();
    ws.commit("link");
    breaks(&ws, "base/src/shared.rs", 1);

    // To its directory, and untracked.
    ws.write("base/src/common/mod.rs", "pub fn common() {}\n");
    ws.write("lone/src/lib.rs", "mod common;\n");
    ws.write("lone/.gitignore", "");
    ws.commit("dir");
    std::os::unix::fs::symlink("../../base/src/common", ws.dir.join("lone/src/common")).unwrap();
    breaks(&ws, "base/src/common/mod.rs", 1);
}

/// The ways a crate can take a file of another: the source of the crate `$me` that takes it from `$it`, and what its manifest
/// adds. Every crate has a `data.txt`, `src/m.rs`, `src/sub/mod.rs`, `src/part.rs`, `src/part.inc` and `src/tool.rs`.
const TAKES: &[(&str, &str, &str)] = &[
    ("nothing", "", ""),
    ("include_str", "pub const T: &str = include_str!(\"../../$it/data.txt\");\n", ""),
    ("include", "pub mod part {\n    include!(\"../../$it/src/part.rs\");\n}\n", ""),
    ("include of another extension", "pub mod part {\n    include!(\"../../$it/src/part.inc\");\n}\n", ""),
    ("path", "#[path = \"../../$it/src/m.rs\"]\npub mod other;\n", ""),
    ("path to a directory", "#[path = \"../../$it/src\"]\npub mod other {\n    pub mod sub;\n}\n", ""),
    ("symlink", "pub mod linked;\n", ""),
    ("symlink to a directory", "pub mod linked_dir;\n", ""),
    ("a file through a symlink of a third", "#[path = \"../../t-symlink/src/linked.rs\"]\npub mod third;\n", ""),
    ("bin path", "", "\n[[bin]]\nname = \"$me-tool\"\npath = \"../$it/src/tool.rs\"\n"),
    ("alias", "use std::include_str as inc;\n\npub const T: &str = inc!(\"../../$it/data.txt\");\n", ""),
    ("alias of another file", "mod names {\n    pub(crate) use std::include_str as inc;\n}\npub mod user;\n", ""),
    (
        "macro",
        "macro_rules! text {\n    ($p:literal) => {\n        include_str!($p)\n    };\n}\npub const T: &str = text!(\"../../$it/data.txt\");\n",
        "",
    ),
    (
        "macro with pieces",
        "macro_rules! text {\n    ($n:ident) => {\n        include_str!(concat!(\"../../$it/\", stringify!($n), \".txt\"))\n    };\n}\npub const T: &str = text!(data);\n",
        "",
    ),
    (
        "macro for the path",
        "macro_rules! at {\n    () => {\n        \"../../$it/data.txt\"\n    };\n}\npub const T: &str = include_str!(at!());\n",
        "",
    ),
    ("manifest dir", "pub const T: &[u8] = include_bytes!(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/../$it/\", \"data.txt\"));\n", ""),
    ("escape", "pub const T: &str = include_str!(\"../../$it/\\x64ata.t\\u{78}t\");\n", ""),
    (
        "only a test",
        "#[cfg(test)]\nmod tests {\n    #[test]\n    fn reads() {\n        assert!(!include_str!(\"../../$it/data.txt\").is_empty());\n    }\n}\n",
        "",
    ),
    ("build script", "", ""),
    ("climbing build script", "", ""),
    ("past a symlink", "pub const T: &str = include_str!(\"up/../../data.txt\");\n", ""),
];

/// A workspace with a crate for each of [`TAKES`], each taking a file of one that `pick` chooses.
#[cfg(unix)]
fn taking(name: &str, pick: &mut impl FnMut(usize) -> usize) -> (Ws, Vec<String>) {
    use std::os::unix::fs::symlink;
    let ws = Ws::new(name);
    let names: Vec<String> = TAKES.iter().map(|(kind, ..)| format!("t-{}", kind.replace([' ', '.'], "-"))).collect();
    let members: Vec<String> = names.iter().map(|n| format!("\"{n}\"")).collect();
    ws.write("Cargo.toml", &format!("[workspace]\nmembers = [{}]\nresolver = \"3\"\n", members.join(", ")));
    for old in ["base", "app", "lone"] {
        fs::remove_dir_all(ws.dir.join(old)).unwrap();
    }
    for (i, (_, source, more)) in TAKES.iter().enumerate() {
        let me = &names[i];
        let it = &names[(i + 1 + pick(names.len() - 1)) % names.len()];
        let fill = |text: &str| text.replace("$me", me).replace("$it", it);
        // Some use another crate: never one after it, as that would be a circle.
        let uses = if i > 0 && pick(3) == 0 { &names[pick(i)] } else { "" };
        let uses = if uses.is_empty() { String::new() } else { format!("{uses} = {{ path = \"../{uses}\" }}\n") };
        let head = "version = \"0.0.0\"\nedition = \"2024\"\n";
        ws.write(&format!("{me}/Cargo.toml"), &format!("[package]\nname = \"{me}\"\n{head}\n[dependencies]\n{uses}{}", fill(more)));
        ws.write(&format!("{me}/src/lib.rs"), &format!("pub mod m;\npub mod sub;\n{}", fill(source)));
        // Read from where the module is found: a crate that takes `m.rs` with a symlink reads its own `data.txt`.
        ws.write(&format!("{me}/src/m.rs"), "pub const M: &str = include_str!(\"../data.txt\");\n");
        // Through a symlink to the directory, `..` goes up from where the directory is.
        ws.write(&format!("{me}/src/sub/mod.rs"), "pub mod deep;\npub const S: &str = include_str!(\"../part.txt\");\n");
        ws.write(&format!("{me}/src/sub/deep.rs"), "pub fn deep() {}\n");
        ws.write(&format!("{me}/src/part.rs"), "pub const P: &str = include_str!(\"part.txt\");\n");
        ws.write(&format!("{me}/src/part.inc"), "pub const P: &str = include_str!(\"part.txt\");\n");
        ws.write(&format!("{me}/src/part.txt"), "part\n");
        ws.write(&format!("{me}/src/tool.rs"), "mod below;\n\nfn main() {\n    below::run();\n}\n");
        ws.write(&format!("{me}/src/below.rs"), "pub fn run() {}\n");
        ws.write(&format!("{me}/data.txt"), "data\n");
        match me.as_str() {
            "t-symlink" => symlink(format!("../../{it}/src/m.rs"), ws.dir.join("t-symlink/src/linked.rs")).unwrap(),
            "t-symlink-to-a-directory" => symlink(format!("../../{it}/src/sub"), ws.dir.join(me).join("src/linked_dir")).unwrap(),
            "t-past-a-symlink" => symlink(format!("../../{it}/src/sub"), ws.dir.join(me).join("src/up")).unwrap(),
            "t-climbing-build-script" => {
                let script = "fn main() {\n    let dir = std::env::var(\"CARGO_MANIFEST_DIR\").unwrap();\n    \
                              let all = std::path::Path::new(&dir).parent().unwrap();\n    \
                              let path = all.join(\"$it\").join(\"data\").with_extension(\"txt\");\n    \
                              println!(\"cargo::rerun-if-changed={}\", path.display());\n    \
                              assert!(!std::fs::read(path).unwrap().is_empty());\n}\n";
                ws.write(&format!("{me}/build.rs"), &fill(script));
            }
            "t-alias-of-another-file" => {
                ws.write(
                    &format!("{me}/src/user.rs"),
                    &fill("use crate::names::inc;\n\npub const T: &str = inc!(\"../../$it/data.txt\");\n"),
                );
            }
            "t-build-script" => {
                // In a module of the script.
                ws.write(&format!("{me}/build.rs"), "mod build_help;\n\nfn main() {\n    build_help::run();\n}\n");
                let help = "pub fn run() {\n    let path = \"../$it/data.txt\";\n    println!(\"cargo::rerun-if-changed={path}\");\n    \
                            assert!(!std::fs::read(path).unwrap().is_empty());\n}\n";
                ws.write(&format!("{me}/build_help.rs"), &fill(help));
            }
            _ => {}
        }
    }
    ws.lock();
    ws.commit("crates");
    (ws, names)
}

/// The members that cargo builds again in a build of the whole workspace, each with whether a crate it uses was built again too.
#[cfg(unix)]
fn rebuilt(ws: &Ws) -> BTreeMap<String, bool> {
    let cargo = |args: &[&str]| {
        let mut cmd = cargo();
        cmd.args(args)
            .current_dir(&ws.dir)
            .env("CARGO_TARGET_DIR", ws.root.join("target-all"))
            .env("CARGO_HOME", ws.root.join("cargo-home"));
        let out = cmd.output().expect("run cargo");
        assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap()
    };
    let mut names = Vec::new();
    for line in cargo(&["check", "--workspace", "--all-targets", "--message-format", "json"]).lines() {
        if line.contains("\"reason\":\"compiler-artifact\"") && line.contains("\"fresh\":false") {
            let id = line.split("\"package_id\":\"").nth(1).unwrap().split('"').next().unwrap();
            names.push(id.split('#').next().unwrap().rsplit('/').next().unwrap().to_owned());
        }
    }
    let uses = |name: &str| {
        let manifest = fs::read_to_string(ws.dir.join(name).join("Cargo.toml")).unwrap();
        names.iter().any(|other| manifest.contains(&format!("path = \"../{other}\" }}")))
    };
    names.iter().map(|name| (name.clone(), uses(name))).collect()
}

/// In a workspace whose crates take each other's files in every way here, one file changes at a time. What cargo builds again is
/// the truth: `affected` lints each of those crates, and tests the ones that no other crate's build explains.
#[cfg(unix)]
#[test]
fn affected_lints_and_tests_what_cargo_builds_again() {
    // `ONE_UNIT_SEED` and `ONE_UNIT_CHANGES`, for a longer search.
    let var = |name: &str, default: u32| std::env::var(name).map_or(default, |v| v.parse().unwrap());
    let seed = var("ONE_UNIT_SEED", 90);
    let mut state = seed;
    let mut pick = |n: usize| {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (state >> 16) as usize % n
    };
    let (ws, names) = taking("taking", &mut pick);
    rebuilt(&ws);
    let mut shown = 0;
    for change in 0..var("ONE_UNIT_CHANGES", 12) {
        let files =
            ["data.txt", "src/m.rs", "src/part.rs", "src/part.inc", "src/part.txt", "src/tool.rs", "src/below.rs", "src/sub/deep.rs"];
        // At first one that some crate takes, by the names its files have.
        let taken = names.iter().skip(1).nth(change as usize).and_then(|me| {
            let dir = ws.dir.join(me);
            let own =
                ["src/lib.rs", "Cargo.toml", "build_help.rs", "src/user.rs"].map(|f| fs::read_to_string(dir.join(f)).unwrap_or_default());
            names.iter().find(|it| own.iter().any(|text| text.contains(&format!("../{it}/"))))
        });
        let it = taken.unwrap_or(&names[pick(names.len())]);
        let file = format!("{it}/{}", files[if pick(2) == 0 { 0 } else { pick(files.len()) }]);
        let text = fs::read_to_string(ws.dir.join(&file)).unwrap();
        let is = |extension: &str| Path::new(&file).extension().is_some_and(|e| e == extension);
        ws.write(&file, &if is("txt") { format!("{text}more\n") } else { format!("{text}// more\n") });
        ws.commit(&file);

        let (code, err) = ws.affected(&["HEAD~1"]);
        let truth = rebuilt(&ws);
        let said = |verb: &str| -> Vec<&str> {
            let part = last(&err).split(verb).nth(1).unwrap_or("").split([';', '(', ')']).next().unwrap_or("");
            part.split(", ").map(str::trim).collect()
        };
        let (tested, linted) = (said("clippy and test "), said("; clippy "));
        for (name, explained) in &truth {
            let name = name.as_str();
            assert!(tested.contains(&name) || (*explained && linted.contains(&name)), "seed {seed}: {file} builds {truth:?}: {err}");
        }
        // Nobody compiles it, or somebody does and it is no reason to say "can't tell".
        assert_eq!(code, Some(if truth.is_empty() && is("rs") { 125 } else { 0 }), "seed {seed}: {file}: {err}");
        shown += usize::from(truth.keys().any(|name| name != it));
    }
    assert!(shown >= 3, "{shown} changes built another crate");
}

/// A changed file that breaks a crate which takes it from another one's directory, and only that crate.
#[cfg(unix)]
#[test]
fn affected_fails_when_a_changed_file_breaks_a_crate_that_takes_it() {
    let ws = Ws::new("changed-taken");
    ws.write("base/src/gen.rs", "pub fn x() -> u32 {\n    1\n}\n");
    ws.write("base/data.txt", "data\n");
    ws.write("lone/src/lib.rs", "include!(\"../../base/src/gen.rs\");\n\npub fn y() -> u32 {\n    x()\n}\n");
    ws.commit("include");
    let fails = |step: &str| {
        let (code, err) = ws.affected(&["main"]);
        assert_eq!(code, Some(1), "{err}");
        assert!(last(&err).contains(step), "{err}");
        ws.reset();
    };
    ws.write("base/src/gen.rs", "pub fn z() -> u32 {\n    1\n}\n");
    fails("clippy base, lone, app");

    fs::remove_file(ws.dir.join("lone/src/lib.rs")).unwrap();
    ws.write("lone/src/lib.rs", "mod linked;\n\npub fn y() -> u32 {\n    linked::x()\n}\n");
    std::os::unix::fs::symlink("../../base/src/gen.rs", ws.dir.join("lone/src/linked.rs")).unwrap();
    ws.commit("symlink");
    ws.write("base/src/gen.rs", "pub fn z() -> u32 {\n    1\n}\n");
    fails("clippy base, lone, app");

    // One that git ignores.
    fs::remove_file(ws.dir.join("lone/src/linked.rs")).unwrap();
    ws.write("lone/.gitignore", "linked.rs\n");
    ws.commit("ignored");
    std::os::unix::fs::symlink("../../base/src/gen.rs", ws.dir.join("lone/src/linked.rs")).unwrap();
    ws.write("base/src/gen.rs", "pub fn z() -> u32 {\n    1\n}\n");
    fails("clippy base, lone, app");

    // Its test fails, not its build.
    ws.write("lone/src/lib.rs", "#[test]\nfn same() {\n    assert_eq!(include_str!(\"../../base/data.txt\"), \"data\\n\");\n}\n");
    ws.commit("test");
    ws.write("base/data.txt", "other\n");
    fails("test base, lone");

    // A path through a link in `base`, which now leads to another directory.
    ws.write("base/v1/data.txt", "data\n");
    ws.write("base/v2/data.txt", "other\n");
    std::os::unix::fs::symlink("v1", ws.dir.join("base/now")).unwrap();
    ws.write("lone/src/lib.rs", "#[test]\nfn same() {\n    assert_eq!(include_str!(\"../../base/now/data.txt\"), \"data\\n\");\n}\n");
    ws.commit("link");
    fs::remove_file(ws.dir.join("base/now")).unwrap();
    std::os::unix::fs::symlink("v2", ws.dir.join("base/now")).unwrap();
    fails("test base, lone");

    // The macro of another crate puts the path together, where only rustc can tell. `base` has it, `app` uses it.
    ws.write("lone/data.txt", "data\n");
    ws.write("base/src/lib.rs", "#[macro_export]\nmacro_rules! text {\n    ($n:ident) => {\n        include_str!(concat!(\"../../lone/\", stringify!($n), \".txt\"))\n    };\n}\n");
    ws.write("app/src/lib.rs", "#[test]\nfn same() {\n    assert_eq!(base::text!(data), \"data\\n\");\n}\n");
    ws.commit("macro");
    ws.write("lone/data.txt", "other\n");
    fails("test app, lone");

    // A test that reads it when it runs.
    ws.write("lone/src/lib.rs", "#[test]\nfn same() {\n    assert_eq!(std::fs::read(\"../base/data.txt\").unwrap(), b\"data\\n\");\n}\n");
    ws.commit("runs");
    ws.write("base/data.txt", "other\n");
    fails("test base, lone");
}

/// Who opens a file only when it runs builds without it, so its tests have to run, for a deleted file too.
#[cfg(unix)]
#[test]
fn affected_tests_who_opens_a_changed_or_deleted_file_when_it_runs() {
    use std::os::unix::fs::symlink;
    let ws = Ws::new("opened");
    let test = |path: &str| format!("#[test]\nfn same() {{\n    assert_eq!(std::fs::read({path}).unwrap(), b\"data\\n\");\n}}\n");
    let fails = |file: &str, step: &str| {
        for gone in [true, false] {
            ws.write(file, "other\n");
            if gone {
                fs::rename(ws.dir.join(file), ws.dir.join(format!("{file}.old"))).unwrap();
            }
            let (code, err) = ws.affected(&["main"]);
            assert_eq!(code, Some(1), "{file}, {gone}: {err}");
            assert!(last(&err).contains(step), "{file}, {gone}: {err}");
            ws.reset();
        }
    };
    ws.write("base/data.txt", "data\n");
    ws.write("base/d/x.txt", "data\n");
    ws.write("lone/src/lib.rs", &test("\"../base/data.txt\""));
    ws.write("lone/tests/t.rs", &test("format!(\"{}/../base/d/x.txt\", env!(\"CARGO_MANIFEST_DIR\"))"));
    ws.commit("opened");
    fails("base/data.txt", "test base, lone");
    fails("base/d/x.txt", "test base, lone");
    // What is ignored of the change isn't who reads the rest of it.
    ws.write("base/data.txt", "other\n");
    assert_eq!(ws.affected(&["main", "--ignore", "lone"]).0, Some(1));
    ws.reset();

    // Through a symlink that names the directory another way.
    fs::remove_file(ws.dir.join("lone/tests/t.rs")).unwrap();
    symlink(&ws.dir, ws.root.join("other-name")).unwrap();
    symlink(ws.root.join("other-name/base/data.txt"), ws.dir.join("lone/linked.txt")).unwrap();
    ws.write("lone/src/lib.rs", &test("\"linked.txt\""));
    ws.commit("linked");
    fails("base/data.txt", "test base, lone");
    fs::remove_file(ws.dir.join("lone/linked.txt")).unwrap();

    // In a module of a file that it takes from a third crate, where only rustc says which modules there are.
    ws.write("app/src/m/mod.rs", "mod n;\n");
    let only = "if env!(\"CARGO_PKG_NAME\") == \"lone\" { \"../base/data.txt\" } else { \"Cargo.toml\" }";
    ws.write(
        "app/src/m/n.rs",
        &format!("#[test]\nfn opens() {{\n    let path = {only};\n    assert_ne!(std::fs::read(path).unwrap(), b\"other\\n\");\n}}\n"),
    );
    ws.write("app/src/lib.rs", "mod m;\n");
    ws.write("lone/src/lib.rs", "#[path = \"../../app/src/m/mod.rs\"]\nmod m;\n");
    ws.commit("module");
    fails("base/data.txt", "test app, base, lone");
    ws.write("app/src/m/n.rs", "");

    // In Rust that isn't in a `.rs` file.
    ws.write("lone/Cargo.toml", "[package]\nname = \"lone\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n[lib]\npath = \"src/lib.inc\"\n");
    let include = "include!(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/src/c.inc\"));\n";
    for (lib, file) in [("", "lib.inc"), ("#[path = \"b.inc\"]\nmod b;\n", "b.inc"), (include, "c.inc")] {
        ws.write("lone/src/lib.inc", lib);
        ws.write(&format!("lone/src/{file}"), &test("\"../base/data.txt\""));
        ws.commit(file);
        fails("base/data.txt", "test base, lone");
    }

    // A test of another crate, with a module that opens it.
    ws.write("lone/src/lib.inc", "");
    ws.write("app/shared/t.rs", "mod h;\n");
    ws.write("app/shared/h.rs", "");
    ws.write(
        "lone/Cargo.toml",
        "[package]\nname = \"lone\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n[lib]\npath = \"src/lib.inc\"\n\n[[test]]\nname = \"t\"\npath = \"../app/shared/t.rs\"\n",
    );
    ws.commit("manifest");
    ws.write("app/shared/h.rs", "#[test]\nfn fails() {\n    panic!()\n}\n");
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(1), "{err}");
    assert!(last(&err).contains("test app, lone"), "{err}");
}

/// The first match of a pattern `<dir>/*/<rest>`, without the crate of that name.
#[cfg(unix)]
const GLOB: &str = "#[cfg(test)]
fn glob(pattern: &str) -> std::path::PathBuf {
    let (dir, rest) = pattern.split_once(\"/*/\").unwrap();
    let mut dirs = std::fs::read_dir(dir).unwrap().map(|d| d.unwrap().path().join(rest));
    dirs.find(|p| p.is_file()).unwrap()
}

";

/// A test that opens the file by a path no single string has.
#[cfg(unix)]
#[test]
fn affected_tests_who_puts_the_path_of_a_changed_file_together_or_lists_its_directory() {
    use std::os::unix::fs::symlink;
    let ws = Ws::new("in-parts");
    ws.write("base/d/x.txt", "data\n");
    ws.write("base/donn\u{e9}es.txt", "data\n");
    ws.write("notes/README.md", "data\n");
    ws.write("notes/LICENSE", "data\n");
    ws.write(".gitignore", "*.log\nlinked\n");
    let manifest = fs::read_to_string(ws.dir.join("lone/Cargo.toml")).unwrap();
    let given = "readme = \"../base/../notes/README.md\"\nlicense-file = \"../notes/LICENSE\"\n";
    ws.write("lone/Cargo.toml", &manifest.replace("license = \"MIT\"\n", given));
    let dir = "std::path::Path::new(env!(\"CARGO_MANIFEST_DIR\"))";
    let first = |dir: &str| format!("std::fs::read_dir({dir}).unwrap().next().unwrap().unwrap().path()");
    for (path, file) in [
        (format!("{dir}.join(\"..\").join(\"base/d/x.txt\")"), "base/d/x.txt"),
        (format!("{dir}.parent().unwrap().join(\"base\").join(\"d\").join(\"x.txt\")"), "base/d/x.txt"),
        (first("\"../base/d\""), "base/d/x.txt"),
        (first(&format!("{dir}.join(\"..\").join(\"base\").join(\"d\")")), "base/d/x.txt"),
        ("glob(\"../*/d/x.txt\")".to_owned(), "base/d/x.txt"),
        ("\"../base/donn\\u{e9}es.txt\"".to_owned(), "base/donn\u{e9}es.txt"),
        ("env!(\"CARGO_PKG_README\")".to_owned(), "notes/README.md"),
        ("env!(\"CARGO_PKG_LICENSE_FILE\")".to_owned(), "notes/LICENSE"),
        // Through a link to a directory, which git ignores.
        ("\"linked/x.txt\"".to_owned(), "base/d/x.txt"),
    ] {
        let glob = if path.starts_with("glob") { GLOB } else { "" };
        ws.write(
            "lone/src/lib.rs",
            &format!("{glob}#[test]\nfn same() {{\n    assert_eq!(std::fs::read({path}).unwrap(), b\"data\\n\");\n}}\n"),
        );
        ws.commit(&path);
        // Only for its own case: the link alone makes `lone` a reader.
        if path.contains("linked") {
            symlink("../base/d", ws.dir.join("lone/linked")).unwrap();
        }
        ws.write(file, "other\n");
        let (code, err) = ws.affected(&["main"]);
        assert_eq!(code, Some(1), "{path}: {err}");
        assert!(last(&err).contains("lone"), "{path}: {err}");
        ws.reset();
    }
}

/// Code with a function of its own that is called `glob`, and that goes up, doesn't list the directories of other crates.
#[test]
fn affected_takes_no_function_of_a_type_for_the_glob_crates() {
    let ws = Ws::new("own-glob");
    let code = |name: &str| {
        format!(
            "pub struct Value;\nimpl Value {{\n    pub fn {name}(_: &str) -> Self {{\n        Value\n    }}\n}}\n\n#[cfg(test)]\nmod tests {{\n    \
             #[test]\n    fn up() {{\n        let mut v = vec![\"base\"];\n        v.pop();\n        super::Value::{name}(\"base\");\n    }}\n}}\n"
        )
    };
    for (name, reads) in [("glob", false), ("read_dir", true)] {
        ws.write("lone/src/lib.rs", &code(name));
        ws.commit(name);
        ws.write("base/src/lib.rs", "pub fn answer() -> u32 {\n    43\n}\n");
        let (code, out, err) = ws.plan(".", &["HEAD"], &[]);
        assert!(out.contains("test base: base/src/lib.rs changed"), "{name}: {code:?} {out}{err}");
        assert_eq!(out.contains("lone"), reads, "{name}: {out}{err}");
        ws.reset();
    }
}

/// Code that lists only the directories it makes, with a module called `glob`, strings with a `*` and the names of directories in
/// other paths. The plan of one that does list the file's directory says so, and not that it names the file.
#[test]
fn affected_takes_no_crate_that_lists_what_it_makes_for_a_reader() {
    let ws = Ws::new("own-lists");
    let code = |uses: &str, dir: &str| {
        format!(
            "{uses}\nfn up(v: &mut Vec<u8>, made: &Path) {{\n    v.pop();\n    v.ends_with(b\"**\");\n    std::fs::read_dir({dir});\n}}\n"
        )
    };
    for (uses, dir, file, reads) in [
        ("use base::glob::pattern::{Case, Mode};", "made", "NOTES.md", false),
        ("use base::glob::{Pattern, glob};", "made", "NOTES.md", true),
        ("", "made.join(\"x/base\")", "base/src/lib.rs", false),
        ("", "made.join(\"base\")", "base/src/lib.rs", true),
    ] {
        ws.write("NOTES.md", "a\n");
        ws.write("lone/src/lib.rs", &code(uses, dir));
        ws.commit(&format!("{uses}{dir}"));
        ws.write(file, "// Other.\n");
        let (code, out, err) = ws.plan(".", &["HEAD"], &[]);
        let why = format!("test lone: lists directories, maybe one above {file}, which changed");
        assert_eq!(out.contains(&why), reads, "{uses} {dir}: {code:?} {out}{err}");
        assert_eq!(out.contains("lone"), reads, "{uses} {dir}: {out}{err}");
        ws.reset();
    }
}

/// A package at the root has its members' files below it, so its code needn't go up to them.
#[test]
fn affected_tests_a_root_package_that_puts_the_path_of_a_members_file_together_or_lists_its_own_directory() {
    let ws = Ws::new("root-in-parts");
    let manifest =
        "[package]\nname = \"root\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n[workspace]\nmembers = [\"base\", \"app\", \"lone\"]\n";
    ws.write("Cargo.toml", manifest);
    ws.write("src/lib.rs", "");
    ws.write("base/data.txt", "data\n");
    ws.lock();
    let dir = "std::path::Path::new(env!(\"CARGO_MANIFEST_DIR\"))";
    let joined = format!("std::fs::read({dir}.join(\"base\").join(\"data.txt\")).unwrap()");
    let walked =
        format!("std::fs::read_dir({dir}).unwrap().find_map(|d| std::fs::read(d.unwrap().path().join(\"data.txt\")).ok()).unwrap()");
    for read in [joined, walked] {
        ws.write("tests/t.rs", &format!("#[test]\nfn same() {{\n    assert_eq!({read}, b\"data\\n\");\n}}\n"));
        ws.commit(&read);
        ws.write("base/data.txt", "other\n");
        let (code, err) = ws.affected(&["main"]);
        assert_eq!(code, Some(1), "{read}: {err}");
        assert!(last(&err).contains("root"), "{read}: {err}");
        ws.reset();
    }
}

/// A procedural macro reads a file while it expands, and cargo expands it again only when rustc was told of the file.
#[test]
fn affected_cant_tell_when_a_procedural_macro_is_handed_a_changed_file_and_doesnt_tell_rustc() {
    let ws = Ws::new("expanded");
    ws.write("Cargo.toml", "[workspace]\nmembers = [\"base\", \"app\", \"lone\", \"mac\"]\nresolver = \"3\"\n");
    let mac = "[package]\nname = \"mac\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n[lib]\nproc-macro = true\n";
    ws.write("mac/Cargo.toml", mac);
    let manifest = fs::read_to_string(ws.dir.join("lone/Cargo.toml")).unwrap();
    ws.write("lone/Cargo.toml", &format!("{manifest}mac = {{ path = \"../mac\" }}\n"));
    ws.write("lone/src/lib.rs", "#[test]\nfn same() {\n    assert_eq!(mac::embed!(\"../base/data.txt\"), \"data\\n\");\n}\n");
    ws.write("base/data.txt", "data\n");
    let embed = |made: &str| {
        format!(
            "use proc_macro::TokenStream;\n\n#[proc_macro]\npub fn embed(input: TokenStream) -> TokenStream {{\n    \
             let path = format!(\"{{}}/{{}}\", std::env::var(\"CARGO_MANIFEST_DIR\").unwrap(), input.to_string().trim_matches('\"'));\n    \
             let text = std::fs::read_to_string(&path).unwrap();\n    format!({made}).parse().unwrap()\n}}\n"
        )
    };
    for (made, code) in [("\"{text:?}\"", 125), ("\"{{{{ const _: &str = include_str!({path:?}); {text:?} }}}}\"", 1)] {
        ws.write("mac/src/lib.rs", &embed(made));
        ws.lock();
        ws.commit(made);
        // Cargo expands it once.
        ws.write("lone/README.md", "lone\n");
        let (found, err) = ws.affected(&["main"]);
        assert_eq!(found, Some(0), "{made}: {err}");
        ws.reset();
        ws.write("base/data.txt", "other\n");
        let (found, err) = ws.affected(&["main"]);
        assert_eq!(found, Some(code), "{made}: {err}");
        assert_eq!(last(&err).contains("lone hands it to a macro that didn't tell rustc of it"), code == 125, "{made}: {err}");
        ws.reset();
    }
}

/// A file that another platform's build of a crate takes, and this one's of another: as code under a `cfg` in a file that
/// is compiled, it is no reason to say "can't tell".
#[test]
fn affected_passes_a_changed_file_that_a_crate_takes_on_another_platform_only() {
    let ws = Ws::new("other-platform");
    ws.write("base/src/gen.rs", "");
    for (attributes, code) in [
        ("#[cfg(windows)]\n#[path = \"../../base/src/gen.rs\"]", 0),
        ("#[cfg_attr(windows, path = \"../../base/src/gen.rs\")]\n#[cfg(windows)]", 0),
        ("#[cfg(feature = \"x\")]\n#[path = \"../../base/src/gen.rs\"]", 125),
    ] {
        ws.write("base/src/lib.rs", "pub mod r#gen;\n\npub fn answer() -> u32 {\n    42\n}\n");
        ws.write("lone/Cargo.toml", "[package]\nname = \"lone\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n[features]\nx = []\n");
        ws.write("lone/src/lib.rs", &format!("{attributes}\npub mod taken;\n"));
        ws.lock();
        ws.commit(attributes);
        ws.write("base/src/gen.rs", "pub fn more() {}\n");
        let (found, err) = ws.affected(&["main"]);
        assert_eq!(found, Some(code), "{attributes}: {err}");
        ws.reset();
        // The build for that platform is broken without it.
        fs::remove_file(ws.dir.join("base/src/gen.rs")).unwrap();
        ws.write("base/src/lib.rs", "pub fn answer() -> u32 {\n    42\n}\n");
        let (found, err) = ws.affected(&["main"]);
        assert_eq!(found, Some(125), "{attributes}: {err}");
        ws.reset();
    }
}

/// Cargo watches the files that it would put in the package for a script that prints no `rerun-if-` line: none of a package
/// below it, nor what the manifest leaves out.
#[test]
fn affected_cant_tell_when_cargo_doesnt_watch_a_file_below_the_package_for_its_build_script() {
    let ws = Ws::new("root-unwatched");
    let root = |rest: &str| {
        format!(
            "[package]\nname = \"root\"\nversion = \"0.0.0\"\nedition = \"2024\"\n{rest}\n[workspace]\nmembers = [\"base\", \"app\", \"lone\"]\n"
        )
    };
    ws.write("src/lib.rs", "");
    ws.write("base/data.txt", "data\n");
    let script = "fn main() {\n    assert_eq!(std::fs::read(\"base/data.txt\").unwrap(), b\"data\\n\");\n}\n";
    ws.write("build.rs", script);
    for rest in ["", "exclude = [\"base\"]\n"] {
        ws.write("Cargo.toml", &root(rest));
        ws.lock();
        ws.commit(&format!("root {rest}"));
        // Cargo runs the script once.
        ws.write("base/README.md", "base\n");
        let (code, err) = ws.affected(&["main"]);
        assert_eq!(code, Some(0), "{rest}: {err}");
        ws.reset();
        ws.write("base/data.txt", "other\n");
        let (code, err) = ws.affected(&["main"]);
        assert_eq!(code, Some(125), "{rest}: {err}");
        assert!(last(&err).contains("base/data.txt changed and the build script of root names it without"), "{rest}: {err}");
        ws.reset();
    }
}

/// What a build script printed is gone, so nobody knows whether cargo ran it again for the file that it names.
#[cfg(unix)]
#[test]
fn affected_cant_tell_when_what_a_build_script_printed_cant_be_read() {
    use std::os::unix::fs::PermissionsExt;
    let ws = Ws::new("printed-gone");
    ws.write("base/data.txt", "data\n");
    let script = "fn main() {\n    println!(\"cargo::rerun-if-changed=../base/data.txt\");\n    \
                  assert!(std::fs::exists(\"../base/data.txt\").unwrap());\n}\n";
    ws.write("lone/build.rs", script);
    ws.commit("script");
    ws.write("base/data.txt", "other\n");
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(0), "{err}");
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned());
    let shim = ws.root.join("cargo");
    let gone = "\\( -name stdout -o -name output \\) -type f -delete";
    let text =
        format!("#!/bin/sh\n\"{cargo}\" \"$@\"\ns=$?\nif [ \"$1\" = clippy ]; then find '{}' {gone}; fi\nexit $s\n", ws.target.display());
    fs::write(&shim, text).unwrap();
    fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).unwrap();
    let (code, err) = ws.affected_with(".", &["main"], &[("CARGO", shim.to_str().unwrap())]);
    assert_eq!(code, Some(125), "{err}");
    assert!(last(&err).contains("base/data.txt changed and the build script of lone names it without"), "{err}");
}

/// A package at the root has its members below its own directory, so nothing in it goes up to their files.
#[test]
fn affected_runs_the_build_script_of_the_root_package_for_a_members_file() {
    let ws = Ws::new("root-script");
    let root = "[package]\nname = \"root\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n";
    ws.write("Cargo.toml", &format!("{root}[workspace]\nmembers = [\"base\", \"app\", \"lone\"]\n"));
    ws.write("src/lib.rs", "");
    ws.write("base/d/x.txt", "data\n");
    let check = "for file in std::fs::read_dir(dir).unwrap() {\n        assert_eq!(std::fs::read(file.unwrap().path()).unwrap(), b\"data\\n\");\n    }";
    let told = "println!(\"cargo::rerun-if-changed={}\", dir.display());\n    ";
    for (told, dir) in [
        (told, "std::path::PathBuf::from(\"base/d\")"),
        // Cargo runs it again for any file below the package.
        ("", "std::path::PathBuf::from(\"base\").join(\"d\")"),
        (told, "std::path::PathBuf::from(format!(\"{}/{}\", \"base\", \"d\"))"),
    ] {
        ws.write("build.rs", &format!("fn main() {{\n    let dir = {dir};\n    {told}{check}\n}}\n"));
        ws.lock();
        ws.commit(dir);
        for file in ["base/d/x.txt", "base/d/y.txt"] {
            ws.write(file, "other\n");
            let (code, err) = ws.affected(&["main"]);
            assert_eq!(code, Some(1), "{dir}: {err}");
            assert!(last(&err).contains("clippy base, ") && last(&err).contains("root"), "{dir}: {err}");
            ws.reset();
        }
    }

    // It names the directory, and cargo may have an old run of it.
    ws.write(
        "build.rs",
        &format!("fn main() {{\n    println!(\"cargo::rerun-if-changed=build.rs\");\n    let dir = \"base/d\";\n    {check}\n}}\n"),
    );
    ws.commit("not told");
    assert_eq!(ws.affected(&["HEAD~1"]).0, Some(0));
    ws.write("base/d/x.txt", "other\n");
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(125), "{err}");
    assert!(last(&err).contains("the build script of root names it without"), "{err}");
    ws.reset();

    // What it makes of the file only its tests see.
    ws.write("src/lib.rs", "#[test]\nfn same() {\n    assert_eq!(env!(\"DATA\"), \"data\");\n}\n");
    ws.write("build.rs", "fn main() {\n    let path = std::path::Path::new(\".\").join(format!(\"b{}e\", \"as\")).join(\"d\").join(\"x\").with_extension(\"txt\");\n    println!(\"cargo::rustc-env=DATA={}\", std::fs::read_to_string(path).unwrap().trim());\n}\n");
    ws.commit("made");
    ws.write("base/d/x.txt", "other\n");
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(1), "{err}");
    assert!(last(&err).contains("test base, root"), "{err}");
}

/// Its tests are nobody's to run, so what it reads is vouched for by no step.
#[test]
fn affected_wont_pass_a_file_that_a_path_crate_outside_the_workspace_reads_by_a_macros_path() {
    let ws = Ws::new("outside-reads");
    ws.with_vendor();
    ws.write("lone/data.txt", "data\n");
    ws.write("vendor/mid/src/lib.rs", "macro_rules! at {\n    ($n:ident) => {\n        concat!(\"../../../lone/\", stringify!($n), \".txt\")\n    };\n}\n\npub fn mid() -> u32 {\n    base::answer() + include_str!(at!(data)).len() as u32\n}\n");
    ws.commit("reads");
    ws.write("lone/data.txt", "other\n");
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(125), "{err}");
    assert!(last(&err).contains("nothing runs the tests of mid, which read lone/data.txt"), "{err}");
}

/// Who only may have read a changed file is tested when what rustc read, or what the build script printed, is gone.
#[cfg(unix)]
#[test]
fn affected_tests_who_cant_be_asked_what_it_read() {
    use std::os::unix::fs::PermissionsExt;
    let ws = Ws::new("cant-ask");
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned());
    let shim = ws.root.join("cargo");
    let text = format!(
        "#!/bin/sh\n\"{cargo}\" \"$@\"\ns=$?\nif [ \"$1\" = clippy ]; then find '{}' {{}} -delete; fi\nexit $s\n",
        ws.target.display()
    );
    ws.write("base/data.txt", "data\n");
    let include = "macro_rules! at {\n    () => {\n        \"lib.rs\"\n    };\n}\n\npub const T: &str = include_str!(at!());\n";
    let script = "fn main() {\n    let up = std::path::Path::new(\"..\").join(\"app\").canonicalize().unwrap();\n    println!(\"cargo::rerun-if-changed={}\", up.display());\n}\n";
    for (lib, build, gone, tested) in [
        ("", script, "\\( -name stdout -o -name output \\)", "base, lone; clippy app"),
        (include, "fn main() {}\n", "-name '*.d'", "app, base, lone"),
    ] {
        ws.write("lone/src/lib.rs", lib);
        ws.write("lone/build.rs", build);
        ws.commit(gone);
        ws.write("base/data.txt", "other\n");
        let (code, err) = ws.affected(&["main"]);
        assert_eq!(code, Some(0), "{err}");
        assert!(last(&err).contains("clippy and test base; clippy app, lone"), "{err}");
        fs::write(&shim, text.replace("{}", gone)).unwrap();
        fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).unwrap();
        let (code, err) = ws.affected_with(".", &["main"], &[("CARGO", shim.to_str().unwrap())]);
        assert_eq!(code, Some(0), "{err}");
        assert!(last(&err).contains(&format!("clippy and test {tested}")), "{gone}: {err}");
        ws.reset();
    }
}

/// Git lists the untracked files while cargo resolves, which can make `Cargo.lock`.
#[test]
fn affected_counts_a_lock_file_that_cargo_makes_while_it_looks() {
    let ws = Ws::new("lock-made");
    fs::remove_file(ws.dir.join("Cargo.lock")).unwrap();
    ws.commit("no lock");
    let (code, err) = ws.affected(&["main"]);
    assert!(!last(&err).contains("nothing changed"), "{err}");
    assert_eq!(code, Some(125), "{err}");
    assert!(ws.dir.join("Cargo.lock").is_file());
}

/// A `..` past a symlink goes up from where that leads, and a build script can put its path together.
#[cfg(unix)]
#[test]
fn affected_follows_a_path_up_from_a_symlinked_directory_and_from_a_build_script() {
    use std::os::unix::fs::symlink;
    let ws = Ws::new("changed-up");
    ws.write("base/data.txt", "data\n");
    ws.write("base/src/d/mod.rs", "pub const T: &str = include_str!(\"../../data.txt\");\n");
    symlink("../../base/src/d", ws.dir.join("lone/src/d")).unwrap();
    let test = |path: &str| format!("#[test]\nfn same() {{\n    assert_eq!({path}, \"data\\n\");\n}}\n");
    let fails = |step: &str| {
        ws.write("base/data.txt", "other\n");
        let (code, err) = ws.affected(&["main"]);
        assert_eq!(code, Some(1), "{err}");
        assert!(last(&err).contains(step), "{err}");
        ws.reset();
    };
    ws.write("lone/src/lib.rs", &format!("mod d;\n\npub const D: &str = d::T;\n\n{}", test("D")));
    ws.commit("link");
    fails("test base, lone");
    ws.write("lone/src/lib.rs", &test("include_str!(\"d/../../data.txt\")"));
    ws.commit("past it");
    fails("test base, lone");

    ws.write("lone/src/lib.rs", "");
    for path in [
        "std::path::Path::new(env!(\"CARGO_MANIFEST_DIR\")).parent().unwrap().join(\"base\").join(\"data\").with_extension(\"txt\")",
        "std::path::PathBuf::from(format!(\"../base/{}.txt\", \"data\"))",
        "std::path::Path::new(\"..\").join(\"base\").join(\"data\").with_extension(\"txt\")",
    ] {
        let script = format!(
            "fn main() {{\n    let path = {path};\n    println!(\"cargo::rerun-if-changed={{}}\", path.display());\n    \
             assert_eq!(std::fs::read(path).unwrap(), b\"data\\n\");\n}}\n"
        );
        ws.write("lone/build.rs", &script);
        ws.commit(path);
        fails("clippy base, lone, app");
    }
    // It is linted for a change that it may read, and its tests run only if it said to watch the file.
    ws.write("base/README.md", "base\n");
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(0), "{err}");
    assert!(last(&err).contains("clippy and test base; clippy app, lone"), "{err}");
}

/// Symlinks that lead to each other, or to a directory above themselves, as fixtures of a file system have them.
#[cfg(unix)]
#[test]
fn affected_reads_many_symlinks_once_and_selects_nobody_for_one_that_leads_around() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let ws = Ws::new("links-around");
    ws.write("base/data.txt", "data\n");
    for i in 0..60 {
        ws.write(&format!("lone/cases/{i}/a.txt"), "");
        symlink("/", ws.dir.join(format!("lone/cases/{i}/cwd"))).unwrap();
        symlink("../../..", ws.dir.join(format!("lone/cases/{i}/top"))).unwrap();
    }
    ws.commit("links");
    ws.write("base/data.txt", "other\n");
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(0), "{err}");
    assert!(last(&err).contains("clippy and test base; clippy app; tests not run: app ("), "{err}");
    ws.reset();

    // One of them is on the way to a file.
    ws.write("lone/src/lib.rs", "#[test]\nfn same() {\n    assert_eq!(include_str!(\"../cases/7/top/base/data.txt\"), \"data\\n\");\n}\n");
    ws.commit("through one");
    ws.write("base/data.txt", "other\n");
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(1), "{err}");
    assert!(last(&err).contains("test base, lone"), "{err}");
    ws.reset();

    // Nobody can say what a file that can't be read names.
    ws.write("lone/src/other.rs", "");
    ws.commit("other");
    let mode = |mode| fs::set_permissions(ws.dir.join("lone/src/other.rs"), fs::Permissions::from_mode(mode)).unwrap();
    ws.write("base/data.txt", "other\n");
    mode(0o000);
    let readable = fs::read(ws.dir.join("lone/src/other.rs")).is_ok();
    let (code, err) = ws.affected(&["main"]);
    mode(0o644);
    // Root reads everything.
    if !readable {
        assert_eq!(code, Some(125), "{err}");
        assert!(last(&err).contains("can't read"), "{err}");
    }
    ws.reset();

    // A license that each crate has a link to is no reason to test them all, but one that reads it is.
    ws.write("base/LICENSE.md", "free\n");
    symlink("../base/LICENSE.md", ws.dir.join("lone/LICENSE.md")).unwrap();
    symlink("../base/LICENSE.md", ws.dir.join("app/LICENSE.md")).unwrap();
    ws.write("lone/src/lib.rs", "#[test]\nfn same() {\n    assert_eq!(include_str!(\"../LICENSE.md\"), \"free\\n\");\n}\n");
    ws.commit("license");
    ws.write("base/LICENSE.md", "other\n");
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(1), "{err}");
    assert!(last(&err).contains("test base, lone ("), "{err}");
    ws.reset();

    // Any other file counts, as a test may list the directory, also one that only has such a name.
    symlink("../base/data.txt", ws.dir.join("lone/licenses.json")).unwrap();
    ws.commit("data");
    ws.write("base/data.txt", "other\n");
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(0), "{err}");
    assert!(last(&err).contains("clippy and test base, lone; clippy app; tests not run: app ("), "{err}");
    ws.reset();

    // Two in each directory, both to the next: twice as many paths each time.
    for i in 0..16 {
        ws.write(&format!("base/d{i}/a.txt"), "a\n");
        for link in ["x", "y"].iter().filter(|_| i > 0) {
            symlink(format!("../d{i}"), ws.dir.join(format!("base/d{}/{link}", i - 1))).unwrap();
        }
    }
    ws.commit("doubled");
    ws.write("base/d15/a.txt", "b\n");
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(125), "{err}");
    assert!(last(&err).contains("too many symlinks lead to"), "{err}");
}

/// Named, and not read in this build: no pass.
#[test]
fn affected_cant_tell_when_a_crate_names_a_changed_file_and_didnt_read_it() {
    let ws = Ws::new("changed-unread");
    ws.write("lone/Cargo.toml", "[package]\nname = \"lone\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n[features]\nx = []\n");
    ws.write("base/data.txt", "data\n");
    ws.write("lone/src/lib.rs", "#[cfg(feature = \"x\")]\npub const T: &str = include_str!(\"../../base/data.txt\");\n");
    ws.lock();
    ws.commit("gated");
    ws.write("base/data.txt", "other\n");
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(125), "{err}");
    assert!(last(&err).contains("base/data.txt changed and lone names it, but didn't compile it (try --all-features)"), "{err}");
    let (code, err) = ws.affected(&["main", "--all-features"]);
    assert_eq!(code, Some(0), "{err}");

    // The build script doesn't tell cargo to run it again, so its last answer may be old.
    ws.reset();
    ws.write("lone/src/lib.rs", "");
    ws.write("lone/build.rs", "fn main() {\n    assert_eq!(std::fs::read(\"../base/data.txt\").unwrap(), b\"data\\n\");\n}\n");
    ws.commit("script");
    let (code, err) = ws.affected(&["HEAD~1"]);
    assert_eq!(code, Some(0), "{err}");
    ws.write("base/data.txt", "other\n");
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(125), "{err}");
    assert!(last(&err).contains("the build script of lone names it without `cargo::rerun-if-changed`"), "{err}");
    let told = "fn main() {\n    println!(\"cargo::rerun-if-changed=../base/data.txt\");\n    \
                assert_eq!(std::fs::read(\"../base/data.txt\").unwrap(), b\"data\\n\");\n}\n";
    ws.reset();
    ws.write("lone/build.rs", told);
    ws.commit("told");
    let (code, err) = ws.affected(&["HEAD~1"]);
    assert_eq!(code, Some(0), "{err}");
    ws.write("base/data.txt", "other\n");
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(1), "{err}");
}

/// The cases that were left of a deleted file.
#[test]
fn affected_wont_pass_a_deleted_file_that_a_build_scripts_module_or_an_odd_include_names() {
    let ws = Ws::new("deleted-odd");
    ws.write("base/data.txt", "data\n");
    ws.write("lone/build.rs", "mod help;\n\nfn main() {\n    help::run();\n}\n");
    ws.write("lone/help.rs", "pub fn run() {\n    std::fs::read(\"../base/data.txt\").unwrap();\n}\n");
    ws.commit("module");
    breaks(&ws, "base/data.txt", 1);

    fs::remove_file(ws.dir.join("lone/build.rs")).unwrap();
    fs::remove_file(ws.dir.join("lone/help.rs")).unwrap();
    for (name, lib) in [
        ("an escape", "pub const T: &str = include_str!(\"../../base/dat\\x61.txt\");\n"),
        (
            "another macro's path",
            "macro_rules! at {\n    () => {\n        \"../../base/data.txt\"\n    };\n}\n\npub const T: &str = include_str!(at!());\n",
        ),
        (
            "its own concat",
            "macro_rules! concat {\n    ($a:literal, $b:literal) => {\n        $a\n    };\n}\n\n\
             pub const T: &str = include_str!(concat!(\"../../base/data.txt\", \"x\"));\n",
        ),
        (
            "a name that ends in macro_rules",
            "macro_rules! my_macro_rules {\n    ($m:ident $p:literal) => {\n        $m!($p)\n    };\n}\n\npub const T: &str = my_macro_rules!(include_str \"../../base/data.txt\");\n",
        ),
    ] {
        ws.write("lone/src/lib.rs", lib);
        ws.commit(name);
        breaks(&ws, "base/data.txt", 1);
    }
    // An included file that isn't `.rs`.
    ws.write("lone/src/lib.rs", "include!(\"part.inc\");\n");
    ws.write("lone/src/part.inc", "pub const T: &str = include_str!(\"../../base/data.txt\");\n");
    ws.commit("part");
    breaks(&ws, "base/data.txt", 1);
}

/// A way to name a file, the file, and what is in `lone` and `app` for it.
type Gated<'a> = (&'a str, &'a str, &'a [(&'a str, &'a str)]);

/// The manifest of `lone` with the feature `x`, and with `rest` in its `[package]`.
fn with_x(rest: &str) -> String {
    format!("[package]\nname = \"lone\"\nversion = \"0.0.0\"\nedition = \"2024\"\n{rest}\n[features]\nx = []\n")
}

/// These items, each behind the feature `x`.
fn behind_x(items: &[&str]) -> String {
    items.iter().flat_map(|item| ["#[cfg(feature = \"x\")]\n", *item, "\n"]).collect()
}

/// Each case names the file only behind the feature `x`: `cargo clippy` passes without it, and the build with `x` is broken.
fn cant_tell_each(name: &str, cases: &[Gated<'_>]) {
    let ws = Ws::new(name);
    let mut wrong = Vec::new();
    for (what, gone, files) in cases {
        ws.git(&["rm", "-r", "--quiet", "lone", "app/src"]);
        let all = [("lone/Cargo.toml", &*with_x("")), ("lone/src/lib.rs", ""), ("app/src/lib.rs", ""), (*gone, "")];
        for (path, text) in all.iter().chain(*files) {
            ws.write(path, text);
        }
        ws.lock();
        ws.commit(what);
        fs::remove_file(ws.dir.join(gone)).unwrap();
        let (code, err) = ws.affected(&["main"]);
        if code != Some(125) || !last(&err).contains(&format!("{gone} is gone")) {
            wrong.push(format!("{what}: {code:?} {}", last(&err)));
        }
        ws.reset();
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn affected_cant_tell_when_a_deleted_file_is_named_by_what_another_file_or_macro_says() {
    let macros = |body: &str| format!("#[allow(unused_macros)]\nmacro_rules! {body}\n");
    let at = [macros("at { () => { \"../../base/data.txt\" }; }"), behind_x(&["pub const T: &str = include_str!(at!());"])].concat();
    let concat = [
        macros("concat { ($a:literal, $b:literal) => { $a }; }"),
        behind_x(&["pub const T: &str = include_str!(concat!(\"../../base/data.txt\", \"x\"));"]),
    ]
    .concat();
    let handed = behind_x(&["mod m;", "pub const T: &str = m::m!(include_str);"]);
    let body = |path: &str| format!("macro_rules! m {{\n    ($i:ident) => {{\n        $i!(\"{path}\")\n    }};\n}}\npub(crate) use m;\n");
    let alias = behind_x(&["use std::include_str as inc;", "#[path = \"../../app/src/shared.rs\"]\npub mod shared;"]);
    let (own, other) = ("lone/data.txt", "base/data.txt");
    cant_tell_each(
        "deleted-gated-name",
        &[
            ("a path that another macro gives", other, &[("lone/src/lib.rs", &at)]),
            ("a `concat!` of its own", other, &[("lone/src/lib.rs", &concat)]),
            ("a macro's own path", other, &[("lone/src/lib.rs", &handed), ("lone/src/m.rs", &body("../../base/data.txt"))]),
            ("a macro's own path, in the crate", own, &[("lone/src/lib.rs", &handed), ("lone/src/m.rs", &body("../data.txt"))]),
            (
                "a private name in a file of another crate",
                other,
                &[("lone/src/lib.rs", &alias), ("app/src/shared.rs", "pub const T: &str = super::inc!(\"../../base/data.txt\");\n")],
            ),
            (
                "a private name in a module of one",
                own,
                &[
                    ("lone/src/lib.rs", &alias),
                    ("app/src/shared.rs", "mod deep;\n"),
                    ("app/src/deep.rs", "pub const T: &str = crate::inc!(\"../../lone/data.txt\");\n"),
                ],
            ),
            (
                "a private name of either crate that has the file",
                other,
                &[
                    ("lone/src/lib.rs", &alias),
                    ("app/src/lib.rs", "#[allow(unused_imports)]\nuse std::include_bytes as raw;\n\n#[cfg(any())]\nmod shared;\n"),
                    ("app/src/shared.rs", "pub const T: &[u8] = super::raw!(\"../../base/data.txt\");\n"),
                ],
            ),
            (
                "a `mod` in a file that isn't `.rs`",
                "lone/src/gone.rs",
                &[("lone/src/lib.rs", "include!(\"part.inc\");\n"), ("lone/src/part.inc", &behind_x(&["mod gone;"]))],
            ),
        ],
    );
}

#[test]
fn affected_cant_tell_when_a_deleted_file_is_named_by_a_build_script_or_a_target_in_a_rarer_way() {
    let script =
        |read: &str| format!("fn main() {{\n    if std::env::var_os(\"CARGO_FEATURE_X\").is_some() {{\n        {read}\n    }}\n}}\n");
    let (own, other) = ("lone/data.txt", "base/data.txt");
    let help = "mod help;\n\nfn main() {\n    help::main();\n}\n";
    let read = script("std::fs::read(\"data.txt\").unwrap();");
    let stem =
        |dir: &str| script(&format!("std::fs::read(std::path::Path::new(\"{dir}\").join(\"data\").with_extension(\"txt\")).unwrap();"));
    let format = "let n = \"da\";\n        std::fs::read(format!(\"{n}ta.txt\")).unwrap();";
    let write = "pub fn main() {\n    let [dir, out] = [\"CARGO_MANIFEST_DIR\", \"OUT_DIR\"].map(|v| std::env::var(v).unwrap());\n    \
                 std::fs::write(format!(\"{out}/m.rs\"), format!(\"#[path = {:?}] mod g;\", format!(\"{dir}/src/{}.rs\", \"gone\"))).unwrap();\n}\n";
    let bin = with_x("\n[[bin]]\nname = \"tool\"\npath = \"tool/\\u0074.rs\"\nrequired-features = [\"x\"]\n");
    let [long, escaped] = ["\"\"\"gen.rs\"\"\"", "\"\\u0067en.rs\""].map(|path| with_x(&format!("build = {path}\n")));
    let module = read.replace("fn main", "pub fn main");
    cant_tell_each(
        "deleted-gated-script",
        &[
            ("a build script's module", own, &[("lone/build.rs", help), ("lone/help.rs", &module)]),
            (
                "code from a build script's module",
                "lone/src/gone.rs",
                &[
                    ("lone/build.rs", help),
                    ("lone/help.rs", write),
                    ("lone/src/lib.rs", &behind_x(&["mod m {\n    include!(concat!(env!(\"OUT_DIR\"), \"/m.rs\"));\n}"])),
                ],
            ),
            ("a stem and an extension", own, &[("lone/build.rs", &stem("."))]),
            ("a stem and an extension, from above", other, &[("lone/build.rs", &stem("../base"))]),
            (
                "a stem and an extension, from above in parts",
                other,
                &[("lone/build.rs", &stem("..").replace("(\"data\")", "(\"base\").join(\"data\")"))],
            ),
            ("a format", own, &[("lone/build.rs", &script(format))]),
            (
                "a format with a name from a module",
                own,
                &[
                    ("lone/build.rs", &format!("mod help;\n\n{}", script("std::fs::read(format!(\"{}.txt\", help::NAME)).unwrap();"))),
                    ("lone/help.rs", "pub const NAME: &str = \"data\";\n"),
                ],
            ),
            (
                "a character",
                "lone/k.txt",
                &[("lone/build.rs", &script("for n in ['j', 'k'] { std::fs::read(format!(\"{n}.txt\")).unwrap(); }"))],
            ),
            (
                "another extension",
                own,
                &[("lone/build.rs", &script("std::fs::read(\"data.proto\".replace(\".proto\", \".txt\")).unwrap();"))],
            ),
            ("a `concat!`", own, &[("lone/build.rs", &script("std::fs::read(concat!(\"da\", \"ta\", \".txt\")).unwrap();"))]),
            ("a slice of pieces", own, &[("lone/build.rs", &script("std::fs::read([\"da\", \"ta.txt\"].concat()).unwrap();"))]),
            (
                "pieces, from above",
                other,
                &[("lone/build.rs", &script("std::fs::read([\"../base/da\", \"ta\", \".txt\"].concat()).unwrap();"))],
            ),
            (
                "a Rust file with a format",
                "lone/src/gone.rs",
                &[("lone/build.rs", &script("for n in [\"lib\", \"gone\"] { std::fs::read(format!(\"src/{n}.rs\")).unwrap(); }"))],
            ),
            (
                "a copy in `OUT_DIR` from a listed directory",
                "lone/pages/a.txt",
                &[
                    ("lone/pages/b.txt", ""),
                    (
                        "lone/build.rs",
                        "fn main() {\n    let out = std::path::PathBuf::from(std::env::var(\"OUT_DIR\").unwrap());\n    \
                         for file in std::fs::read_dir(\"pages\").unwrap().map(Result::unwrap) {\n        \
                         std::fs::copy(file.path(), out.join(file.file_name())).unwrap();\n    }\n}\n",
                    ),
                    ("lone/src/lib.rs", &behind_x(&["pub const T: &str = include_str!(concat!(env!(\"OUT_DIR\"), \"/a.txt\"));"])),
                ],
            ),
            (
                "an inline package",
                own,
                &[
                    (
                        "lone/Cargo.toml",
                        "package = { name = \"lone\", version = \"0.0.0\", edition = \"2024\", build = \"gen.rs\" }\n\n[features]\nx = []\n",
                    ),
                    ("lone/gen.rs", &read),
                ],
            ),
            ("a long string", own, &[("lone/Cargo.toml", &long), ("lone/gen.rs", &read)]),
            ("an escape", own, &[("lone/Cargo.toml", &escaped), ("lone/gen.rs", &read)]),
            ("a target with an escape", "lone/tool/t.rs", &[("lone/Cargo.toml", &bin), ("lone/tool/t.rs", "fn main() {}\n")]),
        ],
    );
}

#[test]
fn affected_cant_tell_when_a_deleted_file_is_named_after_a_variable_in_a_build_script() {
    let script = |dir: &str, text: &str| {
        let read = format!("let dir = {dir};\n        std::fs::read(format!(\"{text}\")).unwrap();");
        format!("fn main() {{\n    if std::env::var_os(\"CARGO_FEATURE_X\").is_some() {{\n        {read}\n    }}\n}}\n")
    };
    let package = "env!(\"CARGO_MANIFEST_DIR\")";
    cant_tell_each(
        "deleted-after-variable",
        &[
            ("a directory", "lone/data.txt", &[("lone/build.rs", &script(package, "{dir}/data.txt"))]),
            ("a directory, for a Rust file", "lone/src/gone.rs", &[("lone/build.rs", &script(package, "{dir}/src/gone.rs"))]),
            ("a part of a directory's name", "lone/v1-x/data.txt", &[("lone/build.rs", &script("1", "v{dir}-x/data.txt"))]),
            ("a directory and its separator", "lone/data.txt", &[("lone/build.rs", &script("\"./\"", "{dir}data.txt"))]),
        ],
    );
}

/// Cargo says nothing of a package that it didn't load, so its script is found by its manifest.
#[test]
fn affected_cant_tell_when_the_build_script_of_a_package_cargo_didnt_load_names_a_deleted_file() {
    let ws = Ws::new("deleted-unloaded-script");
    ws.write("base/data.txt", "data\n");
    ws.write("base/fuzz/Cargo.toml", "[package]\nname = \"fuzz\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n[workspace]\n");
    ws.write("base/fuzz/src/lib.rs", "pub const T: &str = include_str!(\"x.txt\");\n");
    ws.write("base/fuzz/src/x.txt", "");
    ws.write("base/fuzz/build.rs", "mod help;\n\nfn main() {\n    help::run();\n}\n");
    ws.write("base/fuzz/help.rs", "pub fn run() {\n    std::fs::read(\"../data.txt\").unwrap();\n}\n");
    ws.commit("fuzz");
    fs::remove_file(ws.dir.join("base/data.txt")).unwrap();
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(125), "{err}");
    assert!(last(&err).contains("base/data.txt is gone"), "{err}");
}

/// Cargo doesn't know that the script reads the file, so it may not have run it again.
#[test]
fn affected_cant_tell_when_a_build_script_puts_the_name_of_a_changed_file_together_and_doesnt_watch_it() {
    let ws = Ws::new("changed-pieces");
    ws.write("base/data.txt", "data\n");
    ws.write("base/notes.txt", "notes\n");
    let check = "assert_eq!(std::fs::read(&path).unwrap(), b\"data\\n\");";
    for path in [
        "std::path::Path::new(\"../base/data\").with_extension(\"txt\")",
        "format!(\"../base/{}.txt\", \"data\")",
        "format!(\"../base/{}at{}.txt\", 'd', 'a')",
        "\"../base/data.proto\".replace(\".proto\", \".txt\")",
    ] {
        ws.write(
            "lone/build.rs",
            &format!("fn main() {{\n    println!(\"cargo::rerun-if-changed=build.rs\");\n    let path = {path};\n    {check}\n}}\n"),
        );
        ws.commit(path);
        // Another file, and one of `lone`, for which cargo runs the script.
        ws.write("base/notes.txt", "other\n");
        ws.write("lone/README.md", "lone\n");
        let (code, err) = ws.affected(&["main"]);
        assert_eq!(code, Some(0), "{path}: {err}");
        ws.reset();
        ws.write("base/data.txt", "other\n");
        let (code, err) = ws.affected(&["main"]);
        assert_eq!(code, Some(125), "{path}: {err}");
        assert!(last(&err).contains("base/data.txt changed and the build script of lone names it without"), "{path}: {err}");
        ws.reset();
    }
    // The name in a module of the script.
    ws.write("lone/names.rs", "pub const NAME: &str = \"data\";\n");
    ws.write(
        "lone/build.rs",
        &format!(
            "mod names;\n\nfn main() {{\n    println!(\"cargo::rerun-if-changed=build.rs\");\n    \
             let path = format!(\"../base/{{}}.txt\", names::NAME);\n    {check}\n}}\n"
        ),
    );
    ws.commit("module");
    // Cargo runs the script once.
    ws.write("lone/README.md", "lone\n");
    assert_eq!(ws.affected(&["main"]).0, Some(0));
    ws.reset();
    ws.write("base/data.txt", "other\n");
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(125), "{err}");
    ws.reset();
    // In a crate below the script's own package, with no `..`.
    ws.write("base/sub/Cargo.toml", "[package]\nname = \"sub\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n[workspace]\n");
    ws.write("base/sub/src/lib.rs", "");
    ws.write("base/sub/deep.txt", "data\n");
    ws.write(
        "base/build.rs",
        &format!(
            "fn main() {{\n    println!(\"cargo::rerun-if-changed=build.rs\");\n    \
             let path = format!(\"sub/{{}}.txt\", \"deep\");\n    {check}\n}}\n"
        ),
    );
    ws.commit("below");
    ws.write("base/README.md", "base\n");
    assert_eq!(ws.affected(&["main"]).0, Some(0));
    ws.reset();
    ws.write("base/sub/deep.txt", "other\n");
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(125), "{err}");
}

/// What is like the cases above and can't lead to the file that is gone.
#[test]
fn affected_passes_a_deleted_file_that_only_a_path_elsewhere_ends_like() {
    let ws = Ws::new("deleted-alike");
    ws.write("lone/data.txt", "data\n");
    ws.write("lone/src/old.rs", "");
    ws.write(
        "lone/build.rs",
        "fn main() {\n    let out = std::env::var(\"OUT_DIR\").unwrap();\n    let _ = std::fs::read(\"other.csv\");\n    \
         for n in [\"a\", \"b\"] {\n        std::fs::write(format!(\"{out}/{n}.rs\"), \"\").unwrap();\n    }\n    \
         std::fs::write(format!(\"{out}/kept.csv\"), \"\").unwrap();\n}\n",
    );
    ws.write(
        "lone/src/lib.rs",
        "pub const T: &str = include_str!(concat!(env!(\"OUT_DIR\"), \"/kept.csv\"));\npub const N: &str = \"data.txt\";\n",
    );
    ws.write("lone/kept.csv", "");
    ws.commit("alike");
    for gone in ["lone/data.txt", "lone/src/old.rs"] {
        fs::remove_file(ws.dir.join(gone)).unwrap();
        let (code, err) = ws.affected(&["main"]);
        assert_eq!(code, Some(0), "{gone}: {err}");
        ws.reset();
    }
}

#[test]
fn affected_wont_pass_a_deleted_file_that_a_manifest_names() {
    let ws = Ws::new("deleted-manifest-path");
    ws.write("base/src/tool.rs", "fn main() {}\n");
    ws.write(
        "lone/Cargo.toml",
        "[package]\nname = \"lone\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n[[bin]]\nname = \"tool\"\npath = \"../base/src/tool.rs\"\n",
    );
    ws.lock();
    ws.commit("bin");
    breaks(&ws, "base/src/tool.rs", 1);

    ws.write("base/src/shared.rs", "pub fn shared() {}\n");
    ws.write(
        "lone/Cargo.toml",
        "[package]\nname = \"lone\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n[lib]\npath = \"../base/src/shared.rs\"\n",
    );
    ws.lock();
    ws.commit("lib");
    breaks(&ws, "base/src/shared.rs", 1);
}

#[test]
fn affected_wont_pass_a_deleted_file_that_an_ignored_directory_of_another_crate_names() {
    let ws = Ws::new("deleted-ignored-dir");
    ws.write("base/src/shared.rs", "pub fn shared() {}\n");
    ws.write("lone/.gitignore", "src/generated/\n");
    ws.write("lone/src/lib.rs", "mod generated;\n");
    ws.write("lone/src/generated/mod.rs", "#[path = \"../../../base/src/shared.rs\"]\nmod shared;\n");
    ws.commit("ignored");
    breaks(&ws, "base/src/shared.rs", 1);
}

#[test]
fn affected_wont_pass_a_deleted_file_named_in_another_case_where_the_disk_ignores_case() {
    let ws = Ws::new("deleted-case");
    ws.write("base/src/shared.rs", "pub fn shared() {}\n");
    if !ws.dir.join("BASE/src/shared.rs").exists() {
        return;
    }
    ws.write("lone/src/lib.rs", "#[path = \"../../base/src/Shared.rs\"]\nmod shared;\n");
    ws.commit("case");
    breaks(&ws, "base/src/shared.rs", 1);

    ws.write("lone/src/lib.rs", "pub const T: &str = include_str!(\"../../base/src/SHARED.rs\");\n");
    ws.commit("include");
    breaks(&ws, "base/src/shared.rs", 1);
}

#[test]
fn affected_wont_pass_a_deleted_file_that_another_crates_build_script_reads() {
    let ws = Ws::new("deleted-build-read");
    ws.write("base/data.txt", "data\n");
    ws.write("lone/build.rs", "fn main() {\n    std::fs::read(\"../base/data.txt\").unwrap();\n}\n");
    ws.commit("build");
    breaks(&ws, "base/data.txt", 1);

    // Named in parts.
    ws.write(
        "lone/build.rs",
        "use std::path::Path;\n\nfn main() {\n    std::fs::read(Path::new(\"..\").join(\"base\").join(\"data.txt\")).unwrap();\n}\n",
    );
    ws.commit("joined");
    breaks(&ws, "base/data.txt", 1);

    // A `build` key in another table names no build script.
    let manifest = |build: &str| {
        format!("[package]\nname = \"lone\"\nversion = \"0.0.0\"\nedition = \"2024\"\n{build}\n[package.metadata.x]\nbuild = \"x.rs\"\n")
    };
    ws.write("lone/Cargo.toml", &manifest(""));
    ws.commit("metadata");
    breaks(&ws, "base/data.txt", 1);

    // One that `[package]` names.
    ws.write("lone/Cargo.toml", &manifest("build = \"gen.rs\"\n"));
    fs::rename(ws.dir.join("lone/build.rs"), ws.dir.join("lone/gen.rs")).unwrap();
    ws.commit("gen");
    breaks(&ws, "base/data.txt", 1);

    // With comments after the header and the value.
    let commented = manifest("build = 'gen.rs' # the script\n").replacen("[package]", "[ package ] # the crate", 1);
    ws.write("lone/Cargo.toml", &commented);
    ws.commit("comments");
    breaks(&ws, "base/data.txt", 1);

    // With its key quoted, and without a header.
    ws.write("lone/Cargo.toml", &manifest("\"build\" = \"gen.rs\"\n"));
    ws.commit("quoted");
    breaks(&ws, "base/data.txt", 1);
    let dotted = "package.name = \"lone\"\npackage.version = \"0.0.0\"\npackage.edition = \"2024\"\npackage.build = \"gen.rs\"\n";
    ws.write("lone/Cargo.toml", dotted);
    ws.commit("dotted");
    breaks(&ws, "base/data.txt", 1);
}

/// A Rust file named with bytes that aren't UTF-8, tracked and ignored, in a repository where another file is gone: git
/// prints its path, and that is no "can't tell". Only a file system that takes such a name (not macOS) can hold it.
#[cfg(unix)]
#[test]
fn affected_reads_a_path_that_isnt_utf8_when_a_file_is_gone() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    let ws = Ws::new("odd-gone");
    ws.write("base/src/old.rs", "");
    ws.write("lone/.gitignore", "src/ignored*\n");
    let odd = |name: &[u8]| ws.dir.join("lone/src").join(OsStr::from_bytes(name));
    let text = "// include_str!(\"x\") old.rs\n";
    if fs::write(odd(b"odd\xff.rs"), text).is_err() {
        return;
    }
    fs::write(odd(b"ignored\xff.rs"), text).unwrap();
    ws.commit("odd");

    fs::remove_file(ws.dir.join("base/src/old.rs")).unwrap();
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(0), "{err}");
    assert!(!err.contains("isn't UTF-8"), "{err}");
}

#[test]
fn affected_narrows_the_root_manifest_to_the_crates_that_use_a_changed_dependency() {
    let ws = Ws::new("workspace-deps");
    let root = |deps: &str, rest: &str| {
        format!("[workspace]\nmembers = [\"base\", \"app\", \"lone\"]\nresolver = \"3\"\n\n[workspace.dependencies]\n{deps}\n{rest}")
    };
    ws.dep("1.0.0");
    ws.write("Cargo.toml", &root("# One for all.\nlib = { package = \"dep\", path = \"../dep\" }\n", ""));
    ws.write(
        "lone/Cargo.toml",
        "[package]\nname = \"lone\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n[dev-dependencies]\nlib.workspace = true\n",
    );
    ws.write("lone/src/lib.rs", "#[test]\nfn plain() {\n    assert!(!lib::more());\n}\n");
    ws.lock();
    ws.commit("dep");

    // The root manifest is the only change; `Cargo.lock` doesn't show features.
    ws.write("Cargo.toml", &root("lib = { package = \"dep\", path = \"../dep\", default-features = false }\n", ""));
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(0), "{err}");
    assert!(last(&err).starts_with("one-unit: passed: affected main: clippy and test lone ("), "{err}");

    ws.write("Cargo.toml", &root("lib = { package = \"dep\", path = \"../dep\", features = [\"more\"] }\n", ""));
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(1), "{err}");
    assert!(last(&err).starts_with("one-unit: FAILED: affected main: test lone ("), "{err}");

    // Another section as well.
    ws.write("Cargo.toml", &root("lib = { package = \"dep\", path = \"../dep\" }\n", "[profile.dev]\ndebug = 1\n"));
    ws.write("lone/src/lib.rs", "// x\n");
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(125), "{err}");
    assert!(last(&err).contains("can't tell, Cargo.toml changed and no step covers it"), "{err}");

    // Without a lockfile to compare, what else the change moved doesn't show.
    ws.reset();
    let more = root("lib = { package = \"dep\", path = \"../dep\", default-features = false }\n", "");
    ws.git(&["switch", "--quiet", "--create", "ignored"]);
    ws.git(&["rm", "--quiet", "--cached", "Cargo.lock"]);
    ws.write(".gitignore", "Cargo.lock\n");
    ws.commit("no lock file");
    ws.write("Cargo.toml", &more);
    let (code, err) = ws.affected(&["HEAD"]);
    assert_eq!(code, Some(125), "{err}");
    assert!(last(&err).contains("can't tell, no changed file belongs to a crate (workspace-wide: Cargo.toml)"), "{err}");
    ws.reset();
    ws.git(&["switch", "--quiet", "main"]);

    // A comment affects nothing, and is nothing to vouch for.
    ws.reset();
    ws.write("Cargo.toml", &root("# One for us all.\nlib = { package = \"dep\", path = \"../dep\" }\n", ""));
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(125), "{err}");
    assert!(last(&err).contains("no changed file belongs to a crate"), "{err}");
}

/// Clippy lists the root manifest among the files that each crate reads, which says nothing of who does.
#[test]
fn a_changed_root_manifest_does_not_test_every_crate_that_clippy_builds() {
    let ws = Ws::new("root-manifest-read");
    let root = fs::read_to_string(ws.dir.join("Cargo.toml")).unwrap();
    ws.write("Cargo.toml", &format!("{root}# note\n"));
    let app = fs::read_to_string(ws.dir.join("app/src/lib.rs")).unwrap();
    ws.write("app/src/lib.rs", &format!("{app}// x\n"));
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(0), "{err}");
    assert!(last(&err).starts_with("one-unit: passed: affected main: clippy and test app ("), "{err}");
}

impl Ws {
    /// `base` and `lone` use `dep`, a path crate that is no member, and only `base` asks for its feature `more`. `third` uses
    /// none of them. What `affected` changes in its files fails the test.
    fn with_shared(name: &str) -> Self {
        let ws = Self { untouched: true, ..Self::new(name) };
        ws.write(
            "Cargo.toml",
            "[workspace]\nmembers = [\"base\", \"app\", \"lone\", \"third\"]\nexclude = [\"vendor\"]\nresolver = \"3\"\n",
        );
        for name in ["dep", "extra"] {
            ws.write(&format!("vendor/{name}/Cargo.toml"), &package(name, "[features]\nmore = []\nloud = []\n"));
            ws.write(
                &format!("vendor/{name}/src/lib.rs"),
                "#[cfg(feature = \"more\")]\npub fn more() {}\npub fn loud() -> bool {\n    cfg!(feature = \"loud\")\n}\n",
            );
        }
        ws.write("base/Cargo.toml", &uses("base", "dep", "\"more\""));
        ws.write("lone/Cargo.toml", &uses("lone", "dep", ""));
        ws.write("lone/src/lib.rs", "#[test]\nfn quiet() {\n    assert!(!dep::loud());\n}\n");
        ws.write("third/Cargo.toml", &package("third", ""));
        ws.write("third/src/lib.rs", "");
        ws.lock();
        ws.commit("shared");
        ws
    }

    /// Whether `cargo check` passes on the whole workspace: what `affected` answers for.
    fn check_all(&self) -> bool {
        self.check_with(&[])
    }

    /// The same with the tests, so with what only they ask for.
    fn check_all_targets(&self) -> bool {
        self.check_with(&["--all-targets"])
    }

    fn check_with(&self, more: &[&str]) -> bool {
        let mut cmd = cargo();
        cmd.args(["check", "--workspace", "--quiet"]).args(more).current_dir(&self.dir).env("CARGO_HOME", self.root.join("cargo-home"));
        cmd.env("CARGO_TARGET_DIR", self.root.join("target-all")).output().expect("run cargo").status.success()
    }
}

fn package(name: &str, rest: &str) -> String {
    format!("[package]\nname = \"{name}\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n{rest}")
}

/// A member that uses a crate in `vendor` with these features.
fn uses(name: &str, dep: &str, features: &str) -> String {
    package(name, &format!("[dependencies]\n{dep} = {{ path = \"../vendor/{dep}\", features = [{features}] }}\n"))
}

#[test]
fn affected_checks_who_shares_a_dependency_that_loses_a_feature() {
    let ws = Ws::with_shared("shared");
    // `lone` is what the change doesn't touch, and it uses what only `base` asks for.
    ws.write("lone/src/lib.rs", "pub fn run() {\n    dep::more()\n}\n");
    ws.commit("relies on it");
    assert!(ws.check_all());

    ws.write("base/Cargo.toml", &uses("base", "dep", ""));
    assert!(!ws.check_all());
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(1), "{err}");
    assert!(err.contains("one-unit: features changed of dep, used by app, lone\n"), "{err}");
    assert!(last(&err).starts_with("one-unit: FAILED: affected main: clippy lone ("), "{err}");

    // A build script that still asks for it doesn't give it to `lone`, and neither does another platform's crate.
    ws.reset();
    let path = "dep = { path = \"../vendor/dep\", features = [\"more\"] }\n";
    ws.write("third/Cargo.toml", &package("third", &format!("[build-dependencies]\n{path}[target.'cfg(any())'.dependencies]\n{path}")));
    ws.write("third/build.rs", "fn main() {}\n");
    ws.lock();
    ws.commit("a build script");
    ws.write("base/Cargo.toml", &uses("base", "dep", ""));
    assert!(!ws.check_all());
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(1), "{err}");

    // It goes with the crate that asked.
    ws.reset();
    ws.write("Cargo.toml", "[workspace]\nmembers = [\"app\", \"lone\", \"third\"]\nexclude = [\"vendor\"]\nresolver = \"3\"\n");
    ws.write("app/Cargo.toml", &package("app", ""));
    ws.write("app/src/lib.rs", "");
    fs::remove_dir_all(ws.dir.join("base")).unwrap();
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(1), "{err}");
    assert!(last(&err).starts_with("one-unit: FAILED: affected main: clippy lone, third ("), "{err}");
}

#[test]
fn affected_checks_who_shares_a_dependency_that_gains_a_feature() {
    // One more feature changes what `lone` does, and only its tests show it.
    let ws = Ws::with_shared("shared-gain");
    ws.write("base/Cargo.toml", &uses("base", "dep", "\"more\", \"loud\""));
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(1), "{err}");
    assert!(last(&err).starts_with("one-unit: FAILED: affected main: test app, lone ("), "{err}");
    // Alone `lone` would pass: nothing it uses asks for the feature.
    ws.write("app/Cargo.toml", &package("app", ""));
    ws.write("app/src/lib.rs", "");
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(1), "{err}");
    assert!(last(&err).starts_with("one-unit: FAILED: affected main: test base, lone ("), "{err}");
    ws.reset();

    // Nothing in `lone` goes by this one.
    ws.write("base/Cargo.toml", &uses("base", "dep", ""));
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(0), "{err}");
    assert!(
        last(&err).starts_with(
            "one-unit: passed: affected main: clippy and test base; clippy app; for changed features clippy and test app, lone ("
        ),
        "{err}"
    );

    // A manifest that changes no feature adds no crate. Nor does a feature that another crate still asks for.
    ws.write("base/Cargo.toml", &format!("{}\n[package.metadata.x]\ny = 1\n", uses("base", "dep", "\"more\"")));
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(0), "{err}");
    assert!(last(&err).starts_with("one-unit: passed: affected main: clippy and test base; clippy app; tests not run: app ("), "{err}");
    ws.reset();
    ws.write("third/Cargo.toml", &uses("third", "dep", "\"more\""));
    ws.lock();
    ws.commit("third asks too");
    ws.write("base/Cargo.toml", &uses("base", "dep", ""));
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(0), "{err}");
    assert!(last(&err).starts_with("one-unit: passed: affected main: clippy and test base; clippy app; tests not run: app ("), "{err}");
}

#[test]
fn affected_follows_a_feature_of_a_member_and_one_through_the_root_manifest() {
    let ws = Ws::with_shared("shared-member");
    // `lone` uses `base` without saying that it needs `extra`.
    ws.write("base/Cargo.toml", &package("base", "[features]\nextra = []\n"));
    ws.write("base/src/lib.rs", "#[cfg(feature = \"extra\")]\npub fn extra() {}\npub fn answer() -> u32 {\n    42\n}\n");
    ws.write("app/Cargo.toml", &package("app", "[dependencies]\nbase = { path = \"../base\", features = [\"extra\"] }\n"));
    ws.write("lone/Cargo.toml", &package("lone", "[dependencies]\nbase = { path = \"../base\" }\n"));
    ws.write("lone/src/lib.rs", "pub fn run() {\n    base::extra()\n}\n");
    ws.lock();
    ws.commit("a member's feature");
    ws.write("app/Cargo.toml", &package("app", "[dependencies]\nbase = { path = \"../base\" }\n"));
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(1), "{err}");
    assert!(last(&err).starts_with("one-unit: FAILED: affected main: clippy base, lone ("), "{err}");

    // The workspace's entry is for `extra`, and that is what turns the feature of `dep` on.
    let ws = Ws::with_shared("shared-entry");
    let root = |features: &str| {
        format!(
            "[workspace]\nmembers = [\"base\", \"app\", \"lone\", \"third\"]\nexclude = [\"vendor\"]\nresolver = \"3\"\n\n\
             [workspace.dependencies]\nextra = {{ path = \"vendor/extra\", features = [{features}] }}\n"
        )
    };
    let deep = "[features]\ndeep = [\"dep/more\"]\n\n[dependencies]\ndep = { path = \"../dep\" }\n";
    ws.write("Cargo.toml", &root("\"deep\""));
    ws.write("vendor/extra/Cargo.toml", &package("extra", deep));
    ws.write("base/Cargo.toml", &package("base", "[dependencies]\nextra.workspace = true\n"));
    ws.write("lone/src/lib.rs", "pub fn run() {\n    dep::more()\n}\n");
    ws.lock();
    ws.commit("an entry");
    ws.write("Cargo.toml", &root(""));
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(1), "{err}");
    assert!(last(&err).starts_with("one-unit: FAILED: affected main: clippy lone ("), "{err}");
}

fn git_in(dir: &Path, args: &[&str]) {
    let mut git = Command::new("git");
    git.args(["-c", "user.name=t", "-c", "user.email=t@example.com"]).args(args).current_dir(dir);
    git.env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_NOSYSTEM", "1");
    for var in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE"] {
        git.env_remove(var);
    }
    assert!(git.status().unwrap().success(), "git {args:?}");
}

/// A git repository for a crate, to which `publish` adds versions.
fn repository(dir: &Path, lib: &str) {
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(dir.join("src/lib.rs"), lib).unwrap();
    git_in(dir, &["init", "--quiet", "--initial-branch=main"]);
}

fn publish(dir: &Path, manifest: &str) {
    fs::write(dir.join("Cargo.toml"), manifest).unwrap();
    git_in(dir, &["add", "--all"]);
    git_in(dir, &["commit", "--quiet", "--message", "version"]);
}

#[test]
fn affected_follows_a_feature_that_a_new_version_stops_asking_for() {
    let ws = Ws::with_shared("shared-lock");
    // Two repositories, as only a package that isn't by path has versions of its own: `mid` asks for a feature of `dep`.
    let (dep, mid) = (ws.root.join("dep"), ws.root.join("mid"));
    for (dir, lib) in [(&dep, "#[cfg(feature = \"more\")]\npub fn more() {}\n"), (&mid, "")] {
        repository(dir, lib);
    }
    let on = |name: &str, features: &str| {
        format!("[dependencies]\n{name} = {{ git = \"file://{}/{name}\", features = [{features}] }}\n", ws.root.display())
    };
    publish(&dep, &package("dep", "[features]\nmore = []\n"));
    publish(&mid, &package("mid", &on("dep", "\"more\"")));
    ws.write("base/Cargo.toml", &package("base", &on("mid", "")));
    ws.write("lone/Cargo.toml", &package("lone", &on("dep", "")));
    ws.write("lone/src/lib.rs", "pub fn run() {\n    dep::more()\n}\n");
    let cargo = |args: &[&str]| {
        let mut cmd = cargo();
        cmd.args(args).current_dir(&ws.dir).env("CARGO_HOME", ws.root.join("cargo-home"));
        assert!(cmd.status().unwrap().success(), "cargo {args:?}");
    };
    cargo(&["generate-lockfile"]);
    cargo(&["fetch"]);
    ws.commit("by git");

    publish(&mid, &package("mid", &on("dep", "")));
    cargo(&["update", "mid"]);
    assert_eq!(ws.git(&["status", "--porcelain"]), " M Cargo.lock\n");
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(1), "{err}");
    assert!(last(&err).starts_with("one-unit: FAILED: affected main: clippy lone ("), "{err}");

    // The lockfile is a link, and what it leads to changed.
    ws.reset();
    fs::create_dir(ws.dir.join("locks")).unwrap();
    fs::rename(ws.dir.join("Cargo.lock"), ws.dir.join("locks/Cargo.lock")).unwrap();
    std::os::unix::fs::symlink("locks/Cargo.lock", ws.dir.join("Cargo.lock")).unwrap();
    ws.commit("a link");
    cargo(&["update", "mid"]);
    assert_eq!(ws.git(&["status", "--porcelain"]), " M locks/Cargo.lock\n");
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(1), "{err}");
    assert!(last(&err).starts_with("one-unit: FAILED: affected main: clippy app, base, lone ("), "{err}");

    // With a lockfile that git doesn't have, the old features are those of the versions in it, and not of the newest.
    ws.reset();
    ws.write("base/Cargo.toml", &package("base", &on("dep", "\"more\"")));
    cargo(&["generate-lockfile"]);
    let locked = fs::read_to_string(ws.dir.join("Cargo.lock")).unwrap();
    publish(&dep, &package("dep", "[features]\nmore = []\nother = []\n"));
    cargo(&["update", "dep"]);
    ws.write("Cargo.lock", &locked);
    ws.git(&["rm", "--quiet", "--cached", "Cargo.lock"]);
    ws.write(".gitignore", "Cargo.lock\n");
    ws.commit("no lock file");
    ws.write("base/Cargo.toml", &package("base", &on("dep", "")));
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(1), "{err}");
    assert!(last(&err).starts_with("one-unit: FAILED: affected main: clippy lone ("), "{err}");
}

/// `dep` 1.12.0 and 1.13.0, as if from crates.io.
fn vendor_two_versions(ws: &Ws) {
    let vendor = ws.root.join("registry");
    for version in ["1.12.0", "1.13.0"] {
        let dir = vendor.join(format!("dep-{version}"));
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(dir.join("Cargo.toml"), package("dep", "").replace("0.0.0", version)).unwrap();
        fs::write(dir.join("src/lib.rs"), "").unwrap();
        fs::write(dir.join(".cargo-checksum.json"), "{\"files\":{},\"package\":null}").unwrap();
    }
    let config = format!("[source.crates-io]\nreplace-with = \"two\"\n\n[source.two]\ndirectory = \"{}\"\n", vendor.display());
    fs::create_dir_all(ws.root.join("cargo-home")).unwrap();
    fs::write(ws.root.join("cargo-home/config.toml"), config).unwrap();
}

#[test]
fn a_manifest_that_moved_a_package_is_no_pass_when_git_ignores_the_lockfile() {
    let ws = Ws::new("ignored-lock");
    vendor_two_versions(&ws);
    let on = |name: &str, version: &str| package(name, &format!("[dependencies]\ndep = \"{version}\"\n"));
    ws.write("app/Cargo.toml", &package("app", ""));
    ws.write("app/src/lib.rs", "");
    ws.write("base/Cargo.toml", &on("base", "=1.12.0"));
    ws.write("lone/Cargo.toml", &on("lone", "1"));
    ws.lock();
    ws.commit("locked");
    let bump = || ws.write("base/Cargo.toml", &on("base", "=1.13.0"));

    // With the lockfile in git, it shows that `lone` has another version now.
    bump();
    let (code, err) = ws.affected(&["HEAD"]);
    assert_eq!(code, Some(0), "{err}");
    assert!(last(&err).starts_with("one-unit: passed: affected HEAD: clippy and test base, lone ("), "{err}");

    ws.reset();
    ws.git(&["rm", "--quiet", "--cached", "Cargo.lock"]);
    ws.write(".gitignore", "Cargo.lock\n");
    ws.commit("no lock file");
    bump();
    let why = "can't tell, base/Cargo.toml changed and git has no Cargo.lock at the merge base to show which packages that moved, \
               so it can break lone (";
    let (code, err) = ws.affected(&["HEAD"]);
    assert_eq!(code, Some(125), "{err}");
    assert!(last(&err).contains(why), "{err}");
    // `--ignore` is no word for the manifest of a crate that cargo loaded.
    let (code, err) = ws.affected(&["HEAD", "--ignore", "base"]);
    assert_eq!(code, Some(125), "{err}");
    assert!(last(&err).contains(why), "{err}");
    let (code, err) = ws.one_unit(".", &["rustdoc", "HEAD"], &[]);
    assert_eq!(code, Some(125), "{err}");
    assert!(last(&err).contains(why), "{err}");

    // No manifest changed, so none moved a package.
    ws.reset();
    ws.write("base/src/lib.rs", "// x\n");
    let (code, err) = ws.affected(&["HEAD"]);
    assert_eq!(code, Some(0), "{err}");

    // Nobody is left that uses a package that can move: `app` has none.
    ws.reset();
    bump();
    ws.write("lone/src/lib.rs", "// x\n");
    let (code, err) = ws.affected(&["HEAD"]);
    assert_eq!(code, Some(0), "{err}");
    assert!(last(&err).starts_with("one-unit: passed: affected HEAD: clippy and test base, lone ("), "{err}");
}

#[test]
fn affected_does_not_blame_the_change_for_a_feature_that_another_crate_gives() {
    let ws = Ws::with_shared("shared-unasked");
    // `lone` also uses a feature of `extra` that only `third` asks for, and `third` has nothing to do with `dep`.
    let both = "[dependencies]\ndep = { path = \"../vendor/dep\" }\nextra = { path = \"../vendor/extra\" }\n";
    ws.write("lone/Cargo.toml", &package("lone", both));
    ws.write("lone/src/lib.rs", "pub fn run() {\n    extra::more()\n}\n\n#[test]\nfn quiet() {\n    assert!(!dep::loud());\n}\n");
    ws.write("third/Cargo.toml", &uses("third", "extra", "\"more\""));
    ws.lock();
    ws.commit("unasked");
    ws.write("base/Cargo.toml", &uses("base", "dep", ""));
    assert!(ws.check_all());
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(0), "{err}");
    assert!(err.contains("one-unit: clippy again with third, for the features of the whole workspace\n"), "{err}");
    assert!(last(&err).starts_with("one-unit: passed: affected main: clippy and test base; clippy app; for changed features clippy and test app, lone (built with third) ("), "{err}");

    // With `third` there it still fails, in the tests and then in clippy.
    ws.write("base/Cargo.toml", &uses("base", "dep", "\"loud\""));
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(1), "{err}");
    assert!(last(&err).starts_with("one-unit: FAILED: affected main: test app, lone, third ("), "{err}");
    ws.write("base/Cargo.toml", &uses("base", "dep", ""));
    ws.write("lone/src/lib.rs", "pub fn run() {\n    extra::more();\n    dep::more()\n}\n");
    ws.commit("and what `base` gives");
    ws.write("base/Cargo.toml", &uses("base", "dep", "\"more\""));
    ws.commit("gives");
    ws.write("base/Cargo.toml", &uses("base", "dep", ""));
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(1), "{err}");
    assert!(last(&err).starts_with("one-unit: FAILED: affected main: clippy lone, third ("), "{err}");
}

/// `fourth` is linted because `third` changed. It doesn't use `dep`, so only the feature of `extra` that `lone` needs can bring
/// its tests in.
#[test]
fn affected_does_not_say_that_the_tests_of_a_helper_did_not_run() {
    let ws = Ws::with_shared("shared-helper");
    let members = "[workspace]\nmembers = [\"base\", \"app\", \"lone\", \"third\", \"fourth\"]\nexclude = [\"vendor\"]\nresolver = \"3\"\n";
    ws.write("Cargo.toml", members);
    let both = "[dependencies]\ndep = { path = \"../vendor/dep\" }\nextra = { path = \"../vendor/extra\" }\n";
    ws.write("lone/Cargo.toml", &package("lone", both));
    ws.write("lone/src/lib.rs", "pub fn run() {\n    extra::more()\n}\n");
    let asks = "[dependencies]\nthird = { path = \"../third\" }\nextra = { path = \"../vendor/extra\", features = [\"more\"] }\n";
    ws.write("fourth/Cargo.toml", &package("fourth", asks));
    ws.write("fourth/src/lib.rs", "#[test]\nfn helps() {}\n");
    ws.lock();
    ws.commit("a helper that is a dependent");
    let change = || {
        ws.write("base/Cargo.toml", &uses("base", "dep", ""));
        ws.write("third/src/lib.rs", "// x\n");
    };
    let says = "one-unit: passed: affected main: clippy and test base, third; clippy app, fourth; \
                for changed features clippy and test app, lone (built with fourth)";
    change();
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(0), "{err}");
    assert!(err.contains("one-unit: test again with fourth, for the features of the whole workspace\n"), "{err}");
    assert!(last(&err).starts_with(&format!("{says} (")), "{err}");

    // Only clippy needs the feature, so only clippy ran for `fourth`.
    ws.reset();
    ws.write("lone/src/lib.rs", "#[cfg(clippy)]\npub fn run() {\n    extra::more()\n}\n");
    ws.commit("for clippy alone");
    change();
    let (code, err) = ws.affected(&["HEAD"]);
    assert_eq!(code, Some(0), "{err}");
    assert!(err.contains("one-unit: clippy again with fourth,") && !err.contains("test again"), "{err}");
    assert!(last(&err).starts_with(&format!("{}; tests not run: fourth (", says.replace("main", "HEAD"))), "{err}");
}

#[test]
fn affected_cant_tell_when_the_features_before_the_change_cant_be_read() {
    let ws = Ws::with_shared("shared-unread");
    ws.write("third/Cargo.toml", &uses("third", "gone", ""));
    ws.commit("doesn't load");
    ws.git(&["switch", "--quiet", "--create", "repair"]);
    ws.write("third/Cargo.toml", &package("third", ""));
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(125), "{err}");
    assert!(last(&err).contains("can't tell, the features before the change can't be read"), "{err}");
    assert!(last(&err).contains("vendor/gone") && last(&err).contains("clippy and test third)"), "{err}");

    // What is broken anyway still fails, and without a manifest there is nothing to read.
    ws.write("third/src/lib.rs", "pub fn f( {");
    assert_eq!(ws.affected(&["main"]).0, Some(1));
    ws.reset();
    ws.write("third/Cargo.toml", &package("third", ""));
    ws.commit("repaired");
    ws.write("third/src/lib.rs", "// x\n");
    assert_eq!(ws.affected(&["repair"]).0, Some(0));

    // A new crate where the workspace has `more/*`: before the change there was no such directory.
    ws.reset();
    let members = "[workspace]\nmembers = [\"base\", \"app\", \"lone\", \"third\", \"more/*\"]\nexclude = [\"vendor\"]\nresolver = \"3\"\n";
    ws.write("Cargo.toml", members);
    ws.write("more/one/Cargo.toml", &package("one", ""));
    ws.write("more/one/src/lib.rs", "");
    ws.lock();
    ws.commit("a glob");
    ws.write("more/two/Cargo.toml", &uses("two", "dep", "").replace("../vendor", "../../vendor"));
    ws.write("more/two/src/lib.rs", "");
    let (code, err) = ws.affected(&["HEAD"]);
    assert_eq!(code, Some(0), "{err}");
    assert!(last(&err).contains("clippy and test two ("), "{err}");

    // A lockfile that git doesn't have doesn't matter for this.
    ws.reset();
    ws.git(&["rm", "--quiet", "--cached", "Cargo.lock"]);
    ws.write(".gitignore", "Cargo.lock\n");
    ws.commit("no lock file");
    ws.write("base/Cargo.toml", &uses("base", "dep", ""));
    let (code, err) = ws.affected(&["HEAD"]);
    assert_eq!(code, Some(0), "{err}");
    assert!(last(&err).contains("for changed features clippy and test app, lone ("), "{err}");
}

#[test]
fn affected_reads_the_old_features_only_for_a_manifest_and_leaves_nothing() {
    let ws = Ws::with_shared("shared-calls");
    let (fake, calls, temp) = (ws.root.join("cargo"), ws.root.join("calls"), ws.root.join("temp"));
    fs::write(&fake, "#!/bin/sh\necho \"$1\" >> \"$CALLS\"\nexec \"$REAL_CARGO\" \"$@\"\n").unwrap();
    fs::set_permissions(&fake, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    fs::create_dir_all(&temp).unwrap();
    let real = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let run = || {
        fs::write(&calls, "").unwrap();
        let env = [
            ("CARGO", fake.to_str().unwrap()),
            ("REAL_CARGO", &real),
            ("CALLS", calls.to_str().unwrap()),
            ("TMPDIR", temp.to_str().unwrap()),
        ];
        let (code, err) = ws.affected_with(".", &["main"], &env);
        assert_eq!(code, Some(0), "{err}");
        assert_eq!(fs::read_dir(&temp).unwrap().count(), 0, "{err}");
        fs::read_to_string(&calls).unwrap()
    };
    ws.write("third/src/lib.rs", "// x\n");
    assert_eq!(run(), "metadata\nclippy\ntest\n");
    // With a manifest that changes no feature there is nobody to check after that.
    ws.write("third/Cargo.toml", &package("third", "[package.metadata.x]\ny = 1\n"));
    assert_eq!(run(), "metadata\nclippy\ntest\ntree\ntree\n");
    ws.reset();

    ws.write("base/Cargo.toml", &uses("base", "dep", ""));
    fs::remove_file(ws.dir.join("app/README.md")).unwrap();
    // Clippy and the tests run for the same crates, so cargo is asked only once what features those have.
    assert_eq!(run(), "metadata\nclippy\ntest\ntree\ntree\ntree\nclippy\ntest\n");

    // Where `A` and `a` are the same file, the copy has a link to the one when the other is put back.
    ws.reset();
    ws.write("base/Cargo.toml", &uses("base", "dep", ""));
    fs::remove_file(ws.dir.join("app/README.md")).unwrap();
    ws.write("app/Readme.md", "mine\n");
    ws.affected(&["main"]);

    // Cargo brings the old lockfile up to date, and that isn't the checkout's.
    ws.reset();
    let third = fs::read_to_string(ws.dir.join("third/Cargo.toml")).unwrap();
    ws.write("third/Cargo.toml", &uses("third", "extra", ""));
    ws.commit("out of date");
    ws.write("third/Cargo.toml", &third);
    assert!(run().contains("tree"));

    // Every member changed: nobody is left to find.
    for name in ["base", "app", "lone"] {
        ws.write(&format!("{name}/NOTES.md"), "x\n");
    }
    assert!(!run().contains("tree"));
}

#[test]
fn affected_still_fails_what_fails_without_the_crates_that_share_a_dependency() {
    let root = "[workspace]\nmembers = [\"base\", \"app\", \"lone\", \"third\"]\nexclude = [\"vendor\"]\nresolver = \"3\"\n";
    let on = |dep: &str, features: &str| format!("{dep} = {{ path = \"../vendor/{dep}\", features = [{features}] }}\n");
    let ws = Ws::with_shared("shared-own");
    ws.write("Cargo.toml", root);
    ws.write("base/Cargo.toml", &package("base", &format!("[dependencies]\n{}{}", on("dep", "\"loud\""), on("extra", ""))));
    ws.write("lone/src/lib.rs", "");
    ws.write("third/Cargo.toml", &uses("third", "extra", "\"more\""));
    ws.lock();
    ws.commit("loud");
    let fails = |ws: &Ws, step: &str| {
        let (code, err) = ws.affected(&["main"]);
        assert_eq!(code, Some(1), "{err}");
        assert!(last(&err).starts_with(&format!("one-unit: FAILED: affected main: {step} (")), "{err}");
        assert!(!err.contains("features changed") && !err.contains("again with"), "{err}");
    };

    // `base` uses a feature without asking for it, and `third`, which the change has nothing to do with, asks for it.
    ws.write("base/Cargo.toml", &package("base", &format!("[dependencies]\n{}{}", on("dep", ""), on("extra", ""))));
    ws.write("base/src/lib.rs", "pub fn answer() -> u32 {\n    extra::more();\n    42\n}\n");
    assert!(ws.check_all());
    fails(&ws, "clippy base, app");

    // The same, and `lone` asks, which the change does reach.
    ws.reset();
    ws.write("base/Cargo.toml", &uses("base", "dep", "\"loud\", \"more\""));
    ws.write("base/src/lib.rs", "pub fn answer() -> u32 {\n    dep::more();\n    42\n}\n");
    ws.write("lone/Cargo.toml", &uses("lone", "dep", "\"more\""));
    ws.lock();
    ws.commit("lone asks");
    ws.write("base/Cargo.toml", &uses("base", "dep", ""));
    assert!(ws.check_all());
    fails(&ws, "clippy base, app");

    // A test that fails only the first time.
    let ran = ws.root.join("ran");
    let racy = format!("#[test]\nfn racy() {{\n    assert!(std::fs::create_dir({:?}).is_err());\n}}\n", ran.to_str().unwrap());
    ws.write("base/src/lib.rs", &format!("pub fn answer() -> u32 {{\n    42\n}}\n\n{racy}"));
    fails(&ws, "test base");
    assert!(ran.is_dir());
}

/// The caller's `CARGO_*` and `RUST*` don't reach a fixture's build. This test runs itself again with some that would fail it.
#[test]
fn fixtures_do_not_see_the_callers_cargo_settings() {
    const AGAIN: &str = "ONE_UNIT_TEST_WITH_SETTINGS";
    if std::env::var_os(AGAIN).is_none() {
        let out = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "fixtures_do_not_see_the_callers_cargo_settings"])
            .envs([(AGAIN, "1"), ("CARGO_BUILD_WARNINGS", "deny"), ("RUSTFLAGS", "--no-such-flag"), ("RUSTC_WRAPPER", "/none")])
            .output()
            .expect("run this test again");
        let (stdout, stderr) = (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert!(out.status.success() && stdout.contains("1 passed"), "{stdout}{stderr}");
        return;
    }
    let ws = Ws::new("callers-settings");
    // Cargo warns of a dependency that nothing uses, and clippy's `-D warnings` says nothing of it.
    ws.write("app/src/lib.rs", "");
    assert!(ws.check_all(), "cargo itself");
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(one_unit(&["test", "fixture", "tests::passes"]).0, Some(0));
    let (code, text) = rustdoc_in(&ws.dir, &["-p", "app"], &[]);
    assert_eq!(code, Some(0), "{text}");
}

#[test]
fn affected_downloads_what_the_change_replaced() {
    let ws = Ws::with_shared("shared-download");
    let on = |name: &str| format!("[dependencies]\nmid = {{ git = \"file://{}/{name}\" }}\n", ws.root.display());
    for name in ["old", "new"] {
        repository(&ws.root.join(name), "");
        publish(&ws.root.join(name), &package("mid", ""));
    }
    let lock = || {
        let mut cargo = cargo();
        cargo.arg("generate-lockfile").current_dir(&ws.dir).env("CARGO_HOME", ws.root.join("cargo-home"));
        assert!(cargo.status().unwrap().success());
    };
    ws.write("base/Cargo.toml", &package("base", &on("old")));
    lock();
    ws.commit("old");
    ws.write("base/Cargo.toml", &package("base", &on("new")));
    lock();

    let run = || {
        // As on a machine that never had the old one.
        fs::remove_dir_all(ws.root.join("cargo-home")).unwrap();
        let (code, err) = ws.affected_with(".", &["main"], &[("CARGO_NET_RETRY", "0")]);
        assert!(err.contains("offline, trying again with the network\n"), "{err}");
        (code, err)
    };
    let (code, err) = run();
    assert_eq!(code, Some(0), "{err}");
    // It has it now.
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(0), "{err}");
    assert!(!err.contains("trying again"), "{err}");

    // The lockfile isn't in git, so the one there is lacks what the change dropped.
    ws.git(&["rm", "--quiet", "--cached", "Cargo.lock"]);
    ws.write(".gitignore", "Cargo.lock\n");
    ws.commit("no lock file");
    ws.write("base/Cargo.toml", &package("base", ""));
    let (code, err) = run();
    assert_eq!(code, Some(0), "{err}");

    ws.git(&["reset", "--quiet", "--hard", "HEAD~"]);
    ws.write("base/Cargo.toml", &package("base", &on("new")));
    fs::rename(ws.root.join("old"), ws.root.join("away")).unwrap();
    let (code, err) = run();
    assert_eq!(code, Some(125), "{err}");
    assert!(last(&err).contains("can't tell, the features before the change can't be read"), "{err}");
}

#[test]
fn affected_reads_the_old_features_with_all_that_is_above_the_repository() {
    // `lone` uses a crate outside the repository that takes its version from a workspace of its own.
    let ws = Ws::with_shared("shared-above");
    let other = |path: &str, text: &str| {
        let path = ws.root.join("other").join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    };
    other("Cargo.toml", "[workspace]\nmembers = [\"lib\"]\n\n[workspace.package]\nversion = \"0.0.0\"\n");
    other("lib/Cargo.toml", "[package]\nname = \"lib\"\nversion.workspace = true\nedition = \"2024\"\n");
    other("lib/src/lib.rs", "");
    let both = "[dependencies]\ndep = { path = \"../vendor/dep\" }\nlib = { path = \"../../other/lib\" }\n";
    ws.write("lone/Cargo.toml", &package("lone", both));
    ws.lock();
    ws.commit("outside");
    ws.write("base/Cargo.toml", &uses("base", "dep", ""));
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(0), "{err}");
    assert!(err.contains("one-unit: features changed of dep, used by app, lone\n"), "{err}");

    // The repository is a part of a workspace around it.
    ws.reset();
    fs::remove_file(ws.dir.join("Cargo.lock")).unwrap();
    let root = fs::read_to_string(ws.dir.join("Cargo.toml")).unwrap();
    fs::remove_file(ws.dir.join("Cargo.toml")).unwrap();
    let root = ["base", "app", "lone", "third", "vendor"].iter().fold(root, |root, name| root.replace(name, &format!("ws/{name}")));
    fs::write(ws.root.join("Cargo.toml"), root.replace("exclude = [", "exclude = [\"other\", ")).unwrap();
    let mut cargo = cargo();
    cargo.arg("generate-lockfile").current_dir(ws.dir.join("base")).env("CARGO_HOME", ws.root.join("cargo-home"));
    assert!(cargo.status().unwrap().success());
    ws.commit("a part");
    ws.write("base/Cargo.toml", &uses("base", "dep", ""));
    let (code, err) = ws.affected_in("base", &["main"]);
    assert_eq!(code, Some(0), "{err}");
    assert!(err.contains("one-unit: features changed of dep, used by app, lone\n"), "{err}");
}

#[test]
fn affected_reads_the_old_features_through_a_link_that_the_change_repoints() {
    use std::os::unix::fs::symlink;
    let ws = Ws::with_shared("shared-link");
    // What `linked` led to asked for the feature that `lone` relies on.
    for (dir, features) in [("one", "\"more\""), ("two", "")] {
        ws.write(&format!("vendor/{dir}/Cargo.toml"), &uses("linked", "dep", features).replace("../vendor", "../../vendor"));
        ws.write(&format!("vendor/{dir}/src/lib.rs"), "");
    }
    ws.write(
        "Cargo.toml",
        "[workspace]\nmembers = [\"base\", \"app\", \"lone\", \"third\", \"link/*\"]\nexclude = [\"vendor\"]\nresolver = \"3\"\n",
    );
    fs::create_dir(ws.dir.join("link")).unwrap();
    symlink("../vendor/one", ws.dir.join("link/linked")).unwrap();
    ws.write("base/Cargo.toml", &uses("base", "dep", ""));
    ws.write("lone/src/lib.rs", "pub fn run() {\n    dep::more()\n}\n");
    ws.lock();
    ws.commit("a link");
    assert!(ws.check_all());

    fs::remove_file(ws.dir.join("link/linked")).unwrap();
    symlink("../vendor/two", ws.dir.join("link/linked")).unwrap();
    ws.write("third/Cargo.toml", &package("third", "[package.metadata.x]\ny = 1\n"));
    assert!(!ws.check_all());
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(1), "{err}");
    assert!(last(&err).starts_with("one-unit: FAILED: affected main: clippy app, base, linked, lone ("), "{err}");
}

#[test]
fn affected_lints_a_dependent_again_when_the_whole_workspace_gives_it_other_features() {
    let ws = Ws::with_shared("shared-again");
    let dep = fs::read_to_string(ws.dir.join("vendor/dep/src/lib.rs")).unwrap();
    ws.write("vendor/dep/src/lib.rs", &format!("{dep}#[cfg(any(feature = \"loud\", not(feature = \"more\")))]\npub fn either() {{}}\n"));
    ws.write("base/Cargo.toml", &uses("base", "dep", "\"loud\""));
    ws.write("lone/Cargo.toml", &uses("lone", "dep", "\"more\""));
    ws.write("lone/src/lib.rs", "");
    let both = "[dependencies]\nbase = { path = \"../base\" }\ndep = { path = \"../vendor/dep\" }\n";
    ws.write("app/Cargo.toml", &package("app", both));
    // `cargo test` doesn't build it.
    ws.write("app/benches/either.rs", "#[test]\nfn either() {\n    dep::either();\n}\n");
    ws.lock();
    ws.commit("either");
    // With `base`, `dep` has no feature. With `lone` it has `more`, and without `loud` that is one too many.
    ws.write("base/Cargo.toml", &uses("base", "dep", ""));
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(1), "{err}");
    assert!(last(&err).starts_with("one-unit: FAILED: affected main: clippy app, lone ("), "{err}");
}

#[test]
fn affected_keeps_the_features_for_build_scripts_apart() {
    let ws = Ws::with_shared("shared-host");
    let build = |features: &str| format!("[build-dependencies]\ndep = {{ path = \"../vendor/dep\", features = [{features}] }}\n");
    for name in ["base", "third"] {
        ws.write(&format!("{name}/build.rs"), "fn main() {}\n");
    }
    ws.write("third/Cargo.toml", &package("third", &build("")));
    ws.write("lone/src/lib.rs", "pub fn run() {\n    dep::more()\n}\n");
    ws.lock();
    ws.commit("a build script");
    assert!(ws.check_all());

    // `more` is now what the host's build has, and not the target's.
    ws.write("base/Cargo.toml", &package("base", &build("\"more\"")));
    assert!(!ws.check_all());
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(1), "{err}");
    assert!(last(&err).starts_with("one-unit: FAILED: affected main: clippy app, base, lone, third ("), "{err}");
}

#[test]
fn affected_never_writes_the_lockfile_that_the_workspace_had_before() {
    let ws = Ws::with_shared("shared-root");
    // This one doesn't know the variable that says where the lockfile is, as cargo before that setting.
    let old = ws.root.join("old-cargo");
    fs::write(&old, "#!/bin/sh\nunset CARGO_RESOLVER_LOCKFILE_PATH\nexec \"$REAL_CARGO\" \"$@\"\n").unwrap();
    fs::set_permissions(&old, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let real = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    // The old features can be read, unless it says why not.
    let cant_tell = |why: Option<&str>| {
        let env = [("CARGO", old.to_str().unwrap()), ("REAL_CARGO", &real)];
        let (code, err) = ws.affected_with("third", &["main"], &env);
        assert_eq!(code, Some(125), "{err}");
        assert!(last(&err).contains("third/Cargo.toml changed and no step covers it"), "{err}");
        assert!(last(&err).contains(why.unwrap_or_default()), "{err}");
        assert_eq!(last(&err).contains("the features before the change can't be read"), why.is_some(), "{err}");
    };
    // Below, the lockfile isn't up to date at the merge base, and the change gives `third` a workspace of its own.
    let own = package("third", "[workspace]\nmembers = [\"in\"]\n");
    let in_ws = "[workspace]\nmembers = [\"third\", \"third/in\"]\n";
    ws.write("third/in/Cargo.toml", &package("in", ""));
    ws.write("third/in/src/lib.rs", "");

    // It was a member of the workspace above it. A lockfile further up that leads nowhere doesn't matter.
    std::os::unix::fs::symlink("nowhere", ws.root.join("Cargo.lock")).unwrap();
    ws.write("Cargo.toml", in_ws);
    ws.commit("above");
    ws.write("third/Cargo.toml", &own);
    cant_tell(None);
    fs::remove_file(ws.root.join("Cargo.lock")).unwrap();

    // That one is above the repository.
    ws.reset();
    fs::rename(ws.dir.join("Cargo.lock"), ws.root.join("Cargo.lock")).unwrap();
    fs::remove_file(ws.dir.join("Cargo.toml")).unwrap();
    fs::write(ws.root.join("Cargo.toml"), in_ws.replace("third", "ws/third")).unwrap();
    ws.commit("above the repository");
    ws.write("third/Cargo.toml", &own);
    cant_tell(None);
    fs::remove_file(ws.root.join("Cargo.toml")).unwrap();

    // It named a directory that isn't above it.
    ws.reset();
    ws.write("beside/Cargo.toml", "[workspace]\nmembers = [\"../third\", \"../third/in\"]\n");
    fs::rename(ws.root.join("Cargo.lock"), ws.dir.join("beside/Cargo.lock")).unwrap();
    ws.write("third/Cargo.toml", &package("third", "").replace("edition", "workspace = \"../beside\"\nedition"));
    ws.commit("beside");
    ws.write("third/Cargo.toml", &own);
    cant_tell(Some("the workspace had its root somewhere else"));
}

#[test]
fn affected_writes_no_lockfile_where_the_root_was_a_link() {
    let ws = Ws::with_shared("shared-link");
    let root = "[workspace]\nmembers = [\"in\", \"../out\"]\nresolver = \"3\"\n";
    ws.write(".gitignore", "Cargo.lock\n");
    ws.write("out/Cargo.toml", &package("out", "").replace("edition", "workspace = \"../linked\"\nedition"));
    ws.write("out/src/lib.rs", "");
    for dir in ["real", "linked"] {
        ws.write(&format!("{dir}/Cargo.toml"), root);
        ws.write(&format!("{dir}/in/Cargo.toml"), &package("in", ""));
        ws.write(&format!("{dir}/in/src/lib.rs"), "");
    }
    fs::rename(ws.dir.join("linked"), ws.root.join("linked")).unwrap();
    std::os::unix::fs::symlink("real", ws.dir.join("linked")).unwrap();
    ws.commit("a link");
    fs::remove_file(ws.dir.join("linked")).unwrap();
    fs::rename(ws.root.join("linked"), ws.dir.join("linked")).unwrap();
    let (code, err) = ws.affected_in("linked", &["main"]);
    assert_eq!(code, Some(125), "{err}");
    assert!(last(&err).contains("linked was no directory"), "{err}");
}

#[test]
fn affected_never_writes_the_lockfile_that_the_configuration_names() {
    let ws = Ws::with_shared("shared-config");
    ws.write(".cargo/config.toml", "[resolver]\nlockfile-path = \"locks/Cargo.lock\"\n");
    fs::create_dir(ws.dir.join("locks")).unwrap();
    fs::copy(ws.dir.join("Cargo.lock"), ws.dir.join("locks/Cargo.lock")).unwrap();
    ws.write("third/Cargo.toml", &uses("third", "extra", ""));
    ws.commit("two lockfiles");
    // With `extra` at the merge base, both are out of date there.
    ws.write("third/Cargo.toml", &package("third", ""));
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(0), "{err}");

    ws.reset();
    fs::remove_file(ws.dir.join("Cargo.lock")).unwrap();
    ws.affected(&["main"]);
    ws.commit("only that one");
    ws.write("base/Cargo.toml", &uses("base", "dep", ""));
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(125), "{err}");
    assert!(last(&err).contains("cargo keeps the lockfile somewhere else than "), "{err}");
}

#[test]
fn affected_removes_the_copy_of_an_interrupted_run_and_no_other() {
    let ws = Ws::with_shared("shared-left");
    let temp = ws.root.join("temp");
    let [left, going, pipe] = ["left", "going", "pipe"].map(|name| temp.join(format!("one-unit-before-{name}")));
    for dir in [&left, &going] {
        fs::create_dir_all(dir.join("disk")).unwrap();
        fs::write(dir.join("lock"), "").unwrap();
        std::os::unix::fs::symlink(ws.dir.join("lone"), dir.join("disk/lone")).unwrap();
    }
    // Opening this waits forever.
    fs::create_dir(&pipe).unwrap();
    assert!(Command::new("mkfifo").arg(pipe.join("lock")).status().unwrap().success());
    let lock = fs::File::open(going.join("lock")).unwrap();
    lock.lock().unwrap();
    ws.write("base/Cargo.toml", &uses("base", "dep", ""));
    let (code, err) = ws.affected_with(".", &["main"], &[("TMPDIR", temp.to_str().unwrap())]);
    assert_eq!(code, Some(0), "{err}");
    let mut kept: Vec<_> = fs::read_dir(&temp).unwrap().map(|e| e.unwrap().path()).collect();
    kept.sort();
    assert_eq!(kept, [going, pipe]);
    assert!(ws.dir.join("lone/Cargo.toml").is_file());
}

#[test]
fn affected_marks_every_member_in_a_reported_directory() {
    let ws = Ws::new("embedded");
    // Git prints an untracked repository as one path, `inner/`.
    ws.write("Cargo.toml", "[workspace]\nmembers = [\"base\", \"app\", \"lone\", \"inner/[a-z]*\"]\nresolver = \"3\"\n");
    ws.commit("members");
    ws.git(&["init", "--quiet", "inner"]);
    ws.write("inner/deep/Cargo.toml", "[package]\nname = \"deep\"\nversion = \"0.0.0\"\nedition = \"2024\"\n");
    ws.write("inner/deep/src/lib.rs", "");
    ws.lock();
    ws.git(&["add", "Cargo.lock"]);
    ws.git(&["commit", "--quiet", "--message", "lock"]);
    ws.write("lone/src/lib.rs", "// x\n");
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(0), "{err}");
    assert!(last(&err).starts_with("one-unit: passed: affected main: clippy and test deep, lone ("), "{err}");

    ws.write("inner/deep/src/lib.rs", "pub fn f( {");
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(1), "{err}");
    assert!(last(&err).starts_with("one-unit: FAILED: affected main: clippy deep, lone ("), "{err}");
}

#[test]
fn affected_lints_a_crate_that_was_built_before_without_being_named() {
    let ws = Ws::new("cached-lint");
    // Only its tests use `spare`, so only the plain library warns.
    ws.write(
        "base/src/lib.rs",
        "pub fn answer() -> u32 {\n    42\n}\n\nfn spare() -> u32 {\n    1\n}\n\n#[test]\nfn uses() {\n    assert_eq!(spare(), 1);\n}\n",
    );
    ws.git(&["checkout", "--quiet", "-b", "feature"]);
    ws.commit("a warning");
    ws.write("app/src/lib.rs", "pub fn run() -> u32 {\n    base::answer() + 1\n}\n");
    ws.affected(&["HEAD"]);
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(1), "{err}");
    assert!(last(&err).starts_with("one-unit: FAILED: affected main: clippy app, base ("), "{err}");
}

#[test]
fn affected_wont_pass_a_crate_cargo_did_not_load() {
    let ws = Ws::new("unloaded");
    ws.write("lone/fuzz/Cargo.toml", "[package]\nname = \"fuzz\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n[workspace]\n");
    ws.write("lone/fuzz/src/lib.rs", "");
    ws.commit("fuzz");
    ws.write("lone/fuzz/src/lib.rs", "pub fn f( {");
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(125), "{err}");
    assert!(last(&err).contains("lone/fuzz/src/lib.rs") && last(&err).contains("clippy and test lone"), "{err}");
    assert_eq!(ws.affected(&["main", "--ignore", "lone/fuzz"]).0, Some(0));

    // A deleted one was a crate too.
    fs::remove_dir_all(ws.dir.join("lone/fuzz")).unwrap();
    assert_eq!(ws.affected(&["main"]).0, Some(125));
}

#[test]
fn affected_cant_tell_when_cargo_did_not_get_to_answer() {
    let ws = Ws::new("no-answer");
    let fake = ws.root.join("cargo");
    fs::write(
        &fake,
        "#!/bin/sh\ncase \"$FAKE:$1\" in\n  missing:clippy) echo \"error: 'cargo-clippy' is not installed\" >&2; exit 1;;\n  killed:test) kill -9 $$;;\n  inner-killed:clippy) exit 255;;\nesac\nexec \"$REAL_CARGO\" \"$@\"\n",
    )
    .unwrap();
    fs::set_permissions(&fake, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let real = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let fake = fake.to_str().unwrap();
    ws.write("lone/src/lib.rs", "// x\n");

    for (mode, says) in [("missing", "clippy isn't installed"), ("killed", "killed (test)"), ("inner-killed", "killed (clippy)")] {
        let (code, err) = ws.affected_with(".", &["main"], &[("CARGO", fake), ("REAL_CARGO", &real), ("FAKE", mode)]);
        assert_eq!(code, Some(125), "{mode}: {err}");
        assert!(last(&err).contains(says), "{mode}: {err}");
    }
    // The same fake cargo, doing nothing wrong.
    let (code, err) = ws.affected_with(".", &["main"], &[("CARGO", fake), ("REAL_CARGO", &real), ("FAKE", "")]);
    assert_eq!(code, Some(0), "{err}");

    // A graph that doesn't resolve is not a failing crate.
    ws.write(
        "lone/Cargo.toml",
        "[package]\nname = \"lone\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n[dependencies]\nno-such-crate-anywhere = \"1\"\n",
    );
    let (code, err) = ws.affected_with(".", &["main"], &[("CARGO_NET_OFFLINE", "true")]);
    assert_eq!(code, Some(125), "{err}");
}

#[test]
fn affected_runs_the_tests_a_filterset_matches_under_nextest() {
    let ws = Ws::new("filterset");
    let lib = "pub fn answer() -> u32 {\n    43\n}\n\n#[test]\nfn adds() {\n    assert_eq!(2 + 2, 4);\n}\n\n#[test]\nfn breaks() {\n    panic!()\n}\n";
    ws.write("base/src/lib.rs", lib);
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(1), "{err}");

    let (code, err) = ws.affected(&["main", "--filterset", "not test(breaks)"]);
    assert_eq!(code, Some(0), "{err}");
    assert!(
        last(&err).starts_with(
            "one-unit: passed: affected main --filterset 'not test(breaks)': clippy and test base; clippy app; tests not run: app ("
        ),
        "{err}"
    );
    let (code, err) = ws.affected(&["main", "--filterset", "test(breaks)"]);
    assert_eq!(code, Some(1), "{err}");
    assert!(last(&err).starts_with("one-unit: FAILED: affected main --filterset 'test(breaks)': test base"), "{err}");
    let (code, err) = ws.affected(&["main", "--filterset", "test(no_such_test)"]);
    assert_eq!(code, Some(125), "{err}");
    assert!(last(&err).ends_with("can't tell, the filterset matches no test"), "{err}");
    // Neither an empty one, nor one that isn't a filterset, is a pass.
    assert_eq!(ws.affected(&["main", "--filterset", ""]).0, Some(2));
    // One that nextest rejects (exit 94) says nothing of this commit: a syntax error, or a binary that it doesn't have yet.
    for expr in ["test(", "binary(nonesuch) | test(adds)"] {
        let (code, err) = ws.affected(&["main", "--filterset", expr]);
        assert_eq!(code, Some(125), "{expr}: {err}");
        assert!(last(&err).ends_with("can't tell, nextest rejects the filterset"), "{expr}: {err}");
    }
}

#[test]
fn affected_cant_tell_when_the_changed_crate_alone_has_no_test_the_filterset_matches() {
    let ws = Ws::new("filterset-no-tests");
    ws.write("lone/src/lib.rs", "// x\n");
    let (code, err) = ws.affected(&["main", "--filterset", "test(adds)"]);
    assert_eq!(code, Some(125), "{err}");
    assert!(last(&err).ends_with("can't tell, the filterset matches no test"), "{err}");
    // Not so beside a crate that has one: the flag counts the whole run.
    ws.write("base/src/lib.rs", "pub fn answer() -> u32 {\n    43\n}\n\n#[test]\nfn adds() {}\n");
    let (code, err) = ws.affected(&["main", "--filterset", "test(adds)"]);
    assert_eq!(code, Some(0), "{err}");
    assert!(last(&err).contains("clippy and test base, lone"), "{err}");
}

/// A cargo that records every `test` and `nextest` call, one line each, in `calls`.
fn recording_cargo(ws: &Ws) -> (String, PathBuf, String) {
    let (fake, calls) = (ws.root.join("cargo"), ws.root.join("calls"));
    fs::write(&fake, "#!/bin/sh\ncase \"$1\" in test|nextest) echo \"$*\" >> \"$CALLS\";; esac\nexec \"$REAL_CARGO\" \"$@\"\n").unwrap();
    fs::set_permissions(&fake, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let real = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    (fake.to_str().unwrap().to_owned(), calls, real)
}

#[test]
fn affected_quotes_the_filterset_in_the_answer_for_a_shell() {
    let ws = Ws::new("filterset-quote");
    ws.write("base/src/lib.rs", "pub fn answer() -> u32 {\n    43\n}\n\n#[test]\nfn adds() {}\n");
    let (code, err) = ws.affected(&["main", "--filterset", "test(/it's|adds/)"]);
    assert_eq!(code, Some(0), "{err}");
    assert!(last(&err).starts_with(r"one-unit: passed: affected main --filterset 'test(/it'\''s|adds/)': clippy and test base"), "{err}");
}

#[test]
fn affected_runs_the_filterset_again_for_changed_features_and_after_the_no_run_build() {
    // The tests of `app` and `lone` go by features that `base` loses.
    let mut ws = Ws::with_shared("filterset-features");
    ws.untouched = false;
    let (fake, calls, real) = recording_cargo(&ws);
    let run = |ws: &Ws, args: &[&str]| {
        fs::write(&calls, "").unwrap();
        let env = [("CARGO", fake.as_str()), ("REAL_CARGO", &real), ("CALLS", calls.to_str().unwrap())];
        let (code, err) = ws.affected_with(".", args, &env);
        (code, err, fs::read_to_string(&calls).unwrap())
    };
    ws.write("base/Cargo.toml", &uses("base", "dep", ""));
    let (code, err, calls) = run(&ws, &["main", "--filterset", "test(adds) | test(quiet)"]);
    assert_eq!(code, Some(0), "{err}");
    assert!(last(&err).contains("for changed features clippy and test app, lone ("), "{err}");
    let nextest: Vec<_> = calls.lines().filter(|l| l.starts_with("nextest run ")).collect();
    assert_eq!(nextest.len(), 2, "{calls}");
    assert!(nextest[0].contains("-p path+file") && nextest[0].contains("base"), "{calls}");
    assert!(nextest.iter().all(|l| l.ends_with("--no-tests=fail -E test(adds) | test(quiet)")), "{calls}");
    assert!(nextest[1].contains("app") && nextest[1].contains("lone"), "{calls}");
    assert!(!calls.lines().any(|l| l.starts_with("test ")), "{calls}");

    // A dependent that turns on a feature of the changed crate: clippy sees it, and the tests are built the way nextest does,
    // with `cargo test --no-run`, before nextest runs them.
    ws.reset();
    ws.write("base/Cargo.toml", &package("base", "[features]\nextra = []\n"));
    ws.write("app/Cargo.toml", &package("app", "[dependencies]\nbase = { path = \"../base\", features = [\"extra\"] }\n"));
    ws.lock();
    ws.commit("feature");
    ws.write("base/src/lib.rs", "pub fn answer() -> u32 {\n    43\n}\n\n#[test]\nfn adds() {}\n");
    let (code, err, calls) = run(&ws, &["main", "--filterset", "test(adds)"]);
    assert_eq!(code, Some(0), "{err}");
    let lines: Vec<_> = calls.lines().collect();
    assert_eq!(lines.len(), 2, "{calls}");
    assert!(lines[0].starts_with("test --no-fail-fast -p ") && lines[0].contains(" --no-run "), "{calls}");
    assert!(!lines[0].contains("-E"), "{calls}");
    assert!(lines[1].starts_with("nextest run --no-fail-fast -p ") && lines[1].ends_with("--no-tests=fail -E test(adds)"), "{calls}");
}

#[test]
fn affected_passes_the_filterset_after_the_crates_and_nothing_without_it() {
    let ws = Ws::new("filterset-args");
    let (fake, calls) = (ws.root.join("cargo"), ws.root.join("calls"));
    fs::write(
        &fake,
        "#!/bin/sh
case \"$1\" in test|nextest) echo \"$*\" >> \"$CALLS\";; esac
[ \"$FAKE:$1\" = missing:nextest ] && { echo \"error: no such command: nextest\" >&2; exit 101; }
exec \"$REAL_CARGO\" \"$@\"
",
    )
    .unwrap();
    fs::set_permissions(&fake, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let real = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let run = |args: &[&str], mode: &str| {
        fs::write(&calls, "").unwrap();
        let env = [("CARGO", fake.to_str().unwrap()), ("REAL_CARGO", &real), ("CALLS", calls.to_str().unwrap()), ("FAKE", mode)];
        let (code, err) = ws.affected_with(".", args, &env);
        (code, err, fs::read_to_string(&calls).unwrap())
    };
    ws.write("lone/src/lib.rs", "#[test]\nfn works() {}\n");
    let id = |calls: &str| calls.split_whitespace().find(|word| word.contains("lone")).map(str::to_owned).unwrap();

    let (code, err, calls) = run(&["main"], "");
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(calls, format!("test --no-fail-fast -p {}\n", id(&calls)));

    let (code, err, calls) = run(&["main", "--all-features", "--filterset", "test(works)"], "");
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(calls, format!("nextest run --no-fail-fast --all-features -p {} --no-tests=fail -E test(works)\n", id(&calls)));

    let (code, err, _) = run(&["main", "--filterset", "test(works)"], "missing");
    assert_eq!(code, Some(125), "{err}");
    assert!(last(&err).ends_with("can't tell, cargo-nextest isn't installed"), "{err}");
}

#[test]
fn affected_tells_a_crate_from_another_of_its_name() {
    let ws = Ws::new("same-name");
    let manifest = |version: &str| format!("[package]\nname = \"base\"\nversion = \"{version}\"\nedition = \"2024\"\n");
    ws.write("Cargo.toml", "[workspace]\nmembers = [\"base\", \"app\", \"lone\"]\nexclude = [\"old\"]\nresolver = \"3\"\n");
    ws.write("old/Cargo.toml", &manifest("0.0.1"));
    ws.write("old/src/lib.rs", "");
    ws.write("base/Cargo.toml", &format!("{}\n[dev-dependencies]\nold = {{ package = \"base\", path = \"../old\" }}\n", manifest("0.0.0")));
    ws.lock();
    ws.commit("old");
    ws.write("base/src/lib.rs", &LIB_TESTED.replace("2 + 2, 4", "3 + 3, 6"));
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(0), "{err}");
    assert!(last(&err).starts_with("one-unit: passed: affected main: clippy and test base; clippy app; tests not run: app ("), "{err}");
}

impl Ws {
    /// `lone` has a file that is never compiled, one behind a feature that is off, and one that no `mod` names.
    fn with_unread(name: &str) -> Self {
        let ws = Self::new(name);
        ws.write("lone/Cargo.toml", "[package]\nname = \"lone\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n[features]\nextra = []\n");
        ws.write("lone/src/lib.rs", "#[cfg(any())]\nmod off;\n#[cfg(feature = \"extra\")]\nmod extra;\n");
        for file in ["off", "extra", "stray"] {
            ws.write(&format!("lone/src/{file}.rs"), "");
        }
        ws.lock();
        ws.commit("unread");
        ws
    }
}

#[test]
fn affected_wont_pass_a_changed_file_behind_a_cfg() {
    let ws = Ws::with_unread("unread-cfg");
    ws.write("lone/src/off.rs", "// x\n");
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(125), "{err}");
    assert!(
        last(&err).starts_with("one-unit: can't tell, lone/src/off.rs changed and nothing compiled it (try --all-features) ("),
        "{err}"
    );
    let (code, err) = ws.affected(&["main", "--all-features"]);
    assert_eq!(code, Some(125), "{err}");
    assert!(last(&err).starts_with("one-unit: can't tell, lone/src/off.rs changed and nothing compiled it (affected"), "{err}");

    ws.write("lone/src/lib.rs", "mod off;\n");
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(0), "{err}");
}

#[test]
fn affected_wont_pass_a_changed_file_behind_a_feature_that_is_off() {
    let ws = Ws::with_unread("unread-feature");
    ws.write("lone/src/extra.rs", "// x\n");
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(125), "{err}");
    assert!(last(&err).contains("lone/src/extra.rs changed and nothing compiled it (try --all-features)"), "{err}");
    let (code, err) = ws.affected(&["main", "--all-features"]);
    assert_eq!(code, Some(0), "{err}");
}

#[test]
fn affected_wont_pass_a_changed_file_only_a_dependent_turns_on() {
    let ws = Ws::new("untested");
    ws.write(
        "base/Cargo.toml",
        "[package]\nname = \"base\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n[features]\npg = []\n\n\
         [[bin]]\nname = \"tool\"\npath = \"src/tool.rs\"\ntest = false\n",
    );
    ws.write("base/src/lib.rs", "#[cfg(feature = \"pg\")]\nmod pg;\npub fn answer() -> u32 {\n    42\n}\n");
    ws.write("base/src/pg.rs", "");
    // It has no tests, so that it compiles the file too says nothing about the library's tests.
    ws.write("base/src/tool.rs", "#[cfg(feature = \"pg\")]\nmod pg;\nfn main() {}\n");
    ws.write("base/benches/speed.rs", "fn main() {}\n");
    ws.write("base/examples/my-ex.rs", "fn main() {}\n");
    ws.write(
        "app/Cargo.toml",
        "[package]\nname = \"app\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n[dependencies]\n\
         base = { path = \"../base\", features = [\"pg\"] }\n",
    );
    ws.lock();
    ws.commit("pg");

    // Clippy compiles it for `app`; the tests of `base` run without it.
    ws.write("base/src/pg.rs", "#[test]\nfn breaks() {\n    panic!()\n}\n");
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(125), "{err}");
    assert!(last(&err).starts_with("one-unit: can't tell, base/src/pg.rs changed and the tests ran without it"), "{err}");
    let (code, err) = ws.affected(&["main", "--all-features"]);
    assert_eq!(code, Some(1), "{err}");

    // What the tests do compile passes, and so do targets without tests.
    ws.reset();
    ws.write("base/src/lib.rs", "#[cfg(feature = \"pg\")]\nmod pg;\npub fn answer() -> u32 {\n    43\n}\n");
    ws.write("base/benches/speed.rs", "fn main() {}\n// x\n");
    ws.write("base/examples/my-ex.rs", "fn main() {}\n// x\n");
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(0), "{err}");

    // Tests that don't build are a failure of that step.
    ws.write(
        "base/src/lib.rs",
        "#[cfg(feature = \"pg\")]\nmod pg;\npub fn answer() -> u32 {\n    43\n}\n#[cfg(not(feature = \"pg\"))]\ncompile_error!(\"pg\");\n",
    );
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(1), "{err}");
    assert!(last(&err).starts_with("one-unit: FAILED: affected main: test base ("), "{err}");
}

#[test]
fn affected_wont_pass_a_changed_file_no_mod_names() {
    let ws = Ws::with_unread("unread-stray");
    ws.write("lone/src/stray.rs", "// x\n");
    ws.write("lone/src/new.rs", "");
    ws.write("docs/guide.md", "new\n");
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(125), "{err}");
    let says =
        "can't tell, docs/guide.md changed and no step covers it; lone/src/new.rs, lone/src/stray.rs changed and nothing compiled it";
    assert!(last(&err).contains(says), "{err}");

    // `--ignore` applies, and only to the files it names.
    let ignored = ["main", "--ignore", "docs", "--ignore", "lone/src/stray.rs"];
    let (code, err) = ws.affected(&ignored);
    assert_eq!(code, Some(125), "{err}");
    assert!(last(&err).starts_with("one-unit: can't tell, lone/src/new.rs changed and nothing compiled it"), "{err}");
    let (code, err) = ws.affected(&[&ignored[..], &["--ignore", "lone/src/new.rs"]].concat());
    assert_eq!(code, Some(0), "{err}");

    // A step that fails is still a failure, and a file that is gone has nothing left to compile.
    ws.write("lone/src/lib.rs", "#[test]\nfn breaks() {\n    panic!()\n}\n");
    assert_eq!(ws.affected(&["main"]).0, Some(1));
    ws.reset();
    fs::remove_file(ws.dir.join("lone/src/stray.rs")).unwrap();
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(0), "{err}");
}

#[test]
fn affected_finds_every_source_file_a_target_compiled() {
    // The workspace is `rust/`, and cargo runs rustc elsewhere for `peer`, a member outside it.
    let ws = Ws::below("read", "rust");
    ws.write("Cargo.toml", "[workspace]\nmembers = [\"base\", \"app\", \"lone\", \"../peer\"]\nresolver = \"3\"\n");
    ws.write("/peer/Cargo.toml", "[package]\nname = \"peer\"\nversion = \"0.0.0\"\nedition = \"2024\"\nworkspace = \"../rust\"\n");
    let files = [
        ("/peer/src/lib.rs", "mod deep;\n"),
        ("/peer/src/deep.rs", ""),
        ("lone/build.rs", "mod build_help;\n\nfn main() {}\n"),
        ("lone/build_help.rs", ""),
        ("lone/src/lib.rs", "#[path = \"../shared/with space.rs\"]\nmod shared;\nmod link;\n"),
        ("lone/shared/with space.rs", ""),
        ("lone/shared/linked.rs", ""),
        ("lone/src/main.rs", "fn main() {}\n"),
        ("lone/tests/it.rs", "mod common;\n"),
        ("lone/tests/common/mod.rs", ""),
        ("lone/examples/ex.rs", "fn main() {}\n"),
        ("lone/benches/speed.rs", "fn main() {}\n"),
    ];
    for (file, text) in files {
        ws.write(file, text);
    }
    std::os::unix::fs::symlink("../shared/linked.rs", ws.dir.join("rust/lone/src/link.rs")).unwrap();
    ws.lock();
    ws.commit("every kind of target");
    for (file, text) in files {
        ws.write(file, &format!("{text}// x\n"));
    }
    // The second time there is nothing to build.
    for _ in 0..2 {
        let (code, err) = ws.affected_in("rust", &["main"]);
        assert_eq!(code, Some(0), "{err}");
        assert!(last(&err).starts_with("one-unit: passed: affected main: clippy and test lone, peer ("), "{err}");
    }
}

/// A test that leaves the tree dirty: a tracked file that the next commit changes, and a new one.
const WORKS: &str = r#"
#[test]
fn works() {
    assert!(["GIT_DIR", "GIT_INDEX_FILE"].iter().all(|var| std::env::var_os(var).is_none()));
    assert!(!std::path::Path::new("made").exists());
    std::fs::write("made", "").unwrap();
    std::fs::write("src/lib.rs", "changed by the test").unwrap();
}
"#;
const BREAKS: &str = "#[test]\nfn works() {\n    panic!(\"it broke\");\n}\n";
const NO_TEST: &str = "";
const UNBUILT: &str = "pub fn f( {";

impl Ws {
    /// A branch `name` from the first commit, with one commit for each: its subject, and `base/src/lib.rs`.
    fn branch(&self, name: &str, commits: &[(&str, &str)]) {
        self.git(&["checkout", "--quiet", "-B", name, "first"]);
        for (subject, lib) in commits {
            self.write("base/src/lib.rs", &format!("// {subject}\n{lib}"));
            self.commit(subject);
        }
    }

    fn range(&self, range: &str) -> (Option<i32>, String) {
        self.range_with(".", &["base", "works", "--range", range], &[])
    }

    fn range_with(&self, cwd: &str, args: &[&str], env: &[(&str, &str)]) -> (Option<i32>, String) {
        self.one_unit(cwd, &[&["test"], args].concat(), &[&[("TMPDIR", self.tmp().to_str().unwrap())], env].concat())
    }

    /// A `TMPDIR` of its own, behind a symlink as it is on macOS.
    fn tmp(&self) -> PathBuf {
        let (real, link) = (self.root.join("real-tmp"), self.root.join("tmp"));
        if !link.exists() {
            fs::create_dir_all(&real).unwrap();
            std::os::unix::fs::symlink(&real, &link).unwrap();
        }
        link
    }

    /// Where the runs so far had their worktree: each left its lock file beside it.
    fn worktrees(&self) -> Vec<PathBuf> {
        let files = fs::read_dir(self.tmp().canonicalize().unwrap()).unwrap().map(|entry| entry.unwrap().path());
        files.filter(|path| path.extension().is_some_and(|e| e == "lock")).map(|path| path.with_extension("")).collect()
    }

    fn short(&self, rev: &str) -> String {
        self.git(&["rev-parse", "--short", rev]).trim().to_owned()
    }

    /// What `--range` has to leave as it was.
    fn state(&self) -> String {
        [
            &["rev-parse", "HEAD"][..],
            &["symbolic-ref", "HEAD"],
            &["ls-files", "--stage"],
            &["status", "--porcelain"],
            &["diff"],
            &["worktree", "list", "--porcelain"],
        ]
        .map(|args| self.git(args))
        .concat()
    }
}

/// Each commit's line, as its subject and its verdict.
fn walked(stderr: &str) -> Vec<(&str, &str)> {
    let lines = stderr.lines().filter_map(|l| l.strip_prefix("one-unit: ")?.split_once(" s) "));
    lines.map(|(says, subject)| (subject, says.split_once(' ').unwrap().1.split(" (").next().unwrap())).collect()
}

#[test]
fn range_names_the_first_commit_that_fails() {
    let ws = Ws::new("range-fails");
    ws.git(&["tag", "first"]);
    let pass = "passed";

    ws.branch("broken", &[("one", WORKS), ("two", WORKS), ("three", BREAKS), ("four", WORKS)]);
    let (code, err) = ws.range("broken~3..broken");
    assert_eq!(code, Some(1), "{err}");
    assert_eq!(walked(&err), [("one", pass), ("two", pass), ("three", "FAILED")], "{err}");
    let (bad, good) = (ws.short("broken~1"), ws.short("broken~2"));
    assert!(last(&err).starts_with(&format!("one-unit: FAILED: base works: first at {bad}, passed at {good} (")), "{err}");
    assert_eq!(err.matches("Compiling").count(), 1, "only the output of the commit that fails: {err}");

    // Up to HEAD, which is past a commit that doesn't build.
    ws.branch("gap", &[("one", WORKS), ("two", UNBUILT), ("three", BREAKS)]);
    let (code, err) = ws.range("gap~2..");
    assert_eq!(code, Some(1), "{err}");
    let unbuilt = "can't tell, the test didn't build or its target doesn't exist";
    assert_eq!(walked(&err), [("one", pass), ("two", unbuilt), ("three", "FAILED")], "{err}");
    let says = format!("first at {}, last passed at {}; 1 between can't tell", ws.short("gap"), ws.short("gap~2"));
    assert!(last(&err).contains(&says), "{err}");

    ws.branch("new", &[("one", NO_TEST), ("two", BREAKS)]);
    let (code, err) = ws.range("new~1..new");
    assert_eq!(code, Some(1), "{err}");
    assert_eq!(walked(&err), [("one", "can't tell, no test has that exact name"), ("two", "FAILED")], "{err}");
    let says = format!("first at {}, and the test is new there: {} doesn't have it", ws.short("new"), ws.short("new~1"));
    assert!(last(&err).contains(&says), "{err}");
}

#[test]
fn range_without_a_failure_passes_only_with_an_answer_at_the_end() {
    let ws = Ws::new("range-passes");
    ws.git(&["tag", "first"]);

    ws.branch("fine", &[("one", WORKS), ("two", WORKS)]);
    let (code, err) = ws.range("fine~1..fine");
    assert_eq!(code, Some(0), "{err}");
    assert!(last(&err).starts_with("one-unit: passed: base works: at every commit up to "), "{err}");
    assert!(!err.contains("Compiling"), "{err}");

    ws.branch("gone", &[("one", WORKS), ("two", NO_TEST)]);
    let (code, err) = ws.range("gone~1..gone");
    assert_eq!(code, Some(125), "{err}");
    assert!(last(&err).contains("has no answer at"), "{err}");

    ws.branch("old", &[("one", BREAKS), ("two", WORKS)]);
    let (code, err) = ws.range("old~1..old");
    assert_eq!(code, Some(125), "{err}");
    assert_eq!(walked(&err), [("one", "FAILED")], "{err}");
    assert!(last(&err).contains(&format!("already fails at {}", ws.short("old~1"))), "{err}");

    // Nobody reads it, as after `2>&1 | head -1`.
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let tmp = ws.tmp();
    let mut cmd = ws.command(".", &["test", "base", "works", "--range", "old~1..old"], &[("TMPDIR", tmp.to_str().unwrap())]);
    assert_eq!(cmd.stderr(writer).status().unwrap().code(), Some(125));
}

#[test]
fn range_walks_first_parents_from_where_it_was_started() {
    let ws = Ws::new("range-merge");
    ws.git(&["tag", "first"]);
    ws.branch("side", &[("on side", BREAKS)]);
    ws.branch("trunk", &[("one", WORKS)]);
    ws.write("lone/inner/new.txt", "");
    ws.commit("two");
    ws.git(&["merge", "--quiet", "--strategy=ours", "--message", "merge", "side"]);

    // Cargo looks for the workspace from there up.
    let (code, err) = ws.range_with("lone/inner", &["base", "works", "--range", "trunk~2..trunk"], &[]);
    assert_eq!(code, Some(0), "{err}");
    let missing = "can't tell, it doesn't have this directory";
    assert_eq!(walked(&err), [("one", missing), ("two", "passed"), ("merge", "passed")], "{err}");
    assert!(last(&err).contains("no commit before it fails; 1 can't tell"), "{err}");

    // An ancestor, but what comes after it in the list isn't what followed it.
    let (code, err) = ws.range("side..trunk");
    assert_eq!(code, Some(125), "{err}");
    assert!(last(&err).contains("side isn't a first-parent ancestor of trunk"), "{err}");
}

#[test]
fn range_cant_tell_without_a_range() {
    let ws = Ws::new("range-unknown");
    ws.git(&["tag", "first"]);
    ws.branch("other", &[("other", WORKS)]);
    ws.branch("fine", &[("one", WORKS), ("two", WORKS)]);
    for (range, code, says) in [
        ("no-such..fine", 125, "no such commit: no-such"),
        ("fine~1..no-such", 125, "no such commit: no-such"),
        ("other..fine", 125, "other isn't a first-parent ancestor of fine"),
        ("fine..fine~1", 125, "fine isn't a first-parent ancestor of fine~1"),
        ("fine..", 125, "fine and HEAD are the same commit"),
        ("fine~1...fine", 2, ""),
        ("..fine", 2, ""),
        ("fine", 2, ""),
        ("fine~1..--all", 2, ""),
    ] {
        let (got, err) = ws.range(range);
        assert_eq!(got, Some(code), "{range}: {err}");
        assert!(err.contains(says), "{range}: {err}");
        assert_eq!(walked(&err), [], "{range}: {err}");
    }

    // These would lead every commit to the same tree.
    for flag in [&["--manifest-path", "Cargo.toml"][..], &["--manifest-path=/x/Cargo.toml"], &["--target-dir", "x"], &["--target-dir=x"]] {
        let (code, err) = ws.range_with(".", &[&["base", "works", "--range", "fine~1..fine", "--"], flag].concat(), &[]);
        assert_eq!(code, Some(2), "{flag:?}: {err}");
        assert!(err.contains("start one-unit in the directory you want"), "{flag:?}: {err}");
    }
    let (code, err) = ws.range_with(".", &["no-such-crate", "works", "--", "--manifest-path", "Cargo.toml"], &[]);
    assert_eq!(code, Some(125), "without --range it's cargo's: {err}");
}

#[test]
fn range_leaves_the_checkout_as_it_was() {
    let ws = Ws::new("range-unchanged");
    ws.git(&["tag", "first"]);
    ws.branch("broken", &[("one", WORKS), ("two", WORKS), ("three", BREAKS)]);
    let hook = ws.dir.join(".git/hooks/post-checkout");
    fs::create_dir_all(hook.parent().unwrap()).unwrap();
    fs::write(&hook, "#!/bin/sh\n: > \"$HOOKED\"\n").unwrap();
    fs::set_permissions(&hook, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let hooked = ws.root.join("hooked");

    ws.write("app/src/lib.rs", "// staged\n");
    ws.git(&["add", "app"]);
    ws.write("base/src/lib.rs", "// unstaged\n");
    ws.write("lone/new.txt", "untracked\n");
    let before = ws.state();
    // As in a hook, where git names the repository and the index in the environment.
    let (git, index) = (ws.dir.join(".git"), ws.dir.join(".git/index"));
    let in_hook = [("GIT_DIR", git.to_str().unwrap()), ("GIT_INDEX_FILE", index.to_str().unwrap())];
    for (range, want, env) in [("broken~2..broken", 1, &in_hook[..]), ("broken~2..broken~1", 0, &[])] {
        let env = [&[("HOOKED", hooked.to_str().unwrap())], env].concat();
        let (code, err) = ws.range_with(".", &["base", "works", "--range", range], &env);
        assert_eq!(code, Some(want), "{err}");
        assert_eq!(ws.state(), before, "{range}");
    }
    assert!(!hooked.exists(), "the user's hook ran");
    assert!(ws.target.join("one-unit-range/debug").exists());
    assert!(!ws.target.join("debug").exists(), "it built into the checkout's own folder");
}

#[test]
fn range_builds_every_commit_from_its_own_files() {
    let ws = Ws::new("range-stale");
    ws.git(&["tag", "first"]);

    // In both, no file that cargo looks at is newer in the culprit.
    let lists = "#[test]\nfn works() {\n    assert_eq!(env!(\"COUNT\"), \"2\");\n}\n";
    ws.git(&["checkout", "--quiet", "-B", "list"]);
    let script = "fn main() {\n    println!(\"cargo::rustc-env=COUNT={}\", std::fs::read_dir(\"list\").unwrap().count());\n}\n";
    ws.write("base/build.rs", script);
    ws.write("base/list/a", "");
    ws.write("base/list/b", "");
    ws.write("base/src/lib.rs", lists);
    ws.commit("good");
    fs::remove_file(ws.dir.join("base/list/b")).unwrap();
    ws.commit("culprit");
    ws.write("base/src/lib.rs", &format!("// x\n{lists}"));
    ws.commit("innocent");

    let links = "mod imp;\n\n#[test]\nfn works() {\n    assert_eq!(imp::N, 1);\n}\n";
    let link = ws.dir.join("base/src/imp.rs");
    ws.git(&["checkout", "--quiet", "-B", "link", "first"]);
    ws.write("base/src/one.rs", "pub const N: u32 = 1;\n");
    ws.write("base/src/two.rs", "pub const N: u32 = 2;\n");
    std::os::unix::fs::symlink("one.rs", &link).unwrap();
    ws.write("base/src/lib.rs", links);
    ws.commit("good");
    fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink("two.rs", &link).unwrap();
    ws.commit("culprit");
    ws.write("base/src/lib.rs", &format!("// x\n{links}"));
    ws.commit("innocent");

    for range in ["list~2..list", "link~2..link~1"] {
        let (code, err) = ws.range(range);
        assert_eq!(walked(&err), [("good", "passed"), ("culprit", "FAILED")], "{range}: {err}");
        assert_eq!(code, Some(1), "{range}: {err}");
    }
}

#[test]
fn range_keeps_nothing_a_test_left() {
    let ws = Ws::new("range-fresh");
    // After it, git in the worktree would act on the repository above it, or on the one it names.
    let it = r#"
#[test]
fn works() {
    std::fs::create_dir(concat!(env!("CARGO_TARGET_TMPDIR"), "/made")).unwrap();
    std::fs::remove_file("../.git").unwrap();
    if let Ok(git) = std::env::var("LEADS_TO") {
        std::fs::write("../.git", format!("gitdir: {git}\n")).unwrap();
    }
}
"#;
    ws.write("base/tests/it.rs", it);
    ws.commit("one");
    ws.write("README.md", "x\n");
    ws.commit("two");
    ws.write("app/src/lib.rs", "// staged\n");
    ws.git(&["add", "app"]);
    ws.write("lone/new.txt", "untracked\n");
    let before = ws.state();

    let rustc = Command::new("rustc").arg("-vV").output().expect("run rustc");
    let version = String::from_utf8(rustc.stdout).unwrap();
    let host = version.lines().find_map(|l| l.strip_prefix("host: ")).unwrap();
    let (git, elsewhere) = (ws.dir.join(".git"), ws.root.join("elsewhere"));
    // In the checkout, where `.gitignore` hides it.
    let tmp = ws.dir.join("tmp.log");
    fs::create_dir(&tmp).unwrap();
    let args = ["base::it", "works", "--range", "main~1..main", "--"];
    let tmp = ("TMPDIR", tmp.to_str().unwrap());
    let other = [tmp, ("LEADS_TO", git.to_str().unwrap()), ("CARGO_BUILD_BUILD_DIR", elsewhere.to_str().unwrap())];
    // With a target, cargo has the test's directory in another place.
    for (target, env) in [(&[][..], &[tmp][..]), (&["--target", host], &other)] {
        let (code, err) = ws.range_with(".", &[&args, target].concat(), env);
        assert_eq!(code, Some(0), "{target:?}: {err}");
        assert_eq!(ws.state(), before, "{target:?}");
    }
    assert!(!elsewhere.exists(), "it built into the user's build folder");
}

#[test]
fn range_shares_no_worktree_and_replaces_only_its_own() {
    let ws = Ws::new("range-leftover");
    ws.git(&["tag", "first"]);
    ws.branch("fine", &[("one", WORKS), ("two", WORKS)]);
    // No commit has this directory, so nothing is built.
    ws.write("new/x", "");
    let range = |cwd: &str, env: &[(&str, &str)]| {
        let (code, err) = ws.range_with(cwd, &["base", "works", "--range", "fine~1..fine"], env);
        assert_eq!(code, Some(125), "{err}");
        err
    };
    let ended = "has no answer at";
    let list = ws.git(&["worktree", "list"]);
    assert!(last(&range("new", &[])).contains(ended));
    let [dir] = &ws.worktrees()[..] else { panic!("{:?}", ws.worktrees()) };
    assert!(!dir.exists(), "{}", dir.display());

    // Killed while git added it, while it was being removed, and after.
    let leave = || ws.git(&["worktree", "add", "--quiet", "--detach", "--lock", dir.to_str().unwrap(), "first"]);
    for left in ["locked", "without .git", "nothing"] {
        leave();
        match left {
            "without .git" => fs::remove_file(dir.join(".git")).unwrap(),
            "nothing" => fs::remove_dir_all(dir).unwrap(),
            _ => {}
        }
        let err = range("new", &[]);
        assert!(last(&err).contains(ended), "{left}: {err}");
        assert!(!dir.exists(), "{left}");
        assert_eq!(ws.git(&["worktree", "list"]), list, "{left}");
    }

    // A test left what can't be removed.
    leave();
    let mode = |mode| fs::set_permissions(dir.join("base"), std::os::unix::fs::PermissionsExt::from_mode(mode)).unwrap();
    mode(0o555);
    // Root writes where the mode says no: with nothing read-only, there is nothing to leave behind.
    let read_only = fs::write(dir.join("base/probe"), "").is_err();
    if read_only {
        let err = range("new", &[]);
        mode(0o755);
        assert!(last(&err).contains(dir.to_str().unwrap()), "{err}");
    } else {
        mode(0o755);
        fs::remove_file(dir.join("base/probe")).unwrap();
        eprintln!("skipped the read-only leftover: this user can write to a directory with mode 0o555 (root)");
    }
    assert!(last(&range("new", &[])).contains(ended));

    // Another run has the build folder; or had it, and `cargo clean` took its lock file away.
    for path in [ws.target.join("one-unit-range/one-unit.lock"), dir.with_extension("lock")] {
        let lock = fs::File::open(&path).unwrap();
        lock.lock().unwrap();
        let err = range("new", &[]);
        assert!(last(&err).contains("another --range run"), "{}: {err}", path.display());
    }

    fs::create_dir_all(dir).unwrap();
    fs::write(dir.join("mine"), "").unwrap();
    let err = range("new", &[]);
    assert!(last(&err).contains("is in the way"), "{err}");
    assert!(dir.join("mine").exists());

    // Another checkout of the same repository can be running at the same time.
    let (linked, target) = (ws.root.join("linked"), ws.root.join("linked-target"));
    ws.git(&["worktree", "add", "--quiet", "--detach", linked.to_str().unwrap(), "first"]);
    fs::create_dir(linked.join("new")).unwrap();
    let err = range(linked.join("new").to_str().unwrap(), &[("CARGO_TARGET_DIR", target.to_str().unwrap())]);
    assert!(last(&err).contains(ended), "{err}");
    assert_eq!(ws.worktrees().len(), 2);
}

/// Each test says what it needs of the others in its process. `pid_*` leave a file named after their process.
const TOGETHER: &str = r#"
#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    fn leave_pid() {
        std::fs::write(format!("{}.pid", std::process::id()), "").unwrap();
    }
    #[test]
    fn pid_a() {
        leave_pid();
    }
    #[test]
    fn pid_b() {
        leave_pid();
    }
    #[test]
    #[should_panic]
    fn panics() {
        panic!();
    }
    #[test]
    #[ignore = "on purpose"]
    fn ignored() {}
    #[test]
    fn fails() {
        panic!("it broke");
    }
    #[test]
    fn aborts() {
        std::process::abort();
    }

    static TRIPPED: AtomicBool = AtomicBool::new(false);
    #[test]
    fn trips_a() {
        assert!(!TRIPPED.swap(true, Ordering::SeqCst));
    }
    #[test]
    fn trips_b() {
        assert!(!TRIPPED.swap(true, Ordering::SeqCst));
    }

    static DYING: AtomicBool = AtomicBool::new(false);
    fn die_second() {
        if DYING.swap(true, Ordering::SeqCst) {
            std::process::abort();
        }
    }
    #[test]
    fn dies_a() {
        die_second();
    }
    #[test]
    fn dies_b() {
        die_second();
    }

    // Runs a harness whose summary is the last one.
    #[test]
    fn nested_exit() {
        let mut nested = std::process::Command::new(std::env::current_exe().unwrap());
        nested.args(["--exact", "tests::pid_a", "tests::pid_b"]).status().unwrap();
        std::process::exit(0);
    }

    // No stdin, and a pipe for stderr.
    #[test]
    fn plain_io() {
        use std::os::{fd::AsFd, unix::fs::FileTypeExt};
        assert_eq!(std::io::read_to_string(std::io::stdin()).unwrap(), "");
        let stderr = std::fs::File::from(std::io::stderr().as_fd().try_clone_to_owned().unwrap());
        assert!(stderr.metadata().unwrap().file_type().is_fifo());
    }

    // The process it leaves holds stdout and stderr until the file `done` exists, or for a minute.
    fn leave_process() {
        let wait = "for i in $(seq 600); do test -e done && exit; sleep 0.1; done; touch late";
        std::process::Command::new("sh").args(["-c", wait]).spawn().unwrap();
    }
    #[test]
    fn leaks() {
        leave_process();
    }
    #[test]
    fn leaks_and_fails() {
        leave_process();
        panic!("on purpose");
    }
}
"#;

impl Ws {
    fn with_together(name: &str) -> Self {
        let ws = Self::new(name);
        ws.write("base/src/lib.rs", TOGETHER);
        ws
    }

    /// `one-unit test` with this on stdin: the exit code, stderr and stdout.
    fn list(&self, args: &[&str], stdin: &[u8]) -> (Option<i32>, String, String) {
        let file = self.root.join("stdin");
        fs::write(&file, stdin).unwrap();
        let mut cmd = self.command(".", &[&["test"], args].concat(), &[]);
        let out = cmd.stdin(Stdio::from(fs::File::open(file).unwrap())).output().expect("run one-unit");
        let text = |bytes| String::from_utf8_lossy(bytes).into_owned();
        (out.status.code(), text(&out.stderr), text(&out.stdout))
    }
}

/// What the tool itself said, without the times.
fn said(stderr: &str) -> Vec<&str> {
    stderr
        .lines()
        .filter_map(|l| l.strip_prefix("one-unit: "))
        .map(|l| if l.ends_with(" s)") { l.rsplit_once(" (").unwrap().0 } else { l })
        .collect()
}

#[test]
fn several_tests_share_a_process_and_each_has_to_pass() {
    let ws = Ws::with_together("list-names");
    let test = |names: &str| {
        let names: Vec<_> = names.split(' ').map(|name| format!("tests::{name}")).collect();
        let args: Vec<_> = ["base"].into_iter().chain(names.iter().map(String::as_str)).collect();
        let (code, err, _) = ws.list(&args, b"");
        (code, err)
    };

    let (code, err) = test("pid_a pid_b pid_a panics");
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(said(&err), ["passed: base, 3 tests"], "{err}");
    let files = fs::read_dir(ws.dir.join("base")).unwrap().map(|entry| entry.unwrap().path());
    assert_eq!(files.filter(|path| path.extension().is_some_and(|e| e == "pid")).count(), 1, "they ran in more than one process");

    let missing = "base tests::nope: can't tell, no test has that exact name";
    let (code, err) = test("pid_a nope pid_b");
    assert_eq!(code, Some(125), "{err}");
    assert_eq!(said(&err), [missing, "can't tell, not every test ran: base, 3 tests"], "{err}");

    let (code, err) = test("pid_a ignored nope");
    assert_eq!(code, Some(125), "{err}");
    let ignored = "base tests::ignored: can't tell, the test is ignored";
    assert_eq!(said(&err), [ignored, missing, "can't tell, not every test ran: base, 3 tests"], "{err}");
}

#[test]
fn a_failure_with_others_is_tried_again_alone() {
    let ws = Ws::with_together("list-alone");
    let test = |names: &[&str]| {
        let (code, err, _) = ws.list(&[&["base"], names].concat(), b"");
        assert_eq!(code, Some(1), "{err}");
        err
    };

    // A name that matches nothing is told after a failure too.
    let err = test(&["tests::pid_a", "tests::panics", "tests::fails", "tests::nope"]);
    let missing = "base tests::nope: can't tell, no test has that exact name";
    assert_eq!(said(&err), ["base tests::fails: fails alone too", missing, "FAILED: base, 4 tests"], "{err}");

    // Whichever runs second.
    let err = test(&["tests::trips_a", "tests::trips_b"]);
    let [note, end] = said(&err)[..] else { panic!("{err}") };
    assert!(note.starts_with("base tests::trips_") && note.ends_with(": only fails together with others"), "{err}");
    assert_eq!(end, "FAILED: base, 2 tests");

    // It leaves no summary, and perhaps no line for the other one.
    let err = test(&["tests::aborts", "tests::pid_a"]);
    assert_eq!(said(&err)[0], "base tests::aborts: fails alone too", "{err}");

    let err = test(&["tests::dies_a", "tests::dies_b"]);
    let [note, end] = said(&err)[..] else { panic!("{err}") };
    assert!(note.starts_with("base: the process died; ") && note.ends_with(" of 2 tests had no result there and pass alone"), "{err}");
    assert_eq!(end, "FAILED: base, 2 tests");

    // A cargo that is gone after the first run: not being able to look again doesn't undo the failure.
    let fake = ws.root.join("cargo");
    fs::write(&fake, "#!/bin/sh\nrm \"$0\"\nexec \"$REAL_CARGO\" \"$@\"\n").unwrap();
    fs::set_permissions(&fake, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let real = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let env = [("CARGO", fake.to_str().unwrap()), ("REAL_CARGO", &real)];
    let (code, err) = ws.one_unit(".", &["test", "base", "tests::trips_a", "tests::trips_b"], &env);
    assert_eq!(code, Some(1), "{err}");
    assert!(said(&err)[0].starts_with("base: can't run its tests again: "), "{err}");
}

#[test]
fn a_flag_for_the_harness_never_stands_in_for_a_test() {
    let ws = Ws::with_together("list-flags");
    let (a, b, nope) = ("tests::pid_a", "tests::pid_b", "tests::nope");
    let refused = "after the second `--` is neither a flag nor a flag's value";
    let left_out = "base tests::pid_a: can't tell, a flag after the second `--` left it out";
    let unnamed = "base: 1 of 2 tests failed there and pass alone; the output doesn't name them";
    for (args, code, says) in [
        // Each would run as many tests as were named.
        (&[a, nope, "--", "--", b][..], 2, refused),
        (&[nope, "--", "--", "--nocapture", a], 2, refused),
        (&[a, nope, "--", b], 125, "unexpected argument"),
        (&[nope, "--", a], 125, "unexpected argument"),
        (&[a, b, "--", "--", "--exact", "--skip", nope, "--test-threads=1"], 0, "passed: base, 2 tests"),
        (&[a, b, "--", "--", "--skip", a], 125, left_out),
        (&[a, "tests::ignored", "--", "--", "--ignored"], 125, left_out),
        // This one leaves no line that names a test.
        (&["tests::trips_a", "tests::trips_b", "--", "--", "-q"], 1, unnamed),
    ] {
        let (got, err, _) = ws.list(&[&["base"], args].concat(), b"");
        assert_eq!(got, Some(code), "{args:?}: {err}");
        assert!(err.contains(says), "{args:?}: {err}");
    }
}

#[test]
fn a_summary_that_a_test_caused_is_not_the_answer() {
    let ws = Ws::with_together("list-nested");
    for names in [&["tests::nested_exit"][..], &["tests::nested_exit", "tests::panics"]] {
        let args = [&["base"], names, &["--", "--", "--test-threads=1"]].concat();
        let (code, err, _) = ws.list(&args, b"");
        assert_eq!(code, Some(125), "{err}");
        assert!(last(&err).contains("the last summary isn't the test harness's own"), "{err}");
    }
    // This one only prints a line like the harness's first.
    let (code, line) = one_unit(&["test", "fixture::other", "counts_for_itself", "--", "--", "--show-output"]);
    assert_eq!(code, Some(0), "{line}");
}

/// What "only fails together with others" says has to be the only difference.
#[test]
fn several_tests_run_as_each_would_again_alone() {
    let ws = Ws::with_together("list-io");
    let input = ws.root.join("input");
    fs::write(&input, "something\n").unwrap();
    let mut cmd = ws.command(".", &["test", "base", "tests::plain_io", "tests::pid_a"], &[]);
    let stderr = ws.root.join("stderr");
    cmd.stdin(fs::File::open(input).unwrap()).stderr(fs::File::create(&stderr).unwrap());
    let code = cmd.output().expect("run one-unit").status.code();
    let err = fs::read_to_string(stderr).unwrap();
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(said(&err), ["passed: base, 2 tests"], "{err}");
    assert!(err.contains("Compiling"), "cargo's own output is passed through: {err}");
}

#[test]
fn a_list_does_not_wait_for_a_process_that_a_test_left() {
    let ws = Ws::with_together("list-leak");
    ws.write("lone/src/lib.rs", "#[test]\nfn works() {}\n");
    // One test alone is not in it: that one waits, as `cargo test ... | cat` does.
    for (args, stdin, code) in [
        (&["base", "tests::leaks", "tests::pid_a"][..], &b""[..], 0),
        (&["base", "tests::leaks", "tests::leaks_and_fails"], b"", 1),
        (&["-"], b"base tests::leaks\nbase tests::pid_a\nlone works\n", 0),
        (&["-"], b"base tests::leaks_and_fails\nbase tests::pid_a\nlone works\n", 1),
    ] {
        let (got, err, out) = ws.list(args, stdin);
        assert_eq!(got, Some(code), "{args:?}: {err}");
        // All of the harness's output is there, to its last line.
        assert!(out.contains("\ntest result: ") && out.ends_with("s\n\n"), "{args:?}: {out}");
        assert!(!out.contains("one-unit-") && !err.contains("one-unit-"), "{args:?}: {out}{err}");
    }
    assert!(!ws.dir.join("base/late").exists(), "it waited");
    fs::write(ws.dir.join("base/done"), "").unwrap();
}

#[test]
fn nobody_reading_the_output_does_not_change_the_answer() {
    let ws = Ws::with_together("list-unread");
    for (names, code) in
        [(&["tests::pid_a"][..], 0), (&["tests::fails"], 1), (&["tests::pid_a", "tests::pid_b"], 0), (&["tests::pid_a", "tests::fails"], 1)]
    {
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let mut cmd = ws.command(".", &[&["test", "base"], names].concat(), &[]);
        let out = cmd.stdout(writer).stderr(Stdio::piped()).spawn().unwrap().wait_with_output().unwrap();
        assert_eq!(out.status.code(), Some(code), "{names:?}: {}", String::from_utf8_lossy(&out.stderr));
    }
}

#[test]
fn every_unit_of_a_list_runs_and_the_worst_one_is_the_answer() {
    let ws = Ws::with_together("list-units");
    ws.write("lone/src/lib.rs", "#[test]\nfn works() {\n    println!(\"lone ran\");\n}\n");
    let list = |list: &str| ws.list(&["-", "--jobs", "1", "--", "--", "--nocapture"], list.as_bytes());

    // `base` runs first.
    let (code, err, out) = list("lone works\n\nbase tests::fails\n  base   tests::fails\r\n");
    assert_eq!(code, Some(1), "{err}");
    let failed = "FAILED: base tests::fails";
    assert_eq!(said(&err), [failed, "passed: lone works", "FAILED: 2 tests in 2 units; units that failed: 1"], "{err}");
    assert!(out.contains("lone ran"), "{out}");

    let (code, err, _) = list("base tests::nope\nlone works\n");
    assert_eq!(code, Some(125), "{err}");
    let unknown = "can't tell, no test has that exact name: base tests::nope";
    let total = "can't tell, not every test ran: 2 tests in 2 units; units that can't tell: 1";
    assert_eq!(said(&err), [unknown, "passed: lone works", total], "{err}");

    let (code, err, _) = list("base tests::fails\nlone nope\n");
    assert_eq!(code, Some(1), "{err}");
    assert_eq!(said(&err)[2], "FAILED: 2 tests in 2 units; units that failed: 1, that can't tell: 1", "{err}");

    let (code, err, _) = list("base tests::pid_a\nno-such-crate works\n");
    assert_eq!(code, Some(125), "{err}");

    // One unit and one test: as when they are named.
    let (code, err, _) = list("lone works\nlone works\n");
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(said(&err), ["passed: lone works"], "{err}");
}

#[test]
fn a_list_has_to_name_tests() {
    let ws = Ws::new("list-input");
    let (one, range) = (b"base adds\n", "HEAD~1..HEAD");
    for (args, stdin, code, says) in [
        (&["-"][..], &b"base adds\nlone\n"[..], 2, "line 2, `lone`"),
        (&["-"], b"base adds twice\n", 2, "line 1, `base adds twice`"),
        (&["-"], b"base --ignored\n", 2, "line 1, `base --ignored`"),
        (&["-"], b"", 125, "stdin names no test"),
        (&["-"], b"\n \n", 125, "stdin names no test"),
        (&["-"], b"base \xff\n", 125, "can't read the tests from stdin"),
        (&["-", "adds"], one, 2, "it takes no name"),
        (&["-", "--range", range], one, 2, "no --range"),
        (&["base", "adds", "more", "--range", range], b"", 2, "--range takes one test"),
        (&["base"], b"", 2, "name at least one test"),
        (&["base", "adds", "--jobs", "0"], b"", 2, "--jobs"),
        (&["base", "adds", "--jobs", "1", "--range", range], b"", 2, "cannot be used with"),
    ] {
        let (got, err, _) = ws.list(args, stdin);
        assert_eq!(got, Some(code), "{args:?}: {err}");
        assert!(err.contains(says), "{args:?}: {err}");
        assert!(!err.contains("Compiling"), "{args:?}: {err}");
    }
}

#[test]
fn units_run_at_the_same_time_up_to_the_number_of_jobs() {
    let ws = Ws::new("list-jobs");
    // `meets` waits for the other unit's; `apart` fails when the other unit's is running.
    let lib = |me: &str, other: &str| {
        format!(
            r#"
use std::time::{{Duration, Instant}};
#[test]
fn meets() {{
    std::fs::write("../{me}.met", "").unwrap();
    let start = Instant::now();
    while !std::path::Path::new("../{other}.met").exists() {{
        assert!(start.elapsed() < Duration::from_secs(15), "alone");
        std::thread::sleep(Duration::from_millis(5));
    }}
}}
#[test]
fn apart() {{
    std::fs::create_dir("../busy").unwrap();
    std::thread::sleep(Duration::from_millis(500));
    std::fs::remove_dir("../busy").unwrap();
}}
"#
        )
    };
    ws.write("base/src/lib.rs", &lib("base", "lone"));
    ws.write("lone/src/lib.rs", &lib("lone", "base"));

    let (code, err, out) = ws.list(&["-", "--jobs", "2"], b"base meets\nlone meets\n");
    assert_eq!(code, Some(0), "{err}{out}");
    // Both were running, and neither's output is inside the other's.
    let lines: Vec<_> = out.lines().filter_map(|l| l.split_once(' ')).map(|(first, _)| first).collect();
    assert_eq!(lines, ["running", "test", "test", "running", "test", "test"], "{out}");

    let (code, err, out) = ws.list(&["-", "--jobs", "1"], b"base apart\nlone apart\n");
    assert_eq!(code, Some(0), "{err}{out}");
}

#[test]
fn license_is_one_choice_everywhere() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let read = |f: &str| fs::read_to_string(root.join(f)).expect(f);
    assert!(read("Cargo.toml").contains("license = \"FSL-1.1-ALv2\""));
    assert!(read("README.md").contains("FSL-1.1-ALv2"));
    assert!(read("LICENSE-FSL.md").contains("Copyright 2026 Jason Pearson"));
    for old in ["LICENSE-MIT", "LICENSE-APACHE"] {
        assert!(!root.join(old).exists(), "{old} must not exist");
    }
}

fn run_dir(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("run").join(name);
    drop(fs::remove_dir_all(&dir));
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// one-unit, as a user runs it: the exit code, stdout and stderr.
fn checked(dir: &Path, args: &[&str]) -> (Option<i32>, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_one-unit"))
        .args(args)
        .current_dir(dir)
        .env_remove("GITHUB_ACTIONS")
        .output()
        .expect("run one-unit");
    (out.status.code(), String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned())
}

/// Whether the process is there, without waiting on time.
fn alive(pid: u32) -> bool {
    Command::new("kill").args(["-0", &pid.to_string()]).stderr(Stdio::null()).status().is_ok_and(|status| status.success())
}

/// Waits for `done`, up to a few seconds that only a hang would use.
fn until(done: impl Fn() -> bool) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !done() {
        assert!(std::time::Instant::now() < deadline, "still not there after 10 s");
        std::thread::park_timeout(std::time::Duration::from_millis(20));
    }
}

#[test]
fn run_reports_every_check_in_the_order_given() {
    let dir = run_dir("order");
    let (code, out, err) = checked(&dir, &["run", "--parallel", "slow=sh -c 'sleep 0.2; echo slow-out'", "fast=echo fast-out"]);
    assert_eq!(code, Some(0), "{out}{err}");
    let at = |what: &str| out.find(what).unwrap_or_else(|| panic!("{what} missing: {out}"));
    assert!(at("== slow: ok") < at("slow-out"), "{out}");
    assert!(at("slow-out") < at("== fast: ok"), "the order given, not the order finished: {out}");
    assert!(at("== fast: ok") < at("fast-out"), "{out}");
    assert!(err.is_empty(), "{err}");
}

#[test]
fn run_runs_every_check_and_names_the_failed() {
    let dir = run_dir("failed");
    let (code, out, err) = checked(&dir, &["run", "--parallel", "a=true", "b=sh -c 'echo boom; exit 3'", "c=echo after"]);
    assert_eq!(code, Some(1), "{out}{err}");
    for says in ["== a: ok", "== b: failed, exit 3", "boom", "== c: ok", "after"] {
        assert!(out.contains(says), "{says} missing: {out}");
    }
    assert_eq!(err.trim(), "failed: b");
}

#[test]
fn run_in_order_stops_at_nothing_and_reports_each() {
    let dir = run_dir("serial");
    let (code, out, _) = checked(&dir, &["run", "a=echo one", "b=false", "c=echo three"]);
    assert_eq!(code, Some(1), "{out}");
    let at = |what: &str| out.find(what).unwrap_or_else(|| panic!("{what} missing: {out}"));
    assert!(at("== a: ok") < at("one"), "{out}");
    assert!(at("one") < at("== b: failed"), "{out}");
    assert!(at("== b: failed") < at("== c: ok"), "{out}");
}

#[test]
fn run_refuses_a_check_without_a_name() {
    let dir = run_dir("bad");
    let (code, _, err) = checked(&dir, &["run", "--parallel", "nope"]);
    assert_eq!(code, Some(2), "{err}");
    assert!(err.contains("name=command"), "{err}");
}

#[test]
fn run_stops_the_group_on_a_signal() {
    for (signal, code) in [("INT", 130), ("TERM", 143)] {
        let dir = run_dir(&format!("signal-{signal}"));
        let pid_file = dir.join("grandchild");
        let check = format!("a=sh -c 'sleep 30 & echo $! > {}; wait'", pid_file.display());
        let child = Command::new(env!("CARGO_BIN_EXE_one-unit"))
            .args(["run", "--parallel", &check])
            .current_dir(&dir)
            .env_remove("GITHUB_ACTIONS")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start one-unit");
        until(|| pid_file.exists());
        let grandchild: u32 = fs::read_to_string(&pid_file).unwrap().trim().parse().unwrap();
        assert!(alive(grandchild), "{signal}: the check never started");
        assert!(
            Command::new("kill").args(["-s", signal, &child.id().to_string()]).status().unwrap().success(),
            "{signal}: can't signal one-unit"
        );
        let out = child.wait_with_output().unwrap();
        let (stdout, stderr) = (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert_eq!(out.status.code(), Some(code), "{signal}: {stdout}{stderr}");
        assert!(stdout.contains(&format!("== a: stopped by {signal}, still running")), "{signal}: {stdout}");
        assert!(stderr.contains(&format!("stopped by {signal}")), "{signal}: {stderr}");
        until(|| !alive(grandchild));
    }
}

impl Ws {
    /// Adds to a file, after what is there.
    fn append(&self, path: &str, text: &str) {
        let path = self.dir.join(self.sub).join(path);
        let mut old = fs::read_to_string(&path).unwrap();
        old.push_str(text);
        fs::write(path, old).unwrap();
    }
}

/// The gate's steps in `ws`, and the path table they plan from.
fn gate(ws: &Ws, steps: &str) {
    ws.append("Cargo.toml", &format!("\n[workspace.metadata.one-unit.prepush]\nbase = \"main\"\n{steps}"));
    ws.write(
        "ci-verdict.toml",
        "[check.rust]\npaths = [\"**/*.rs\"]\n\n[check.docs]\npaths = [\"docs/**\"]\n\n[check.always]\nalways = true\n",
    );
}

const STEPS: &str = r#"
[[workspace.metadata.one-unit.prepush.step]]
name = "rust"
run = "echo rust {base}"
checks = ["rust"]

[[workspace.metadata.one-unit.prepush.step]]
name = "docs"
run = "echo docs"
checks = ["docs"]

[[workspace.metadata.one-unit.prepush.step]]
name = "any"
run = "echo any"
quick = true
"#;

fn planned(ws: &Ws, args: &[&str]) -> (Option<i32>, Vec<String>, String) {
    let out = ws.command(".", &[&["prepush", "--plan"], args].concat(), &[]).output().unwrap();
    let steps = String::from_utf8_lossy(&out.stdout).lines().map(str::to_owned).collect();
    (out.status.code(), steps, String::from_utf8_lossy(&out.stderr).into_owned())
}

#[test]
fn prepush_plans_the_steps_a_change_needs() {
    let ws = Ws::new("prepush-plan");
    gate(&ws, STEPS);
    ws.commit("the gate");

    // A Rust change: the steps of its check, and the one that any change runs.
    ws.write("base/src/lib.rs", "pub fn answer() -> u32 {\n    43\n}\n");
    let (code, steps, err) = planned(&ws, &[]);
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(steps, ["rust", "any"], "{err}");
    // A documentation change: another step.
    ws.reset();
    ws.write("docs/a.md", "a\n");
    let (_, steps, err) = planned(&ws, &[]);
    assert_eq!(steps, ["docs", "any"], "{err}");
    // A path the table doesn't cover runs every check, so every step.
    ws.reset();
    ws.write("README.md", "a\n");
    let (_, steps, err) = planned(&ws, &[]);
    assert_eq!(steps, ["rust", "docs", "any"], "{err}");
    // Nothing changed: nothing to check.
    ws.reset();
    let (code, steps, err) = planned(&ws, &[]);
    assert_eq!((code, steps.len()), (Some(0), 0), "{err}");
    // --quick keeps its own, --all keeps every one.
    ws.write("base/src/lib.rs", "pub fn answer() -> u32 {\n    44\n}\n");
    let (_, steps, _) = planned(&ws, &["--quick"]);
    assert_eq!(steps, ["any"]);
    let (_, steps, _) = planned(&ws, &["--all"]);
    assert_eq!(steps, ["rust", "docs", "any"]);
    // No merge base: everything, never nothing.
    let (_, steps, err) = planned(&ws, &["--base", "no-such-branch"]);
    assert_eq!(steps, ["rust", "docs", "any"], "{err}");
}

/// A path table is text, so it can't be asked about a name that isn't. `?` is one byte of a path, and the character that would
/// stand for the odd byte has three: the step would be left out.
#[cfg(unix)]
#[test]
fn prepush_runs_every_step_for_a_path_that_isnt_utf8() {
    let ws = Ws::new("prepush-odd");
    gate(&ws, STEPS);
    ws.write("ci-verdict.toml", "[check.rust]\npaths = [\"docs/odd?.txt\"]\n\n[check.docs]\npaths = [\"docs/**\"]\n");
    ws.commit("the gate");
    commit_odd_name(&ws, "docs");
    let (code, steps, err) = planned(&ws, &["--base", "HEAD~1"]);
    assert_eq!((code, steps.len()), (Some(0), 0), "added and gone again: {err}");
    let (code, steps, err) = planned(&ws, &[]);
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(steps, ["rust", "docs", "any"], "{err}");
    assert!(err.contains(r#"one-unit: can't ask ci-verdict.toml about "docs/odd\377.txt", which isn't UTF-8"#), "{err}");
    let (_, steps, err) = planned(&ws, &["--quick"]);
    assert_eq!(steps, ["any"], "{err}");
}

#[test]
fn prepush_without_a_path_table_runs_every_step() {
    let ws = Ws::new("prepush-no-table");
    gate(&ws, STEPS);
    fs::remove_file(ws.dir.join(ws.sub).join("ci-verdict.toml")).unwrap();
    ws.write("base/src/lib.rs", "pub fn answer() -> u32 {\n    43\n}\n");
    let (_, steps, err) = planned(&ws, &[]);
    assert_eq!(steps, ["rust", "docs", "any"], "{err}");
}

#[test]
fn prepush_runs_the_steps_and_stops_at_the_first_failure() {
    let ws = Ws::new("prepush-run");
    let steps = r#"
[[workspace.metadata.one-unit.prepush.step]]
name = "ok"
run = "echo one"

[[workspace.metadata.one-unit.prepush.step]]
name = "bad"
run = "echo boom; exit 3"

[[workspace.metadata.one-unit.prepush.step]]
name = "after"
run = "echo should-not-run"
"#;
    gate(&ws, steps);
    ws.commit("the gate");
    ws.write("docs/a.md", "a\n");
    let (code, err) = ws.one_unit(".", &["prepush"], &[]);
    assert_eq!(code, Some(1), "{err}");
    for says in ["ok ... start", "ok ok", "bad ... start", "boom", "bad FAILED", "rerun: echo boom; exit 3"] {
        assert!(err.contains(says), "{says} missing: {err}");
    }
    assert!(!err.contains("should-not-run"), "{err}");
}

#[test]
fn prepush_skips_what_a_pass_covers_and_what_cant_run() {
    let ws = Ws::new("prepush-skip");
    let steps = r#"
[[workspace.metadata.one-unit.prepush.step]]
name = "fast"
run = "echo fast"
skips = ["slow"]

[[workspace.metadata.one-unit.prepush.step]]
name = "slow"
run = "echo slow"

[[workspace.metadata.one-unit.prepush.step]]
name = "needs"
run = "echo needs"
missing = "false"
why = "no tool here"
"#;
    gate(&ws, steps);
    ws.commit("the gate");
    ws.write("docs/a.md", "a\n");
    let (code, err) = ws.one_unit(".", &["prepush"], &[]);
    assert_eq!(code, Some(0), "{err}");
    assert!(err.contains("slow skipped (fast passed)"), "{err}");
    assert!(err.contains("needs skipped (no tool here)"), "{err}");
    assert!(!err.contains("slow\n") && !err.contains("needs\n"), "{err}");
}

/// The step that a pass skips can be the one that would have found the break, so the pass says what it didn't run.
#[test]
fn prepush_says_whose_tests_a_passing_affected_step_didnt_run() {
    let ws = Ws::new("prepush-untested");
    let steps = r#"
[[workspace.metadata.one-unit.prepush.step]]
name = "affected"
run = "\"$ONE_UNIT\" affected {base}"
skips = ["test"]

[[workspace.metadata.one-unit.prepush.step]]
name = "test"
run = "exit 1"

[[workspace.metadata.one-unit.prepush.step]]
name = "other"
run = "echo quiet"
"#;
    gate(&ws, steps);
    ws.commit("the gate");
    ws.write("base/src/lib.rs", "pub fn answer() -> u32 {\n    43\n}\n\n#[test]\nfn adds() {\n    assert_eq!(2 + 2, 4);\n}\n");
    let (code, err) = ws.one_unit(".", &["prepush", "--base", "HEAD"], &[("ONE_UNIT", env!("CARGO_BIN_EXE_one-unit"))]);
    assert_eq!(code, Some(0), "{err}");
    let says = "one-unit: passed: affected HEAD: clippy and test base; clippy app; tests not run: app (";
    assert_eq!(err.lines().filter(|line| line.starts_with(says)).count(), 1, "{err}");
    assert!(err.contains("test skipped (affected passed)"), "{err}");
    // Another command's output stays out of a pass.
    assert!(err.contains("other ok") && !err.contains("quiet"), "{err}");
}

#[test]
fn prepush_goes_on_when_a_soft_step_cant_tell() {
    let ws = Ws::new("prepush-soft");
    let steps = r#"
[[workspace.metadata.one-unit.prepush.step]]
name = "maybe"
run = "echo \"one-unit: can't tell, why\"; exit 125"
soft = true

[[workspace.metadata.one-unit.prepush.step]]
name = "after"
run = "echo after"
"#;
    gate(&ws, steps);
    ws.commit("the gate");
    ws.write("docs/a.md", "a\n");
    let (code, err) = ws.one_unit(".", &["prepush"], &[]);
    assert_eq!(code, Some(0), "{err}");
    assert!(err.contains("one-unit: can't tell, why"), "{err}");
    assert!(err.contains("maybe can't tell (exit 125)"), "{err}");
    assert!(err.contains("after ok"), "{err}");
}

#[test]
fn prepush_needs_its_steps() {
    let ws = Ws::new("prepush-none");
    let (code, err) = ws.one_unit(".", &["prepush"], &[]);
    assert_eq!(code, Some(125), "{err}");
    assert!(err.contains("no prepush steps"), "{err}");
}

#[test]
fn hook_install_points_git_at_the_hooks_it_writes() {
    let ws = Ws::new("hook-install");
    let hook = ws.dir.join(".githooks/pre-push");
    let (code, err) = ws.one_unit(".", &["hook", "install"], &[]);
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(ws.git(&["config", "core.hooksPath"]).trim(), ".githooks");
    let text = fs::read_to_string(&hook).unwrap();
    assert!(text.contains("exec 'one-unit' prepush"), "{text}");
    {
        use std::os::unix::fs::PermissionsExt;
        assert!(fs::metadata(&hook).unwrap().permissions().mode() & 0o111 != 0, "not executable");
    }
    // The same again is fine; a different hook is not, without --force.
    assert_eq!(ws.one_unit(".", &["hook", "install"], &[]).0, Some(0));
    fs::write(&hook, "#!/bin/sh\necho mine\n").unwrap();
    let (code, err) = ws.one_unit(".", &["hook", "install"], &[]);
    assert_eq!(code, Some(125), "{err}");
    assert!(err.contains("--force"), "{err}");
    let (code, err) = ws.one_unit(".", &["hook", "install", "--force", "--binary", "/opt/my tools/one-unit"], &[]);
    assert_eq!(code, Some(0), "{err}");
    assert!(fs::read_to_string(&hook).unwrap().contains("exec '/opt/my tools/one-unit' prepush"));
}

#[test]
fn check_runs_the_gates_in_one_command() {
    let ws = Ws::new("check");
    ws.write("deny.toml", "[licenses]\nallow = [\"MIT\"]\n\n[bans]\nwildcards = \"allow\"\n");
    // An empty file isn't rustfmt-clean.
    ws.write("lone/src/lib.rs", "pub fn nothing() {}\n");
    let (code, err) = ws.one_unit(".", &["check", "--no-test"], &[]);
    assert_eq!(code, Some(0), "{err}");
    // A warning fails clippy, and clippy is after fmt.
    ws.write("lone/src/lib.rs", "pub fn bad() {\n    let unused = 1;\n}\n");
    let (code, err) = ws.one_unit(".", &["check", "--no-test"], &[]);
    assert_eq!(code, Some(1), "{err}");
    assert!(err.contains("FAILED: clippy"), "{err}");
}

#[test]
fn check_tests_unless_told_not_to() {
    let ws = Ws::new("check-test");
    ws.write("deny.toml", "[licenses]\nallow = [\"MIT\"]\n\n[bans]\nwildcards = \"allow\"\n");
    ws.write("lone/src/lib.rs", "pub fn nothing() {}\n");
    let (code, err) = ws.one_unit(".", &["check"], &[]);
    assert_eq!(code, Some(0), "{err}");
    ws.write("base/src/lib.rs", "pub fn answer() -> u32 {\n    42\n}\n\n#[test]\nfn adds() {\n    assert_eq!(2 + 2, 5);\n}\n");
    let (code, err) = ws.one_unit(".", &["check", "--no-test"], &[]);
    assert_eq!(code, Some(0), "the tests were left out: {err}");
    let (code, err) = ws.one_unit(".", &["check"], &[]);
    assert_eq!(code, Some(1), "{err}");
    assert!(err.contains("FAILED: test"), "{err}");
}

#[test]
fn leak_check_passes_when_nothing_is_left() {
    let ws = Ws::new("leak-clean");
    let temp = ws.root.join("temp");
    fs::create_dir_all(&temp).unwrap();
    let (code, err) = ws.one_unit(".", &["test", "--leak-check", "--prefix", "one-unit-leak-test-"], &[("TMPDIR", temp.to_str().unwrap())]);
    assert_eq!(code, Some(0), "{err}");
    assert!(err.contains("nothing left behind"), "{err}");
}

#[test]
fn leak_check_names_a_file_a_test_left() {
    let ws = Ws::new("leak-file");
    let temp = ws.root.join("temp");
    fs::create_dir_all(&temp).unwrap();
    ws.append(
        "base/src/lib.rs",
        r#"
#[test]
fn leaves() {
    let dir = std::env::var("TMPDIR").unwrap();
    std::fs::write(std::path::Path::new(&dir).join("one-unit-leak-test-left"), "x").unwrap();
}
"#,
    );
    let (code, err) = ws.one_unit(".", &["test", "--leak-check", "--prefix", "one-unit-leak-test-"], &[("TMPDIR", temp.to_str().unwrap())]);
    assert_eq!(code, Some(1), "{err}");
    assert!(err.contains("left behind"), "{err}");
    assert!(err.contains("one-unit-leak-test-left"), "{err}");
}

#[test]
fn leak_check_kills_a_process_a_test_left() {
    if !Command::new("setsid").arg("--version").stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success()) {
        // Without setsid there is no session to find them in: the script checked directories only on macOS too.
        return;
    }
    let ws = Ws::new("leak-process");
    let temp = ws.root.join("temp");
    fs::create_dir_all(&temp).unwrap();
    ws.append(
        "base/src/lib.rs",
        r#"
#[test]
fn leaves_a_process() {
    let child = std::process::Command::new("sleep").arg("30").spawn().unwrap();
    let dir = std::env::var("TMPDIR").unwrap();
    std::fs::write(std::path::Path::new(&dir).join("one-unit-leak-test-pid"), child.id().to_string()).unwrap();
}
"#,
    );
    let (code, err) = ws.one_unit(".", &["test", "--leak-check", "--prefix", "one-unit-leak-test-"], &[("TMPDIR", temp.to_str().unwrap())]);
    assert_eq!(code, Some(1), "{err}");
    assert!(err.contains("still running (killed)"), "{err}");
    let pid: u32 = fs::read_to_string(temp.join("one-unit-leak-test-pid")).unwrap().trim().parse().unwrap();
    until(|| !alive(pid));
}

#[test]
fn stress_runs_the_tests_under_load() {
    let ws = Ws::new("stress");
    let env = [("STRESS_FACTOR", "1"), ("NEXTEST_FACTOR", "1"), ("STRESS_RUNS", "1"), ("STRESS_TIMEOUT", "120s")];
    let (code, err) = ws.one_unit(".", &["test", "--stress"], &env);
    assert_eq!(code, Some(0), "{err}");
    assert!(err.contains("pass 1: cargo test"), "{err}");
    // A failing suite is a failure under stress too.
    ws.write("base/src/lib.rs", "pub fn answer() -> u32 {\n    42\n}\n\n#[test]\nfn adds() {\n    assert_eq!(2 + 2, 5);\n}\n");
    let (code, err) = ws.one_unit(".", &["test", "--stress"], &env);
    assert_eq!(code, Some(1), "{err}");
}

/// One crate for each rustdoc lint, with the one defect that breaks it (`rustdoc -W help`, less `missing_doc_code_examples`,
/// which stable rustdoc doesn't have). A lint that is off unless asked is asked for in the crate, as a repository that wants
/// it would. The last is what only the second pass, with `--document-private-items`, reads: the docs of a private item.
const RUSTDOC_DEFECTS: &[(&str, &str)] = &[
    ("bare-urls", "//! Crate.\n\n/// See https://example.com now.\npub fn f() {}\n"),
    ("broken-footnote", "//! Crate.\n\n/// A note[^missing].\npub fn f() {}\n"),
    ("broken-intra-doc-links", "//! Crate.\n\n/// See [`nothing`].\npub fn f() {}\n"),
    ("invalid-codeblock-attributes", "//! Crate.\n\n/// ```compile-fail\n/// let x = 1;\n/// ```\npub fn f() {}\n"),
    ("invalid-html-tags", "//! Crate.\n\n/// An <unclosed> tag.\npub fn f() {}\n"),
    ("invalid-markdown-table", "//! Crate.\n\n/// | a | b |\n/// |---|---|\n/// | x | y | z |\npub fn f() {}\n"),
    ("invalid-rust-codeblocks", "//! Crate.\n\n/// ```rust\n/// fn main( {\n/// ```\npub fn f() {}\n"),
    ("missing-crate-level-docs", "#![warn(rustdoc::missing_crate_level_docs)]\n\n/// A fn.\npub fn f() {}\n"),
    ("private-doc-tests", "//! Crate.\n#![warn(rustdoc::private_doc_tests)]\n\n/// ```\n/// assert!(true);\n/// ```\nfn f() {}\n"),
    ("private-intra-doc-links", "//! Crate.\n\n/// See [`Hidden`].\npub fn f() {}\n\nstruct Hidden;\n"),
    ("redundant-explicit-links", "//! Crate.\n\n/// See [Other](Other).\npub fn f() {}\n\npub struct Other;\n"),
    ("unescaped-backticks", "//! Crate.\n#![warn(rustdoc::unescaped_backticks)]\n\n/// Escape `this\npub fn f() {}\n"),
    ("unused-footnote-definition", "//! Crate.\n\n/// Text.\n///\n/// [^unused]: text\npub fn f() {}\n"),
    ("private-item-docs", "//! Crate.\n\n/// See [`nothing`].\nfn f() {}\n"),
];

/// A workspace of the crates above and `clean`, which breaks nothing, with a lockfile so `--locked` holds offline.
fn rustdoc_workspace(name: &str) -> PathBuf {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join("rustdoc").join(name);
    drop(fs::remove_dir_all(&root));
    let mut crates = RUSTDOC_DEFECTS.to_vec();
    crates.push(("clean", "//! Crate.\n\n/// Fine, see [`g`].\npub fn f() {}\n\n/// Also fine.\npub fn g() {}\n"));
    let mut lock = String::from("version = 4\n");
    for (name, source) in &crates {
        let dir = root.join("crates").join(name);
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(dir.join("Cargo.toml"), format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n")).unwrap();
        fs::write(dir.join("src/lib.rs"), source).unwrap();
        lock.push_str(&format!("\n[[package]]\nname = \"{name}\"\nversion = \"0.1.0\"\n"));
    }
    fs::write(root.join("Cargo.toml"), "[workspace]\nresolver = \"3\"\nmembers = [\"crates/*\"]\n").unwrap();
    fs::write(root.join("Cargo.lock"), lock).unwrap();
    root
}

fn rustdoc_in(root: &Path, args: &[&str], env: &[(&str, &std::ffi::OsStr)]) -> (Option<i32>, String) {
    let mut cmd = tool();
    cmd.arg("rustdoc").args(args);
    output_in(root, cmd, env)
}

/// Runs `cmd` in `root`, with a target directory and a cargo home of its own there.
fn output_in(root: &Path, mut cmd: Command, env: &[(&str, &std::ffi::OsStr)]) -> (Option<i32>, String) {
    cmd.current_dir(root)
        .env("CARGO_TERM_COLOR", "never")
        .env("CARGO_TARGET_DIR", root.join("target"))
        .env("CARGO_HOME", root.join("cargo-home"))
        .env_remove("MAKEFLAGS");
    let out = cmd.envs(env.iter().copied()).output().expect("run it");
    (out.status.code(), String::from_utf8_lossy(&out.stderr).into_owned() + &String::from_utf8_lossy(&out.stdout))
}

/// A `rustdoc` in front of the real one: the `PATH` that has it. `$real` is the real one, `$root` the workspace.
fn rustdoc_shim(root: &Path, script: &str) -> std::ffi::OsString {
    use std::os::unix::fs::PermissionsExt as _;
    let shim = root.join("shim");
    fs::create_dir_all(&shim).unwrap();
    let which = Command::new("rustup").args(["which", "rustdoc"]).current_dir(env!("CARGO_MANIFEST_DIR")).output().expect("rustup which");
    let real = String::from_utf8(which.stdout).unwrap().trim().to_owned();
    let file = shim.join("rustdoc");
    fs::write(&file, format!("#!/bin/sh\nreal='{real}'\nroot='{}'\n{script}\n", root.display())).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
    std::env::join_paths(std::iter::once(shim).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap()))).unwrap()
}

/// A shim that writes each of its command lines to `rustdoc.log`.
const LOGGED: &str = "echo \"$*\" >> \"$root/rustdoc.log\"\nexec \"$real\" \"$@\"";

/// How often rustdoc read this crate.
fn passes_of(root: &Path, name: &str) -> usize {
    let log = fs::read_to_string(root.join("rustdoc.log")).unwrap_or_default();
    log.lines().filter(|l| l.contains(&format!("--crate-name {name} "))).count()
}

/// Each defect fails the command, in its own crate and by its own lint, and the crate that breaks nothing doesn't. All at
/// once: crates document in parallel, and nothing is rendered, so nothing waits for `target/doc/.lock`.
#[test]
fn rustdoc_fails_each_rustdoc_lint_and_only_the_crates_that_break_one() {
    let root = rustdoc_workspace("lints");
    let mut args = vec![];
    for (name, _) in RUSTDOC_DEFECTS.iter().map(|(n, s)| (*n, *s)).chain([("clean", "")]) {
        args.extend(["-p", name]);
    }
    let (code, text) = rustdoc_in(&root, &args, &[]);
    assert_eq!(code, Some(1), "{text}");
    for (name, _) in RUSTDOC_DEFECTS {
        assert!(text.contains(&format!("error: could not document `{name}`")), "`{name}` passed: {text}");
    }
    assert!(!text.contains("could not document `clean`"), "{text}");
    for (name, _) in RUSTDOC_DEFECTS.iter().filter(|(name, _)| *name != "private-item-docs") {
        assert!(
            text.contains(&format!("rustdoc::{name}")) || text.contains(&format!("rustdoc::{}", name.replace('-', "_"))),
            "`rustdoc::{name}` not named: {text}"
        );
    }
    assert!(last(&text).contains("FAILED: rustdoc"), "{text}");
    for doc in ["target/doc", "target/one-unit-rustdoc/target/doc"].map(|doc| root.join(doc)) {
        assert!(!doc.join(".lock").exists(), "rustdoc never took the shared lock");
        assert!(!doc.exists() || fs::read_dir(&doc).unwrap().next().is_none(), "nothing is rendered");
    }
    let (code, text) = rustdoc_in(&root, &["-p", "clean"], &[]);
    assert_eq!(code, Some(0), "{text}");
    let (code, text) = rustdoc_in(&root, &["-p", "no-such-crate"], &[]);
    assert_eq!(code, Some(125), "{text}");
}

/// The diagnostics in cargo's JSON messages, by crate, lint, message and place, each with its text as often as it was reported.
/// Less rustc's closing counts, which name no place.
fn doc_diagnostics(text: &str) -> BTreeMap<String, Vec<String>> {
    let mut found: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for line in text.lines().filter(|line| line.starts_with('{')) {
        let value: serde_json::Value = serde_json::from_str(line).expect("a JSON line");
        let message = &value["message"];
        if value["reason"] != "compiler-message" || message["spans"].as_array().unwrap().is_empty() {
            continue;
        }
        let at: Vec<String> = message["spans"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|s| s["is_primary"] == true)
            .map(|s| format!("{}:{}:{}", s["file_name"], s["byte_start"], s["byte_end"]))
            .collect();
        let what = format!("{} {} {} {} {at:?}", value["target"]["name"], message["level"], message["code"]["code"], message["message"]);
        found.entry(what).or_default().push(message["rendered"].as_str().unwrap().to_owned());
    }
    found
}

/// It says what `cargo doc` says without and with `--document-private-items`, no less and nothing of its own, and what both of
/// those say once. In `one-place` rustdoc can't map the text of an attribute to the source, so all in it is at one place.
#[test]
fn rustdoc_reports_the_diagnostics_of_both_cargo_doc_passes_once() {
    let root = rustdoc_workspace("both");
    put(&root, "crates/one-place/Cargo.toml", &package("one-place", ""));
    let docs = r"See [`o\u{6e}e`] and [`tw\u{6f}`].\n\nAgain [`o\u{6e}e`], <\x69> and <\x62>.";
    put(&root, "crates/one-place/src/lib.rs", &format!("//! Crate.\n\n#[doc = \"{docs}\"]\npub fn f() {{}}\n"));
    let doc = |more: &[&str]| {
        let mut cargo = cargo();
        cargo.args(["doc", "--workspace", "--no-deps", "--keep-going", "--message-format", "json"]).args(more);
        let (code, text) = output_in(&root, cargo, &[("RUSTDOCFLAGS", "-D warnings".as_ref())]);
        assert_eq!(code, Some(101), "{text}");
        doc_diagnostics(&text)
    };
    let (public, private) = (doc(&[]), doc(&["--document-private-items"]));
    assert_eq!(public.keys().filter(|what| what.contains("one-place") || what.contains("one_place")).count(), 4, "{public:#?}");

    let mut args = vec!["-p", "one-place", "-p", "clean"];
    args.extend(RUSTDOC_DEFECTS.iter().flat_map(|(name, _)| ["-p", name]));
    args.extend(["--", "--message-format", "json"]);
    let (code, text) = rustdoc_in(&root, &args, &[]);
    assert_eq!(code, Some(1), "{text}");
    let ours = doc_diagnostics(&text);

    let names = public.keys().chain(private.keys()).collect::<BTreeSet<_>>();
    assert_eq!(ours.keys().collect::<BTreeSet<_>>(), names);
    for (what, texts) in &ours {
        let of = |pass: &BTreeMap<String, Vec<String>>| pass.get(what).cloned().unwrap_or_default();
        let (public, private) = (of(&public), of(&private));
        assert_eq!(texts.len(), public.len().max(private.len()), "how often: {what}");
        assert!(texts.iter().all(|text| public.contains(text) || private.contains(text)), "{what}: {texts:?}");
    }
}

/// A crate that passed isn't linted again while its sources, its flags and the toolchain are the same, even when every file
/// is new to cargo; and it is when one of them changes.
#[test]
fn rustdoc_lints_a_crate_again_only_when_something_it_reads_changed() {
    let root = rustdoc_workspace("reuse");
    let path = rustdoc_shim(&root, LOGGED);
    let linted = || passes_of(&root, "clean");

    let (code, text) = rustdoc_in(&root, &["-p", "clean"], &[("PATH", &path)]);
    assert_eq!(code, Some(0), "{text}");
    assert_eq!(linted(), 2, "the two lint sets, once each");
    let lib = root.join("crates/clean/src/lib.rs");
    let source = fs::read_to_string(&lib).unwrap();

    // The same bytes, a new mtime: cargo documents the crate again, and one-unit answers from the record.
    fs::write(&lib, &source).unwrap();
    let (code, text) = rustdoc_in(&root, &["-p", "clean"], &[("PATH", &path)]);
    assert_eq!(code, Some(0), "{text}");
    assert_eq!(linted(), 2, "the record held: {text}");

    // Other bytes with an error in them: linted, and it fails.
    fs::write(&lib, format!("{source}\n/// See [`nothing`].\nfn h() {{}}\n")).unwrap();
    let (code, text) = rustdoc_in(&root, &["-p", "clean"], &[("PATH", &path)]);
    assert_eq!(code, Some(1), "{text}");
    assert_eq!(linted(), 4);

    // Put back, it passes again, and the failure was never recorded as a pass.
    fs::write(&lib, &source).unwrap();
    let (code, text) = rustdoc_in(&root, &["-p", "clean"], &[("PATH", &path)]);
    assert_eq!(code, Some(0), "{text}");
    assert_eq!(linted(), 4, "the first record still holds");
}

/// With a base, the crates are the ones `affected` names: the changed one and the ones that use it, not the rest.
#[test]
fn rustdoc_documents_the_changed_crates_and_their_dependents_only() {
    let ws = Ws::new("rustdoc");
    ws.write("base/src/lib.rs", "/// See [`nothing`].\npub fn answer() -> u32 {\n    42\n}\n");
    let (code, text) = ws.one_unit(".", &["rustdoc", "main"], &[("CARGO_TERM_COLOR", "never")]);
    assert_eq!(code, Some(1), "{text}");
    assert!(text.contains("error: could not document `base`"), "{text}");
    ws.write("base/src/lib.rs", "/// Fine.\npub fn answer() -> u32 {\n    42\n}\n");
    let (code, text) = ws.one_unit(".", &["rustdoc", "main"], &[("CARGO_TERM_COLOR", "never")]);
    assert_eq!(code, Some(0), "{text}");
    for documented in ["base", "app"] {
        assert!(text.contains(&format!("Documenting {documented} ")), "{documented} in {text}");
    }
    assert!(!text.contains("Documenting lone "), "{text}");
    let (code, text) = ws.one_unit(".", &["rustdoc"], &[("CARGO_TERM_COLOR", "never")]);
    assert_eq!(code, Some(2), "a base or a crate is needed: {text}");
}

/// A workspace of these files, and a shim that logs. Each crate is a directory with a `Cargo.toml`.
fn doc_workspace(name: &str, files: &[(&str, &str)]) -> (PathBuf, std::ffi::OsString) {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join("rustdoc").join(name);
    drop(fs::remove_dir_all(&root));
    let dirs: Vec<_> = files.iter().filter_map(|(path, _)| path.strip_suffix("/Cargo.toml")).map(|dir| format!("\"{dir}\"")).collect();
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("Cargo.toml"), format!("[workspace]\nresolver = \"3\"\nmembers = [{}]\n", dirs.join(", "))).unwrap();
    for (path, text) in files {
        put(&root, path, text);
    }
    let path = rustdoc_shim(&root, LOGGED);
    (root, path)
}

fn put(root: &Path, path: &str, text: &str) {
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

const BROKEN: &str = "//! Crate.\n\n/// See [`nothing`].\npub fn f() {}\n";
const FINE: &str = "//! Crate.\n\n/// Fine.\npub fn f() {}\n";

/// Cargo can call a crate fresh that rustdoc never linted this way: after `cargo doc` with the same flags.
#[test]
fn rustdoc_lints_what_cargo_calls_fresh() {
    let (root, path) = doc_workspace(
        "fresh",
        &[
            ("a/Cargo.toml", &package("a", "")),
            ("a/src/lib.rs", "//! Crate.\n\n/// See [`nothing`].\nfn f() {}\n"),
            ("b/Cargo.toml", &package("b", "")),
            ("b/src/lib.rs", "//! Crate.\n#![doc = include_str!(\"../../README.md\")]\n"),
            ("README.md", "Fine.\n"),
        ],
    );
    let env = [("PATH", &*path)];
    let doc = |flags: &str| {
        let mut cargo = cargo();
        cargo.args(["doc", "--no-deps"]);
        let (code, text) = output_in(&root, cargo, &[("PATH", &*path), ("RUSTDOCFLAGS", flags.as_ref())]);
        assert_eq!(code, Some(0), "{text}");
    };
    doc("-D warnings");
    let (code, text) = rustdoc_in(&root, &["-p", "a"], &env);
    assert_eq!(code, Some(1), "a private item's docs: {text}");
    let (code, text) = rustdoc_in(&root, &["-p", "b"], &env);
    assert_eq!(code, Some(0), "{text}");
    put(&root, "README.md", "See [`nothing`].\n");
    let (code, text) = rustdoc_in(&root, &["-p", "b"], &env);
    assert_eq!(code, Some(1), "an included file: {text}");

    // Ours doesn't stand in for the user's either: nothing was rendered, and `cargo doc` renders.
    put(&root, "README.md", "Rendered again.\n");
    let (code, text) = rustdoc_in(&root, &["-p", "b"], &env);
    assert_eq!(code, Some(0), "{text}");
    let html = root.join("target/doc/b/index.html");
    assert!(!fs::read_to_string(&html).unwrap().contains("Rendered again"));
    doc("-D warnings");
    assert!(fs::read_to_string(&html).unwrap().contains("Rendered again"));
    // And nothing of a run is left but the records.
    let left: Vec<_> = fs::read_dir(root.join("target/one-unit-rustdoc")).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert!(left.iter().all(|name| name == "target" || name.len() == 32), "{left:?}");
}

/// Files that change while rustdoc reads them. The shim changes them at a known point: the pass for the private items waits until
/// the plain one has ended, and then does `$edit` once, before or after it reads.
#[test]
fn rustdoc_does_not_pass_on_bytes_it_did_not_read() {
    let files = [
        ("a/Cargo.toml", package("a", "")),
        (
            "a/src/lib.rs",
            "//! Crate.\n#![doc = include_str!(\"../the notes.md\")]\n#![doc = include_str!(\"part.rs\")]\nmod m;\n".to_owned(),
        ),
        ("a/src/m.rs", "//! Fine.\n".to_owned()),
        ("a/src/part.rs", "Fine.\n".to_owned()),
        ("a/the notes.md", "Fine.\n".to_owned()),
    ];
    let files: Vec<(&str, &str)> = files.iter().map(|(path, text)| (*path, text.as_str())).collect();
    let (root, _) = doc_workspace("edited", &files);
    let broken = "echo '//! See [`nothing`].' >";
    // What is edited, when, and the answers: in that run, and in the next.
    for (edit, when, code, next) in [
        (format!("{broken} a/src/m.rs"), "after", 1, 1),
        (format!("{broken} a/src/m.rs"), "before", 1, 1),
        (format!("{broken} a/src/m.rs; touch -t 200001010000 a/src/m.rs"), "after", 1, 1),
        // rustc gives no hash for a name with a space, and a late one for what `include_str!` reads.
        ("echo 'See [`nothing`].' > 'a/the notes.md'".to_owned(), "after", 1, 1),
        ("echo 'See [`nothing`].' > 'a/the notes.md'; touch -t 200001010000 'a/the notes.md'".to_owned(), "after", 1, 1),
        ("echo 'See [`nothing`].' > new; touch -t 200001010000 new; mv new a/src/part.rs".to_owned(), "after", 1, 1),
        // Edits that break nothing are linted again, and pass.
        ("echo '//! Also fine.' > a/src/m.rs".to_owned(), "after", 0, 0),
        ("echo '//! Also fine.' > a/src/m.rs".to_owned(), "before", 0, 0),
        // A file that goes, and one that comes where the module could also be.
        ("rm a/src/m.rs".to_owned(), "after", 1, 1),
        ("mkdir a/src/m; echo > a/src/m/mod.rs".to_owned(), "after", 1, 1),
    ] {
        drop(fs::remove_dir_all(root.join("a")));
        drop(fs::remove_dir_all(root.join("target")));
        for (path, text) in &files {
            put(&root, path, text);
        }
        // Only the included file that is edited: another one, as new, would have the crate linted twice anyway.
        let mut lib = "//! Crate.\n".to_owned();
        for (name, path) in [("the notes.md", "../the notes.md"), ("part.rs", "part.rs")] {
            if edit.contains(name) {
                lib.push_str(&format!("#![doc = include_str!(\"{path}\")]\n"));
            }
        }
        put(&root, "a/src/lib.rs", &(lib + "mod m;\n"));
        drop(fs::remove_file(root.join("plain-ended")));
        drop(fs::remove_file(root.join("edited")));
        let script = format!(
            "case \"$*\" in\n*--document-private-items*) ;;\n*--crate-name*) \"$real\" \"$@\"; code=$?; : > \"$root/plain-ended\"; exit $code ;;\n\
             *) exec \"$real\" \"$@\" ;;\nesac\n\
             edit() {{ [ -e \"$root/edited\" ] || (cd \"$root\" && : > edited && {edit}); }}\n\
             while [ ! -e \"$root/plain-ended\" ]; do sleep 0.01; done\n\
             [ {when} = after ] || edit\n\"$real\" \"$@\"; code=$?\n[ {when} = before ] || edit\nexit $code"
        );
        let path = rustdoc_shim(&root, &script);
        let (got, text) = rustdoc_in(&root, &["-p", "a"], &[("PATH", &path)]);
        assert!(root.join("edited").exists(), "{edit}: {text}");
        assert_eq!(got, Some(code), "{when} {edit}: {text}");
        let (got, text) = rustdoc_in(&root, &["-p", "a"], &[]);
        assert_eq!(got, Some(next), "the run after {when} {edit}: {text}");
    }

    // One that never holds still: no answer, and no record.
    drop(fs::remove_dir_all(root.join("a")));
    for (path, text) in &files {
        put(&root, path, text);
    }
    let path = rustdoc_shim(&root, "\"$real\" \"$@\"; code=$?\necho \"//! $$\" >> \"$root/a/src/m.rs\"\nexit $code");
    let (code, text) = rustdoc_in(&root, &["-p", "a"], &[("PATH", &path)]);
    assert_eq!(code, Some(125), "{text}");
    assert!(last_said(&text).contains("can't tell, files of lib a changed while it was linted"), "{text}");
}

/// The last line of one-unit's, with stdout behind stderr.
fn last_said(text: &str) -> &str {
    text.lines().rfind(|line| line.starts_with("one-unit: ")).unwrap_or_default()
}

/// A record stands for one toolchain, one set of flags and features, and everything the crate read.
#[test]
fn rustdoc_takes_no_record_for_anything_else() {
    let lib = "//! Crate.\n#![doc = include_str!(\"../../outside.md\")]\nmod m;\n#[doc = mac::docs!()]\npub struct S;\n\
               #[cfg(feature = \"x\")]\n/// See [`nothing`].\npub fn x() {}\n/// .\npub const V: Option<&str> = option_env!(\"MARK\");\n";
    let mac = "//! Macros.\nuse proc_macro::TokenStream;\n\n/// Docs.\n#[proc_macro]\npub fn docs(_: TokenStream) -> TokenStream {\n    \
               \"\\\"Fine.\\\"\".parse().unwrap()\n}\n";
    let manifest =
        "[features]\nx = []\n\n[dependencies]\nmac = { path = \"../mac\" }\n\n[package.metadata.one-unit]\nreads = [\"../listed\"]\n";
    let (root, path) = doc_workspace(
        "records",
        &[
            ("a/Cargo.toml", &package("a", manifest)),
            ("a/src/lib.rs", lib),
            ("a/src/m.rs", "//! Fine.\n"),
            ("mac/Cargo.toml", &package("mac", "[lib]\nproc-macro = true\n")),
            ("mac/src/lib.rs", mac),
            ("outside.md", "Fine.\n"),
            ("listed/one.md", "1\n"),
        ],
    );
    let run = |args: &[&str], env: &[(&str, &str)]| {
        let before = passes_of(&root, "a");
        let mut all: Vec<(&str, &std::ffi::OsStr)> = vec![("PATH", &path)];
        all.extend(env.iter().map(|(name, value)| (*name, value.as_ref())));
        let (code, text) = rustdoc_in(&root, &[&["-p", "a"], args].concat(), &all);
        (code, passes_of(&root, "a") - before, text)
    };
    let same = |why: &str| {
        let (code, passes, text) = run(&[], &[]);
        assert_eq!((code, passes), (Some(0), 0), "{why}: {text}");
    };
    let (code, _, text) = run(&[], &[]);
    assert_eq!(code, Some(0), "{text}");
    same("nothing changed");

    let (code, _, text) = run(&["--", "--features", "x"], &[]);
    assert_eq!(code, Some(1), "another feature set: {text}");
    let (code, _, text) = run(&["--", "--release"], &[]);
    assert_eq!(code, Some(0), "{text}");
    let (code, passes, text) = run(&[], &[("MARK", "1")]);
    assert_eq!(code, Some(0), "{text}");
    assert!(passes >= 2, "a variable it reads: {text}");
    let (_, _, _) = run(&[], &[]);
    same("the variable is gone again");

    // Flags in the manifest reach rustdoc as arguments.
    put(&root, "a/Cargo.toml", &package("a", &format!("{manifest}\n[lints.rustdoc]\nmissing_crate_level_docs = \"deny\"\n")));
    let (code, passes, text) = run(&[], &[]);
    assert_eq!(code, Some(0), "{text}");
    assert!(passes >= 2, "another lint level: {text}");
    put(&root, "a/Cargo.toml", &package("a", manifest));
    same("the first flags");

    // A file outside the package that it includes, one that `reads` names, and one that is new there.
    for (file, text, code) in [("outside.md", "See [`nothing`].\n", 1), ("listed/one.md", "2\n", 0), ("listed/two.md", "1\n", 0)] {
        let old = fs::read_to_string(root.join(file)).ok();
        put(&root, file, text);
        let (got, passes, text) = run(&[], &[]);
        assert_eq!(got, Some(code), "{file}: {text}");
        assert!(passes >= 2, "{file}: {text}");
        match old {
            Some(old) => put(&root, file, &old),
            None => fs::remove_file(root.join(file)).unwrap(),
        }
        run(&[], &[]);
        same(file);
    }
    // rustc refuses a module in two places, and no file that the record names changed.
    put(&root, "a/src/m/mod.rs", "");
    assert_eq!(run(&[], &[]).0, Some(1), "a module in two places");
    fs::remove_dir_all(root.join("a/src/m")).unwrap();
    same("in one again");

    // What a macro writes, with no change to the crate that uses it. The macro's own docs are linted as any.
    put(&root, "mac/src/lib.rs", &mac.replace("Fine.", "See [`nothing`]."));
    assert_eq!(run(&[], &[]).0, Some(1), "another macro");
    put(&root, "mac/src/lib.rs", &mac.replace("/// Docs.", "/// See [`nothing`]."));
    let (code, text) = rustdoc_in(&root, &["-p", "mac"], &[]);
    assert_eq!(code, Some(1), "{text}");
    put(&root, "mac/src/lib.rs", mac);
    run(&[], &[]);
    same("the first macro");

    // The same arguments for another rustdoc.
    let other = format!("[ \"$1\" = -vV ] && {{ \"$real\" -vV; echo other; exit; }}\n{LOGGED}");
    rustdoc_shim(&root, &other);
    let (code, passes, text) = run(&[], &[]);
    assert_eq!(code, Some(0), "{text}");
    assert!(passes >= 2, "another toolchain: {text}");

    // The user's own rustdoc, by the variable that cargo reads.
    let named = root.join("shim/mine");
    fs::rename(root.join("shim/rustdoc"), &named).unwrap();
    fs::remove_file(root.join("rustdoc.log")).unwrap();
    let (code, text) = rustdoc_in(&root, &["-p", "mac"], &[("RUSTDOC", named.as_os_str())]);
    assert_eq!(code, Some(0), "{text}");
    assert!(passes_of(&root, "mac") >= 2, "{text}");
}

/// Cargo is content with a crate, or a target, that it documents nothing of.
#[test]
fn rustdoc_does_not_pass_what_was_not_documented() {
    let (root, _) = doc_workspace(
        "nothing",
        &[
            ("fine/Cargo.toml", &package("fine", "")),
            ("fine/src/lib.rs", FINE),
            ("tests-only/Cargo.toml", &package("tests-only", "")),
            ("tests-only/tests/t.rs", "//! Tests.\n"),
            ("no-doc/Cargo.toml", &package("no-doc", "[lib]\ndoc = false\n")),
            ("no-doc/src/lib.rs", BROKEN),
            ("gated/Cargo.toml", &package("gated", "[features]\ntool = []\n\n[[bin]]\nname = \"tool\"\nrequired-features = [\"tool\"]\n")),
            ("gated/src/lib.rs", FINE),
            ("gated/src/bin/tool.rs", "//! Tool.\n\n/// See [`nothing`].\nfn main() {}\n"),
            ("twins/Cargo.toml", &package("twins", "")),
            ("twins/src/lib.rs", FINE),
            ("twins/src/main.rs", "//! Never documented: it has its library's name.\nfn main() {}\n"),
            ("broken/Cargo.toml", &package("broken", "")),
            ("broken/src/lib.rs", "//! Crate.\n\n/// Fine.\npub fn f() -> u32 {\n    \"text\"\n}\n"),
            ("above/Cargo.toml", &package("above", "[dependencies]\nbroken = { path = \"../broken\" }\n")),
            ("above/src/lib.rs", BROKEN),
            ("unstable/Cargo.toml", &package("unstable", "")),
            ("unstable/src/lib.rs", "//! Crate.\n#![feature(rustc_private)]\n"),
        ],
    );
    for (args, code, says) in [
        (&["-p", "fine"][..], 0, "passed: rustdoc fine ("),
        (&["-p", "tests-only"], 125, "can't tell, cargo documents nothing of tests-only (rustdoc tests-only)"),
        (&["-p", "fine", "-p", "tests-only"], 125, "can't tell, cargo documents nothing of tests-only (rustdoc fine, tests-only)"),
        (&["-p", "no-doc"], 125, "can't tell, cargo documents nothing of no-doc"),
        (&["-p", "gated"], 125, "can't tell, cargo didn't document bin tool of gated"),
        (&["-p", "gated", "--", "--features", "tool"], 1, "FAILED: rustdoc gated"),
        (&["-p", "gated", "--", "--lib"], 125, "can't tell, cargo didn't document bin tool of gated"),
        (&["-p", "twins"], 0, "passed: rustdoc twins ("),
        // Nothing was said of `above`'s own docs, which are broken too.
        (&["-p", "above"], 125, "can't tell, cargo failed, and not on a doc lint"),
        // Cargo doesn't allow this one on a stable toolchain.
        (&["-p", "unstable"], 1, "FAILED: rustdoc unstable"),
    ] {
        let (got, text) = rustdoc_in(&root, args, &[]);
        assert_eq!(got, Some(code), "{args:?}: {text}");
        assert!(last_said(&text).contains(says), "{args:?}: {text}");
    }
    // Cargo takes this variable before the one that makes a warning fail.
    put(&root, "fine/src/lib.rs", BROKEN);
    let (code, text) = rustdoc_in(&root, &["-p", "fine"], &[("CARGO_ENCODED_RUSTDOCFLAGS", "--cap-lints\u{1f}allow".as_ref())]);
    assert_eq!(code, Some(1), "{text}");
    // A rustdoc that breaks says nothing of the crate.
    let path = rustdoc_shim(&root, "case \"$*\" in *--crate-name*) exit 101 ;; *) exec \"$real\" \"$@\" ;; esac");
    let (code, text) = rustdoc_in(&root, &["-p", "fine"], &[("PATH", &path)]);
    assert_eq!(code, Some(125), "{text}");

    for (name, code) in [("twins", 0), ("tests-only", 125), ("no-doc", 125)] {
        let mut doc = tool();
        doc.args(["doc", name]);
        let (got, text) = output_in(&root, doc, &[]);
        assert_eq!(got, Some(code), "doc {name}: {text}");
    }
}

/// With a base, a changed file that no linted crate read is no pass, as in `affected`.
#[test]
fn rustdoc_names_the_changed_files_it_does_not_cover() {
    let ws = Ws::new("rustdoc-files");
    ws.write("README.md", "Fine.\n");
    ws.write("lone/src/lib.rs", "#![doc = include_str!(\"../../README.md\")]\n");
    ws.write("app/Cargo.toml", &uses_base("[features]\nx = []\n\n[lints]\nworkspace = true\n"));
    ws.write(
        "app/src/lib.rs",
        "//! App.\n#[cfg(feature = \"x\")]\nmod m;\n#[cfg(feature = \"x\")]\n#[path = \"../tests/shared.rs\"]\nmod shared;\n",
    );
    ws.write("app/src/m.rs", "//! Fine.\n");
    ws.write("app/tests/shared.rs", "//! Fine.\n");
    ws.write("app/tests/t.rs", "//! Fine.\nmod shared;\n");
    ws.write("app/build.rs", "fn main() {}\n");
    ws.write("app/tests/inner/Cargo.toml", &package("inner", "[features]\nx = []\n"));
    ws.write("app/tests/inner/src/lib.rs", "//! Inner.\n#[cfg(feature = \"x\")]\nmod m;\n");
    ws.write("app/tests/inner/src/m.rs", "//! Fine.\n");
    let root = "[workspace]\nmembers = [\"base\", \"app\", \"app/tests/inner\", \"lone\"]\nresolver = \"3\"\n\n[workspace.lints.rustdoc]\n";
    ws.write("Cargo.toml", &format!("{root}missing_crate_level_docs = \"allow\"\n"));
    ws.lock();
    ws.commit("more");
    let broken = "//! See [`nothing`].\n";
    let rustdoc = |args: &[&str]| ws.one_unit(".", &[&["rustdoc", "main"], args].concat(), &[("CARGO_TERM_COLOR", "never")]);

    let wider = format!("{root}missing_crate_level_docs = \"warn\"\n");
    for (file, text, code, says) in [
        ("README.md", "Still fine.\n", 125, "README.md changed and no step covers it"),
        // `lone` has it in its docs.
        ("README.md", "See [`nothing`].\n", 1, "FAILED: rustdoc app, base, lone"),
        ("Cargo.toml", &*wider, 125, "Cargo.toml changed and no step covers it"),
        (".cargo/config.toml", "[build]\nrustdocflags = []\n", 125, ".cargo/config.toml changed and no step covers it"),
        ("app/src/m.rs", broken, 125, "app/src/m.rs changed and no documented crate read it (try -- --all-features)"),
        ("app/src/nobody.rs", broken, 125, "app/src/nobody.rs changed and no documented crate read it"),
        ("app/tests/shared.rs", broken, 125, "app/tests/shared.rs changed and no documented crate read it"),
        ("app/tests/inner/src/m.rs", broken, 125, "app/tests/inner/src/m.rs changed and no documented crate read it"),
        // `cargo doc` never documents these.
        ("app/tests/t.rs", broken, 0, "passed: rustdoc app, base"),
        ("app/tests/more/mod.rs", broken, 0, "passed: rustdoc app, base"),
        ("app/build.rs", "//! See [`nothing`].\nfn main() {}\n", 0, "passed: rustdoc app, base"),
    ] {
        ws.reset();
        // Something else in the change is linted.
        ws.write("base/src/lib.rs", "//! Base.\n\n/// Fine.\npub fn answer() {}\n");
        ws.write("app/README.md", "changed\n");
        ws.write(file, text);
        let (got, err) = rustdoc(&[]);
        assert_eq!(got, Some(code), "{file}: {err}");
        assert!(last(&err).contains(says), "{file}: {err}");
        assert!(!last(&err).contains("path+file"), "{file}: {err}");
    }
    ws.reset();
    ws.write("app/src/m.rs", broken);
    let (code, err) = rustdoc(&["--", "--all-features"]);
    assert_eq!(code, Some(1), "{err}");
    ws.reset();
    ws.write("README.md", "Also fine.\n");
    ws.write("app/README.md", "changed\n");
    let (code, err) = rustdoc(&["--ignore", "README.md"]);
    assert_eq!(code, Some(0), "the user's word, as in affected: {err}");
    let (code, err) = ws.one_unit(".", &["rustdoc", "HEAD", "--ignore", "README.md", "--ignore", "app"], &[]);
    assert_eq!(code, Some(0), "a file in a crate counts, whatever is ignored: {err}");
}

/// A manifest for `app`, which uses `base`.
fn uses_base(rest: &str) -> String {
    package("app", &format!("[dependencies]\nbase = {{ path = \"../base\" }}\n\n{rest}"))
}

/// A crate that uses the changed one only with a feature that cargo was asked for, or that shares a dependency whose features
/// changed.
#[test]
fn rustdoc_reaches_the_crates_that_only_a_feature_connects() {
    let ws = Ws::new("rustdoc-optional");
    let optional = "[features]\nx = [\"dep:base\"]\n\n[dependencies]\nbase = { path = \"../base\", optional = true }\n";
    ws.write("app/Cargo.toml", &package("app", optional));
    ws.write("app/src/lib.rs", "//! App.\n\n#[cfg(feature = \"x\")]\n/// See [`base::answer`].\npub fn run() {}\n");
    ws.lock();
    ws.commit("optional");
    ws.write("base/src/lib.rs", "//! Base.\n\n/// Renamed.\npub fn reply() {}\n");
    let (code, err) = ws.one_unit(".", &["rustdoc", "main", "--", "--all-features"], &[]);
    assert_eq!(code, Some(1), "{err}");

    let ws = Ws::with_shared("rustdoc-shared");
    ws.write("base/Cargo.toml", &uses("base", "dep", ""));
    let (code, err) = ws.one_unit(".", &["rustdoc", "main"], &[]);
    assert_eq!(code, Some(125), "{err}");
    assert!(last(&err).contains("features changed of dep, used by lone, which this didn't lint"), "{err}");
}

/// `#![feature]` passes where rustc lets it through and nowhere else, whatever a run before it was allowed.
#[test]
fn rustdoc_allows_a_feature_only_where_cargo_doc_does() {
    let (root, _) = doc_workspace(
        "bootstrap",
        &[
            ("a/Cargo.toml", &package("a", "")),
            ("a/src/lib.rs", "//! Crate.\n#![feature(rustc_private)]\n"),
            ("reader/Cargo.toml", &package("reader", "")),
            ("reader/src/lib.rs", "//! Crate.\n\n/// Text.\npub const B: Option<&str> = option_env!(\"RUSTC_BOOTSTRAP\");\n"),
        ],
    );
    let run = |name: &str, value: Option<&str>| {
        let env: Vec<_> = value.iter().map(|value| ("RUSTC_BOOTSTRAP", std::ffi::OsStr::new(*value))).collect();
        rustdoc_in(&root, &["-p", name], &env)
    };
    // What `cargo doc` said of each, with 1.100.1. The first leaves a record.
    for (value, code) in [
        (Some("1"), 0),
        (None, 1),
        (Some("a"), 0),
        (Some("x,a"), 0),
        (Some("other"), 1),
        (Some("0"), 1),
        (Some("-1"), 1),
        (Some(""), 1),
        (Some("1"), 0),
    ] {
        let (got, text) = run("a", value);
        assert_eq!(got, Some(code), "{value:?}: {text}");
    }
    // The same from cargo's configuration, and then without it.
    put(&root, ".cargo/config.toml", "[env]\nRUSTC_BOOTSTRAP = \"1\"\n");
    let (code, text) = run("a", None);
    assert_eq!(code, Some(0), "{text}");
    fs::remove_file(root.join(".cargo/config.toml")).unwrap();
    let (code, text) = run("a", None);
    assert_eq!(code, Some(1), "{text}");

    // It is 1 in the passes, so a crate that reads it is linted as it would be with 1.
    for (value, code) in [(None, 125), (Some("1"), 0), (None, 125)] {
        let (got, text) = run("reader", value);
        assert_eq!(got, Some(code), "{value:?}: {text}");
    }
    let (code, text) = rustdoc_in(&root, &["-p", "reader"], &[("RUSTC_BOOTSTRAP", "1".as_ref()), ("RUST_TARGET_PATH", "/none".as_ref())]);
    assert_eq!(code, Some(125), "{text}");
    // A warning that cargo is told to leave out still fails.
    put(&root, "reader/src/lib.rs", BROKEN);
    let (code, text) = rustdoc_in(&root, &["-p", "reader"], &[("CARGO_BUILD_WARNINGS", "allow".as_ref())]);
    assert_eq!(code, Some(1), "{text}");
}

/// A library and a binary of one root file: the answer for one never stands for the other, whichever the directory lists first.
#[test]
fn rustdoc_takes_no_report_for_another_target_of_the_same_file() {
    let bin = "\n[[bin]]\nname = \"x\"\npath = \"src/lib.rs\"\n";
    let gated = format!("[features]\nmore = []\n{bin}required-features = [\"more\"]\n");
    let lib = "//! Crate.\n#[allow(dead_code)]\nfn main() {}\n";
    let (root, _) = doc_workspace("one-file", &[("a/Cargo.toml", &package("a", &gated)), ("a/src/lib.rs", lib)]);
    let (code, text) = rustdoc_in(&root, &["-p", "a"], &[]);
    assert_eq!(code, Some(125), "{text}");
    assert!(last_said(&text).contains("cargo didn't document bin x of a"), "{text}");
    let (code, text) = rustdoc_in(&root, &["-p", "a", "--", "--features", "more"], &[]);
    assert_eq!(code, Some(0), "{text}");

    // Only the binary's own file never holds still. Another feature's name is another name for each report.
    let lib =
        "//! Crate.\n#![doc = include_str!(concat!(\"../\", env!(\"CARGO_CRATE_NAME\"), \".md\"))]\n#[allow(dead_code)]\nfn main() {}\n";
    let path = rustdoc_shim(
        &root,
        "\"$real\" \"$@\"; code=$?\ncase \"$*\" in *'--crate-name x '*) echo \"$$\" >> \"$root/a/x.md\" ;; esac\nexit $code",
    );
    for name in ["f0", "f1", "f2", "f3", "f4", "f5", "f6", "f7"] {
        put(&root, "a/Cargo.toml", &package("a", &format!("[features]\n{name} = []\n{bin}")));
        put(&root, "a/src/lib.rs", lib);
        put(&root, "a/a.md", "Fine.\n");
        put(&root, "a/x.md", "Fine.\n");
        let (code, text) = rustdoc_in(&root, &["-p", "a"], &[("PATH", &path)]);
        assert_eq!(code, Some(125), "{name}: {text}");
        assert!(last_said(&text).contains("files of bin x changed while it was linted"), "{name}: {text}");
    }
}

/// A cargo that writes each call to `calls`, one line each.
fn every_call(ws: &Ws) -> [(&'static str, String); 3] {
    let (fake, calls) = (ws.root.join("cargo"), ws.root.join("calls"));
    fs::write(&fake, "#!/bin/sh\necho \"$*\" >> \"$CALLS\"\nexec \"$REAL_CARGO\" \"$@\"\n").unwrap();
    fs::set_permissions(&fake, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let text = |path: PathBuf| path.to_str().unwrap().to_owned();
    let real = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    [("CARGO", text(fake)), ("REAL_CARGO", real), ("CALLS", text(calls))]
}

/// A name, the files that change, the exit code of a run and the lines of the plan.
type Case<'a> = (&'a str, &'a [(&'a str, &'a str)], i32, &'a str);

/// The crates in the plan are the ones that cargo is then started for, step by step, and the plan starts cargo only to read.
#[test]
fn affected_plans_what_a_run_builds_and_builds_nothing() {
    let ws = Ws::with_shared("plan");
    ws.write("base/build.rs", "fn main() {\n    println!(\"cargo::rerun-if-changed=build.rs\");\n}\n");
    ws.write("third/Cargo.toml", &package("third", "[dev-dependencies]\nbase = { path = \"../base\" }\n"));
    ws.write("third/src/lib.rs", "// x\n");
    ws.lock();
    ws.commit("a build script and a dev edge");
    let env = every_call(&ws);
    let env = env.each_ref().map(|(name, value)| (*name, value.as_str()));
    let calls = || fs::read_to_string(ws.root.join("calls")).unwrap();

    let lib = "pub fn answer() -> u32 {\n    43\n}\n";
    let cases: [Case<'_>; 6] = [
        (
            "a file",
            &[("base/src/lib.rs", lib)],
            0,
            "clippy and test base: base/src/lib.rs changed\nclippy app: uses base\nclippy third: its tests use base\n",
        ),
        (
            "one in no crate as well",
            &[("base/src/lib.rs", lib), ("docs/a.md", "a\n")],
            125,
            "clippy and test base: base/src/lib.rs changed\nclippy app: uses base\nclippy third: its tests use base\n",
        ),
        (
            "a feature that others share",
            &[("base/Cargo.toml", &uses("base", "dep", ""))],
            0,
            "clippy and test base: base/Cargo.toml changed\nclippy app: uses base\nclippy third: its tests use base\n\
             test app: uses dep through base; dep has other features now\n\
             clippy and test lone: uses dep; dep has other features now\n\
             test third: its tests use dep through base; dep has other features now\n",
        ),
        (
            "a crate that takes the file of another",
            &[("lone/src/lib.rs", "pub const X: &str = include_str!(\"../../app/README.md\");\n"), ("app/README.md", "more\n")],
            0,
            "clippy and test app: app/README.md changed\nclippy and test lone: lone/src/lib.rs changed\n",
        ),
        ("a file that nothing compiles", &[("lone/src/stray.rs", "")], 125, "clippy and test lone: lone/src/stray.rs changed\n"),
        (
            "a path crate that is no member",
            &[("vendor/dep/src/lib.rs", "pub fn more() {}\npub fn loud() -> bool {\n    false\n}\n")],
            125,
            "clippy app: uses dep through base\nclippy base: uses dep\nclippy lone: uses dep\nclippy third: its tests use dep through base\n",
        ),
    ];
    for (name, files, code, lines) in cases {
        ws.reset();
        drop(fs::remove_dir_all(&ws.target));
        for (path, text) in files {
            ws.write(path, text);
        }
        fs::write(ws.root.join("calls"), "").unwrap();
        let before = ws.files();
        let (planned, out, says) = ws.plan(".", &["main"], &env);
        assert_eq!(out, lines, "{name}: {says}");
        assert_eq!(planned, Some(if name == "a file that nothing compiles" { 0 } else { code }), "{name}: {says}");
        assert!(says.contains("only a build tells the rest"), "{name}: {says}");
        assert!(calls().lines().all(|call| call.starts_with("metadata ") || call.starts_with("tree ")), "{name}: {}", calls());
        assert!(!ws.target.exists() && before == ws.files(), "{name}: it wrote something");

        fs::write(ws.root.join("calls"), "").unwrap();
        let (got, err) = ws.affected_with(".", &["main"], &env);
        assert_eq!(got, Some(code), "{name}: {err}");
        let mut run = BTreeMap::from([("clippy", BTreeSet::new()), ("test", BTreeSet::new())]);
        for call in calls().lines() {
            if let Some(crates) = run.get_mut(call.split(' ').next().unwrap()) {
                let ids = call.split(" -p ").skip(1).map(|rest| rest.split(['#', ' ']).next().unwrap());
                crates.extend(ids.map(|id| id.rsplit('/').next().unwrap().to_owned()));
            }
        }
        assert_eq!(lists_of(&out), run, "{name}: {}", calls());
    }
}

/// In a large workspace each of these takes long, so none waits for another: here each one ends only when the others have started.
#[test]
fn affected_plan_reads_the_features_beside_the_sources_and_asks_for_each_step_at_once() {
    let ws = Ws::with_shared("plan-at-once");
    ws.write("third/Cargo.toml", &package("third", "[dev-dependencies]\nbase = { path = \"../base\" }\n"));
    ws.write("third/src/lib.rs", "// x\n");
    ws.write("base/old.txt", "x\n");
    ws.lock();
    ws.commit("a dev edge");
    ws.write("base/Cargo.toml", &uses("base", "dep", ""));
    fs::remove_file(ws.dir.join("base/old.txt")).unwrap();

    let (bin, started) = (ws.root.join("bin"), ws.root.join("started"));
    fs::create_dir_all(&bin).unwrap();
    fs::create_dir_all(&started).unwrap();
    // `meet <kind> <how many>` waits until so many of the kind have started. The cap is for a version where they never do.
    let meet = "meet() {\n  i=0\n  while [ $(ls \"$STARTED\" | grep -c \"^$1\") -lt $2 ]; do\n    \
                i=$((i + 1)); [ $i -gt 400 ] && echo \"error: $1 alone\" >&2 && exit 9; sleep 0.05\n  done\n}\n";
    let cargo = "case \"$*\" in\n\
                 *' -p '*) : > \"$STARTED/step.$$\"; meet step 3 ;;\n\
                 'tree '*) : > \"$STARTED/whole.$$\"; meet whole 2 ;;\n\
                 esac\necho \"$*\" >> \"$CALLS\"\nexec \"$REAL_CARGO\" \"$@\"\n";
    let git = "case \" $* \" in *' grep '*) meet whole 2 ;; esac\nPATH=$REAL_PATH exec git \"$@\"\n";
    for (name, text) in [("cargo", cargo), ("git", git)] {
        fs::write(bin.join(name), format!("#!/bin/sh\n{meet}{text}")).unwrap();
        fs::set_permissions(bin.join(name), std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    }
    let text = |path: PathBuf| path.to_str().unwrap().to_owned();
    let real_path = std::env::var("PATH").unwrap();
    let env = [
        ("CARGO", text(bin.join("cargo"))),
        ("REAL_CARGO", std::env::var("CARGO").unwrap_or_else(|_| "cargo".into())),
        ("CALLS", text(ws.root.join("calls"))),
        ("STARTED", text(started)),
        ("PATH", format!("{}:{real_path}", text(bin))),
        ("REAL_PATH", real_path),
    ];
    let (code, out, says) = ws.plan(".", &["main"], &env.each_ref().map(|(name, value)| (*name, value.as_str())));
    let lines = "clippy and test base: base/Cargo.toml changed\nclippy app: uses base\nclippy third: its tests use base\n\
                 test app: uses dep through base; dep has other features now\n\
                 clippy and test lone: uses dep; dep has other features now\n\
                 test third: its tests use dep through base; dep has other features now\n";
    assert_eq!((code, out.as_str()), (Some(0), lines), "{says}");
    let calls = fs::read_to_string(ws.root.join("calls")).unwrap();
    let trees: Vec<&str> = calls.lines().filter(|call| call.starts_with("tree ")).collect();
    assert_eq!((trees.len(), trees.iter().collect::<BTreeSet<_>>().len()), (5, 5), "each is asked once: {calls}");
}

#[test]
fn affected_plan_ends_like_no_pass_and_has_no_lines_without_a_plan() {
    let ws = Ws::new("plan-codes");
    ws.write("base/src/lib.rs", "this doesn't compile\n");
    let (code, _, says) = ws.plan(".", &["main"], &[]);
    assert_eq!(code, Some(0), "{says}");
    assert!(last(&says).starts_with("one-unit: planned, nothing was checked: affected main: clippy 2, test 1, of 3 crates ("), "{says}");
    ws.write("docs/a.md", "a\n");
    let (code, _, says) = ws.plan(".", &["main", "--all-features"], &[]);
    assert_eq!(code, Some(125), "{says}");
    let end = "one-unit: can't tell, docs/a.md changed and no step covers it \
               (planned, nothing was checked: affected main --all-features: clippy 2, test 1, of 3 crates)";
    assert!(last(&says).starts_with(end), "{says}");
    // A file that is gone and may still be named.
    ws.reset();
    ws.write("lone/src/lib.rs", "#[cfg(any())]\nmod old;\n");
    ws.write("lone/src/old.rs", "");
    ws.commit("old");
    fs::remove_file(ws.dir.join("lone/src/old.rs")).unwrap();
    let (code, out, says) = ws.plan(".", &["main"], &[]);
    assert_eq!((code, out.as_str()), (Some(125), "clippy and test lone: lone/src/old.rs changed\n"), "{says}");
    assert!(last(&says).contains("can't tell, lone/src/old.rs is gone and "), "{says}");

    // Where a run stops before it builds, there is no plan.
    ws.reset();
    let (code, out, says) = ws.plan(".", &["main"], &[]);
    assert_eq!((code, out.as_str()), (Some(125), ""), "{says}");
    ws.write("docs/a.md", "a\n");
    let (code, out, says) = ws.plan(".", &["main"], &[]);
    assert_eq!((code, out.as_str()), (Some(125), ""), "{says}");
    assert!(last(&says).contains("no changed file belongs to a crate"), "{says}");
    let (code, out, says) = ws.plan(".", &["no-such-base"], &[]);
    assert_eq!((code, out.as_str()), (Some(125), ""), "{says}");
}

/// Only the tests of `base` use what the lockfile changed, so `app`, which uses `base`, isn't linted for it. If the new version
/// takes a feature away that `app` relied on, the features say so.
#[test]
fn affected_stops_at_a_dev_edge_from_the_lock_file_unless_a_feature_goes_past_it() {
    let ws = Ws::with_shared("lock-dev");
    let (dep, mid) = (ws.root.join("dep"), ws.root.join("mid"));
    for (dir, lib) in [(&dep, "#[cfg(feature = \"more\")]\npub fn more() {}\n"), (&mid, "")] {
        repository(dir, lib);
    }
    let on =
        |name: &str, features: &str| format!("{name} = {{ git = \"file://{}/{name}\", features = [{features}] }}\n", ws.root.display());
    let asks =
        |features: &str, version: &str| package("mid", &format!("[dependencies]\n{}", on("dep", features))).replace("0.0.0", version);
    publish(&dep, &package("dep", "[features]\nmore = []\n"));
    publish(&mid, &asks("\"more\"", "1.0.0"));
    ws.write("base/Cargo.toml", &package("base", &format!("[dev-dependencies]\n{}", on("mid", ""))));
    ws.write("app/Cargo.toml", &package("app", &format!("[dependencies]\nbase = {{ path = \"../base\" }}\n{}", on("dep", ""))));
    ws.write("app/src/lib.rs", "pub fn run() -> u32 {\n    dep::more();\n    base::answer()\n}\n");
    ws.write("lone/Cargo.toml", &package("lone", ""));
    ws.write("lone/src/lib.rs", "");
    let cargo = |args: &[&str]| {
        let mut cmd = cargo();
        cmd.args(args).current_dir(&ws.dir).env("CARGO_HOME", ws.root.join("cargo-home"));
        assert!(cmd.status().unwrap().success(), "cargo {args:?}");
    };
    cargo(&["generate-lockfile"]);
    cargo(&["fetch"]);
    ws.commit("by git");
    assert!(ws.check_all_targets());

    publish(&mid, &asks("\"more\"", "1.0.1"));
    cargo(&["update", "mid"]);
    assert!(ws.check_all_targets());
    let (code, out, says) = ws.plan(".", &["main"], &[]);
    assert_eq!(
        (code, out.as_str()),
        (Some(0), "clippy and test base: its tests use mid; mid 1.0.1 is different in Cargo.lock\n"),
        "{says}"
    );
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(0), "{err}");
    assert!(last(&err).starts_with("one-unit: passed: affected main: clippy and test base ("), "{err}");

    publish(&mid, &asks("", "1.0.2"));
    cargo(&["update", "mid"]);
    assert!(!ws.check_all_targets());
    let (code, err) = ws.affected(&["main"]);
    assert_eq!(code, Some(1), "{err}");
    assert!(last(&err).starts_with("one-unit: FAILED: affected main: clippy app"), "{err}");
}

/// The sets `one-unit clippy --affected` lints, each a name with the rest of its table.
fn clippy_sets(ws: &Ws, sets: &[(&str, &str)]) {
    let table = |(name, rest): &(&str, &str)| format!("\n[[workspace.metadata.one-unit.clippy.sets]]\nname = \"{name}\"\n{rest}\n");
    let sets: String = sets.iter().map(table).collect();
    ws.write("Cargo.toml", &format!("[workspace]\nmembers = [\"base\", \"app\", \"lone\"]\nresolver = \"3\"\n{sets}"));
    ws.commit("sets");
}

/// What each set did, from what the command says of it: linted, passed before, and the same as in an earlier set.
fn set_counts(err: &str) -> Vec<[usize; 3]> {
    let lines = err.lines().filter(|line| line.starts_with("one-unit: clippy set `"));
    let counts =
        |line: &str| line.rsplit_once("): ").unwrap().1.split(", ").map(|part| part.split(' ').next().unwrap().parse().unwrap()).collect();
    lines.map(counts).map(|counts: Vec<usize>| counts.try_into().unwrap()).collect()
}

/// A crate that is linted for a target whose standard library isn't installed: it is its own `core`. Without the harness its tests
/// need no `test` crate either.
fn without_core(ws: &Ws, name: &str, rest: &str) {
    let lib = "[package]\nname = \"NAME\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n[lib]\nharness = false\ndoctest = false\n";
    ws.write(&format!("{name}/Cargo.toml"), &lib.replace("NAME", name));
    let lang = "#![allow(internal_features)]\n#![feature(no_core, lang_items)]\n#![no_core]\n#![cfg_attr(test, no_main)]\n\n#[lang = \"pointee_sized\"]\npub trait PointeeSized {}\n\
                #[lang = \"meta_sized\"]\npub trait MetaSized: PointeeSized {}\n#[lang = \"sized\"]\npub trait Sized: MetaSized {}\n";
    ws.write(&format!("{name}/src/lib.rs"), &format!("{lang}{rest}"));
}

const WINDOWS: &str = "x86_64-pc-windows-msvc";
const FREEBSD: &str = "x86_64-unknown-freebsd";

#[test]
fn clippy_affected_fails_in_the_only_set_that_has_the_lint() {
    let ws = Ws::new("clippy-sets");
    let manifest = "[package]\nname = \"base\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n[features]\ndefault = [\"std\"]\nstd = []\nextra = []\n\n\
                    [lints.rust]\nunexpected_cfgs = { level = \"warn\", check-cfg = ['cfg(special)'] }\n";
    ws.write("base/Cargo.toml", manifest);
    ws.write("app/Cargo.toml", &package("app", "[dependencies]\nbase = { path = \"../base\", default-features = false }\n"));
    clippy_sets(
        &ws,
        &[
            ("host", ""),
            ("extra", "features = [\"base/extra\"]"),
            ("bare", "no-default-features = true"),
            ("special", "cfg = [\"special\"]"),
            ("release", "profile = \"release\""),
        ],
    );
    let lib = |cfg: &str| {
        let (always, never) = ("pub fn answer() -> u32 {\n    42\n}\n", "pub fn lint(x: bool) -> bool {\n    x == true\n}\n");
        format!("{always}\n#[cfg({cfg})]\n{never}")
    };
    for (cfg, only) in
        [("feature = \"extra\"", "extra"), ("not(feature = \"std\")", "bare"), ("special", "special"), ("not(debug_assertions)", "release")]
    {
        ws.write("base/src/lib.rs", &lib(cfg));
        let (code, err) = ws.one_unit(".", &["clippy", "--affected", "main"], &[]);
        assert_eq!(code, Some(1), "{cfg}: {err}");
        assert!(last(&err).starts_with(&format!("one-unit: FAILED: clippy --affected main: base (set `{only}`) (")), "{cfg}: {err}");
        assert!(err.contains("equality checks against true") && err.contains(&format!("in crate `base`, set `{only}`")), "{cfg}: {err}");
        assert_eq!(err.matches("equality checks against true").count(), 1, "the library and its tests say it once: {err}");
    }
    ws.write("base/src/lib.rs", "pub fn answer() -> u32 {\n    43\n}\n");
    let (code, err) = ws.one_unit(".", &["clippy", "--affected", "main"], &[]);
    assert_eq!(code, Some(0), "{err}");
    assert!(last(&err).starts_with("one-unit: passed: clippy --affected main: app, base in 5 sets ("), "{err}");
    assert!(!err.contains("lone"), "{err}");
}

/// Without the set's flags cargo's graph has no `app -> base`, so the change alone doesn't say that `app` has to be linted.
#[test]
fn clippy_affected_lints_a_dependent_that_only_the_sets_cfg_makes_one() {
    let ws = Ws::new("clippy-cfg-dependent");
    let lints = "[lints.rust]\nunexpected_cfgs = { level = \"warn\", check-cfg = ['cfg(special)'] }\n";
    let table = "[target.'cfg(special)'.dependencies]\nbase = { path = \"../base\" }\n";
    ws.write("app/Cargo.toml", &package("app", &format!("{table}\n{lints}")));
    ws.write("app/src/lib.rs", "#[cfg(special)]\npub fn run() -> u32 {\n    base::answer()\n}\n");
    for flags in ["cfg = [\"special\"]", "env = { RUSTFLAGS = \"--cfg special\" }"] {
        clippy_sets(&ws, &[("host", ""), ("special", flags)]);
        ws.write("base/src/lib.rs", "pub fn answer() -> u64 {\n    43\n}\n");
        let (code, err) = ws.one_unit(".", &["clippy", "--affected", "main"], &[]);
        assert_eq!(code, Some(1), "{flags}: {err}");
        assert!(last(&err).starts_with("one-unit: FAILED: clippy --affected main: app (set `special`) ("), "{flags}: {err}");
        ws.reset();
    }
}

/// `fuzz` compiles `base`, but lints only itself.
#[test]
fn clippy_affected_says_nothing_of_a_crate_when_every_set_is_for_another_workspace() {
    let ws = Ws::new("clippy-elsewhere");
    ws.write("fuzz/Cargo.toml", &format!("{}\n[workspace]\n", package("fuzz", "[dependencies]\nbase = { path = \"../base\" }\n")));
    ws.write("fuzz/src/lib.rs", "pub fn fuzz() -> u32 {\n    base::answer()\n}\n");
    let lock = "version = 4\n\n[[package]]\nname = \"base\"\nversion = \"0.0.0\"\n\n[[package]]\nname = \"fuzz\"\nversion = \"0.0.0\"\ndependencies = [\n \"base\",\n]\n";
    ws.write("fuzz/Cargo.lock", lock);
    clippy_sets(&ws, &[("fuzz", "workspace = \"fuzz\"")]);
    let run = || ws.one_unit(".", &["clippy", "--affected", "main"], &[]);

    ws.write("base/src/lib.rs", "pub fn answer() -> u32 {\n    43\n}\n");
    let (code, err) = run();
    assert_eq!(code, Some(125), "{err}");
    assert!(last(&err).contains("no set is for the workspace of app, base"), "{err}");
    // What does fail is still said.
    ws.write("fuzz/src/lib.rs", "pub fn fuzz() -> u64 {\n    base::answer()\n}\n");
    let (code, err) = run();
    assert_eq!(code, Some(1), "{err}");
    ws.reset();
    // The set answers for its own crates.
    ws.write("fuzz/src/lib.rs", "pub fn fuzz() -> u32 {\n    base::answer() + 1\n}\n");
    let (code, err) = run();
    assert_eq!(code, Some(0), "{err}");
}

/// Cargo refuses a feature that no crate it is asked for has, so the ones that have it are linted along.
#[test]
fn clippy_affected_asks_for_the_crates_that_have_the_sets_features() {
    let ws = Ws::new("clippy-features");
    ws.write("base/Cargo.toml", &package("base", "[features]\nextra = []\n"));
    clippy_sets(&ws, &[("plain", "features = [\"extra\"]"), ("named", "features = [\"base/extra\"]\nprofile = \"release\"")]);
    ws.write("lone/src/lib.rs", "pub fn one() -> u32 {\n    1\n}\n");
    for counts in [[1, 0, 0], [0, 1, 0]] {
        let (code, err) = ws.one_unit(".", &["clippy", "--affected", "main"], &[]);
        assert_eq!((code, set_counts(&err)), (Some(0), vec![counts; 2]), "{err}");
        assert!(!err.contains("Checking app"), "{err}");
    }
}

/// `lone` alone would get `base` without the feature that `app` asks for: then what was linted isn't what the stamp would say.
#[test]
fn clippy_affected_lints_a_crate_with_the_features_its_key_has() {
    let ws = Ws::new("clippy-unified");
    ws.write("base/Cargo.toml", &package("base", "[features]\nextra = []\n"));
    ws.write("app/Cargo.toml", &package("app", "[dependencies]\nbase = { path = \"../base\", features = [\"extra\"] }\n"));
    ws.write("lone/Cargo.toml", &package("lone", "[dependencies]\nbase = { path = \"../base\" }\n"));
    ws.write("lone/src/lib.rs", "pub fn one() -> u32 {\n    base::answer()\n}\n");
    ws.lock();
    clippy_sets(&ws, &[("host", "")]);
    ws.write("app/src/lib.rs", "pub fn run() -> u32 {\n    base::answer() + 1\n}\n");
    ws.write("lone/src/lib.rs", "pub fn one() -> u32 {\n    base::answer() + 1\n}\n");
    for counts in [[2, 0, 0], [0, 2, 0], [1, 1, 0], [0, 2, 0]] {
        if counts == [1, 1, 0] {
            ws.write("lone/src/lib.rs", "pub fn two() -> u32 {\n    base::answer() + 2\n}\n");
        }
        let (code, err) = ws.one_unit(".", &["clippy", "--affected", "main"], &[]);
        assert_eq!((code, set_counts(&err)), (Some(0), vec![counts]), "{err}");
    }
}

#[test]
fn clippy_affected_lints_on_each_target_only_the_crate_that_can_tell_them_apart() {
    let ws = Ws::new("clippy-targets");
    without_core(&ws, "lone", "");
    let env = "env = { RUSTC_BOOTSTRAP = \"1\" }";
    let target = |triple: &str| format!("target = \"{triple}\"\n{env}");
    clippy_sets(&ws, &[("host", env), ("windows", &target(WINDOWS)), ("freebsd", &target(FREEBSD))]);
    let run = || ws.one_unit(".", &["clippy", "--affected", "main"], &[]);

    // `base` and `app` need a `core` that isn't there for the other targets, so linting them there would be no pass. `lone` is asked for
    // too, as the sets have an `env`.
    ws.write("base/src/lib.rs", "pub fn answer() -> u32 {\n    43\n}\n");
    let (code, err) = run();
    assert_eq!((code, set_counts(&err)), (Some(0), vec![[3, 0, 0], [0, 0, 3], [0, 0, 3]]), "{err}");
    let (code, err) = run();
    assert_eq!((code, set_counts(&err)), (Some(0), vec![[0, 3, 0], [0, 0, 3], [0, 0, 3]]), "{err}");

    without_core(&ws, "lone", "\n#[cfg(windows)]\npub trait OnWindows {}\n");
    let (code, err) = run();
    assert_eq!((code, set_counts(&err)), (Some(0), vec![[1, 2, 0], [1, 0, 2], [1, 0, 2]]), "{err}");
    let (code, err) = run();
    assert_eq!((code, set_counts(&err)), (Some(0), vec![[0, 3, 0], [0, 1, 2], [0, 1, 2]]), "{err}");

    // Only there, and it is seen there.
    for (cfg, only) in [("windows", "windows"), ("target_os = \"freebsd\"", "freebsd")] {
        without_core(&ws, "lone", &format!("\n#[cfg({cfg})]\nfn unused() {{}}\n"));
        let (code, err) = run();
        assert_eq!(code, Some(1), "{err}");
        assert!(last(&err).starts_with(&format!("one-unit: FAILED: clippy --affected main: lone (set `{only}`) (")), "{err}");
    }

    // A crate that can tell, for a target that can't be built for, isn't one that failed.
    ws.reset();
    ws.write("base/src/lib.rs", "pub fn answer() -> u32 {\n    if cfg!(windows) { 1 } else { 2 }\n}\n");
    let (code, err) = run();
    assert_eq!(code, Some(125), "{err}");
    assert!(last(&err).contains(&format!("set `windows`: the standard library of {WINDOWS} isn't installed")), "{err}");
}

#[test]
fn clippy_affected_lints_again_what_a_stamp_cant_answer_for() {
    let ws = Ws::new("clippy-stamps");
    clippy_sets(&ws, &[("host", "")]);
    let run = || {
        let (code, err) = ws.one_unit(".", &["clippy", "--affected", "main"], &[]);
        (code, set_counts(&err), err)
    };
    let settled = |linted: usize, reused: usize, why: &str| {
        let (code, counts, err) = run();
        assert_eq!((code, counts), (Some(0), vec![[linted, reused, 0]]), "{why}: {err}");
    };
    ws.write("base/src/lib.rs", "pub fn answer() -> u32 {\n    43\n}\n");
    settled(2, 0, "new");
    settled(0, 2, "as it was");
    ws.write("app/src/lib.rs", "pub fn run() -> u32 {\n    base::answer() + 1\n}\n");
    settled(1, 1, "app changed");
    ws.write("base/src/lib.rs", "pub fn answer() -> u32 {\n    44\n}\n");
    settled(1, 1, "a body that app can't see changed");
    ws.write("clippy.toml", "too-many-arguments-threshold = 1\n");
    ws.write("app/src/lib.rs", "pub fn run(a: u32, b: u32) -> u32 {\n    base::answer() + a + b\n}\n");
    let (code, _, err) = run();
    assert_eq!(code, Some(1), "{err}");
    assert!(err.contains("too many arguments"), "{err}");
    fs::remove_file(ws.dir.join("clippy.toml")).unwrap();
    settled(1, 1, "without the configuration");

    // What rustc reads beyond the crate has no stamp, and a build script can read anything.
    ws.write("notes.txt", "x");
    ws.commit("notes");
    ws.write("app/src/lib.rs", "pub const NOTES: &str = include_str!(\"../../notes.txt\");\n");
    settled(1, 0, "reads outside");
    settled(1, 0, "reads outside, again");
    ws.write("app/src/lib.rs", "pub fn run() {}\n");
    ws.write("app/build.rs", "fn main() {\n    println!(\"cargo::rerun-if-changed=build.rs\");\n}\n");
    settled(1, 0, "a build script");
    settled(1, 0, "a build script, again");
}

/// A set's crate isn't linted again for what its lint can't see of the crates it uses.
#[test]
fn clippy_affected_stops_at_a_crate_that_cant_see_what_changed_below_it() {
    let ws = Ws::new("clippy-interface");
    ws.write("lone/Cargo.toml", &package("lone", "[dependencies]\napp = { path = \"../app\" }\n"));
    ws.lock();
    clippy_sets(&ws, &[("host", "")]);
    let base = |text: &str| ws.write("base/src/lib.rs", text);
    let settled = |counts: [usize; 3], why: &str| {
        let (code, err) = ws.one_unit(".", &["clippy", "--affected", "main"], &[]);
        assert_eq!((code, set_counts(&err)), (Some(0), vec![counts]), "{why}: {err}");
    };
    base("pub fn answer() -> u32 {\n    43\n}\n");
    settled([3, 0, 0], "new");
    base("pub fn answer() -> u32 {\n    // Why.\n    44\n}\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn answers() {}\n}\n");
    settled([1, 2, 0], "a body, a comment and a test");
    settled([0, 3, 0], "as it was");
    base("pub fn answer() -> u32 {\n    44\n}\n\npub fn more() {}\n");
    settled([3, 0, 0], "a new item");
    base("pub fn answer() -> u32 {\n    45\n}\n\npub const fn more() {}\n");
    settled([3, 0, 0], "a signature");
    ws.write("app/src/lib.rs", "pub fn run() -> u32 {\n    base::answer() + 1\n}\n");
    base("pub fn answer() -> u32 {\n    46\n}\n\npub const fn more() {}\n");
    settled([2, 1, 0], "bodies in both");
    base("pub fn answer() -> u32 {\n    47\n}\n\npub const LINE: u32 = line!();\n");
    settled([3, 0, 0], "it can tell a line");
    base("// Moved.\npub fn answer() -> u32 {\n    47\n}\n\npub const LINE: u32 = line!();\n");
    settled([3, 0, 0], "a comment above that line");

    // A body that doesn't compile fails there, whatever the others passed with.
    base("pub fn answer() -> u32 {\n    47\n}\n");
    settled([2, 1, 0], "lone passed with this in view, before app's own body changed");
    base("pub fn answer() -> u32 {\n    \"47\"\n}\n");
    let (code, err) = ws.one_unit(".", &["clippy", "--affected", "main"], &[]);
    assert_eq!((code, set_counts(&err)), (Some(1), vec![[1, 2, 0]]), "{err}");
    assert!(last(&err).starts_with("one-unit: FAILED: clippy --affected main: base (set `host`) ("), "{err}");
}

/// The set for `fuzz` builds `base` with a feature that no other set has, and doesn't lint it: only `fuzz` can say that it compiles.
#[test]
fn clippy_affected_lints_a_crate_again_when_nothing_else_compiles_what_it_uses_so() {
    let ws = Ws::new("clippy-interface-elsewhere");
    ws.write("base/Cargo.toml", &package("base", "[features]\nextra = []\n"));
    let uses = "[dependencies]\nbase = { path = \"../base\", features = [\"extra\"] }\n";
    ws.write("fuzz/Cargo.toml", &format!("{}\n[workspace]\n", package("fuzz", uses)));
    ws.write("fuzz/src/lib.rs", "pub fn fuzz() -> u32 {\n    base::answer()\n}\n");
    let lock = "version = 4\n\n[[package]]\nname = \"base\"\nversion = \"0.0.0\"\n\n[[package]]\nname = \"fuzz\"\nversion = \"0.0.0\"\ndependencies = [\n \"base\",\n]\n";
    ws.write("fuzz/Cargo.lock", lock);
    clippy_sets(&ws, &[("host", ""), ("fuzz", "workspace = \"fuzz\"")]);
    let run = || ws.one_unit(".", &["clippy", "--affected", "main"], &[]);
    let body = |text: &str| ws.write("base/src/lib.rs", &format!("pub fn answer() -> u32 {{\n    {text}\n}}\n"));
    body("43");
    let (code, err) = run();
    assert_eq!((code, set_counts(&err)), (Some(0), vec![[2, 0, 0], [1, 0, 0]]), "{err}");
    body("if cfg!(feature = \"extra\") { 1 } else { 2 }");
    let (code, err) = run();
    assert_eq!((code, set_counts(&err)), (Some(0), vec![[1, 1, 0], [1, 0, 0]]), "{err}");
    body("#[cfg(feature = \"extra\")]\n    return \"1\";\n    #[cfg(not(feature = \"extra\"))]\n    2");
    let (code, err) = run();
    assert_eq!((code, set_counts(&err)), (Some(1), vec![[1, 1, 0], [1, 0, 0]]), "{err}");
}

/// A stamp names the files that were read then. A module of the tests of what is below isn't seen, so it says nothing of now.
#[test]
fn clippy_affected_takes_no_file_of_a_changed_crate_from_another_crates_stamp() {
    let ws = Ws::new("clippy-interface-files");
    clippy_sets(&ws, &[("host", "")]);
    let run = || ws.one_unit(".", &["clippy", "--affected", "main"], &[]);
    let lib = |tests: &str| format!("pub fn answer() -> u32 {{\n    43\n}}\n\n#[cfg(test)]\nmod tests {{\n    {tests}\n}}\n");
    ws.write("base/src/lib.rs", &lib("mod more;"));
    ws.write("base/src/tests/more.rs", "");
    let (code, err) = run();
    assert_eq!((code, set_counts(&err)), (Some(0), vec![[2, 0, 0]]), "{err}");
    ws.write("base/src/lib.rs", &lib(""));
    let (code, err) = run();
    assert_eq!((code, set_counts(&err)), (Some(125), vec![[1, 1, 0]]), "{err}");
    assert!(last(&err).contains("base/src/tests/more.rs changed and no set compiled it"), "{err}");
}

#[test]
fn clippy_affected_says_nothing_of_a_set_it_cant_read_or_a_file_no_set_reads() {
    let ws = Ws::new("clippy-unknown");
    let run = |env: &[(&str, &str)]| ws.one_unit(".", &["clippy", "--affected", "main"], env);
    let unknown = |env: &[(&str, &str)], says: &str| {
        let (code, err) = run(env);
        assert_eq!(code, Some(125), "{says}: {err}");
        assert!(last(&err).contains(says) || err.contains(says), "{says}: {err}");
        assert!(!err.contains("passed: "), "{says}: {err}");
    };
    let change = || ws.write("base/src/lib.rs", "pub fn answer() -> u32 {\n    43\n}\n");
    change();
    unknown(&[], "no sets");
    for (rest, says) in [
        ("feature = [\"x\"]", "`feature` means nothing"),
        ("features = [\"base/nosuch\"]", "the set `host`: cargo can't say what it builds"),
        ("target = \"no-such-target\"", "no-such-target"),
        ("workspace = \"nowhere\"", "the set `host`: there is no Cargo.toml in"),
    ] {
        clippy_sets(&ws, &[("host", rest)]);
        ws.write("base/src/lib.rs", "pub fn answer() -> u32 {\n    44\n}\n");
        unknown(&[], says);
        ws.commit("next");
        change();
        ws.commit("next");
    }

    clippy_sets(&ws, &[("host", ""), ("cfg", "cfg = [\"special\"]")]);
    unknown(&[], "nothing changed since");
    ws.write("base/src/lib.rs", "pub fn answer() -> u32 {\n    45\n}\n");
    unknown(&[("RUSTC", "false")], "rustc didn't name its host");
    // Cargo would then not take the cfg.
    unknown(&[("RUSTFLAGS", "")], "RUSTFLAGS is set");

    // No `mod` names it: the first run compiles without it, and the second has only a stamp.
    ws.write("base/src/unused.rs", "");
    for _ in 0..2 {
        unknown(&[], "base/src/unused.rs changed and no set compiled it");
    }
    fs::remove_file(ws.dir.join("base/src/unused.rs")).unwrap();
    ws.write("README.md", "x");
    unknown(&[], "README.md changed and no set covers it");
    let (code, err) = ws.one_unit(".", &["clippy", "--affected", "main", "--ignore", "README.md"], &[]);
    assert_eq!(code, Some(0), "{err}");
    // A module of its own, read from the stamp too.
    fs::remove_file(ws.dir.join("README.md")).unwrap();
    ws.write("base/src/lib.rs", "mod more;\npub use more::answer;\n");
    ws.write("base/src/more.rs", "pub fn answer() -> u32 {\n    46\n}\n");
    // `lone` too in the set with the cfg, where it passed before.
    for counts in [vec![[2, 0, 0], [0, 1, 2]], vec![[0, 2, 0], [0, 1, 2]]] {
        let (code, err) = run(&[]);
        assert_eq!((code, set_counts(&err)), (Some(0), counts), "{err}");
    }

    for args in [&["clippy"][..], &["clippy", "base", "--affected", "main"], &["clippy", "--affected", "main", "--", "--release"]] {
        assert_eq!(ws.one_unit(".", args, &[]).0, Some(2), "{args:?}");
    }
}

#[test]
fn clippy_affected_lints_every_crate_for_a_configuration_and_another_workspace() {
    let ws = Ws::new("clippy-whole");
    ws.write("fuzz/Cargo.toml", &format!("{}\n[workspace]\n", package("fuzz", "[dependencies]\nbase = { path = \"../base\" }\n")));
    ws.write("fuzz/src/lib.rs", "pub fn fuzz() -> u32 {\n    base::answer()\n}\n");
    let lock = "version = 4\n\n[[package]]\nname = \"base\"\nversion = \"0.0.0\"\n\n[[package]]\nname = \"fuzz\"\nversion = \"0.0.0\"\ndependencies = [\n \"base\",\n]\n";
    ws.write("fuzz/Cargo.lock", lock);
    clippy_sets(&ws, &[("host", ""), ("fuzz", "workspace = \"fuzz\"")]);
    let run = || ws.one_unit(".", &["clippy", "--affected", "main"], &[]);

    // It uses `base`, which this workspace's graph doesn't say.
    ws.write("base/src/lib.rs", "pub fn answer() -> u64 {\n    43\n}\n");
    ws.write("app/src/lib.rs", "pub fn run() -> u64 {\n    base::answer()\n}\n");
    let (code, err) = run();
    assert_eq!(code, Some(1), "{err}");
    assert!(last(&err).contains(": fuzz (set `fuzz`) ("), "{err}");
    ws.reset();

    // Its own files are covered by its set, and only as far as that compiles them.
    ws.write("fuzz/src/lib.rs", "pub fn fuzz() -> u32 {\n    base::answer() + 1\n}\n");
    let (code, err) = run();
    assert_eq!(code, Some(0), "{err}");
    ws.write("fuzz/src/unused.rs", "");
    let (code, err) = run();
    assert_eq!(code, Some(125), "{err}");
    assert!(last(&err).contains("fuzz/src/unused.rs changed and no set compiled it"), "{err}");
    ws.reset();

    ws.write("clippy.toml", "too-many-arguments-threshold = 9\n");
    let (code, err) = run();
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(set_counts(&err)[0], [3, 0, 0], "{err}");
}
