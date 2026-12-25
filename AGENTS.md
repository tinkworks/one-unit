# one-unit

Runs one test, or lints one crate, and says whether it passed.

## Map

- `src/unit.rs`: what to run (`Unit`, a list of tests), and the verdict from the test harness's output (`Tally`). No I/O.
- `src/list.rs`: runs the tests of a list, one process for each unit, and tries again alone what failed with others.
- `src/affected.rs`: which crates a change touches, and their dependents, each with why. `affected --plan` prints it, and a run
  starts from it. No I/O.
- `src/deps.rs`: which packages a change to `Cargo.lock` or the root `Cargo.toml` is about, the features in what
  `cargo tree` prints, and the `reads` of a package's `Cargo.toml` (or "can't tell"). No I/O.
- `src/cfg.rs`: `cfg` predicates and their value on a target (`Target`: macOS on Apple silicon, Linux on x86-64 and Arm,
  Windows on x86-64). No I/O.
- `src/clippy.rs`: `clippy --affected`'s engine, in the library for mek (feature `clippy`): the lints of each target and feature
  set, a crate once per key, and not again for a change below it that it can't see. `clippy/inputs.rs` is what a key holds,
  `clippy/cfgflags.rs` how a set's `--cfg` reaches every unit, `clippy/sets.rs` the sets in the manifest. A key that leaves out an
  input is a wrong pass: when in doubt, put it in.
- `src/platforms.rs`: which crates of a workspace can behave differently on one target than on another, from their
  manifests and a token scan of their sources (`Source`, kept by the caller). No I/O.
- `src/named.rs`: which paths a Rust file writes, where rustc reads them from, and whether one leads to a given file. No I/O.
- `src/readers.rs`: who reads a changed file from another crate's directory or through a symlink, for `affected`.
- `src/reach.rs`: which crates a change reaches, from `Cargo.lock`, where each package by path is and, for
  `reach_reading`, its manifest's `reads`. `reach_lints` stops at a change its users can't see. No I/O.
- `src/interface.rs`: what of a Rust file a dependent's check can see, by a token scan, for `reach_lints` and `clippy`'s keys. No I/O.
- `src/flags.rs`: the packages and features that cargo's arguments ask for, and whether the manifests have those
  features (`cargo metadata`). No I/O.
- `src/depinfo.rs`: which files rustc read, from cargo's JSON messages and rustc's dep-info. No I/O.
- `src/rustdoc.rs`: `rustdoc`: cargo's `RUSTDOC` is this binary, which lints each crate with no output and both lint sets,
  and records the crates that passed. Run by `one-unit rustdoc`; `main` acts as rustdoc first when `ONE_UNIT_RUSTDOC_WRAPPER` is set.
  Its docs hold the rule for when the command may say "passed": change that first, then the code.
- `src/sha256.rs`: SHA-256, to compare a file with what rustc says it read. No I/O.
- `src/range.rs`: what `--range` was given, and the answer from each commit's verdict. No I/O.
- `src/repo.rs`: the git and cargo facts `affected` needs (changed files, the resolved graph, which source files
  nothing compiled, the features before the change), and the commits and the worktree of `--range`.
- `src/main.rs`: commands; runs cargo and git and passes cargo's output through.
- `tests/fixture/`: a crate with a test of each kind (passes, fails, ignored, aborts). It is its own workspace.
- `docs/outside-tinkworks.md`: one-unit tried on five public repositories: the numbers, and the commands to measure again.

The exit codes are the interface: 125 means "no answer" and never 0. Add a case to `tests/cli.rs` for each new
way to have no answer.

## Rules

- Work on a branch and open a pull request. Never push to `main`.
- A check answers in under a second. Work grows with the change or the named target, never with the
  size of the repository.
- Never report success for work that didn't happen: no match, no input or an unreadable file is an
  error with its own exit code.
- A new dependency needs a reason: `default-features = false`, only the features used, one version
  of every crate (`deny.toml`).
- No `unsafe`.
- Unit tests live in the module. `tests/cli.rs` runs the built binary. Tests write only under
  `CARGO_TARGET_TMPDIR`.
- A number in the README names the machine, the date and the command that reproduces it.

## Validate

```bash
cargo fmt --check && cargo lint && cargo t
```

CI also runs `cargo deny`, `cargo shear`, lock-rules, repo-rules (`repo-rules.toml`), actionlint, zizmor,
shellcheck and typos. `ci` is the one check to require.

## Releasing

Dispatching the Release workflow publishes main's newest green commit, and its bump pull request moves main to the
next version. Do it without asking once the version is ready and has proven its value:
[RELEASING.md](RELEASING.md), which is the same in every tool, says what that takes. The workflow runs the released
release-plan that `ci/tools.txt` pins (`scripts/pinned-binary.sh`), never the one in the tree.

## Main is red

The run summary lists the merges it covers. Run the failed test alone at a commit in that range
until you find the one that broke it, then fix forward:

```bash
gh workflow run ci.yml -f job=rust -f ref=<full sha> -f test='test(=name)'
```
