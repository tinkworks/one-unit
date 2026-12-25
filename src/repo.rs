//! The git and cargo facts `affected` and `--range` start from, the worktree `--range` runs in, and the copy that `affected`
//! reads the features before the change from. Nothing else here writes, except what cargo itself writes.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::OsStr;
use std::fs::{self, File, TryLockError};
use std::hash::{BuildHasher, DefaultHasher, Hash, Hasher, RandomState};
use std::io::{ErrorKind, Write};
use std::os::unix::{ffi::OsStrExt, fs::symlink};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::Context;

use crate::affected::{Dep, Krate, Lists, Narrowed, Node, Read};
use crate::depinfo::{self, Artifact};
use crate::range::{Commit, Range};
use crate::readers::Sources;
use crate::{cargo, say};
use one_unit::deps::{self, Features};
use one_unit::named::GIVEN;
use one_unit::platforms;

/// Runs git in `dir` and returns its output, or what it said on failure.
pub(crate) fn git(dir: &Path, args: &[&str]) -> anyhow::Result<String> {
    let out = output(Command::new("git").arg("-C").arg(dir), args)?;
    String::from_utf8(out).context("can't tell, git printed a path that isn't UTF-8")
}

/// Paths from `git -z`, as bytes: a name needn't be UTF-8.
fn paths(bytes: &[u8]) -> Vec<PathBuf> {
    bytes.split(|b| *b == 0).filter(|p| !p.is_empty()).map(path).collect()
}

fn path(bytes: &[u8]) -> PathBuf {
    PathBuf::from(OsStr::from_bytes(bytes))
}

fn git_bytes(dir: &Path, args: &[&str]) -> anyhow::Result<Vec<u8>> {
    output(Command::new("git").arg("-C").arg(dir), args)
}

fn output(git: &mut Command, args: &[&str]) -> anyhow::Result<Vec<u8>> {
    let out = git.args(args).stdin(Stdio::null()).output().context("start git")?;
    anyhow::ensure!(out.status.success(), "`git {}` said: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
    Ok(out.stdout)
}

/// What git sets for a hook. With these, git in the worktree of `--range` would act on the user's checkout.
pub(crate) const GIT_ENV: [&str; 4] = ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_COMMON_DIR"];

/// Git for `--range`: on the repository `dir` is in, whatever the environment says, and without the user's hooks.
fn git_alone(dir: &Path, args: &[&str]) -> anyhow::Result<String> {
    let mut git = Command::new("git");
    for var in GIT_ENV {
        git.env_remove(var);
    }
    let out = output(git.arg("-C").arg(dir).args(["-c", "core.hooksPath=/dev/null"]), args)?;
    // Lossy: a commit's subject can be in any encoding.
    Ok(String::from_utf8_lossy(&out).into_owned())
}

/// The good commit, then every first-parent commit after it up to the bad one.
pub(crate) fn commits(range: &Range) -> anyhow::Result<Vec<Commit>> {
    let here = Path::new(".");
    let resolve = |rev: &str| {
        git_alone(here, &["rev-parse", "--verify", "--end-of-options", &format!("{rev}^{{commit}}")])
            .map(|sha| sha.trim().to_owned())
            .with_context(|| format!("can't tell, no such commit: {rev}"))
    };
    let (good, bad) = (resolve(&range.good)?, resolve(&range.bad)?);
    anyhow::ensure!(good != bad, "can't tell, {} and {} are the same commit", range.good, range.bad);

    let list = |args: &[&str]| -> anyhow::Result<Vec<Commit>> {
        let out = git_alone(here, &[&["rev-list", "--first-parent", "--reverse", "--format=%H%x00%h%x00%s"], args].concat())?;
        // Git puts a line `commit <sha>` before each.
        let commits = out.lines().skip(1).step_by(2).map(|line| {
            let mut parts = line.splitn(3, '\0').map(str::to_owned);
            Some(Commit { sha: parts.next()?, short: parts.next()?, subject: parts.next()? })
        });
        commits.collect::<Option<_>>().context("can't tell, git rev-list printed something else")
    };
    let mut commits = list(&["--max-count=1", &good])?;
    commits.extend(list(&[&format!("{good}..{bad}")])?);
    // Also when the good one was merged in: the commit after it in the list is then not the one that follows it.
    let parent = commits.get(1).and_then(|next| git_alone(here, &["rev-parse", "--verify", &format!("{}^1", next.sha)]).ok());
    anyhow::ensure!(
        parent.is_some_and(|sha| sha.trim() == good),
        "can't tell, {} isn't a first-parent ancestor of {}",
        range.good,
        range.bad
    );
    Ok(commits)
}

/// Where one-unit was started, from the git top level.
pub(crate) fn prefix() -> anyhow::Result<String> {
    Ok(git_alone(Path::new("."), &["rev-parse", "--show-prefix"])?.trim_end_matches('\n').to_owned())
}

/// What `cargo metadata` says without resolving anything.
fn metadata() -> anyhow::Result<serde_json::Value> {
    let out = cargo()
        .args(["metadata", "--no-deps", "--format-version", "1"])
        .stdin(Stdio::null())
        .stderr(Stdio::inherit())
        .output()
        .context("start cargo")?;
    anyhow::ensure!(out.status.success(), "can't tell, the workspace doesn't load");
    serde_json::from_slice(&out.stdout).context("can't tell, cargo metadata printed something else")
}

/// The folder cargo builds into here.
pub(crate) fn target_dir() -> anyhow::Result<PathBuf> {
    Ok(metadata()?["target_directory"].as_str().context("can't tell, cargo metadata lacks a field")?.into())
}

/// What `cargo doc` documents here, and where it builds.
pub(crate) struct Documents {
    pub(crate) target: PathBuf,
    /// Where it keeps what it builds on the way, which is `target` unless the user's configuration says otherwise.
    pub(crate) build: PathBuf,
    /// Every member.
    pub(crate) packages: Vec<Documentable>,
}

pub(crate) struct Documentable {
    pub(crate) id: String,
    pub(crate) name: String,
    /// Canonical, as every path here but those in `reads`, which are from this one.
    pub(crate) dir: PathBuf,
    pub(crate) reads: Vec<String>,
    /// What `cargo doc` documents by default. It leaves out a binary with its library's name. One whose required features are
    /// off is among them.
    pub(crate) targets: Vec<Target>,
    /// The root files of its tests, benches, examples and build script, if they aren't documented.
    pub(crate) others: Vec<PathBuf>,
}

/// A target that `cargo doc` documents.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Target {
    /// What to call it, such as `bin tool`.
    pub(crate) label: String,
    /// As rustdoc is told it: with `_` for `-`.
    pub(crate) crate_name: String,
    /// A program, so a binary or an example, and not some kind of library.
    pub(crate) program: bool,
    /// A proc macro, which is built for this machine whatever `--target` says.
    pub(crate) host_only: bool,
    pub(crate) src: PathBuf,
}

impl Documentable {
    /// Whether this source file can only be a test's, a bench's, an example's or the build script's. `named` are the files that
    /// the documented targets name in a string, and so could take in from anywhere.
    pub(crate) fn never_documents(&self, file: &Path, named: &BTreeSet<String>) -> bool {
        let below = |root: &PathBuf| root.parent().is_some_and(|dir| file.starts_with(dir));
        // A build script is in the package's own directory, where everything is.
        let beside = |root: &&PathBuf| root.parent() != Some(&*self.dir) && below(root);
        let other = self.others.iter().any(|root| root == file) || self.others.iter().any(|root| beside(&root));
        let documented = self.targets.iter().any(|t| t.src == file || (below(&t.src) && !self.others.iter().any(|o| o == file)));
        other && !documented && !file.file_name().is_some_and(|name| named.contains(&*name.to_string_lossy()))
    }
}

