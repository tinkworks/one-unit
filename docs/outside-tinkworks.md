# Tried outside tinkworks

`one-unit affected` over the last 100 first-parent commits of five public Rust repositories, and `one-unit test` on a known
bad commit of each ([#74](https://github.com/tinkworks/one-unit/issues/74)). Everything ran on local clones; nothing was pushed
to those repositories or opened there.

**In short:** `test` was right 10 times of 10. `affected` had one wrong pass among the 500 commits, in a repository that doesn't
commit its `Cargo.lock`. It also passes a change that breaks only a dependent's test, which matters most where one crate holds
[the tests of another](#tests-that-live-in-another-crate). It leaves out a lot only
where the workspace is large and the change is at its edge. For three of the five owners, it would fail every change on one old
clippy warning.

Measured on 25 December 2026, on a Linux x86-64 cloud VM with 4 cores (Xeon, 2.3 GHz) and 16 GB, with Rust 1.97.0 and one-unit at
c15e5c4, unless a line says otherwise.

## The repositories

| Repository | Shape | Commits |
| --- | --- | --- |
| [sharkdp/fd](https://github.com/sharkdp/fd) | a single crate | 95dc6454d to d5e53849c |
| [rustls/rustls](https://github.com/rustls/rustls) | 13 crates, two `Cargo.lock`s | f789a3f90 to e3b09eeb8 |
| [tokio-rs/prost](https://github.com/tokio-rs/prost) | 16 crates, build scripts that run `protoc` and CMake, no committed `Cargo.lock` | 9f5a38101 to 894f4a7f9 |
| [typst/typst](https://github.com/typst/typst) | 21 crates, git dependencies | 496c1bb09 to 172df910a |
| [GitoxideLabs/gitoxide](https://github.com/GitoxideLabs/gitoxide) | 76 crates, three `Cargo.lock`s | 883fd8b89 to 068049301 |

## What `affected` leaves out

`one-unit affected <commit>^ --plan` at each commit. "Left out" is neither linted nor tested. The time is with everything
downloaded and nothing else running. In gitoxide's median and mean, a 125 counts with the crates that its plan names.

| Repository | Left out, median | Left out, mean | Can't tell (125) | Median time | Slowest |
| --- | --- | --- | --- | --- | --- |
| fd | 0% | 0% | 0 | 0.10 s | 0.11 s |
| rustls | 0% | 24% | 12 | 0.17 s | 0.42 s |
| prost | 19% | 28% | 39 | 0.12 s | 0.57 s |
| typst | 24% | 35% | 4 | 0.25 s | 0.68 s |
| gitoxide | 85% | 57% | 23 | 0.43 s | 1.54 s |

- **On newer code, gitoxide's median is 18%.** 7c6f52d has a wider rule for crates that list directories
  ([#118](https://github.com/tinkworks/one-unit/issues/118)). The other medians are the same there. With the fix for that issue
  the median is 20%, and the mean 44% (17% at 7c6f52d): 25 December 2026, Rust 1.100.1, a Linux x86-64 cloud VM with 4 cores, by
  [the first command below](#measure-it-again). The rest of the gap is crates that go up and name each part of the path, such as
  `Cargo.lock`, and `gix-testtools`, which goes up, names `tests` and lists directories.
- **Most of the 125s** are a changed file in no crate, such as a workflow or a changelog. A list of paths to `ignore` is for
  those; none of these repositories has one.

### Where the time goes in gitoxide

The four slowest plans, in ms by part at 9d2cdf6, one run each ([#119](https://github.com/tinkworks/one-unit/issues/119)):

| Commit | Files changed | `cargo metadata` | git | Scans of the sources | `cargo tree`, before and now | `cargo tree`, for the steps |
| --- | --- | --- | --- | --- | --- | --- |
| ce69d0ef3 | 129 | 315 | 82 | 866 | 531 | 556 |
| 883fd8b89 | 149 | 263 | 95 | 720 | 476 | none |
| dae14be98 | 72 | 389 | 82 | 335 | 528 | 790 |
| 26224bfc0 | 123 | 432 | 75 | 442 | 468 | 706 |

**These grow with the repository, not with the change:** `cargo metadata` and each `cargo tree`, which resolve the whole graph;
reading every Rust file for the name of a changed one (1,935 files with 22.6 MB, about 0.2 s on 4 cores); and for a deleted file
`git grep` over every file, about 0.15 s. Comparing the sources with the changed files grows with both.

Since then `--plan` runs the scans beside each other and beside the first two `cargo tree`s, and those for the steps at the same time.
Every one of the 100 plans is the same as before:

| | Median | Slowest | Over 1 s | ce69d0ef3 | 883fd8b89 | dae14be98 | 26224bfc0 |
| --- | --- | --- | --- | --- | --- | --- | --- |
| 9d2cdf6 | 0.82 s | 2.51 s | 33 of 100 | 2.50 s | 1.49 s | 2.18 s | 2.10 s |
| with #119 | 0.79 s | 1.54 s | 16 of 100 | 1.60 s | 1.03 s | 1.59 s | 1.42 s |

What is left can't overlap: the features need the graph, and what to ask for the steps needs the features and the scans. The first
three columns are one run of each commit, the others medians of 5. All on 25 December 2026 with Rust 1.100.1, on a Linux x86-64
cloud VM with 4 cores (Xeon, 2.1 GHz), slower than the one above, by [the first command below](#measure-it-again).

## Is what it leaves out safe?

Three checks, because the first alone is weak: these projects merge what passes, and in the whole sample no test of any crate
went from passing to failing, but for one of gitoxide's that measures CPU time. It failed once, at 883fd8b89, whose answer is a 125.

1. **The tests.** `cargo nextest run --workspace` at each commit and at its parent, looking for a test that fails only after the
   change. Doctests didn't run.
2. **What cargo builds.** The members that cargo builds again when going from the parent to the commit. One that `affected` left
   out is a hole.
3. **What tests read.** For typst and gitoxide, all tests ran once under `strace` at the newest commit, to list the files each
   crate's tests open in the rest of the repository. The list was matched with what each of the 100 commits changed.

| Repository | Commits with tests | Results of left-out crates | Newly failing | Commits with builds compared | A pass with a hole |
| --- | --- | --- | --- | --- | --- |
| fd | nothing to leave out | | | | |
| rustls | 100 | 1,701 | 0 | 100 | 0 |
| prost | 94 | 26,847 | 0 | 94 | **1** |
| typst | 100 | 7,808 | 0 | 99 | 0 |
| gitoxide | 100 | 294,299 | 0 | 99 | 0 |

- **The wrong pass** is prost's 903bf0539, a new version of criterion in two manifests. It moved a package that `prost-derive`
  uses, and the plan leaves `prost-derive` out. No test failed. Git ignores the lockfile there, so `affected` doesn't see it change
  ([#114](https://github.com/tinkworks/one-unit/issues/114)).
- **The reads** found one commit in gitoxide, 3a268c29b, that changes a file (`.gitattributes`) which git opens in the tests of a
  crate that isn't tested. Those tests passed. This leaves manifests out: many gitoxide tests run cargo, which opens all of them.
- **gitoxide's tests ran in two parts**, the 25 newest commits and later the 75 older ones, on two VMs of the same kind.

**Not covered:**

- Six commits of prost: three don't compile here, with the Rust and the packages of today; one build failed on a missing generated
  file, probably because we had stopped an earlier one; and two come right after one of those, so they have no parent to compare with.
- 17 tests of rustls that need IPv6, and 9 to 14 of gitoxide, which fail here at every commit that has them.

## Tests that live in another crate

The checks above are about crates that are left out. A crate that uses a changed one is linted, and its tests don't run. So a change
that breaks only such a test is a wrong pass ([#123](https://github.com/tinkworks/one-unit/issues/123)). The README has this under
[Limits](../README.md#limits).

It happens in rustls, where the crate `rustls-test` has tests of `rustls`. With the change of f39dc10fa in `rustls/src` undone and its
new test kept, `affected` passes, and `one-unit test` fails on that test (one-unit 5de02f8, Rust 1.100.1).

#123 counts, by paths, how many of the commits that change source and add tests add one in a crate whose source they don't change. It is
an estimate:

| Repository | Change source and add tests | With a new test in another crate |
| --- | --- | --- |
| fd | 18 | 0 |
| rustls | 21 | 10 |
| prost | 9 | 2 |
| typst | 11 | 0 |
| gitoxide | 58 | 1 |

## A real run

`one-unit affected <commit>^`, which lints and tests, at the newest commits:

| Repository | Runs | Passed | Why not |
| --- | --- | --- | --- |
| fd | 10 | 10 | |
| typst | 6 | 6 | |
| rustls | 10 | 0 | one old warning in `rustls-test` |
| prost | 10 | 0 | one old warning in `prost-types` |
| gitoxide | 6 | 0 | one old warning in `gix-pathspec` |

The README says that an old warning fails too. Still, for three of five repositories the answer was "FAILED" whatever the change,
and no test ran ([#116](https://github.com/tinkworks/one-unit/issues/116)).

## `one-unit test` at a known bad commit

The bad commit is the one before a fix, with the tests of the fix (for typst, the fix without its one changed line). Then the same
test with the whole fix.

| Repository | Fix | Test | Before | After |
| --- | --- | --- | --- | --- |
| fd | 84821c4fb | `fd-find::tests test_size_symlinks` | 1 | 0 |
| rustls | 0f57288d6 | `rustls-test::api tests_with_aws_lc_rs::server_cert_verifier::client_check_server_valid_purpose` | 1 | 0 |
| prost | c06713594 | `tests decode_error::test_decode_error_map_invalid_wire_type` | 1 | 0 |
| typst | 4f22c6413 | `typst-library foundations::bytes::tests::test_bytes_to_str_from_str` | 1 | 0 |
| gitoxide | 153590659 | `gix-object::object commit::message::body::conflicts_below_trailers_are_neither_trailers_nor_body` | 1 | 0 |

The numbers are exit codes: 1 is a failed test, 0 a pass.

## A second run, with bat and nushell

Another run the same day, on a VM of the same kind, with one-unit at 1a34be8 (0.3.8, after #110) and Rust 1.100.1, or the 1.98.1 that
nushell pins. It adds two repositories, and has fd, rustls and gitoxide again:

- [sharkdp/bat](https://github.com/sharkdp/bat): a single crate with a build script, 100 commits after 46eacfbb up to 61398f03.
- [nushell/nushell](https://github.com/nushell/nushell): 46 crates, 100 commits after 7876fb9f0 up to c1634abbd. These are the last 100 with a
  git dependency in `Cargo.lock`, not the newest.

| Repository | Left out, median | Not tested, median | Can't tell (125) | Median time | Slowest |
| --- | --- | --- | --- | --- | --- |
| bat | 0% | 0% | 1 | 0.19 s | 0.43 s |
| nushell | 22% | 85% | 1 | 0.76 s | 1.80 s |

- **No wrong pass was found in nushell, by a weaker check:** its whole suite ran at every 20th commit only, and no test began to fail between two
  of them. A break that was repaired in between isn't seen. bat has nothing to leave out.
- **Up to half of the crates tested in nushell** were there because something in them is called `glob`
  ([#112](https://github.com/tinkworks/one-unit/issues/112)): without that rule, 93% would not be tested. At 5de02f8, where a real
  `glob::glob` still counts, it is 87%.
- **Real runs depend on the Rust version.** With 1.100.1, 34 of 40 commits of rustls and 4 of 10 of gitoxide passed, so the old warnings of
  [the runs above](#a-real-run) didn't stop them. In fd it was the other way round: 15 of 100 failed on a lint. bat passed 97 of 100, and the
  other 3 were 125. nushell passed 0 of 5, on 5 tests that fail here at every commit.
- **`test`** was right in both: 1 before the fix and 0 with it, for bat's 6b7153e09
  (`bat::integration_tests help_with_force_colorization_when_piped`) and nushell's e47fbe615
  (`nu-parser::test_parser signature_dangling_type_colon::case_1_bracket`).

## What was filed

| Issue | Kind |
| --- | --- |
| [#112](https://github.com/tinkworks/one-unit/issues/112) | too wide: anything called `glob` (fixed) |
| [#113](https://github.com/tinkworks/one-unit/issues/113) | 125 for every deleted file in gitoxide, for one include in a macro (fixed in part) |
| [#114](https://github.com/tinkworks/one-unit/issues/114) | wrong pass: a lockfile that git ignores |
| [#116](https://github.com/tinkworks/one-unit/issues/116) | one old warning fails every change |
| [#118](https://github.com/tinkworks/one-unit/issues/118) | too wide: gitoxide since #110 (fixed in part) |
| [#119](https://github.com/tinkworks/one-unit/issues/119) | slow: up to 1.5 s for a plan, 1.9 s on newer code |
| [#123](https://github.com/tinkworks/one-unit/issues/123) | wrong pass: a change that breaks only a dependent's test |

Nothing crashed.

## Measure it again

In a full clone of one of the repositories, with `one-unit` on `PATH`. For prost, also `protoc` 25.3 with its `include` folder, and
`git submodule update --init --recursive` at the commits that have a submodule.

```bash
export RUSTUP_TOOLCHAIN=1.97.0
git log --first-parent --reverse -100 --format=%H <newest commit> > /tmp/commits
while read -r c; do
  git checkout -q --detach "$c" && cargo metadata --format-version 1 > /dev/null 2>&1    # downloads aren't timed
  echo "$c $(one-unit affected "$c^" --plan 2>&1 | tail -n 1)"
done < /tmp/commits
```

For the checks, at each commit in that order, starting at the parent of the first:

```bash
cargo nextest run --workspace --no-run 2>&1 | grep 'Compiling .*(/'    # the members that cargo builds again
cargo nextest run --workspace --no-fail-fast
```

The [second run](#a-second-run-with-bat-and-nushell) used `RUSTUP_TOOLCHAIN=1.100.1`, and for nushell the version it pins.

typst's own suite has a harness that nextest can't list. Add `-E 'not binary_id(typst-tests::tests)'` to both, and run it with
`cargo test -p typst-tests --test tests`.
