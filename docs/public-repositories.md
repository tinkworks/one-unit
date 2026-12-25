# On other Rust repositories

`one-unit` 0.3.8 (1a34be8) on five public Rust repositories that don't come from the template that every user so far shares, on 25 December
2026, for [#74](https://github.com/tinkworks/one-unit/issues/74). All of it ran on local clones. Nothing was pushed to or opened
on those repositories.

**No wrong answer was found**, but this says little: the check [below](#wrong-answers) doesn't look at each commit on its own, and it saw no
commit that broke a test, so `affected` had nothing to miss. In half of the commits it leaves out about a fifth of the crates or more in two
large workspaces, and nothing in the other three repositories.

## The repositories

| Repository | Chosen for | Members | The 100 commits, after..up to |
| --- | --- | --- | --- |
| [sharkdp/fd](https://github.com/sharkdp/fd) | a single crate | 1 | `61c5399..d5e5384` |
| [sharkdp/bat](https://github.com/sharkdp/bat) | a build script | 1 | `46eacfbb..61398f03` |
| [rustls/rustls](https://github.com/rustls/rustls) | two `Cargo.lock` files | 13 | `11e8b39d..e3b09eeb` |
| [GitoxideLabs/gitoxide](https://github.com/GitoxideLabs/gitoxide) | a workspace of over 50 crates | 76 | `883fd8b89..4fc1def13` |
| [nushell/nushell](https://github.com/nushell/nushell) | a git dependency | 46 | `7876fb9f0..c1634abbd` |

Each range is the last 100 first-parent commits of the default branch, but not for nushell. It takes `reedline` from git only between its
releases, so its range is the last 100 commits with a git source in `Cargo.lock`.

## What `affected` leaves out

`one-unit affected <commit>^ --plan` at each commit, with no `--ignore` and no lists in a `Cargo.toml`. A crate is left out if it is
neither linted nor tested. One that is only linted uses a changed crate, and its tests don't run.

| Repository | Left out, median | Not tested, median | Known to end in 125 |
| --- | --- | --- | --- |
| fd | 0% | 0% | 0 of 100 |
| bat | 0% | 0% | 1 |
| rustls | 0% | 92% | 12 |
| gitoxide | 18% | 91% | 22 |
| nushell | 22% | 85% | 1 |

- In fd and bat there is one crate, so there is nothing to leave out.
- In rustls, 51 of the 100 commits reach all 13 members. The mean left out is 24%.
- In gitoxide most crates have tests that use `gix-testtools`, which uses some of the others, so most changes lint about 60 of the 76.
- Most of the 125s in rustls and gitoxide are for files in no crate or in an excluded one (`.github/`, `fuzz/`, an example's
  `package-lock.json`). `ignore` in the root `Cargo.toml` is for those. Six in gitoxide are for deleted files
  ([#113](https://github.com/tinkworks/one-unit/issues/113)).

## Wrong answers

A wrong answer is a pass for a commit that breaks the tests of a crate it left out. Building and testing a whole workspace at each of the
100 commits was too slow here. Instead, `cargo nextest run --workspace` ran at both ends of each range and at points in between. A test
that fails at one point and not at the point before it would have been traced to its commit.

| Repository | A run every | Tests at the last commit | Tests that began to fail |
| --- | --- | --- | --- |
| rustls | 5 commits | 697 | 0 |
| gitoxide | 5 commits | 7,416 | 4, new tests that need the network |
| nushell | 20 commits | 15,517 | 0 |

- **What this can't see:** a break that a later commit repaired before the next point, a doctest, and what breaks only with other
  features or on another platform. For fd and bat there is no crate that could be left out.
- The four in gitoxide came with the crate `gix-reqwest` in `26224bfc0`, which the plan for that commit tests. The runs had no network.
- 17 tests in rustls, 8 in gitoxide and 5 in nushell failed at every point, so they say nothing about a commit. 13 of those in rustls
  connect to public sites. Why the others fail here wasn't looked into. The runs were as root, in a container.

## Whole runs

`one-unit affected <commit>^`, which builds and lints and tests, with no network. The times are with other builds on the
same machine, so they only say how long to expect.

| Repository | Commits | 0 | 1 | 125 | Median |
| --- | --- | --- | --- | --- | --- |
| fd | all 100 | 85 | 15 | 0 | 8 s |
| bat | all 100 | 97 | 0 | 3 | 35 s |
| rustls | 40 | 34 | 3 | 3 | 29 s |
| gitoxide | every 10th | 4 | 5 | 1 | 179 s |
| nushell | every 20th | 0 | 5 | 0 | 315 s |

`one-unit` never crashed. The 15 in fd are lints that this machine's clippy (1.100.1) has and the commit's authors didn't see. A repository without
a `rust-toolchain.toml` can meet this at any new Rust. The others with 1 are tests that fail at every point above, or that need the network.

## `test`

At the parent of a bug fix, with the tests of the fix, and then at the fix. The first run builds everything, with dependencies already
downloaded and nothing else running:

| Test | Before the fix | Same again | At the fix |
| --- | --- | --- | --- |
| fd `89d10fc00f`: `fd-find::tests test_number_parsing_errors` | failed, 55.0 s | failed, 7.5 s | passed, 0.8 s |
| bat `6b7153e097`: `bat::integration_tests help_with_force_colorization_when_piped` | failed, 31.3 s | failed, 0.7 s | passed, 0.9 s |
| rustls `f9291327ad`: `rustls-test::api tests_with_aws_lc_rs::crypto::tls12_write_is_not_split_across_confidentiality_limit` | failed, 30.5 s | failed, 0.1 s | passed, 2.0 s |
| gitoxide `583d4d6400`: `gix-object::object commit::message::body::conflicts_without_trailers_remain_in_the_body` | failed, 24.3 s | failed, 0.2 s | passed, 1.9 s |
| nushell `e47fbe6156`: `nu-parser::test_parser signature_dangling_type_colon::case_1_bracket` | failed, 39.4 s | failed, 0.2 s | passed, 1.9 s |

The first try in rustls was 125: its tests are in `tests_with_aws_lc_rs::crypto`, not `crypto`, and `one-unit` takes only the exact name.

## Slow cases

`affected --plan`, with nothing else running, in seconds. The rule is that a check answers in under a second.

| Repository | Median | Slowest | Over a second |
| --- | --- | --- | --- |
| fd | 0.10 | 0.29 | 0 of 100 |
| bat | 0.19 | 0.43 | 0 |
| rustls | 0.18 | 0.43 | 0 |
| gitoxide | 0.60 | 1.90 | 24 |
| nushell | 0.76 | 1.80 | 6 |

## Filed

No wrong answer and no crash, so these are about cost:

- [#112](https://github.com/tinkworks/one-unit/issues/112): anything named `glob` makes a crate a reader of other crates' files. In nushell
  that was about half of the crates it tested.
- [#113](https://github.com/tinkworks/one-unit/issues/113): one include in a macro made every deleted file in gitoxide "can't tell".
- [#121](https://github.com/tinkworks/one-unit/issues/121): a plan takes over a second in a large workspace, mostly when a manifest changed.

The first is fixed, and the second in part. With main at 5de02f8, the same day, over the same commits: gitoxide leaves 93% untested
and ends in 125 at 19 commits, and nushell leaves 87% untested. The crates left out are as before.

## Again

On an Intel Xeon at 2.30 GHz with 4 cores and 16 GB, Linux. In a clone, for a range that ends at `$END`:

```bash
for c in $(git rev-list --first-parent -n 100 "$END"); do
  git checkout -q --detach "$c" && one-unit affected "$c^" --plan 2>&1 | tail -n 1
done
```