pub(crate) fn documents() -> anyhow::Result<Documents> {
    let lacks = || "can't tell, cargo metadata lacks a field";
    let meta = metadata()?;
    let mut packages = Vec::new();
    for package in meta["packages"].as_array().with_context(lacks)? {
        let text = |v: &serde_json::Value, key: &str| v[key].as_str().map(str::to_owned).with_context(lacks);
        let manifest = PathBuf::from(text(package, "manifest_path")?);
        let dir = manifest.parent().and_then(|dir| dir.canonicalize().ok()).with_context(lacks)?;
        let all = package["targets"].as_array().with_context(lacks)?;
        let is_bin = |t: &serde_json::Value| t["kind"][0] == "bin";
        let is_lib = |t: &serde_json::Value| !is_bin(t) && !["test", "bench", "example", "custom-build"].iter().any(|k| t["kind"][0] == *k);
        let crate_name = |t: &serde_json::Value| t["name"].as_str().unwrap_or_default().replace('-', "_");
        let hidden = |bin: &serde_json::Value| is_bin(bin) && all.iter().any(|t| is_lib(t) && crate_name(t) == crate_name(bin));
        let (mut targets, mut others) = (Vec::new(), Vec::new());
        for target in all {
            let src = PathBuf::from(text(target, "src_path")?);
            // One that isn't there fails in cargo.
            let src = src.canonicalize().unwrap_or(src);
            if target["doc"] == true && !hidden(target) {
                let kind = if is_lib(target) { "lib" } else { target["kind"][0].as_str().unwrap_or_default() };
                targets.push(Target {
                    label: format!("{kind} {}", text(target, "name")?),
                    crate_name: crate_name(target),
                    program: target["crate_types"][0] == "bin",
                    host_only: target["kind"][0] == "proc-macro",
                    src,
                });
            } else if !is_bin(target) && !is_lib(target) {
                others.push(src);
            }
        }
        let reads = list(&package["metadata"], "reads", &["reads"], &manifest)?;
        packages.push(Documentable { id: text(package, "id")?, name: text(package, "name")?, dir, reads, targets, others });
    }
    let target: PathBuf = meta["target_directory"].as_str().with_context(lacks)?.into();
    let build = meta["build_directory"].as_str().map_or_else(|| target.clone(), PathBuf::from);
    Ok(Documents { target, build, packages })
}

/// The workspace root and its `[workspace.metadata]`, as cargo reads them. Nothing is resolved, so no lockfile is written.
pub(crate) fn workspace_metadata() -> anyhow::Result<(PathBuf, serde_json::Value)> {
    let meta = metadata()?;
    let root = meta["workspace_root"].as_str().context("can't tell, cargo metadata lacks a field")?;
    Ok((PathBuf::from(root), meta["metadata"].clone()))
}

/// The worktree `--range` runs in: away from the user's checkout, and gone when this is dropped.
pub(crate) struct Worktree {
    pub(crate) dir: PathBuf,
    /// The folder cargo builds into from there.
    pub(crate) build: PathBuf,
    /// Held until the worktree is gone.
    _locks: [File; 2],
}

impl Worktree {
    /// Takes a path that is always the same for this repository and `build`, so that cargo can reuse what it built.
    pub(crate) fn new(build: &Path) -> anyhow::Result<Self> {
        fs::create_dir_all(build).with_context(|| format!("can't tell, can't create {}", build.display()))?;
        let build = build.canonicalize()?;
        let repository =
            PathBuf::from(git_alone(Path::new("."), &["rev-parse", "--git-common-dir"])?.trim_end_matches('\n')).canonicalize()?;
        let mut hash = DefaultHasher::new();
        // The build folder too: another checkout of this repository can be running.
        (repository, &build).hash(&mut hash);
        // Canonical, as git lists it.
        #[expect(clippy::disallowed_methods, reason = "below the repository, cargo would read the checkout's own configuration")]
        let temp = std::env::temp_dir().canonicalize().context("can't tell, no temporary directory")?;
        let dir = temp.join(format!("one-unit-{:016x}", hash.finish()));

        let lock = |path: PathBuf| {
            let file = File::options().write(true).create(true).truncate(false).open(&path);
            let file = file.with_context(|| format!("can't tell, can't open {}", path.display()))?;
            match file.try_lock() {
                Ok(()) => Ok(file),
                Err(TryLockError::WouldBlock) => anyhow::bail!("can't tell, another --range run has {}", path.display()),
                Err(TryLockError::Error(e)) => Err(e).with_context(|| format!("can't tell, can't lock {}", path.display())),
            }
        };
        // The second, because `cargo clean` removes the first. The first, because two repositories, or two runs with
        // another TMPDIR, can share a build folder.
        let locks = [lock(build.join("one-unit.lock"))?, lock(dir.with_extension("lock"))?];
        Ok(Self { dir, build, _locks: locks })
    }

    /// Makes the worktree again, for this commit. Every file is then new, so cargo builds the workspace again: it goes by
    /// the times of the files it knows, and a deleted file, a repointed symlink or one that a macro read would get
    /// this commit the binary of the one before. And nothing a test wrote there stays, or in `CARGO_TARGET_TMPDIR`.
    pub(crate) fn check_out(&self, commit: &str) -> anyhow::Result<()> {
        // With the locks held, one that git lists is ours: the last commit's, or left from a run that was killed.
        remove(&self.dir)?;
        anyhow::ensure!(
            self.dir.symlink_metadata().is_err(),
            "can't tell, {} is in the way, and isn't a worktree of ours",
            self.dir.display()
        );
        let path = self.dir.to_str().context("can't tell, the temporary directory isn't UTF-8")?;
        git_alone(Path::new("."), &["worktree", "add", "--detach", path, commit])?;

        // With a target triple, cargo puts it in the triple's folder. It makes it again when it builds the test.
        let mut tmp = vec![self.build.join("tmp")];
        for entry in fs::read_dir(&self.build)? {
            tmp.push(entry?.path().join("tmp"));
        }
        for dir in tmp.iter().filter(|dir| dir.is_dir()) {
            remove_all(dir)?;
        }
        Ok(())
    }
}

impl Drop for Worktree {
    fn drop(&mut self) {
        if let Err(e) = remove(&self.dir) {
            say(&format!("{e:#}"));
        }
    }
}

/// Removes a worktree, also one that is half gone. Leaves a directory that git doesn't list alone.
fn remove(dir: &Path) -> anyhow::Result<()> {
    let list = git_alone(Path::new("."), &["worktree", "list", "--porcelain"])?;
    if !list.lines().any(|l| l.strip_prefix("worktree ").is_some_and(|path| Path::new(path) == dir)) {
        return Ok(());
    }
    remove_all(dir)?;
    // Twice: git locks a worktree while it adds it.
    git_alone(Path::new("."), &["worktree", "remove", "--force", "--force", &dir.to_string_lossy()])?;
    Ok(())
}

fn remove_all(dir: &Path) -> anyhow::Result<()> {
    match fs::remove_dir_all(dir) {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(e).with_context(|| format!("can't tell, can't remove {}", dir.display())),
        _ => Ok(()),
    }
}

/// The commit the change starts from: the merge base of `base` and `HEAD`.
pub(crate) fn merge_base(top: &Path, base: &str) -> anyhow::Result<String> {
    let commit = format!("{base}^{{commit}}");
    let sha =
        git(top, &["rev-parse", "--verify", "--end-of-options", &commit]).with_context(|| format!("can't tell, no such base: {base}"))?;
    let commit = git(top, &["merge-base", sha.trim(), "HEAD"]).with_context(|| format!("can't tell, no merge base with {base}"))?;
    Ok(commit.trim().to_owned())
}

/// Every path that differs from `merge_base`, in the working tree or not tracked yet, joined to `top` and
/// sorted. A deleted file has no real path to canonicalize.
pub(crate) fn changed_files(top: &Path, merge_base: &str) -> anyhow::Result<Vec<PathBuf>> {
    changed(top, merge_base, || untracked(top, "."))
}

/// The files that git neither tracks nor ignores: `what` in `dir`, or all below it for `.`.
pub(crate) fn untracked(dir: &Path, what: &str) -> anyhow::Result<Vec<PathBuf>> {
    let listed = git_bytes(dir, &["ls-files", "--others", "--exclude-standard", "-z", "--", what])?;
    Ok(paths(&listed).into_iter().map(|p| dir.join(p)).collect())
}

