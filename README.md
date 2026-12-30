# one-unit

Runs one test, or lints one crate, and says whether it passed. It is for the moment after a big CI job goes
red: rerun the one thing that failed, at any commit, without the rest.

```console
$ one-unit test app::e2e serves_http
one-unit: passed: app::e2e serves_http (0.41 s)
```

## Install

```bash
cargo binstall one-unit            # a prebuilt binary
cargo install --locked one-unit    # or build it
```

In GitHub Actions, with the version pinned:

```yaml
- uses: taiki-e/install-action@v2
  with:
    tool: one-unit@0.3.7
```

Each [release](https://github.com/tinkworks/one-unit/releases) has `one-unit-<target>-v<version>.tar.gz` and its
`.sha256` for Linux (x86_64 and arm64, static) and macOS (arm64). The command needs a Unix system and doesn't build for
Windows. The library (`one_unit::reach` and the others, with `default-features = false`) does.

## Use

```bash
one-unit test rb-core stats::tests::parses_durations    # a unit test
one-unit test rb::e2e serves_http                       # a test in tests/e2e.rs
one-unit test rb::bin/rb cmd::env::tests::renders       # a unit test in a binary
one-unit test rb-core stats::tests::a retry::tests::b   # several, in one process
cargo nextest list -T oneline | one-unit test -         # a list, one `unit name` a line
one-unit test rb::e2e serves_http --range v1.2..main    # the commit that broke it
one-unit clippy rb-core                                 # every target, warnings fail
one-unit clippy --affected origin/main                  # what a change reaches, in every target and feature set
one-unit doc rb-core                                    # broken links fail
one-unit rustdoc origin/main                            # the doc lints of what a change reaches, nothing rendered
one-unit feature rb-db postgres                         # one feature, no default features
one-unit test rb::e2e pg_works -- --features postgres   # the rest goes to cargo
one-unit affected origin/main                           # what a change touched, and nothing else
one-unit affected origin/main --all-features            # the same, with the code behind features
one-unit affected origin/main --plan                    # which crates that would be and why, without building
one-unit affected origin/main --filterset 'not test(slow_)'  # the tests a nextest filterset matches
one-unit check                                         # fmt, clippy, deny and the tests, before a push
one-unit test --stress                                 # the tests on a host overloaded on purpose
one-unit test --leak-check --prefix rb-test-            # fail if the tests leave files or processes
one-unit run --parallel 'lint=cargo clippy --all-targets' 'test=cargo nextest run'  # named checks at once
```

Tests are named the way nextest prints them, so you can paste from a CI log.

After a second `--` come flags for the test harness: `one-unit test rb::e2e serves_http -- -- --nocapture`. Anything there
that is neither a flag nor a flag's value is bad usage: the harness would run it as one more test, and it could stand in
for a named one that is missing. Cargo refuses such a name before the second `--`, and that is 125. The names are always
matched exactly, with or without `--exact`.

## Several tests

Several tests of one unit (a crate's library, a test target or a binary) run in one process, each once. `-` reads the
tests from stdin, and each unit in the list gets one process. It passes only if every test that was named ran and passed.

```console
$ one-unit test base tests::pid_a tests::trips_a tests::trips_b
...
one-unit: base tests::trips_b: only fails together with others
one-unit: FAILED: base, 3 tests (0.16 s)
```

Tests in one process share its memory, environment and working directory. So after a failure, each test that isn't known
to have passed runs again alone, and gets a line: it fails alone too, or it only fails together with others. If the process
died, the tests that had no result yet and pass alone are counted in one line. It is a failure either way. A name that
matches no test, an ignored test and one that a flag such as `--skip` left out are named, and are 125.

Several tests get no stdin, and their stderr is a pipe, the first time and again alone. One test alone gets yours.

With several units, each unit's output is printed whole when it ends, and a failure doesn't stop the others. At the end each
unit gets a line, and the last line is the answer for all: 1 if one failed, else 125 if one can't tell, else 0. As many
units run at once as there are cores, and on Linux at most one for each 512 MB of free memory. macOS doesn't say how much
is free in a file, so there it is cores only. `--jobs <n>` sets another number.

On tinkworks/rust-build at b48230e, an Apple M3 Max busy with other builds (load 31 to 43), 13 December 2026, everything built
before, medians of 7 rounds:

| | Time |
| --- | --- |
| Eight tests of rb-core, eight times `one-unit test rb-core <name>` | 0.59 s |
| The same in one, `one-unit test rb-core <name>...` | 0.08 s |
| All 188 tests in 14 units, `cargo nextest run` | 3.8 s |
| The same from a file, `one-unit test - < list` | 3.5 s |

The first run of the whole list took 38 s there, although `cargo nextest list` had just built every test: see Limits.

## Range

`--range <good>..<bad>` finds the commit that broke a test. It runs the test at the good commit, then at each
first-parent commit after it, oldest first, and stops at the first that fails. `<good>..` goes up to `HEAD`.

```console
$ one-unit test rb::e2e no_compile_time_manifest_dir_outside_build_scripts --range 4a1ca65..dc6ca3e
one-unit: 4a1ca65 can't tell, no test has that exact name (46.10 s) Sanctioned unsafe boundary crates with enforced SAFETY comments (#77)
one-unit: 3a5e777 can't tell, no test has that exact name (2.67 s) docs: docs/benchmarks.md as the one source of published numbers (#83)
one-unit: 377bd7c can't tell, no test has that exact name (1.59 s) release: opt-in crates.io publishing through trusted publishing (#85)
...
one-unit: dc6ca3e FAILED (1.76 s) docs: per-worktree disk cost and a recommended setup for many worktrees (#86)
one-unit: FAILED: rb::e2e no_compile_time_manifest_dir_outside_build_scripts: first at dc6ca3e, and the test is new there: 377bd7c doesn't have it (52.59 s)
```

That is tinkworks/rust-build on an Apple M3 Max busy with other builds, 13 December 2026, with nothing built before. The same
command again took 7.59 s.

Each commit gets a line, and only the one that fails shows its output. The result also says what came before it: the
test passed there, the test is new in the commit that fails (two changes clashed, and the repair may belong to the
other one), or so many commits in between can't tell.

Your checkout is not touched. The commits are checked out in a git worktree of its own in the temporary directory,
removed at the end and, if a run was killed, by the next one; your git hooks don't run. It builds into
`one-unit-range` in your target folder and keeps that for the next run. `cargo clean` removes it. Each commit starts from
freshly written files, so the workspace's own crates are built again for each, and its dependencies only when they change.

## Run

`one-unit run` takes checks as `name=command`, each command a string for the shell, and reports each one in the order
given: its output, whether it passed and how long it took. Every check runs to its end, whatever the others do, and the
exit code is 1 if one failed.

```console
$ one-unit run --parallel 'lint=cargo clippy' 'test=cargo nextest run'
== lint: ok (12 s)
...
== test: ok (9 s)
...
```

`--parallel` runs them at the same time; without it they run one after another. At once, each check is its own process
group, so `INT` or `TERM` stops everything each one started: the ones still running are named with their output so far,
and the exit code is 130 for `INT` or 143 for `TERM`. Under GitHub Actions, a passing check's output is folded into a
group, and a failing one gets an error annotation.

## Prepush

`one-unit prepush` runs the local gate: the steps a change needs, cheapest first, stopping at the first failure. The
steps are the repository's, in the root `Cargo.toml`:

```toml
[workspace.metadata.one-unit.prepush]
base = "origin/main"          # what a change is against, unless --base says otherwise
verdict = "ci-verdict.toml"    # the path table that says which checks a change needs

[[workspace.metadata.one-unit.prepush.step]]
name = "fmt"
run = "cargo fmt --all --check"
checks = ["rust"]             # the ci-verdict checks that plan it; none: any change

[[workspace.metadata.one-unit.prepush.step]]
name = "affected"
run = "one-unit affected {base}"
checks = ["rust", "cargo"]
quick = true                  # also in --quick
soft = true                   # an exit code other than 0, 1 or 2: say why and go on
skips = ["clippy", "test"]     # not run after a pass, which covers less than they do: see below
missing = "cargo deny --version"    # if it fails, the step is skipped
why = "cargo-deny isn't installed"  # and this is said
```

The change is every file since the merge base with the base, plus uncommitted and untracked ones. `{base}` in a
`run` is the base. `--plan` prints the steps and runs nothing; `--quick` keeps the quick ones; `--all` runs every one.
Without a merge base, when the path table can't be read, or when the name of a changed file isn't UTF-8, every step runs
(with `--quick`, every quick one): never nothing. A step that names a check
the table doesn't have never runs, except with `--all`.

A step that passes shows only the last `one-unit: ` line of its output, if it has one. Read it when the step skips others: a
pass of `affected` doesn't cover the tests of the crates it names after `tests not run:`, so a change that breaks one of
those passes the gate above, and `test`, which would have found it, is skipped. Leave `test` out of `skips` to run it too, or
leave it to CI.

`one-unit plan` is `prepush --plan` in the normal mode. `one-unit hook install` points git at `.githooks/` and writes
its `pre-push` to run `one-unit prepush` (`--binary` names another one; `--force` replaces a hook that differs). Skip
it once with `git push --no-verify`.

## Check

`one-unit check` runs the gates to pass before a push, in one command: `cargo fmt --all --check`,
`cargo clippy --all-targets -- -D warnings`, `cargo deny check` (skipped when cargo-deny isn't installed) and the
tests (`cargo nextest run`, or `cargo test` without it). `--no-test` leaves out the tests.

`--low-disk` is for a small machine: it builds without incremental output or debuginfo, with one job for each core
and at most one for each 2 GB of memory, and it fails with the free space before a build rather than in the middle of
a link.

## Stress and leak-check

`one-unit test --stress` runs the workspace's tests on a host overloaded on purpose, so load flakes show here and not
by accident in CI. It builds first without the load, then for each run starts a burner (`stress-ng` when it is
installed, busy and forking threads otherwise) and runs `cargo test` at `cores × STRESS_FACTOR` threads, then
`cargo nextest` at `cores × NEXTEST_FACTOR`. `STRESS_FACTOR` (16), `NEXTEST_FACTOR` (4), `STRESS_RUNS` (1) and
`STRESS_TIMEOUT` (`30m`) tune it. A pass that fails, or runs out of time (its whole process group is stopped), is 1.

`one-unit test --leak-check` runs the workspace's tests and fails when they leave files in the temp directories or
processes behind: on Linux the command runs in a session of its own, and what is still in it afterwards is listed and
killed. `--prefix rb-test-` counts only entries named so (repeatable; without it every new entry counts). On macOS
only the directories are checked, as before, because `ps` has no session id there. Cargo arguments go after `--`.

## Affected

```console
$ one-unit affected origin/main
one-unit: passed: affected origin/main: clippy and test core; clippy app; tests not run: app (0.80 s)
```

The change is every file that differs between the merge base of the base and `HEAD`, and the working tree:
staged, unstaged and untracked (not ignored) files, and a rename counts as both paths. Each file belongs to
the package whose directory is the deepest one containing it; a path git reports as a whole directory (a
submodule, an embedded repository) touches every package below it. A change to `Cargo.lock` or to the root
manifest's `[workspace.dependencies]` also changes the members that use what is different in it (see below), so
their tests run too. Then, stopping at the first step that fails:

1. `cargo clippy --all-targets -p <changed>... -p <dependents>... -- -D warnings`
2. `cargo test --no-fail-fast -p <changed>...`

`--filterset <EXPR>` runs step 2 as `cargo nextest run --no-fail-fast -p <changed>... --no-tests=fail -E <EXPR>`,
and so does the test run for changed features (see below); clippy doesn't change. The answer names the filterset. A
filterset that matches no test, one that nextest rejects (exit 94: a syntax error, but also a `binary()` or `package()` that
doesn't exist at this commit, which the exit code doesn't tell apart), or no `cargo-nextest` installed, is 125; an empty one
is 2. `--no-tests=fail` counts the whole run, not each crate: a changed crate without tests gives 125 only when no other
crate in the run has a matching test, otherwise it passes. Nextest's own profile
(`--profile`) is not passed: it uses its default one, with the default filter that your configuration gives it.
Nextest doesn't run doctests, so with `--filterset` they are not run.

`--all-features` turns on every feature of every crate, in the graph and in both steps. Without it, code behind a
feature that is off is not compiled. A changed file that such a `mod` leaves out is named (see below), but a change
that breaks only such code inside a file that is compiled passes.

Dependents are the members that use a changed crate in cargo's resolved graph for this platform, transitively,
through `[patch]` and path crates outside the workspace as well. A dev-dependency edge adds its crate but goes
no further: a crate's tests don't reach its users. So a member whose tests alone use a package that `Cargo.lock` changed is tested, and
its users aren't linted for that. If the package now gives another one other features, those are followed (see below).

A changed file that no step covers is never a pass. If the steps pass and one of these changed, the answer is
125, naming the files, relative to the git top level (a name that isn't UTF-8 in quotes, as git writes it):

- a file in no crate, such as a root `README.md`, `scripts/` or `docs/`. `--ignore <path>` (repeatable; a file,
  or everything under a directory, from the git top level) is your word that it can't affect any crate. It
  never applies to a file that a step compiled, a path crate outside the workspace or a workspace-wide file.
  [Lists in Cargo.toml](#lists-in-cargotoml) keep these paths, and say which crate reads such a file.
- a `.rs` file of a checked crate that nothing compiled: its `mod` is behind a `cfg` for another platform or a
  feature that is off, it is in a target whose `required-features` are off, or no `mod` names it. The files rustc
  read are in the dep-info it writes for every target clippy checks. One that clippy compiled only because a
  dependent turns a feature on, and the tests didn't, is named too, unless its target has no tests of its own (most
  examples and benches). `--ignore` applies, for a file that only a test reads, such as `tests/ui/*.rs`. A deleted
  file has nothing left to compile, and is not one of these, when nothing may still name it (tracked, untracked
  or ignored). In any crate, that is
  - a `#[path]` to it, or to a directory above a Rust file, and for a Rust file any string that leads to it;
  - the path of an `include!`, `include_str!` or `include_bytes!`, also under a name a `use` gives it. One whose path isn't
    written there (a macro's `$name`, `at!()`, `env!("X")`, a `concat!` that the file defines itself) may name any file that
    ends as it does, and any file at all if its end isn't written either. One in `OUT_DIR` may name a file of the same name,
    as a build script can copy it there;
  - any string in a file with an include among a macro's tokens, or in a build script and its modules;
  - a string in the body of a `macro_rules!`, when some file hands a macro an include by its name (`m!(include_str)`);
  - the root file of a target, a `path` or `build` in a `Cargo.toml`, or a symlink to it or to a directory above it.

  In its own crate, it is also a `mod` of its name under any `cfg` or from a macro (`mod $name;`), or a build script that
  writes code naming files (`mod `, `#[path`, `include!` in a string). An
  include exported under another name (`pub use std::include_str as text;`) may name any file. On a disk that ignores
  case, names are compared in lower case, and a deleted file whose name is UTF-8 but not ASCII may be named by
  anything. A crate whose file may name it is linted too, and one that still may after that is named as gone, since
  the build that turns that `cfg` on is broken.

  A build script can also put the name of a file together from its strings, its character literals and numbers, one after the
  other: the text of a `format!` and what goes in it, `["da", "ta.txt"].concat()`, `concat!("da", "ta.txt")`, or a stem and an
  extension (`join("data").with_extension("txt")`), also of a string with another one (`"data.proto".replace(".proto", ".txt")`).
  The variable of a `format!` can also be any directory, or a part of its name (`format!("{dir}/data.txt")`). This counts for a
  file of its own crate, and [below](#files-of-another-crate) says when for one of another. Not seen, when the script reads the
  file only under a `cfg` or a feature, or an earlier build left in `OUT_DIR` what it made of the file: a name with a part from
  the environment, a listed directory, another program, a range of characters (`'a'..='c'`) or a word of the code (`true`,
  `stringify!(data)`), or with a part of a string that is cut or changed in another way (`"my-data.txt".replace('-', "_")`,
  `"my_data.txt".trim_start_matches("my_")`, `with_extension("")`), or a file whose directory has its name in two strings
  (`["my", "data/a.txt"].concat()`). Name the file itself in the crate's [`reads`](#lists-in-cargotoml): a deletion is then
  125, as the list names a path that doesn't exist.

  An include is among a macro's tokens when its name is anywhere in a macro call's
  brackets, in a `macro_rules!` or in an attribute other than `#[doc]`, whatever is next to it. A variable of that
  name there counts too, and so does a whole `include_str!("x")` in a call's brackets, but not in those of a standard macro that
  hands its arguments on as they are (`assert_eq!`, `concat!`, `format!`, `vec!` and the like), unless the file has that macro's
  name without a `!` after it, as in `use other::assert_eq`. If such a file also has a `$` in
  its code, as each `macro_rules!` with an argument has, it may name any file. A whole include that the body of a
  `macro_rules!` writes itself is read as one outside a macro: a `$` in its path may be anything, one elsewhere in the
  file doesn't matter. A name that a private `use` gives an include
  (`use std::include_str as inc;`) counts in every file whose nearest `Cargo.toml` above is the same, and in the files that
  one of those takes from another crate's directory. A crate that reads
  such a file as [below](#files-of-another-crate) is linted too, so an include that is compiled fails there. Not seen,
  when a `cfg` turns the code off: a `concat!` or another of those standard macros that another file of the crate defines
  or a `use other::*` brings, a path that a procedural macro makes or that a macro puts together with `concat!` for an include
  it is handed, a module that a macro declares in a build script, and
  the build script of a crate that cargo didn't load when its manifest spells `build` in a rarer way (in an inline `package`
  table, or with an escape).
- a file of another crate that an include, a `#[path]` or a manifest names, when rustc didn't read it for that crate (not when a
  macro of its own is handed the path, or one puts it together); or that a build script names without telling cargo to watch it. See
  [Files of another crate](#files-of-another-crate).
- a file in a path crate outside the workspace: a member is checked through it, but nothing runs its tests.
- a file in a crate cargo didn't load, inside a member's directory: an excluded `fuzz/`, a test fixture, a path
  dependency that is off, vendored sources, a crate the change deleted or moved. The member is checked.
  `--ignore` applies, for when the member's tests cover it.
- a workspace-wide file, when some member was not among the changed crates. These are the root `Cargo.toml` and
  `Cargo.lock` when they can't be narrowed (see below), and `rust-toolchain`, `rust-toolchain.toml`, `clippy.toml`,
  `.clippy.toml` and anything under `.cargo/` anywhere in the repository: they can break any crate, and checking
  them all would make the work grow with the repository. One inside exactly one member's directory (no other crate
  at or below it) is that member's own. In a repository of one crate there is no other member, so it passes.

The root `Cargo.toml` and `Cargo.lock` are compared with the merge base, and narrowed to the crates they reach:

- **`Cargo.lock`:** the packages that are new or different in it, and every member that uses one, directly or
  through others. It can't be narrowed when one of them isn't in the graph (for another platform, or behind a
  feature that is off), or when anything but its packages is different.
- **Root `Cargo.toml`:** the entries of `[workspace.dependencies]` that differ, every member that lists one, and
  every member that uses a package of its name through others. It can't be narrowed when another section is
  different too (comments don't count), when no crate that lists one uses it in the graph, or when the merge base
  has no `Cargo.lock`, which is where the other packages it moved show.

`Cargo.lock` is looked at after cargo resolved the graph, so an edit that makes cargo rewrite it counts.

**When git ignores `Cargo.lock`**, as in many libraries, nothing shows which packages a changed `Cargo.toml` moved for other
members. So when the merge base has no `Cargo.lock` and a `Cargo.toml` changed, a pass is 125 if a member whose tests didn't run
uses any package from a registry or a git repository, directly or through others. The answer names the lockfile and those members.
A member that uses only packages by path can't be broken this way. Commit the lockfile to have the change narrowed instead.

When these steps passed and a `Cargo.toml` or `Cargo.lock` changed, the features each package has in a build of the whole
workspace are compared with the merge base too. Every other member that uses a package that gained or lost one may rely on a
feature that only the changed crate asked for, so clippy and the tests run for it, in steps of their own:

```console
one-unit: features changed of serde, used by b
```

Those steps also take in the changed crates when nobody else asks for the feature. Such a member can rely on a feature that a
third crate asks for as well. So when one of these steps fails, it runs again with every member that uses a package the step
built with other features than the whole workspace does, and it is a failure if that fails too. The first steps are never tried
again.

The old features come from `cargo tree` on a copy of the merge base in the temporary directory, which is mostly links to
your checkout. When it needs packages that this machine doesn't have, such as the old version after a bump, cargo downloads
them. This changes nothing in your checkout but `target`. If it still can't be read, because the merge base doesn't load, there is
no network or the lockfile isn't beside the root manifest (`resolver.lockfile-path`), a pass is 125. So it is after a bump of a
vendored crate, as your checkout no longer has the old version.

It is a fast check before CI, not a replacement for it.

[docs/outside-tinkworks.md](docs/outside-tinkworks.md) has what it leaves out, and what it got wrong, over 100 commits of five public
repositories.

### Plan

`--plan` prints the crates that `affected` would start with, one a line on stdout, each with the first reason found. It compiles
nothing and runs no build script and no test:

```console
$ one-unit affected origin/main --plan
clippy and test core: core/src/lib.rs changed
clippy app: uses core
one-unit: only a build tells the rest: it can fail, add crates (one that turns out to read a changed file is tested, and who uses it is linted), or end in 125 (such as for a changed source file that nothing compiles)
one-unit: planned, nothing was checked: affected origin/main: clippy 2, test 1, of 3 crates (0.20 s)
```

`affected` runs the list that this prints. The crates that share a changed feature are in it, after the others, so one can have
two lines. A plan is never an answer about the change:

- **0** is a plan, and nothing is known yet that would keep a run from passing. The last line starts with `planned`, never with `passed`.
- **125** with lines is a plan of a run that won't pass, whatever the steps say: a file that no step covers changed, a deleted
  file may still be named, or features can't be read or git has no old `Cargo.lock` for a changed manifest (which a run needs only
  while there are members it didn't test). The last line has the reason. Such a run is 125, or 1 if a step fails.
- **125** without lines is no plan: `affected` would stop there too, before it builds, with the same message.

What only a build tells is not in the plan: whether a step fails, which files rustc read, and what a build script says to watch. By
that, `affected` can test a crate that the plan only lints ("may read a changed file" is one reason for a line, but any linted
crate can turn out to have read one) and lint the ones that use it. A step for changed features that fails is tried again with more
crates. And a changed source file that nothing compiled, a missing clippy or nextest, or a `--filterset` that matches no test is 125
only then.

It starts `cargo metadata`, and `cargo tree` when a `Cargo.toml` or `Cargo.lock` changed. As in a run, these can bring `Cargo.lock` up to
date and download packages that this machine doesn't have.

**In a large workspace a plan can take over a second**, as cargo resolves the whole graph and every Rust file is read for the names
of the changed ones. In [gitoxide](https://github.com/GitoxideLabs/gitoxide) (76 crates, 1,935 Rust files) the median is 0.7 s, and
1.0 s (at most 1.5 s) when a `Cargo.toml` or `Cargo.lock` changed: `one-unit affected <commit>^ --plan` at 100 commits, 25 December
2026, a Linux x86-64 cloud VM with 4 cores (Xeon, 2.1 GHz).
[Where the time goes](docs/outside-tinkworks.md#where-the-time-goes-in-gitoxide) has the parts.

### Files of another crate

A crate that takes a changed or deleted file from another crate's directory counts as changed: clippy and its tests run, and its
users are linted, also one below a path that `--ignore` names, as that is about the changed files. That is any crate with

- a string that leads to the file from the directory of the source file or of its package, whoever reads it: `include!`,
  `include_str!`, `include_bytes!`, `#[path]`, a macro, a test that opens it. In `format!("{dir}/../x")` the variable is taken for
  the package's directory;
- code that goes up (a string with `..`, `parent()`, `ancestors()` or `pop()`) and has each part of the path in its strings, from
  the directory that the file and the package are both in: `dir.join("..").join("a").join("x.txt")`. In a package whose
  directory the file is below, as one at the root, the code needn't go up;
- code that lists directories (`read_dir`, `WalkDir`, `WalkBuilder`, `glob` or `globwalk`) and names one above the file: in a string
  (`"../a"`), in the call with only `..`s (`read_dir("..")`), or where it goes up, by the name of the directory that both are in or
  of the next one (`top.join("a")`), unless the string has a part before it that isn't in the file's path (`"x/a"`). The plan says
  "lists directories" for these. Which directory a call gets isn't followed, so a crate that lists only what it makes counts too
  when it goes up and names such a directory for something else.
  For `glob` and `globwalk` a wildcard stands for any name: `"../*/x.txt"` lists all of `..`.
  A `glob` that can't be the function of the `glob` crate or a re-export of it doesn't count: a method (`x.glob()`), a function of
  a type (`Value::glob()`), a `fn glob` or `mod glob`, or a module in a longer path, unless that ends in `glob` or `glob_with`, or in
  braces with one of them, a `*` or `self` (`glob::{Pattern, glob_with}`, but not `glob::pattern::{Case, Mode}`).
  In a package whose directory the file is below, any code that lists directories counts, whatever it names;
- `CARGO_PKG_README` or `CARGO_PKG_LICENSE_FILE` in a string of its own files, when its manifest gives that file;
- a `path` or `build` in its `Cargo.toml`, or a symlink, that leads to it. A symlink beside its `Cargo.toml` to a license, notice,
  readme or changelog, by its name (with no extension, `.md` or `.txt`), counts only when a string names it;
- a `#[path]`, `include!`, manifest or symlink to a Rust file that reads the changed one in turn;
- a build script with its name in a string, or that of a directory above it, in the script or in a module of it;
- a build script with the pieces of its name in strings, if it isn't a Rust file, as [above](#affected) for a deleted file of
  its own crate. A string also has to name the directory it is in, and the script has to go up from its own
  (`..`, `parent()`, `ancestors()` or `pop()`), unless the file is below its package's.

Some crates only may read the file, and these are linted. Their tests run when rustc says that it read the file, or a
Rust file with a string that leads to it, or when cargo watches it for the build script (`cargo::rerun-if-changed`, or any file
below the package if the script prints no `rerun-if-` line), or when that can't be read:

- one with an include whose path can't be read (`include_str!($p)`, a variable, a name that a `use` gives it) or goes up again
  from a directory (`link/../x`), and the crates that use it too if a macro has the include;
- one that takes a Rust file, when the changed file can be a module of that;
- one whose build script goes up to a path that it puts together (`..`, `parent()`, `ancestors()` or `pop()`), or has the file
  below its package's directory, as a package at the root has.

A crate that hands the path to a macro which may be a procedural one (`embed!("../a/x.txt")`, not `embed!(read("../a/x.txt"))`) is
125 when rustc wasn't told of the file: cargo may still have the old expansion. Only in a crate that uses a procedural macro,
itself or through another one, and not for a macro of the standard library or of the same file.

A `#[path]` under a `cfg` that is off on every platform of the build (`#[cfg(windows)]` on Linux) is no reason for 125 when some
crate compiles the file. For a deleted file it is one.

A build script that prints no `rerun-if-` line and names a file of another package below its own is 125. So is one whose manifest
has an `include` or `exclude`. Cargo doesn't watch such files for it, and may not have run it again.

Not seen: a path that a test reads from a data file or the environment, or gets from another crate, as from a function that returns
the top directory; one with a part that no string has as it is (`format!("{name}.txt")`, `with_extension`); a directory that is
listed from a path with only `..`s, when that is put in a variable first, or from `parent()` alone; a readme or license that a file
of another crate asks cargo for; a string in a Rust file that a crate at another depth takes, read from that crate's
directory; a build script that gets the path from the environment or another program, or from a function in another crate that
puts it together. Nor one that watches nothing and gets a part of the name, or its directory's name, from anywhere but its own
strings, where cargo has an old run of it: name the file in the crate's `reads`. Of the symlinks, not one that leads out of the
repository, nor one in a directory that git ignores whole unless its name ends in `.rs`.
When more than 10,000 paths lead to a changed file through symlinks, the answer is 125.

### Lists in Cargo.toml

```toml
# The root Cargo.toml: what can't affect any crate, as with --ignore. From the workspace root.
[workspace.metadata.one-unit]
ignore = ["docs", "CHANGELOG.md", ".github"]

# A crate's Cargo.toml: what its tests or its build read outside its directory. From that directory.
[package.metadata.one-unit]
reads = ["../../contract/cases"]
```

Each entry is a file, or everything under a directory; there are no globs. A change to a file in `reads` counts as a change to
the crate: clippy and its tests run, and its dependents are linted. `--ignore` adds to `ignore`, and `reads` goes before both. So
before you ignore a directory, look for the tests that read it, and name it in `reads` there.

What a list can't do:

- Excuse a file in the change that edits the list. An edited `ignore` does nothing yet, and an edited `reads` only adds its
  crate, so the file is still named, with 125. An edit to another part of the manifest is fine, if the list is in a table with
  the header above. In another form, any edit of the manifest counts.
- Find all who read a file. If two crates do, name it in both.
- Excuse a workspace-wide file, or with `reads` one that is in another crate: the crate that reads it is checked as well, and
  all that is said above about the file stays. One in a crate that cargo didn't load, such as a fixture, has to be in `ignore`
  too.
- Name a path that doesn't exist, in upper and lower case as git has it, or one outside the repository. That is 125, also when
  the change doesn't touch the crate, as is any other key below `one-unit`. Only `ignore` can name what the change itself removed.
- See through every link. `reads` follows those in the path it names, and not those in the directory it leads to. `ignore`
  means the link itself.

### As a library

A program that has a change's files only as text, with no checkout, no git and no cargo, such as a server that reads them
through GitHub's API, can ask `one_unit::reach::reach_reading(lock, old_lock, packages, manifests, changed)`: the root
`Cargo.lock` after and before the change, each package by path with its directory, each one's `Cargo.toml` as text,
and the changed paths. It answers the changed crates and their dependents, or `Reach::Everything` with the reason, which
is 125. A change to a file another crate's `reads` names reaches that crate, as in `affected`; a missing manifest, or a
list it can't read or place in the repository, is `Reach::Everything`. It doesn't see the sources, so a crate that
[takes a file of another](#files-of-another-crate) needs it in its `reads`. Else it answers wider than `affected`, never
narrower: `Cargo.lock` doesn't mark dev-dependencies, so their users count too, and any change to a `Cargo.toml`
(a package's can turn on features of a dependency the others share), or to a file in no crate, is every crate.
`one_unit::reach::reach(lock, old_lock, packages, changed)`, with no manifests, is deprecated: it can't know who reads
a changed path, so any change is `Reach::Everything`.

`one_unit::reach::reach_lints(lock, old_lock, packages, manifests, sources, changed)` is the same for `cargo check` and
`cargo clippy` alone: it leaves out the dependents of a crate whose change they can't see. That is one in Rust files that
differ only in comments that aren't documentation, blank space, `#[cfg(test)]` modules, or the bodies of functions that are
plain: not `const`, `async`, generic, `#[inline]`, in a trait or returning `impl Trait`, and with no `impl` and no macro but
the standard ones inside. `sources` gives the repository's paths, and a file's text before and after the change. It is a token
scan, so what it isn't sure of counts as seen: a crate with a build script, one that a proc macro or a package with build
dependencies uses, a file that says `line!` or takes in Rust source. It can't see what another crate's macro does with the
crate's code. **Don't pick tests with it**: a dependent's tests run the bodies it leaves out.

`one_unit::platforms::platforms(lock, crates, paths, source, on, against)` answers which crates can behave differently
on one target than on another (`one_unit::cfg::AARCH64_MACOS` against `X86_64_LINUX`; `AARCH64_LINUX` and `X86_64_WINDOWS` are there too), with a reason each: a cfg in
their own code that can differ, a target-specific dependency, a build script that reads the target, Objective-C,
Swift or C that tests a platform macro, or a crate that uses one of those. It is a token scan, not a compiler, so it
answers wider, never narrower: a file it can't place in the module tree counts. `source` gives
`one_unit::platforms::Source::read(path, text)` of a file, which depends on the text alone: keep it by blob id and only
changed files are read again. `one_unit::platforms::tests(...)`, with the same arguments, answers for each of those
crates the tests that can differ, as a [nextest filterset](https://nexte.st/docs/filtersets/) term: for each target
(library, binary, integration test) the tests under the modules whose files differ, named by the module tree it walks
(`#[path]` modules by their declared names, a shared `tests/common/mod.rs` once for each test that reaches it), and the
whole target when its root file differs. It answers `package(=name)` when the reason goes beyond the crate's own Rust
files, when the manifest gives a `[[bin]]` or `[[test]]` a path and no name, or when a differing file is reached from
no target. The choice is by module, so it is narrower than the crate: a test in another module, or in another target,
that calls into a differing module isn't chosen. It is meant for a platform's extra job beside a full run elsewhere.

Take it with `default-features = false`: the library then depends on std alone. The `cli` feature, on by default, is
the binary's.

## Clippy in every set

`one-unit clippy --affected <base>` lints the crates a change reaches, the ones [`affected`](#affected) would lint, in every target and
feature set that the root `Cargo.toml` names:

```toml
[[workspace.metadata.one-unit.clippy.sets]]
name = "linux"

[[workspace.metadata.one-unit.clippy.sets]]
name = "windows"
target = "x86_64-pc-windows-msvc"        # needs `rustup target add`
features = ["app/tray"]                  # as cargo takes them; the crates that have them are linted along
no-default-features = true
profile = "ci"
cfg = ["no_sdk"]                         # --cfg names, for every unit
env = { SDK_DIR = "none" }

[[workspace.metadata.one-unit.clippy.sets]]
name = "fuzz"
workspace = "fuzz"                       # another workspace, below the root's directory
```

Only `name` is needed. Another key there is 125, so a misspelled one can't lint something else. The sets run in order, each as one
`cargo clippy --all-targets --no-deps --keep-going -- -D warnings`, in one target directory. A failure doesn't stop the later sets,
and each diagnostic says which crate and set it is from:

```console
   = one-unit: in crate `app`, set `windows` (x86_64-pc-windows-msvc, --no-default-features --features app/tray)
...
one-unit: FAILED: clippy --affected origin/main: app (set `windows`) (1.20 s)
```

A crate is linted once for all the sets where its inputs are the same, and not again while they stay so. Cargo's unit graph says what
they are, without compiling: the features, profile and version of everything below the crate, its source and that of each path
dependency, the toolchain, and the files and variables that configure cargo and clippy. In addition:

- the target counts for a crate that may tell it: with a word such as `windows`, `unix`, `target_os`, `extern` or `c_long`
  anywhere in its files (Markdown and `Cargo.toml` aside), a module of `std` that differs between systems (`fs`, `sync`, `path`,
  ...), or a `[target.*]` table; or above a crate that does. A word in a comment is enough. A target that isn't 64-bit x86 or Arm shares
  nothing;
- the set's `cfg` and `env` count for a crate with one of their names in it, in the same way;
- all of these count for a crate above a build script, a procedural macro or a package from a registry or git, which it doesn't
  read. So a crate that uses `serde` is linted for every target.

A crate that passed isn't linted again for a change below it that its lint can't see: in a comment, a `#[cfg(test)]` module or the body
of a plain function, as for [`reach_lints`](#as-a-library). The crate that changed is linted, and says whether it still compiles. So this
holds only for a crate that the set lints as it builds it for the others, and not for one that

- has a build script or is a procedural macro, or is built rather than checked, for one of these;
- can tell its lines or its source (`line!`, `include!`), turns on an unstable feature, or can't be read as Rust;
- takes all names of another crate (`use other::*`, `extern crate`), or calls a macro outside a function's body that is neither
  standard nor defined in that file: what such a macro does isn't seen. `#[cfg(test)]` modules, and `tests`, `benches` and `examples` beside a
  library in `src`, may do any of this. A derive or an attribute macro that tells its line, and a macro with a standard
  one's name that comes in by a `*` of the crate's own names, are missed.

Nor does it hold with rustflags that may have `--cfg test` or an unstable flag.

What passed is remembered in `one-unit-clippy` in the target directory, which `cargo clean` removes. A crate above a build script or
procedural macro of the repository isn't remembered, as those can read anything, nor is one that read a file or a variable of the
machine that its inputs don't hold (`include_str!("../../x")`). These are linted each time, which cargo answers from its cache when
nothing changed.

Every crate is asked for, and the ones whose inputs passed before are skipped, when a configuration file for the whole workspace
changed (`clippy.toml`, `rust-toolchain.toml`, ...), or a `Cargo.toml` or `Cargo.lock` that could give another crate other features. So
it is for all crates of a set with a `workspace`, since the root's graph doesn't have them, and of a set with a `cfg` or an `env`, since
these can turn on a `[target.'cfg(..)'.dependencies]` table that makes another crate a dependent.

It is 125 when a set, its unit graph or the toolchain can't be read, when a target's standard library isn't installed, when rustflags are
configured in a way that would lose a set's `cfg` (such as `RUSTFLAGS`), when the change reaches a crate of the root's workspace and every
set has a `workspace`, and when a changed file is one that no set covers or
compiled, as with `affected`. `--ignore` and the [lists](#lists-in-cargotoml) apply.

On tinkworks/waaagh at 00def72 with three sets (no features, `waaagh/postgres`, `waaagh/otel`), a cloud VM with 4 cores of a 2.1 GHz Xeon, 25 December
2026, release build, everything built before, medians of 5 rounds, each with a new comment in `crates/waaagh-jobs/src/lib.rs`, which `waaagh` uses:

| | Time |
| --- | --- |
| `one-unit clippy --affected HEAD` after the edit, 2 of 11 crates in 3 sets | 4.9 s |
| `cargo clippy --workspace --all-targets`, with each set's features, after the edit | 3.8 s |
| `one-unit clippy --affected HEAD` again, nothing to lint | 1.1 s |

So it isn't faster than cargo where cargo's cache is warm and each set has other inputs, as here: reading what the inputs are takes about a
second. It saves the crates that are the same in several sets, above all on several targets, where cargo lints each for each.

What a crate can't see below it saves more the more crates use the one that changed. There, with the same sets, a VM with 4 cores of a 2.3 GHz
Xeon, 25 December 2026, `one-unit clippy --affected HEAD` after a new comment at the end of a crate's `lib.rs`, medians of 3 to 5 rounds,
against the same command built from 325aa84, which lints every dependent again:

| The comment is in | Crate lints | Time |
| --- | --- | --- |
| `crates/waaagh-core`, which 6 crates use, directly or not | 2, before 19 | 3.5 s, before 4.2 s |
| the same with `CARGO_INCREMENTAL=0`, as in CI | 2, before 19 | 5.5 s, before 7.8 s |
| `crates/waaagh-jobs`, which 1 crate uses | 3, before 6 | 3.2 s, before 3.0 s |

A program can take the same as a library, `one_unit::clippy::run(root, sets, stamps)`, with `default-features = false` and the feature
`clippy`. It adds `anyhow` and `serde_json`, and runs cargo.

## Rustdoc

`one-unit rustdoc <base>` answers what `RUSTDOCFLAGS="-D warnings" cargo doc --no-deps` would say of the crates a change
reaches: those [`affected`](#affected) would lint. `-p <crate>` (repeatable) names them instead. Nothing is rendered, so no crate
waits for the lock on `target/doc`. Each crate is linted as cargo asks and again with `--document-private-items`.

It passes only if every documented target of every such crate was linted in this run, or has a record: an earlier pass by the same
rustdoc, with the same flags, features and toolchain variables (`RUSTC_BOOTSTRAP` and the like), over the same bytes of every file
it read. A library and a binary that share a file, or two `--target`s, each need their own. Everything else is 125 with its reason:

- a changed file that no crate it linted covers, as with `affected`: one in no crate (`--ignore` and the
  [lists](#lists-in-cargotoml) apply), a workspace-wide file, a source file that no documented crate read, because its `mod` is
  behind a feature that is off or it is in a binary that isn't documented. Tests, benches, examples and build scripts
  aren't documented, so a change to one needs no answer.
- a crate that cargo documents nothing of (only tests, or `doc = false`), or a target it left out: a binary whose
  `required-features` are off, or what `-- --lib` excludes.
- a crate below that doesn't compile. One that fails its own lints is 1, whatever else can't be told.
- features that the change turned on or off for a crate it didn't lint.
- a changed `Cargo.toml` when git has no `Cargo.lock` at the merge base, if a crate it didn't lint uses a package from a registry or
  a git repository.
- files that changed while they were read, twice in a row.
- with a base, a `build.target` in a configuration file that isn't this machine: name it with `-- --target`, so that the graph has it.
- `RUST_TARGET_PATH`, and a crate that reads `RUSTC_BOOTSTRAP` itself.

Limits:

- Code behind a feature that is off isn't linted: `-- --all-features`. With a base, a changed file that such a `mod` leaves out is
  named, but a change that breaks only such code inside a file that is read passes.
- A binary with its library's name is never documented by `cargo doc`, nor linted here.
- `RUSTDOCFLAGS`, `CARGO_ENCODED_RUSTDOCFLAGS` and `build.rustdocflags` are replaced, so a `--cfg docsrs` there is dropped.
  `RUSTDOC` is used if it is set; `build.rustdoc` isn't.
- A file that a macro reads without telling rustc isn't seen, nor is it by cargo. `include_str!` tells it, and `reads` in the crate's
  manifest can name one.
- An included file that changed in the 3 seconds before a pass is linted twice, as nothing says which bytes were read.
- The records are in `one-unit-rustdoc` in your target directory, one small file for each crate and set of flags. `cargo clean`
  removes them, and the directory of a run that was killed. The next `cargo doc` renders the linted crates again; until then their pages stay.

Twelve crates of 200 documented items that use clap, Apple M3 Max busy with other builds (load 27 to 38), 20 December 2026, release
build, medians of 7 runs of `one-unit rustdoc -p <each>`: 0.46 s when nothing changed, 0.51 s after an edit to one of them. The first
run in an empty target directory took 3.3 s, and 0.7 s after a `cargo doc`, because it uses what that compiled.

It reports what `cargo doc` reports without and with `--document-private-items`, and what both say once: `tests/cli.rs` compares them
on a crate for each rustdoc lint.

## Exit codes

| Code | Meaning |
| --- | --- |
| 0 | It ran and passed. With `--plan`, a plan was printed and nothing ran |
| 1 | It ran and failed |
| 2 | Bad usage, such as a line on stdin that isn't `unit name`, or a test's name after a second `--` |
| 125 | Can't tell: no such test, crate or feature (so `git bisect run` skips a commit from before the feature), the test is ignored, it didn't build, the test harness left no summary of its own, or stdin names no test or can't be read |

For `feature`, `clippy` and `doc`, a feature is "no such feature" when no package that cargo would give it to has it: not
one of the `-p` packages (and `--workspace`), nor, for `pkg/feature`, the member or dependency `pkg`; and a `dep:` one, which cargo takes only in a manifest. That is read from the
manifests (`cargo metadata`) before cargo runs, never from what cargo prints, so a crate whose own `compile_error!` speaks of a
missing feature still fails (1). When it can't be told from the manifests, such as for a `-p` pattern, cargo runs, and a refusal
of its own is 1. `test` doesn't build then, which is 125 too.

With `--range`, 0 is a pass at the bad commit with no failure before it, and 1 is a commit that fails after the good
one. 125 is a good commit that already fails, no answer at the bad one and no failure before it, an unknown
commit, two ends that are the same, a good one that isn't a first-parent ancestor of the bad one, another run using the
build folder or the worktree, and a directory in the way of the worktree. `--manifest-path` or `--target-dir` after `--` is
bad usage.

`affected --plan` is 0 or 125, and [Plan](#plan) says when. `affected` adds these 125s: not a git repository, an unknown base, no merge base, a workspace that doesn't load
(including a graph that can't be resolved), nothing changed, no changed file in a crate, cargo killed by a
signal or clippy not installed after a step failed, a changed file that no step covers or nothing compiled, a wrong
list in a `Cargo.toml`, and features at the merge base that can't be read (see above). A step that fails, including a
changed crate that doesn't build, is 1.

`clippy --affected` has its 125s [above](#clippy-in-every-set).

`rustdoc` and `doc` add a crate that cargo documents nothing of, and `rustdoc` the reasons [above](#rustdoc).

`cargo test` exits 0 when a name matches nothing. `one-unit` doesn't. 125 is what `git bisect run` reads as
"skip this commit", so on a long range this halves its way to the commit that broke a test, in your checkout:

```bash
git bisect start <bad> <good>
git bisect run one-unit test rb::e2e serves_http
```

## Limits

- It runs cargo, so it is as fast as cargo's build cache lets it be.
- Only tests using Rust's standard harness.
- Each unit of a list is built with the features it has on its own, as when one test runs alone. A build of the whole workspace
  can have turned on more, and then the first run builds some crates again. After an edit the units wait for each
  other's builds.
- A list has no time limit for a test, and doesn't read nextest's configuration.
- Nextest reports a process that a test left running. `one-unit` doesn't. With several tests it doesn't wait for it
  either. One test alone does, if the process holds stdout, and so does `--range`.
- A test can print what looks like the harness's output, and then it can be 125 although it passed. It takes a lone
  `running 1 test` or summary line with `--nocapture`, or another test binary that the test starts, that writes to the
  same stdout and that dies before its summary.
- After a failure, the tests without a result run again one after another. If a process with many tests died early,
  that is many runs.
- `--range` runs every commit in turn, up to the first that fails, on this platform and with the same cargo
  arguments. It takes one test, and no `--manifest-path` or `--target-dir`, which would lead every commit to the same tree: start it in
  the directory you want instead. Submodules aren't checked out, and cargo doesn't see a `.cargo/config.toml` or
  `rust-toolchain.toml` above the repository. It can't tell a commit that doesn't build from one without the test's
  target. It needs `git` on `PATH`.
- `affected` uses this platform, and default features or all of them: it takes no other cargo arguments, because a
  feature one crate has and a dependent lacks would read as a failure. `--filterset` is the one way to run fewer tests, and
  a pass with it vouches only for the tests it matched; it takes no other nextest arguments, so no `--profile`. With `--all-features`, code that is only
  there while a feature is off isn't checked. A crate that uses a changed crate or package only for another
  platform, or behind a feature that is off, is not among its users. It needs `git` on `PATH`.
- `affected` lints dependents, which type-checks them; their tests don't run, and a pass names them after
  `tests not run:`. `affected` still passes when the change breaks a test there. Code of theirs that clippy never
  sees, under `#[cfg(not(clippy))]`, isn't checked.
- Whether something compiled a changed source file is asked per file. Code in it that a `cfg` turns off isn't
  noticed, not even all of it (`#![cfg(windows)]` or `#![cfg(feature = "x")]` at its top). Nor is a file that is
  only read as text (`include_str!`), or a source file not named `.rs`. A file that only the tests compile is named
  although they ran: under `#[cfg(not(clippy))]`, or under `#[cfg(not(feature = "x"))]` when a dependent turns `x` on.
- Cargo gives a crate every feature that any crate in the same step asks for, as it does for the whole workspace.
  So `affected` doesn't notice a feature that one of them forgot to ask for, or a warning in code that is only
  there while a feature is off. The features it compares are those of a build with tests. What breaks only in one without
  them, because a dev-dependency asked for the feature, isn't noticed. Nor is a member that a changed feature breaks only
  together with a feature that a crate outside those steps asks for.
- `affected` finds who reads a changed file of another crate from what the sources say (see
  [Files of another crate](#files-of-another-crate)). That section
  lists what isn't seen. Nor is what a crate that cargo didn't load reads, or a macro by a path it makes itself (a proc macro,
  or one of a registry crate). Name such a file in the crate's `reads`.
  Git names a changed submodule, not the files in it: one inside a member's directory, or with a member in it,
  can hide a crate or a file that nothing checked, or a feature that changed.
- `affected` reads the graph for the machine it runs on, also when `build.target` names another. An old warning in
  a dependent, or in a member that a checked crate uses, fails too, as it does in `cargo clippy --workspace`. So does one, or a
  test that failed before, in a member that is there because of its features.
- A `Cargo.lock` that git ignores can change with no change that git sees, by `cargo update` or a new version in the registry.
  `affected` doesn't notice that: it asks for the lockfile only when a `Cargo.toml` changed (see [Affected](#affected)).
- Files marked `skip-worktree` or `assume-unchanged` are not seen by git, so not by it.

## License

Licensed under the [Functional Source License, Version 1.1, ALv2 Future License](LICENSE-FSL.md)
(FSL-1.1-ALv2): the source is available, you may use it for anything except a competing service, and
each version becomes Apache-2.0 two years after its release. Unless you explicitly state otherwise, any
contribution intentionally submitted for inclusion in this project by you is licensed the same way.