/// [`changed_files`], with what `untracked` says of those, asked after git compared the others.
pub(crate) fn changed(
    top: &Path,
    merge_base: &str,
    untracked: impl FnOnce() -> anyhow::Result<Vec<PathBuf>>,
) -> anyhow::Result<Vec<PathBuf>> {
    let tracked = git_bytes(
        top,
        &["diff", "--name-only", "-z", "--no-renames", "--ignore-submodules=none", "--no-relative", "--no-ext-diff", merge_base, "--"],
    )?;
    let mut files: Vec<PathBuf> = paths(&tracked).into_iter().map(|p| top.join(p)).chain(untracked()?).collect();
    files.sort();
    files.dedup();
    Ok(files)
}

/// The text of a file at the merge base.
pub(crate) fn before(top: &Path, merge_base: &str, path: &Path) -> Option<String> {
    let mut object = std::ffi::OsString::from(format!("{merge_base}:"));
    object.push(path.strip_prefix(top).ok()?);
    let out = Command::new("git").arg("-C").arg(top).arg("show").arg(object).stdin(Stdio::null()).output().ok()?;
    if out.status.success() { String::from_utf8(out.stdout).ok() } else { None }
}

/// What the changes to `Cargo.lock` and the root `Cargo.toml` come down to. One that can't be read, or has no old
/// text, stays what it is without this: a file that can break any crate.
pub(crate) fn narrow(top: &Path, merge_base: &str, root: &Path, nodes: &[Node], changed: &[PathBuf]) -> Narrowed {
    let old = |path: &Path| before(top, merge_base, path);
    let texts = |path: &Path| {
        changed.iter().find(|c| *c == path)?;
        Some((old(path)?, fs::read_to_string(path).ok()?))
    };
    let (lock, manifest) = (root.join("Cargo.lock"), root.join("Cargo.toml"));
    let packages = texts(&lock).and_then(|(old, new)| deps::changed_packages(&old, &new));
    let keys = texts(&manifest)
        // One dependency can move another, and only a lockfile that git knows shows that.
        .filter(|_| old(&lock).is_some())
        .and_then(|(old, new)| deps::changed_workspace_deps(&old, &new));
    let mut narrowed = Narrowed::default();
    narrowed.lock(nodes, lock, packages.as_deref());
    narrowed.manifest(nodes, manifest, keys.as_ref());
    narrowed
}

/// The lists of the workspace, with the paths that `--ignore` gave. One that leads nowhere is an error: it would be taken for
/// a file that nobody reads, or that somebody ignores.
pub(crate) fn lists(top: &Path, merge_base: &str, workspace: &Workspace, changed: &[PathBuf], ignore: &[String]) -> anyhow::Result<Lists> {
    let mut lists = Lists { ignore: ignore.iter().map(|p| top.join(p)).collect(), ..Lists::default() };
    let edited = |manifest: &PathBuf, of: &str| {
        let same = |old: String| fs::read_to_string(manifest).is_ok_and(|new| deps::same_lists(&old, &new, of));
        changed.binary_search(manifest).is_ok() && !before(top, merge_base, manifest).is_some_and(same)
    };
    // As git and Linux see it: elsewhere `Docs` can lead to `docs`.
    let exists = |at: &Path| at.is_symlink() || at.canonicalize().is_ok_and(|real| real == at);
    let names = |key: &str, manifest: &Path, path: &str| {
        format!("can't tell, `{key}` in {} names {path}, which", manifest.strip_prefix(top).unwrap_or(manifest).display())
    };

    let manifest = workspace.root.join("Cargo.toml");
    let void = !workspace.ignore.is_empty() && edited(&manifest, "workspace");
    for path in &workspace.ignore {
        let says = || names("ignore", &manifest, path);
        // Not what a link leads to: only the link was named.
        let path = Path::new(path);
        let at = match (path.parent(), path.file_name()) {
            (Some(parent), Some(name)) => follow(&workspace.root, parent).1.join(name),
            _ => follow(&workspace.root, path).1,
        };
        anyhow::ensure!(at.starts_with(top), "{} is outside the repository", says());
        let removed = || changed.iter().any(|c| c.starts_with(&at));
        anyhow::ensure!(exists(&at) || removed(), "{} doesn't exist", says());
        if !void {
            lists.ignore.push(at);
        }
    }
    if void {
        lists.edited.insert(manifest);
    }

    for (by, paths) in &workspace.reads {
        let Some(dir) = &workspace.nodes[*by].dir else { continue };
        let manifest = dir.join("Cargo.toml");
        let edited = edited(&manifest, "package");
        for path in paths {
            let says = || names("reads", &manifest, path);
            let (links, at) = follow(dir, Path::new(path));
            anyhow::ensure!(at.starts_with(top), "{} is outside the repository", says());
            // Also when this change removed it: every change after it would stop here.
            anyhow::ensure!(exists(&at), "{} doesn't exist", says());
            // Where a link leads is a part of what is read.
            lists.reads.extend(links.into_iter().chain([at]).map(|path| Read { path, by: *by, edited }));
        }
        if edited {
            lists.edited.insert(manifest);
        }
    }
    Ok(lists)
}

/// Each link on the way from `dir`, which is canonical, to `path`, and where that ends.
fn follow(dir: &Path, path: &Path) -> (Vec<PathBuf>, PathBuf) {
    let (mut links, mut at, mut rest) = (Vec::new(), dir.to_owned(), path.to_owned());
    loop {
        let mut parts = rest.components();
        match parts.next() {
            None => return (links, at),
            Some(Component::CurDir) => {}
            Some(Component::ParentDir) => drop(at.pop()),
            Some(part) => at.push(part),
        }
        rest = PathBuf::from(parts.as_path());
        // As many as Linux follows: one can lead to itself.
        if links.len() < 40
            && let Ok(to) = fs::read_link(&at)
        {
            links.push(at.clone());
            at.pop();
            rest = to.join(rest);
        }
    }
}

/// The paths in the list `key` of `one-unit` in a manifest's metadata, where no other key can be.
fn list(metadata: &serde_json::Value, key: &str, known: &[&str], manifest: &Path) -> anyhow::Result<Vec<String>> {
    let (ours, manifest) = (&metadata["one-unit"], manifest.display());
    if ours.is_null() {
        return Ok(Vec::new());
    }
    let ours = ours.as_object().with_context(|| format!("can't tell, `one-unit` in {manifest} isn't a table"))?;
    if let Some(other) = ours.keys().find(|k| !known.contains(&k.as_str())) {
        let only = if known.len() == 1 {
            format!("the only key there is `{}`", known[0])
        } else {
            format!("there it is one of {}", known.join(", "))
        };
        anyhow::bail!("can't tell, `{other}` below `one-unit` in {manifest} means nothing: {only}");
    }
    let Some(paths) = ours.get(key) else { return Ok(Vec::new()) };
    let path = |p: &serde_json::Value| p.as_str().filter(|p| !p.is_empty()).map(str::to_owned);
    let paths = paths.as_array().and_then(|paths| paths.iter().map(path).collect());
    paths.with_context(|| format!("can't tell, `{key}` below `one-unit` in {manifest} isn't a list of paths"))
}

/// The directories from `top` down to a changed path that hold a `Cargo.toml`, or did until this change.
pub(crate) fn manifest_dirs(top: &Path, changed: &[PathBuf]) -> Vec<PathBuf> {
    let above: BTreeSet<&Path> = changed.iter().flat_map(|p| p.ancestors().take_while(|a| a.starts_with(top))).collect();
    let has_one = |dir: &Path| {
        let manifest = dir.join("Cargo.toml");
        manifest.is_file() || changed.binary_search(&manifest).is_ok()
    };
    above.into_iter().filter(|dir| has_one(dir)).map(Path::to_owned).collect()
}

/// Those of `sources` that rustc didn't read for any of `artifacts`. One that is gone is left to [`gone_but_named`].
/// An artifact whose dep-info can't be found or read counts as having read nothing.
pub(crate) fn unread(root: &Path, sources: &[PathBuf], artifacts: &[&Artifact]) -> BTreeSet<PathBuf> {
    let mut unread: BTreeSet<PathBuf> = sources.iter().filter(|s| !matches!(s.try_exists(), Ok(false))).cloned().collect();
    if unread.is_empty() {
        return unread;
    }
    let dep_infos = artifacts.iter().flat_map(|a| &a.files).flat_map(|f| depinfo::paths(f));
    let read: BTreeSet<_> = dep_infos.flat_map(|d| depinfo::sources(&fs::read_to_string(d).unwrap_or_default(), root)).collect();
    unread.retain(|s| !read.contains(s));
    if !unread.is_empty() {
        // `src/../x.rs`, or a symlink: rustc read both the link and what it leads to.
        let link = |r: &PathBuf| Some(r.parent()?.canonicalize().ok()?.join(r.file_name()?));
        let resolved: BTreeSet<_> = read.iter().flat_map(|r| [link(r), r.canonicalize().ok()]).flatten().collect();
        unread.retain(|s| !resolved.contains(s));
    }
    unread
}

/// The files that rustc read for this artifact, as its dep-info has them, and none if that can't be found or read.
pub(crate) fn reads(root: &Path, artifact: &Artifact) -> Vec<PathBuf> {
    let dep_infos = artifact.files.iter().flat_map(|f| depinfo::paths(f));
    dep_infos.flat_map(|d| depinfo::sources(&fs::read_to_string(d).unwrap_or_default(), root)).collect()
}

/// Why a file [`gone_but_named`] finds is no pass.
pub(crate) const GONE: &str =
    "is gone and a `mod`, `#[path]`, include, build script, manifest or symlink may still name it behind a cfg that is off";

/// The files a change deleted that a Rust file may still name, and the files that may.
#[derive(Debug, Default)]
pub(crate) struct Gone {
    pub(crate) named: BTreeSet<PathBuf>,
    /// The Rust files that may name one: the crates that hold them are to be built.
    pub(crate) by: BTreeSet<PathBuf>,
}

/// Those of `files` that are gone and that a file under `top` (tracked, untracked or ignored) may still name, as
/// [`platforms::Names`] reads it. Under a `cfg` that is off, or in a crate the change doesn't build, nothing compiles
/// that name, and the break waits for the build that does.
///
/// - A string that leads to it, in any crate: `#[path]`, or for a file that isn't Rust only an include (under any name
///   a `use` gives it), a string in a file with an include among a macro's tokens, or in a build script; an include whose
///   path is a `concat!` or a macro's `$name` when its end can be the file's name. A `#[path]` to a directory above a
///   Rust file. An include exported under another name may be called with any path.
/// - The name a private `use` gives an include counts in every file of its crate, which is by directory here: the nearest
///   one above with a `Cargo.toml`. Also in one that the crate takes from another directory (`#[path]`, `include!`).
/// - A string in the body of any `macro_rules!`, once any file hands a macro an include by its name.
/// - A `mod` of its module, for a Rust file, in its own crate: the nearest directory above with a `Cargo.toml`, or one
///   the change deleted, without the crates below it.
/// - The build script of its crate, with its modules, when a string there is code that names files (`mod `, `#[path`,
///   `include!`): it can write a `mod` that an `include!` reads. Also when its strings can be put together to the file's name.
/// - A target of a loaded package that has it for its root file, or a string in a `Cargo.toml` that leads to it.
/// - A symlink that leads to it or to a directory above it.
///
/// On a disk that ignores case, names are compared in lower case, and a UTF-8 name that isn't ASCII may be named by any.
/// Git finds the files that hold a name, so each is read once and only those are, with the ones `sources` read as Rust though
/// they aren't named `.rs`. A file it can't read may name any.
/// `changed` is the whole change, for the manifests it deleted.
pub(crate) fn gone_but_named(
    top: &Path,
    files: &[&Path],
    changed: &[PathBuf],
    listed: &Listed,
    sources: &Sources<'_>,
) -> anyhow::Result<Gone> {
    let gone: Vec<&Path> = files.iter().copied().filter(|f| matches!(f.try_exists(), Ok(false))).collect();
    let mut found = Gone::default();
    if gone.is_empty() {
        return Ok(found);
    }
    let blind = case_blind(top);
    let fold = |text: &str| if blind { text.to_lowercase() } else { text.to_owned() };
    let deleted_manifests: BTreeSet<&Path> = changed.iter().filter(|f| f.ends_with("Cargo.toml")).filter_map(|f| f.parent()).collect();
    let is_crate = |d: &Path| d.join("Cargo.toml").is_file() || deleted_manifests.contains(d);
    let crate_of = |f: &Path| f.ancestors().skip(1).take_while(|d| d.starts_with(top)).find(|d| is_crate(d)).map(Path::to_owned);

    let Listed { links, ignored, .. } = listed;
    // Any include, whatever follows it on its line or the next: `Names::of` reads its tokens, so a path or a macro's `$name`
    // on another line of the call still counts. Any `path =`, for a `#[path]` to a directory.
    let mut patterns: BTreeSet<String> =
        ["(^|[^[:alnum:]_])include(_str|_bytes)?([^[:alnum:]_]|$)".to_owned(), "(^|[^[:alnum:]_])path[[:space:]]*=".to_owned()].into();
    let file_names: BTreeSet<String> = gone.iter().filter_map(|g| g.file_name()?.to_str()).map(escape).collect();
    patterns.extend(file_names.iter().cloned());
    // A string can spell the name with an escape, or on two lines.
    patterns.insert("\\\\(x[0-7]|u\\{|$)".to_owned());
    let case = if blind { &["-i"][..] } else { &[] };
    let mut anywhere = grep(top, case, &patterns, &["*.rs"])?;
    // What is Rust and git's `*.rs` leaves out.
    let unlisted: Vec<PathBuf> = ignored.iter().cloned().chain(sources.unnamed()).collect();
    anywhere.extend(unlisted.iter().cloned());
    let manifests = if file_names.is_empty() { BTreeSet::new() } else { grep(top, case, &file_names, &["Cargo.toml", "*/Cargo.toml"])? };

    // Each crate that lost a Rust file, with the modules it lost.
    let mut crates: BTreeMap<PathBuf, BTreeSet<String>> = BTreeMap::new();
    for g in gone.iter().filter(|g| g.extension().is_some_and(|e| e == "rs")) {
        if let (Some(dir), Some(module)) = (crate_of(g), module(g)) {
            crates.entry(dir).or_default().insert(fold(module));
        }
    }
    let mut own: BTreeMap<&Path, BTreeSet<PathBuf>> = BTreeMap::new();
    // A crate the change deleted whole has no file left to name one.
    for (dir, modules) in crates.iter().filter(|(dir, _)| dir.is_dir()) {
        let mut patterns: BTreeSet<String> = modules.iter().map(|m| escape(m)).collect();
        patterns.insert("mod[[:space:]]*\\$[[:alnum:]_]+".to_owned());
        let mut files = grep(dir, &[&["-w"][..], case].concat(), &patterns, &["*.rs"])?;
        files.extend(unlisted.iter().filter(|f| f.starts_with(dir)).cloned());
        files.retain(|f| crate_of(f).as_deref() == Some(dir.as_path()));
        own.insert(dir, files);
    }

    // A build script reads what its strings name. Cargo says which file it is, and of a package it didn't load the manifest does.
    let mut scripts = sources.scripts();
    for dir in gone.iter().filter_map(|g| crate_of(g)).chain(anywhere.iter().filter_map(|f| crate_of(f))) {
        if !sources.loaded(&dir) && !scripts.contains_key(&dir) {
            let files = build_script(&dir).map(|script| sources.script_files(&script)).transpose()?;
            scripts.insert(dir, files.into_iter().flatten().map(|(file, _)| file).collect());
        }
    }
    let script_files: BTreeSet<&PathBuf> = scripts.values().flatten().collect();
    let none = BTreeSet::new();
    // `None` for a file the change deleted as well: it names nothing. `Some(None)` for one that can't be read.
    let names = |f: &Path, aliases: &BTreeSet<String>| match fs::read_to_string(f) {
        Err(e) if e.kind() == ErrorKind::NotFound => None,
        text => {
            let script = script_files.contains(&f.to_owned());
            let of = |t: String| {
                let dir = f.parent().map_or_else(String::new, |d| fold(&slashed(d)));
                let names = if f.file_name().is_some_and(|n| n == "Cargo.toml") {
                    platforms::Names::of_manifest(&fold(&t), &dir)
                } else {
                    platforms::Names::of_crate(&fold(&t), aliases)
                };
                if script { names.reading() } else { names }
            };
            Some(text.ok().map(of))
        }
    };
    let mut read: BTreeMap<PathBuf, Option<platforms::Names>> = BTreeMap::new();
    let to_read: BTreeSet<&PathBuf> =
        anywhere.iter().chain(&manifests).chain(own.values().flatten()).chain(script_files.iter().copied()).collect();
    for f in to_read {
        read.extend(names(f, &none).map(|n| (f.clone(), n)));
    }
    let home = |f: &Path| crate_of(f).unwrap_or_else(|| top.to_owned());
    read_by_alias(&unlisted, case, home, || sources.taken(home), names, &mut read, &mut anywhere)?;
    let handed = read.values().flatten().any(platforms::Names::hands);

    for g in gone {
        // Rust's strings are UTF-8, so one can name a path that isn't only by a name built where it can't be read.
        let path = fold(&slashed(g));
        let by_path =
            |f: &&PathBuf| read.get(*f).is_some_and(|n| n.as_ref().is_none_or(|n| n.path(&path) || (handed && n.path_in_a_macro(&path))));
        let mut by: Vec<&PathBuf> = anywhere.iter().chain(&manifests).chain(script_files.iter().copied()).filter(by_path).collect();
        let dir = crate_of(g);
        if let (Some(dir), Some(module)) = (&dir, module(g).filter(|_| g.extension().is_some_and(|e| e == "rs"))) {
            let module = fold(module);
            let by_mod = |f: &&PathBuf| read.get(*f).is_some_and(|n| n.as_ref().is_none_or(|n| n.mod_of(&module)));
            by.extend(own.get(dir.as_path()).into_iter().flatten().filter(by_mod));
        }
        let name = path.rsplit('/').next().unwrap_or(&path);
        // Of its own crate. The readers have the script of another one.
        if let Some(files) = dir.as_ref().and_then(|dir| scripts.get(dir)) {
            let all: Vec<&platforms::Names> = files.iter().filter_map(|f| read.get(f)?.as_ref()).collect();
            let pieces = platforms::Names::put_together(&all, name);
            let may = |n: &platforms::Names| n.writes_code() || pieces;
            by.extend(files.iter().filter(|f| read.get(*f).is_some_and(|n| n.as_ref().is_none_or(may))));
        }
        let g_folded = PathBuf::from(&path);
        let targets = sources.targets_at(g);
        by.extend(&targets);
        by.extend(links.iter().filter(|(_, to)| g_folded.starts_with(to)).map(|(link, _)| link));
        // A disk that ignores case may also fold other letters, or their forms (NFC, NFD), as it likes. A string can't
        // name a path that isn't UTF-8 there either.
        let odd = blind && g.to_str().is_some_and(|g| !g.is_ascii());
        if !by.is_empty() || odd {
            found.named.insert(g.to_owned());
            found.by.extend(by.into_iter().cloned());
        }
    }
    Ok(found)
}

/// Files that can say who reads another one.
pub(crate) struct Listed {
    /// The Rust files that git knows and the untracked ones.
    pub(crate) rust: BTreeSet<PathBuf>,
    /// The symlinks, tracked, untracked or ignored, with the path each leads to (lower case where the disk ignores case). In a
    /// directory that git ignores whole, only one with a name in `.rs`.
    pub(crate) links: Vec<(PathBuf, PathBuf)>,
    /// The Rust files that git ignores.
    pub(crate) ignored: Vec<PathBuf>,
}

impl Listed {
    /// `tracked` is what [`tracked`] says, and each untracked file is in `changed`.
    pub(crate) fn new(top: &Path, tracked: Vec<(PathBuf, bool)>, changed: &[PathBuf], mut ignored: Vec<PathBuf>) -> Listed {
        let mut all: BTreeMap<PathBuf, bool> = changed.iter().map(|f| (f.clone(), f.is_symlink())).collect();
        all.extend(tracked);
        let links = all.iter().filter(|(_, link)| **link).map(|(file, _)| file);
        let links = symlinks(top, links.chain(ignored.iter().filter(|f| f.is_symlink())));
        ignored.retain(|f| f.extension().is_some_and(|e| e == "rs"));
        let rust = all.into_keys().filter(|f| f.extension().is_some_and(|e| e == "rs")).collect();
        Listed { rust, links, ignored }
    }
}

/// The Rust files and the symlinks that git tracks below `top`, each with whether it is one.
pub(crate) fn tracked(top: &Path) -> anyhow::Result<Vec<(PathBuf, bool)>> {
    let staged = git_bytes(top, &["ls-files", "-z", "--stage"])?;
    let mut files = Vec::new();
    // `<mode> <object> <stage>\t<path>`: 120000 is a symlink.
    for entry in staged.split(|b| *b == 0).filter(|e| !e.is_empty()) {
        let tab = entry.iter().position(|b| *b == b'\t').context("can't read what `git ls-files --stage` says")?;
        let (link, name) = (entry.starts_with(b"120000 "), &entry[tab + 1..]);
        if link || name.ends_with(b".rs") {
            files.push((top.join(path(name)), link));
        }
    }
    Ok(files)
}

/// The Rust files and the symlinks below `top` that git ignores, but for a symlink in a directory that is ignored whole.
pub(crate) fn ignored(top: &Path) -> anyhow::Result<Vec<PathBuf>> {
    // A directory that is ignored whole, such as `target/`, git names without its files: each is looked
    // into, but not where cargo builds or npm installs.
    let listed = paths(&git_bytes(top, &["ls-files", "-z", "--others", "--ignored", "--exclude-standard", "--directory"])?);
    let listed = listed.into_iter().map(|f| top.join(f));
    let is_named = |f: &PathBuf| f.extension().is_some_and(|e| e == "rs") || f.is_symlink();
    let (mut ignored, mut whole): (Vec<PathBuf>, Vec<PathBuf>) = listed.partition(is_named);
    while let Some(dir) = whole.pop() {
        let skip = dir.file_name().is_none_or(|n| n == "target" || n == "node_modules" || n.as_encoded_bytes().starts_with(b"."));
        if skip || !dir.is_dir() {
            continue;
        }
        let listed = paths(&git_bytes(&dir, &["ls-files", "-z", "--others", "--ignored", "--exclude-standard", "--", "*.rs"])?);
        ignored.extend(listed.into_iter().map(|f| dir.join(f)));
    }
    Ok(ignored)
}

/// Reads again, into `read` and `anywhere`, each file that holds a name a `use` in another file of its crate (`home`) gives
/// an include. They can give it another one, so until there is none that is new. `taken` says which files are in a crate from
/// another directory; `unlisted` are the ones that git doesn't find.
fn read_by_alias(
    unlisted: &[PathBuf],
    case: &[&str],
    home: impl Fn(&Path) -> PathBuf,
    taken: impl FnOnce() -> anyhow::Result<BTreeMap<PathBuf, BTreeSet<PathBuf>>>,
    names: impl Fn(&Path, &BTreeSet<String>) -> Option<Option<platforms::Names>>,
    read: &mut BTreeMap<PathBuf, Option<platforms::Names>>,
    anywhere: &mut BTreeSet<PathBuf>,
) -> anyhow::Result<()> {
    let mut aliases: BTreeMap<PathBuf, BTreeSet<String>> = BTreeMap::new();
    if read.values().flatten().all(|n| n.aliases().is_empty()) {
        return Ok(());
    }
    let taken = taken()?;
    let homes = |f: &Path| taken.get(f).into_iter().flatten().cloned().chain([home(f)]).collect::<BTreeSet<_>>();
    loop {
        let mut more = aliases.clone();
        for (f, n) in &*read {
            if let Some(n) = n.as_ref().filter(|n| !n.aliases().is_empty()) {
                for home in homes(f) {
                    more.entry(home).or_default().extend(n.aliases().iter().cloned());
                }
            }
        }
        if more == aliases {
            return Ok(());
        }
        for (dir, given) in more.iter().filter(|(dir, given)| aliases.get(*dir) != Some(*given)) {
            // Git may fold only ASCII, so any other letter is any text.
            let pattern = |a: &String| a.split(|c: char| !c.is_ascii()).map(escape).collect::<Vec<_>>().join(".*");
            let mut files = grep(dir, case, &given.iter().map(pattern).collect(), &["*.rs"])?;
            files.extend(unlisted.iter().filter(|f| f.starts_with(dir)).cloned());
            files.retain(|f| home(f) == *dir);
            files.extend(taken.iter().filter(|(_, by)| by.contains(dir)).map(|(f, _)| f.clone()));
            for f in &files {
                // One in two crates can call by the names of both.
                let all: BTreeSet<String> = homes(f).iter().filter_map(|home| more.get(home)).flatten().cloned().collect();
                read.extend(names(f, &all).map(|n| (f.clone(), n)));
            }
            anywhere.extend(files);
        }
        aliases = more;
    }
}

/// Whether the disk `top` is on finds a name in another case.
pub(crate) fn case_blind(top: &Path) -> bool {
    let git = top.join(".git");
    git.exists() && top.join(".GIT").exists()
}

/// Where each of `links` leads, for those that still are links.
fn symlinks<'a>(top: &Path, links: impl Iterator<Item = &'a PathBuf>) -> Vec<(PathBuf, PathBuf)> {
    let blind = case_blind(top);
    let mut found = Vec::new();
    for link in links {
        let (Ok(to), Some(parent)) = (fs::read_link(link), link.parent()) else { continue };
        let Ok(parent) = parent.canonicalize() else { continue };
        let at = normal(&parent.join(to));
        let at = if blind { PathBuf::from(at.to_string_lossy().to_lowercase()) } else { at };
        found.push((link.clone(), at));
    }
    found
}

/// `path` as text, with `/` between its parts.
pub(crate) fn slashed(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

/// `path` without its `.`s and `..`s, whatever is a symlink on its way.
pub(crate) fn normal(path: &Path) -> PathBuf {
    let mut at = PathBuf::new();
    for part in path.components() {
        match part {
            Component::ParentDir => drop(at.pop()),
            Component::CurDir => {}
            other => at.push(other),
        }
    }
    at
}

/// The module a Rust file is: its stem, or for a `mod.rs` its directory's name.
fn module(file: &Path) -> Option<&str> {
    let stem = file.file_stem()?.to_str()?;
    if stem == "mod" { file.parent()?.file_name()?.to_str() } else { Some(stem) }
}

/// The build script of the crate in `dir`, if it has one: `build.rs`, or what `package.build` in its manifest says, with
/// any part of the key in a header and any quoted.
fn build_script(dir: &Path) -> Option<PathBuf> {
    let manifest = fs::read_to_string(dir.join("Cargo.toml")).unwrap_or_default();
    let parts = |key: &str| key.split('.').map(|p| p.trim().trim_matches(['"', '\'']).to_owned()).collect::<Vec<_>>();
    let mut table = Vec::new();
    let mut named = None;
    for line in manifest.lines().map(str::trim) {
        if line.starts_with('[') {
            // A header's name has no `#`, so what follows one is a comment.
            let header = line.split('#').next().unwrap_or(line).trim_end();
            table = parts(header.trim_start_matches('[').trim_end_matches(']'));
        } else if let Some((_, value)) =
            line.split_once('=').filter(|(key, _)| [table.clone(), parts(key)].concat() == ["package", "build"])
        {
            // The string, or a bare `false` or `true`, before any comment.
            let value = value.trim();
            let value = match value.chars().next() {
                Some(quote @ ('"' | '\'')) => value[1..].split(quote).next().unwrap_or(""),
                _ => value.split('#').next().unwrap_or("").trim(),
            };
            named = Some(value.to_owned());
        }
    }
    let script = dir.join(named.as_deref().filter(|n| *n != "false" && *n != "true").unwrap_or("build.rs"));
    script.is_file().then_some(script)
}

/// A name as an extended regular expression that matches only it.
fn escape(name: &str) -> String {
    name.chars().flat_map(|c| if "\\.[]()*+?{}|^$".contains(c) { vec!['\\', c] } else { vec![c] }).collect()
}

/// The tracked and untracked files below `dir` that `pathspecs` match and that hold one of `patterns`, extended
/// regular expressions.
fn grep(dir: &Path, flags: &[&str], patterns: &BTreeSet<String>, pathspecs: &[&str]) -> anyhow::Result<BTreeSet<PathBuf>> {
    let mut args = vec!["grep", "-l", "-z", "-I", "--untracked", "-E"];
    args.extend(flags);
    for p in patterns {
        args.extend(["-e", p]);
    }
    args.push("--");
    args.extend(pathspecs);
    let out = Command::new("git").arg("-C").arg(dir).args(&args).stdin(Stdio::null()).output().context("start git")?;
    // 1 is "nothing matched".
    anyhow::ensure!(
        out.status.success() || (out.status.code() == Some(1) && out.stderr.is_empty()),
        "`git {}` said: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(paths(&out.stdout).into_iter().map(|f| dir.join(f)).collect())
}

/// A checkout as it was at the merge base, in the temporary directory and gone when this is dropped: what the change touched
/// is put back, and all else is a link to the checkout. So making it takes as long as the change is big.
struct Before {
    dir: PathBuf,
    /// In `dir`, and stands for `/`: what the manifests name outside the repository has to be where they say.
    disk: PathBuf,
    /// Held as long as this is used.
    _lock: File,
}

impl Before {
    fn new(top: &Path, merge_base: &str, root: &Path, changed: &[PathBuf]) -> anyhow::Result<Self> {
        #[expect(clippy::disallowed_methods, reason = "below the repository, cargo would take it for a part of it")]
        let temp = std::env::temp_dir().canonicalize().context("no temporary directory")?;
        for entry in fs::read_dir(&temp).into_iter().flatten().flatten() {
            // Nobody holds the lock of one that an interrupted run left.
            let ours = entry.file_name().to_string_lossy().starts_with("one-unit-before-");
            let lock = entry.path().join("lock");
            // Others can write here too, and opening a pipe waits for its other end.
            let is_file = || fs::symlink_metadata(&lock).is_ok_and(|lock| lock.is_file());
            if ours && is_file() && File::open(&lock).is_ok_and(|lock| lock.try_lock().is_ok()) {
                drop(fs::remove_dir_all(entry.path()));
            }
        }
        let id = format!("{:016x}", RandomState::new().build_hasher().finish());
        let [new, dir] = ["new", "before"].map(|kind| temp.join(format!("one-unit-{kind}-{id}")));
        fs::create_dir(&new).with_context(|| format!("create {}", new.display()))?;
        let lock = File::create(new.join("lock"))?;
        lock.lock()?;
        // Only now another run can take it for one that was left.
        fs::rename(&new, &dir)?;
        let before = Self { disk: dir.join("disk"), dir, _lock: lock };

        let root_lock = root.join("Cargo.lock");
        let mut put_back: BTreeSet<&Path> = changed.iter().map(PathBuf::as_path).chain([root_lock.as_path()]).collect();
        let is_text = |path: &&Path| path.to_str().is_some();
        if !put_back.iter().all(is_text) && !takes_any_name(&before.dir)? {
            // Then a checkout of the commit before can't have had these here either. A crate can still have been in one.
            let manifest = put_back.iter().find(|path| !is_text(path) && path.ends_with("Cargo.toml"));
            anyhow::ensure!(manifest.is_none(), "this disk can't hold a manifest whose path isn't UTF-8");
            put_back.retain(is_text);
        }
        let parts: BTreeSet<&Path> = put_back.iter().flat_map(|p| p.ancestors().skip(1)).collect();
        let in_git = put_back.union(&parts).copied().filter(|p| p.starts_with(top)).collect();
        let old = objects(top, merge_base, in_git, &before.dir.join("names"))?;
        let was = |path: &Path, kind: &str| old.get(path).filter(|(is, _)| is == kind).map(|(_, content)| content);
        // Everything is made new, so nothing is written through a link to the checkout. One can be in the way where `A` and `a`
        // are the same file.
        // Cargo doesn't load a directory that `crates/*` matches and that has no manifest, so one that is new is left out.
        let made: Vec<&Path> = parts.iter().copied().filter(|part| !part.starts_with(top) || was(part, "tree").is_some()).collect();
        for part in &made {
            fs::create_dir(before.at(part))?;
            // One that the change removed has no entries.
            for entry in fs::read_dir(part).into_iter().flatten() {
                let entry = entry?;
                let path = entry.path();
                // Git names a repository in this one, and not the files in it.
                if !parts.contains(&*path) && (entry.file_type()?.is_dir() || !put_back.contains(&*path)) {
                    symlink(&path, before.at(&path))?;
                }
            }
        }
        for path in &put_back {
            let Some(content) = was(path, "blob") else { continue };
            if path.parent().and_then(|dir| was(dir, "tree")).is_some_and(|tree| has_link(tree, path.file_name().unwrap_or_default())) {
                symlink(OsStr::from_bytes(content), before.at(path))?;
            } else {
                File::create_new(before.at(path))?.write_all(content)?;
            }
        }
        // It can have been a link to another directory of the checkout, and the lockfile would be written there.
        anyhow::ensure!(made.contains(&root), "{} was no directory", root.display());
        if was(&root_lock, "blob").is_none() {
            // Git doesn't know the lockfile: what the manifests say is compared with the same versions then.
            // Cargo has just read or written it.
            let text = fs::read(&root_lock).with_context(|| format!("cargo keeps the lockfile somewhere else than {}", root.display()))?;
            File::create_new(before.at(&root_lock))?.write_all(&text)?;
        }
        // Cargo writes the lockfile when it is out of date, and the workspace can have had its root in any directory above. So
        // none of them stays a link. Not in a directory that isn't made here: that can be the checkout's own.
        for part in made {
            let lock = before.at(part).join("Cargo.lock");
            if fs::symlink_metadata(&lock).is_ok_and(|lock| lock.is_symlink()) {
                let text = fs::read(&lock);
                fs::remove_file(&lock)?;
                // One that leads nowhere is as good as none.
                if let Ok(text) = text {
                    File::create_new(&lock)?.write_all(&text)?;
                }
            }
        }
        Ok(before)
    }

    fn at(&self, path: &Path) -> PathBuf {
        self.disk.join(path.strip_prefix("/").unwrap_or(path))
    }
}

impl Drop for Before {
    fn drop(&mut self) {
        // Doesn't follow the links.
        if let Err(e) = remove_all(&self.dir) {
            say(&format!("{e:#}"));
        }
    }
}

/// Whether git's object of a directory has a link of this name: it lists each entry as `<mode> <name>\0<id>`.
fn has_link(tree: &[u8], name: &OsStr) -> bool {
    let entry = [b"120000 ", name.as_bytes(), b"\0"].concat();
    tree.windows(entry.len()).any(|window| window == entry)
}

/// Whether the disk that `dir` is on takes a name that isn't UTF-8. macOS's doesn't. Leaves a file in `dir`.
fn takes_any_name(dir: &Path) -> anyhow::Result<bool> {
    match File::create_new(dir.join(OsStr::from_bytes(b"any\xff"))) {
        Ok(_) => Ok(true),
        Err(e) if e.raw_os_error() == Some(rustix::io::Errno::ILSEQ.raw_os_error()) => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// The name git has for each path at this commit, one a line, in the path's own bytes.
fn object_names(top: &Path, commit: &str, paths: &BTreeSet<&Path>) -> anyhow::Result<Vec<u8>> {
    let mut names = Vec::new();
    for path in paths {
        let path = path.strip_prefix(top).unwrap_or(path).as_os_str().as_bytes();
        anyhow::ensure!(!path.contains(&b'\n'), "a file's name has a line end in it");
        names.extend([commit.as_bytes(), b":", path, b"\n"].concat());
    }
    Ok(names)
}

/// What each path is at this commit, `blob` or `tree`, with the content. Those it doesn't have are left out. `names` is a
/// file to ask git with.
fn objects<'a>(top: &Path, commit: &str, paths: BTreeSet<&'a Path>, names: &Path) -> anyhow::Result<BTreeMap<&'a Path, (String, Vec<u8>)>> {
    fs::write(names, object_names(top, commit, &paths)?)?;
    let out =
        Command::new("git").arg("-C").arg(top).args(["cat-file", "--batch"]).stdin(File::open(names)?).output().context("start git")?;
    anyhow::ensure!(out.status.success(), "`git cat-file` said: {}", String::from_utf8_lossy(&out.stderr).trim());
    // `<id> <type> <size>` and the content, or only a line that says the name, or the id of a submodule, and why not.
    let mut rest = &out.stdout[..];
    let mut next = || {
        let (header, after) = rest.split_at_checked(rest.iter().position(|b| *b == b'\n')?)?;
        rest = &after[1..];
        let header = String::from_utf8_lossy(header);
        let [id, kind, size] = header.split(' ').collect::<Vec<_>>()[..] else { return Some(None) };
        let Some(size) = size.parse().ok().filter(|_| !id.contains(':')) else { return Some(None) };
        let (text, after) = rest.split_at_checked(size)?;
        rest = after.get(1..)?;
        Some(Some((kind.to_owned(), text.to_vec())))
    };
    let mut found = BTreeMap::new();
    for path in paths {
        found.extend(next().context("`git cat-file` printed something else")?.map(|object| (path, object)));
    }
    Ok(found)
}

/// The workspace as cargo resolves it for this platform, with default or all features.
pub(crate) struct Workspace {
    pub(crate) root: PathBuf,
    /// Every package, with what it uses.
    pub(crate) nodes: Vec<Node>,
    /// The list in the root manifest, from its directory.
    ignore: Vec<String>,
    /// The list of each package that has one, by index and from its directory.
    reads: Vec<(usize, Vec<String>)>,
    /// The root file of each target of each package by path.
    pub(crate) roots: Vec<Root>,
    /// The files whose paths cargo gives a package by path, each with its variable of [`GIVEN`].
    pub(crate) given: Vec<(usize, &'static str, PathBuf)>,
    /// The procedural macros.
    pub(crate) proc_macros: BTreeSet<usize>,
    pub(crate) host: String,
    /// The host and the others that the graph is for.
    pub(crate) targets: Vec<String>,
    pub(crate) all_features: bool,
}

/// A target's root file, as cargo resolves the manifest.
pub(crate) struct Root {
    /// Index of its package's node.
    pub(crate) node: usize,
    pub(crate) file: PathBuf,
    /// Whether it is the build script.
    pub(crate) script: bool,
}

impl Workspace {
    /// The features each package has when cargo builds these crates together, or the whole workspace. Not from `cargo
    /// metadata`: what it says includes features that only another platform's build has, or only a build script's.
    pub(crate) fn features(&self, crates: Option<&BTreeSet<Krate>>) -> anyhow::Result<Features> {
        self.tree(None, crates, Some("--offline"))
    }

    /// The features each package of the whole workspace had at the merge base.
    pub(crate) fn features_before(&self, top: &Path, merge_base: &str, changed: &[PathBuf]) -> anyhow::Result<Features> {
        let before = Before::new(top, merge_base, &self.root, changed)?;
        let manifest = before.at(&self.root).join("Cargo.toml");
        if !fs::read_to_string(&manifest).unwrap_or_default().lines().any(|line| line.starts_with("[workspace")) {
            // Its `package.workspace` can lead to the checkout, where cargo would write the lockfile.
            let args = ["locate-project", "--workspace", "--message-format", "plain", "--manifest-path"];
            let out = cargo().args(args).arg(&manifest).stdin(Stdio::null()).output().context("start cargo")?;
            let root = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim_end());
            let dir = root.parent().and_then(|dir| dir.canonicalize().ok());
            anyhow::ensure!(dir.is_some_and(|dir| dir.starts_with(&before.dir)), "the workspace had its root somewhere else");
        }
        self.tree(Some(&before), None, Some("--offline")).or_else(|_| {
            // The change replaced a version that this machine never had, as it does after a bump on a clean one.
            say("can't read the features before the change offline, trying again with the network");
            self.tree(Some(&before), None, None)
        })
    }

    /// Runs where we were started, for the toolchain and the configuration of the checkout.
    fn tree(&self, before: Option<&Before>, crates: Option<&BTreeSet<Krate>>, offline: Option<&str>) -> anyhow::Result<Features> {
        let root = before.map_or_else(|| self.root.clone(), |before| before.at(&self.root));
        let prefix = &before.map_or_default(|before| before.disk.to_string_lossy());
        let mut tree = cargo();
        if before.is_some() {
            // The configuration can name a lockfile of the checkout, and this goes before it.
            tree.env("CARGO_RESOLVER_LOCKFILE_PATH", root.join("Cargo.lock"));
        }
        tree.arg("tree").args(offline);
        tree.args(["--color", "never", "--charset", "utf8", "--format", deps::TREE, "--target", &self.host]);
        tree.arg("--manifest-path").arg(root.join("Cargo.toml")).args(self.all_features.then_some("--all-features"));
        match crates {
            Some(crates) => tree.args(crates.iter().flat_map(|k| ["-p", &k.id])),
            None => tree.arg("--workspace"),
        };
        let out = tree.stdin(Stdio::null()).output().context("start cargo")?;
        if !out.status.success() {
            // In one line, without what came before the error, the advice after it and the directory of the copy.
            let said = String::from_utf8_lossy(&out.stderr).replace(&**prefix, "");
            let error = said.lines().map(str::trim).skip_while(|l| !l.starts_with("error")).take_while(|l| !l.starts_with("note:"));
            anyhow::bail!("{}", error.filter(|l| !l.is_empty() && *l != "Caused by:").collect::<Vec<_>>().join(": "));
        }
        let features = deps::features(&String::from_utf8(out.stdout).context("`cargo tree` printed something else")?, prefix);
        anyhow::ensure!(!features.is_empty(), "`cargo tree` printed something else");
        Ok(features)
    }
}

/// `top` is the git top level: the lists in a manifest outside it are for another repository. The graph is this platform's, and
/// of `others` too.
pub(crate) fn workspace(top: &Path, all_features: bool, others: &[String]) -> anyhow::Result<Workspace> {
    let rustc = Command::new(std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into())).arg("-vV").stdin(Stdio::null()).output();
    let rustc = rustc.context("start rustc")?;
    let version = String::from_utf8_lossy(&rustc.stdout);
    let host = version.lines().find_map(|l| l.strip_prefix("host: ")).context("can't tell, rustc didn't name its host")?;

    // Resolving can write `Cargo.lock`, so this runs before the changed files are listed.
    let out = cargo()
        .args(["metadata", "--format-version", "1", "--filter-platform", host])
        .args(others.iter().flat_map(|other| ["--filter-platform", other]))
        .args(all_features.then_some("--all-features"))
        .stdin(Stdio::null())
        .stderr(Stdio::inherit())
        .output()
        .context("start cargo")?;
    anyhow::ensure!(out.status.success(), "can't tell, the workspace doesn't load");
    let meta: serde_json::Value = serde_json::from_slice(&out.stdout).context("can't tell, cargo metadata printed something else")?;
    let lacks = || "can't tell, cargo metadata lacks a field";
    let text = |v: &serde_json::Value, key: &str| v[key].as_str().map(str::to_owned).with_context(lacks);

    let root = PathBuf::from(text(&meta, "workspace_root")?);
    let root = root.canonicalize().with_context(|| format!("can't tell, no such directory: {}", root.display()))?;
    let ours = |dir: &Path, metadata, key, known: &[&str]| match dir.strip_prefix(top) {
        Ok(dir) => list(metadata, key, known, &dir.join("Cargo.toml")),
        Err(_) => Ok(Vec::new()),
    };
    let ignore = ours(&root, &meta["metadata"], "ignore", &["ignore", "prepush", "clippy"])?;
    let mut reads = Vec::new();
    let members: Vec<&str> = meta["workspace_members"].as_array().with_context(lacks)?.iter().filter_map(|m| m.as_str()).collect();
    let mut nodes = Vec::new();
    let mut roots = Vec::new();
    let (mut given, mut proc_macros) = (Vec::new(), BTreeSet::new());
    let mut index = HashMap::new();
    for package in meta["packages"].as_array().with_context(lacks)? {
        let id = text(package, "id")?;
        // Only a package by path has files of ours.
        let dir = if package["source"].is_null() {
            let manifest = PathBuf::from(text(package, "manifest_path")?);
            let dir = manifest.parent().with_context(lacks)?;
            Some(dir.canonicalize().with_context(|| format!("can't tell, no such directory: {}", dir.display()))?)
        } else {
            None
        };
        index.insert(id.clone(), nodes.len());
        let member = members.contains(&id.as_str());
        let mut lists = Vec::new();
        if package["targets"].as_array().into_iter().flatten().any(|target| target["kind"][0] == "proc-macro") {
            proc_macros.insert(nodes.len());
        }
        if let Some(dir) = &dir {
            let files = GIVEN.into_iter().zip(["readme", "license_file"]);
            given.extend(files.filter_map(|(variable, key)| Some((nodes.len(), variable, normal(&dir.join(package[key].as_str()?))))));
            let paths = ours(dir, &package["metadata"], "reads", &["reads"])?;
            if !paths.is_empty() {
                reads.push((nodes.len(), paths));
            }
            for dep in package["dependencies"].as_array().with_context(lacks)? {
                let name = text(dep, "name")?;
                lists.push((dep["rename"].as_str().unwrap_or(&name).to_owned(), name));
            }
            for target in package["targets"].as_array().with_context(lacks)? {
                let file = normal(Path::new(&text(target, "src_path")?));
                // One that is gone has no real path of its own, and its directory can have one.
                let real = file.parent().zip(file.file_name()).and_then(|(dir, name)| Some(dir.canonicalize().ok()?.join(name)));
                roots.push(Root { node: nodes.len(), file: real.unwrap_or(file), script: target["kind"][0] == "custom-build" });
            }
        }
        nodes.push(Node {
            krate: Krate { name: text(package, "name")?, id },
            version: text(package, "version")?,
            source: package["source"].as_str().map(str::to_owned),
            dir,
            member,
            deps: Vec::new(),
            lists,
        });
    }
    for node in meta["resolve"]["nodes"].as_array().with_context(|| "can't tell, cargo metadata has no resolved graph")? {
        let Some(&from) = node["id"].as_str().and_then(|id| index.get(id)) else { continue };
        for dep in node["deps"].as_array().into_iter().flatten() {
            let Some(&to) = dep["pkg"].as_str().and_then(|id| index.get(id)) else { continue };
            let kinds = dep["dep_kinds"].as_array().map_or(&[][..], Vec::as_slice);
            let dev = !kinds.is_empty() && kinds.iter().all(|k| k["kind"].as_str() == Some("dev"));
            nodes[from].deps.push(Dep { to, dev });
        }
    }
    let targets = [host].into_iter().chain(others.iter().map(String::as_str)).map(str::to_owned).collect();
    Ok(Workspace { root, nodes, ignore, reads, roots, given, proc_macros, host: host.to_owned(), targets, all_features })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_is_asked_for_a_path_in_its_own_bytes() {
        let odd = OsStr::from_bytes(b"/top/odd\xff.txt");
        let paths = [Path::new("/top"), Path::new("/top/a b"), Path::new(odd)].into();
        assert_eq!(object_names(Path::new("/top"), "c0", &paths).unwrap(), b"c0:\nc0:a b\nc0:odd\xff.txt\n");
        assert!(object_names(Path::new("/top"), "c0", &[Path::new("/top/a\nb")].into()).is_err());
    }

    #[test]
    fn a_directory_has_a_link_by_its_own_bytes() {
        let tree = b"100644 a\xff\0iiiiiiiiiiiiiiiiiiii120000 b\xff\0iiiiiiiiiiiiiiiiiiii";
        assert!(has_link(tree, OsStr::from_bytes(b"b\xff")));
        for name in [&b"a\xff"[..], b"b\xfe", b"b", "b\u{fffd}".as_bytes()] {
            assert!(!has_link(tree, OsStr::from_bytes(name)), "{name:?}");
        }
    }
}
