//! What a crate's lint reads: the bytes a key is made of, and, after a lint, rustc's own list of what it read
//! (its dep-info), which says whether the key held all of it. What neither can show has no stamp.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use anyhow::Context as _;

use super::Set;
use crate::interface::File;
use crate::sha256;

/// The files that configure cargo and rustc, in every directory from the workspace's up.
const CARGO_FILES: &[&str] = &[".cargo/config", ".cargo/config.toml", "Cargo.toml", "rust-toolchain", "rust-toolchain.toml"];

/// The files clippy takes its configuration from: the first one from the crate's directory up.
const CLIPPY_FILES: &[&str] = &[".clippy.toml", "clippy.toml"];

/// Lints that run `cargo metadata`, so they read the manifest of every package of the workspace: the `cargo` group.
const CARGO_LINTS: &[&str] = &[
    "cargo_common_metadata",
    "clippy::cargo",
    "multiple_crate_versions",
    "negative_feature_names",
    "redundant_feature_names",
    "wildcard_dependencies",
];

/// Collects what a key is made of. [`Digest::update`] is for what has a fixed length, and [`feed`] for the rest.
#[derive(Default)]
pub(super) struct Digest(Vec<u8>);

impl Digest {
    pub(super) fn update(&mut self, bytes: &[u8]) {
        self.0.extend_from_slice(bytes);
    }
}

pub(super) fn digest() -> Digest {
    Digest::default()
}

pub(super) fn finish(ctx: Digest) -> [u8; 32] {
    sha256::digest(&ctx.0)
}

pub(super) fn feed(ctx: &mut Digest, bytes: impl AsRef<[u8]>) {
    let bytes = bytes.as_ref();
    ctx.update(&u64::try_from(bytes.len()).unwrap_or(u64::MAX).to_le_bytes());
    ctx.update(bytes);
}

/// Words that mean something else on another platform in any Rust source: what a `cfg` predicate names (with everything that
/// starts with `target_`), the C types of `core::ffi` (with everything that starts with `c_`), and code for one
/// architecture, linker or ABI.
const PLATFORM_WORDS: &[&str] = &["unix", "windows", "arch", "asm", "extern", "global_asm", "link_section", "naked_asm", "thread_local"];

/// The modules of the standard library with types whose size, or items whose presence, goes by the platform. They count only in a
/// package that has the word `std` too: nothing of them is in the prelude.
const STD_WORDS: &[&str] = &["env", "ffi", "fs", "io", "net", "os", "path", "process", "sync", "thread", "time"];

/// Whether rustflags with this text may have `--cfg test` or an unstable flag. Wide on purpose.
fn opens(flags: &str) -> bool {
    flags.contains("cfg") && flags.contains("test") || flags.contains("-Z") || flags.contains('@')
}

/// Whether a manifest has a table for some targets only (`[target.'cfg(..)'.dependencies]`), however it is written.
fn names_target(manifest: &str) -> bool {
    manifest.lines().any(|line| {
        let line: String = line.chars().filter(|c| !c.is_whitespace() && !matches!(c, '"' | '\'')).collect();
        ["[target.", "[target]", "target.", "target={"].iter().any(|start| line.starts_with(start))
    })
}

/// Whether `text`, a manifest or a source file, turns on a lint of [`CARGO_LINTS`]. In a manifest the group is the
/// key `cargo`; a dependency on the crate of that name is taken for it too.
fn cargo_lints(text: &str, manifest: bool) -> bool {
    let group = |rest: &str| {
        let rest = rest.trim_start_matches(['"', '\'', ' ', '\t']);
        rest.starts_with('=') || rest.starts_with(".level") || rest.starts_with(".priority")
    };
    CARGO_LINTS.iter().any(|lint| text.contains(lint))
        || manifest && (text.contains("clippy.cargo") || text.split("cargo").skip(1).any(group))
}

/// What reading a path package's directory says.
#[derive(Default)]
pub(super) struct Source {
    pub digest: [u8; 32],
    /// Every file the digest holds the bytes of, where it really is.
    files: BTreeSet<PathBuf>,
    /// Every word of every text file but Markdown and `Cargo.toml`, in comments and strings too: a file of any name can be included.
    words: HashSet<String>,
    pub cargo_lints: bool,
    /// Whether the manifest has a table for some targets only.
    target_tables: bool,
    rust: Rust,
}

/// What the package's Rust files show to a crate that uses it.
#[derive(Default)]
struct Rust {
    /// As [`Source::digest`], but of a Rust file only what a dependent's check can see.
    interface: [u8; 32],
    /// Whether a dependent may see more than that, for a file of the package, and for one in [`ASIDE`].
    open: bool,
    open_aside: bool,
    /// Whether a module's file is named with `#[path]`.
    places_modules: bool,
}

/// Directories of a package that a library in `src` has no module in, unless a `#[path]` leads there.
const ASIDE: &[&str] = &["benches", "examples", "tests"];

impl Source {
    /// What a crate that uses the package's library, which starts at the file `src`, can see of it when it is checked. `None` when that
    /// can't be told from the package's whole source.
    pub(super) fn seen(&self, dir: &Path, src: &Path) -> Option<&[u8; 32]> {
        let apart = !self.rust.places_modules && src.starts_with(dir.join("src"));
        let closed = !self.rust.open && (apart || !self.rust.open_aside) && src.extension().is_some_and(|e| e == "rs");
        closed.then_some(&self.rust.interface)
    }

    /// Whether the package's own source can mean something else on another platform. Wide on purpose, as
    /// [`Source::sensitive`] is.
    pub(super) fn platform(&self) -> bool {
        let has = |words: &[&str]| words.iter().any(|w| self.words.contains(*w));
        self.target_tables
            || has(PLATFORM_WORDS)
            || self.words.iter().any(|w| w.starts_with("target_") || w.starts_with("c_"))
            || self.words.contains("std") && has(STD_WORDS)
    }

    /// Whether the package's own source can mean something else under `set`'s cfgs or environment. Wide on purpose: a
    /// word in a comment is enough.
    pub(super) fn sensitive(&self, set: &Set) -> bool {
        set.cfg.iter().any(|c| self.words.contains(c.split('=').next().unwrap_or(c).trim()))
            || set.env.keys().any(|k| self.words.contains(k))
    }

    fn text(&mut self, path: &Path, bytes: &[u8]) {
        if path.extension().is_some_and(|e| e == "md") {
            return;
        }
        // Rust source is UTF-8.
        let Ok(text) = std::str::from_utf8(bytes) else { return };
        let manifest = path.file_name().is_some_and(|n| n == "Cargo.toml");
        self.cargo_lints |= cargo_lints(text, manifest);
        if manifest {
            // Not Rust, and the root one names the sets' own cfgs and variables.
            self.target_tables |= names_target(text);
            return;
        }
        for word in text.split(|c: char| !c.is_ascii_alphanumeric() && c != '_').filter(|w| !w.is_empty()) {
            if !self.words.contains(word) {
                self.words.insert(word.to_owned());
            }
        }
    }
}

impl Rust {
    /// The interface of a Rust file, for `interface`; `None` when its bytes are to be in it.
    fn read(&mut self, path: &Path, bytes: &[u8]) -> Option<Vec<u8>> {
        let file = std::str::from_utf8(bytes).ok().and_then(File::read);
        let open = file.as_ref().is_none_or(|f| f.whole_crate_matters() || f.takes_foreign_names());
        self.places_modules |= file.as_ref().is_some_and(File::places_modules);
        let aside = path.components().next().is_some_and(|first| ASIDE.iter().any(|dir| first.as_os_str() == *dir));
        *(if aside { &mut self.open_aside } else { &mut self.open }) |= open;
        Some(file?.interface().bytes())
    }
}

/// Reads path packages' directories once each.
pub(super) struct Sources {
    /// Directories that are no source of the package above them: the other path packages' and cargo's target
    /// directories. If a crate does read one, its dep-info says so.
    skipped: BTreeSet<PathBuf>,
    /// What `skipped` is made from, which can exist only after cargo ran.
    skip: Vec<PathBuf>,
    read: HashMap<PathBuf, Rc<Source>>,
}

impl Sources {
    pub(super) fn new(packages: impl Iterator<Item = PathBuf>, targets: impl Iterator<Item = PathBuf>) -> Sources {
        // One that doesn't exist yet can't be walked into either.
        let skip: Vec<PathBuf> = packages.chain(targets).collect();
        Sources { skipped: skip.iter().filter_map(|d| d.canonicalize().ok()).collect(), skip, read: HashMap::new() }
    }

    /// Drops what was read, so the next [`Sources::get`] reads the files again, and looks for the directories to skip
    /// again: a target directory is there once cargo has run.
    pub(super) fn forget(&mut self) {
        self.read.clear();
        self.skipped = self.skip.iter().filter_map(|d| d.canonicalize().ok()).collect();
    }

    pub(super) fn get(&mut self, dir: &Path) -> anyhow::Result<Rc<Source>> {
        if let Some(read) = self.read.get(dir) {
            return Ok(read.clone());
        }
        let mut ctx = [digest(), digest()];
        let mut source = Source::default();
        let root = dir.canonicalize().with_context(|| format!("reading {}", dir.display()))?;
        self.walk(&root, &root, &mut ctx, &mut source).with_context(|| format!("reading {}", dir.display()))?;
        let [whole, interface] = ctx;
        (source.digest, source.rust.interface) = (finish(whole), finish(interface));
        let source = Rc::new(source);
        self.read.insert(dir.to_path_buf(), source.clone());
        Ok(source)
    }

    /// `ctx` is for [`Source::digest`] and [`Rust::interface`].
    fn walk(&self, root: &Path, dir: &Path, ctx: &mut [Digest; 2], source: &mut Source) -> anyhow::Result<()> {
        let mut entries: Vec<_> = std::fs::read_dir(dir)?.collect::<Result<_, _>>()?;
        entries.sort_by_key(std::fs::DirEntry::file_name);
        for entry in entries {
            let path = entry.path();
            let kind = entry.file_type()?;
            if kind.is_dir() {
                if entry.file_name() != ".git" && !self.skipped.contains(&path) {
                    self.walk(root, &path, ctx, source)?;
                }
                continue;
            }
            let name = path.strip_prefix(root).unwrap_or(&path);
            for ctx in ctx.iter_mut() {
                feed(ctx, name.as_os_str().as_encoded_bytes());
            }
            let mut file = path.clone();
            if kind.is_symlink() {
                let to = std::fs::read_link(&path)?;
                for ctx in ctx.iter_mut() {
                    feed(ctx, to.as_os_str().as_encoded_bytes());
                }
                // A link to a file is read as the file. Below a link to a directory nothing is in the key.
                match path.canonicalize() {
                    Ok(to) => file = to,
                    Err(_) => continue,
                }
            }
            if !file.is_file() {
                // Modules below a link to a directory can be in one of `ASIDE`.
                source.rust.open |= file.is_dir();
                continue;
            }
            let bytes = std::fs::read(&file)?;
            let whole = sha256::digest(&bytes);
            let interface = path.extension().is_some_and(|e| e == "rs").then(|| source.rust.read(name, &bytes)).flatten();
            ctx[0].update(&whole);
            ctx[1].update(if interface.is_some() { b"\x01" } else { b"\x02" });
            ctx[1].update(&interface.map_or(whole, |bytes| sha256::digest(&bytes)));
            source.text(&path, &bytes);
            source.files.insert(file);
        }
        Ok(())
    }
}

/// `set`'s target directory: what cargo takes from the environment, or its default.
pub(super) fn target_dir(workspace: &Path, set: &Set) -> PathBuf {
    let named = ["CARGO_TARGET_DIR", "CARGO_BUILD_TARGET_DIR"]
        .iter()
        .find_map(|name| set.env.get(*name).map(PathBuf::from).or_else(|| std::env::var_os(name).map(PathBuf::from)));
    workspace.join(named.filter(|d| !d.as_os_str().is_empty()).unwrap_or_else(|| PathBuf::from("target")))
}

/// Whether the variable `name` configures cargo, rustc or clippy and can change a lint: every one named for them but
/// those that only say where things go, how much runs at once, or what cargo tells a program it runs.
fn configures(name: &str) -> bool {
    const OTHERWISE: &[&str] = &[
        "CARGO_BUILD_BUILD_DIR",
        "CARGO_BUILD_JOBS",
        "CARGO_BUILD_TARGET_DIR",
        "CARGO_HOME",
        "CARGO_INCREMENTAL",
        "CARGO_MAKEFLAGS",
        "CARGO_PRIMARY_PACKAGE",
        "CARGO_TARGET_DIR",
        "CARGO_TARGET_TMPDIR",
        "RUSTUP_HOME",
        "RUST_BACKTRACE",
        "RUST_LOG",
        "RUST_MIN_STACK",
        "RUST_RECURSION_COUNT",
    ];
    const OTHERWISE_ALL: &[&str] = &["CARGO_HTTP_", "CARGO_NET_", "CARGO_REGISTRIES_", "CARGO_REGISTRY_", "CARGO_TERM_", "RUST_TEST_"];
    ["CARGO_", "CLIPPY_", "RUST"].iter().any(|p| name.starts_with(p))
        && !OTHERWISE.contains(&name)
        && !OTHERWISE_ALL.iter().any(|p| name.starts_with(p))
        && !of_the_package(name)
}

/// A variable cargo sets for rustc from the package's manifest, which is in the key.
fn of_the_package(name: &str) -> bool {
    name == "CARGO_CRATE_NAME" || ["CARGO_BIN_", "CARGO_MANIFEST_", "CARGO_PKG_"].iter().any(|p| name.starts_with(p))
}

/// The variables that configure cargo, rustc or clippy for `set`: the machine's, then the set's own.
pub(super) fn configuring(set: &Set) -> BTreeMap<String, String> {
    std::env::vars_os()
        .map(|(k, v)| (k.to_string_lossy().into_owned(), v.to_string_lossy().into_owned()))
        .chain(set.env.iter().map(|(k, v)| (k.clone(), v.clone())))
        .filter(|(k, _)| configures(k))
        .collect()
}

/// What every key of a set holds: the toolchain and the configuration.
#[derive(Default)]
pub(super) struct Base {
    pub digest: [u8; 32],
    /// The directory cargo runs in.
    workspace: PathBuf,
    /// Each package's own clippy configuration: every file that is, or could be, from its directory up.
    clippy: BTreeMap<PathBuf, [u8; 32]>,
    /// The configuration files read.
    files: BTreeSet<PathBuf>,
    /// `Cargo.lock`'s sources, with a git dependency's commit or a download's checksum, by name and version.
    locked: BTreeMap<(String, String), Vec<String>>,
    /// Where cargo keeps what it downloaded.
    downloads: Vec<PathBuf>,
    /// Flags that a set's `--cfg`s can replace, or that go by the target: no crate is the same in two sets that differ in those.
    pub sensitive: bool,
    /// Flags that can build a dependency with its `#[cfg(test)]` modules, or turn on what gives a function's body a meaning
    /// for others.
    pub opens: bool,
    /// Why no crate can have a stamp.
    pub unprovable: Option<&'static str>,
    /// What it was made from, to make it again.
    toolchain: String,
    packages: BTreeSet<PathBuf>,
}

impl Base {
    /// The same base from the files as they are now.
    pub(super) fn again(&self, set: &Set) -> anyhow::Result<Base> {
        Base::new(&self.workspace, set, &self.toolchain, &self.packages)
    }

    /// `packages` is the directories of the packages the set's graph lints.
    pub(super) fn new(workspace: &Path, set: &Set, toolchain: &str, packages: &BTreeSet<PathBuf>) -> anyhow::Result<Base> {
        let mut base = Base {
            workspace: workspace.canonicalize().context("reading the workspace's directory")?,
            toolchain: toolchain.to_owned(),
            packages: packages.clone(),
            ..Base::default()
        };
        let mut ctx = digest();
        feed(&mut ctx, toolchain);
        let env = configuring(set);
        for (name, value) in &env {
            feed(&mut ctx, name);
            feed(&mut ctx, value);
            base.sensitive |= name.ends_with("RUSTFLAGS");
            base.opens |= name.ends_with("RUSTFLAGS") && opens(value);
            base.unprovable = base.unprovable.or_else(|| cargo_lints(value, false).then_some(READS_METADATA));
        }
        let home = set
            .env
            .get("CARGO_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("CARGO_HOME").filter(|h| !h.is_empty()).map(PathBuf::from))
            .or_else(|| std::env::home_dir().map(|h| h.join(".cargo")));
        let mut configuration = Vec::new();
        for dir in base.workspace.clone().ancestors() {
            for name in CARGO_FILES {
                configuration.push((*name, base.file(&mut ctx, &dir.join(name))?));
            }
        }
        if let Some(home) = home {
            let home = base.workspace.join(home);
            for name in ["config", "config.toml"] {
                configuration.push((".cargo/config", base.file(&mut ctx, &home.join(name))?));
            }
            base.downloads = [Some(home.clone()), home.canonicalize().ok()]
                .into_iter()
                .flatten()
                .flat_map(|h| [h.join("registry/src"), h.join("git/checkouts")])
                .collect();
        }
        for (name, text) in &configuration {
            let cargo_config = name.starts_with(".cargo");
            base.sensitive |= cargo_config && text.contains("rustflags");
            base.opens |= text.contains("rustflags") && opens(text);
            if cargo_lints(text, *name == "Cargo.toml") {
                base.unprovable = Some(READS_METADATA);
            } else if cargo_config && text.lines().any(|l| l.trim_start().trim_start_matches(['"', '\'']).starts_with("include")) {
                base.sensitive = true;
                base.unprovable = Some("a cargo configuration file includes another");
            }
        }
        if let Some(dir) = env.get("CLIPPY_CONF_DIR") {
            // Relative to the directory rustc runs in.
            let dir = base.workspace.join(dir);
            base.clippy_files(&mut ctx, &dir)?;
        }
        base.digest = finish(ctx);
        for package in packages {
            let mut ctx = digest();
            base.clippy_files(&mut ctx, package)?;
            base.clippy.insert(package.clone(), finish(ctx));
        }
        if let Ok(lock) = std::fs::read_to_string(base.workspace.join("Cargo.lock")) {
            base.locked = locked(&lock);
        }
        Ok(base)
    }

    fn clippy_files(&mut self, ctx: &mut Digest, dir: &Path) -> anyhow::Result<()> {
        for dir in dir.ancestors() {
            for name in CLIPPY_FILES {
                self.file(ctx, &dir.join(name))?;
            }
        }
        Ok(())
    }

    /// Feeds one configuration file's name and bytes, or that it isn't there, and says what it holds.
    fn file(&mut self, ctx: &mut Digest, path: &Path) -> anyhow::Result<String> {
        match std::fs::read(path) {
            Ok(bytes) => {
                ctx.update(b"\x01");
                feed(ctx, &bytes);
                self.files.insert(path.canonicalize().with_context(|| format!("reading {}", path.display()))?);
                Ok(String::from_utf8_lossy(&bytes).into_owned())
            }
            // Cargo and clippy run as the same user: what can't be read here is nothing to them either.
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory | ErrorKind::PermissionDenied) => {
                ctx.update(b"\x02");
                Ok(String::new())
            }
            Err(e) => Err(anyhow::Error::new(e).context(format!("reading {}", path.display()))),
        }
    }

    /// All of the set's configuration, every package's clippy files included.
    pub(super) fn configuration(&self) -> [u8; 32] {
        let mut ctx = digest();
        ctx.update(&self.digest);
        for clippy in self.clippy.values() {
            ctx.update(clippy);
        }
        finish(ctx)
    }

    /// The clippy configuration of the package in `dir`.
    pub(super) fn clippy(&self, dir: &Path) -> anyhow::Result<&[u8; 32]> {
        self.clippy.get(dir).with_context(|| format!("{} isn't a package of the workspace's graph", dir.display()))
    }

    /// The exact source of a package that isn't in the repository, or `None` when the lockfile doesn't say or its
    /// files aren't what cargo downloaded (vendored, or replaced by a directory, whose files can be edited).
    pub(super) fn locked(&self, name: &str, version: &str, src: &Path) -> Option<&[String]> {
        let sources = self.locked.get(&(name.to_owned(), version.to_owned()))?;
        self.downloads.iter().any(|d| src.starts_with(d)).then_some(sources.as_slice())
    }

    /// What a unit of the package in `dir` read, by its dep-info.
    pub(super) fn read(&self, dir: &Path, source: &Source, set: &Set, dep_info: &str) -> UnitRead {
        // Cargo runs rustc in the workspace's directory, or in the package's when that is elsewhere.
        let Ok(package) = dir.canonicalize() else {
            return UnitRead { outside: Some(format!("`{}`", dir.display())), ..UnitRead::default() };
        };
        let cwd = if package.starts_with(&self.workspace) { &self.workspace } else { &package };
        let (names, variables) = dep_info_inputs(dep_info);
        if names.is_empty() {
            return UnitRead { outside: Some("no list of what it read".to_owned()), ..UnitRead::default() };
        }
        let mut read = UnitRead::default();
        for name in names {
            let path = cwd.join(&name);
            let target = path.canonicalize().ok();
            if read.outside.is_none() && !target.as_ref().is_some_and(|f| source.files.contains(f) || self.files.contains(f)) {
                read.outside = Some(format!("`{name}`"));
            }
            // By the name it has, which can be a symlink's, and by where it is.
            let link = path.parent().and_then(|d| d.canonicalize().ok()).zip(path.file_name()).map(|(dir, name)| dir.join(name));
            read.files.extend(link.into_iter().chain(target));
        }
        read.outside = read.outside.or_else(|| {
            let known = |v: &String| of_the_package(v) || configures(v) || set.env.contains_key(v) && source.words.contains(v);
            variables.into_iter().find(|v| !known(v)).map(|v| format!("the variable `{v}`"))
        });
        read
    }
}

/// What rustc read for a unit.
#[derive(Clone, Default)]
pub(super) struct UnitRead {
    /// The first of it that no key holds.
    pub outside: Option<String>,
    /// The files, with their directories' real paths.
    pub files: BTreeSet<PathBuf>,
}

pub(super) const READS_METADATA: &str = "a lint of clippy's `cargo` group reads every manifest";

/// `Cargo.lock`'s packages that have a source pinned by a commit or a checksum.
fn locked(lock: &str) -> BTreeMap<(String, String), Vec<String>> {
    let mut out: BTreeMap<(String, String), Vec<String>> = BTreeMap::new();
    for package in lock.split("[[package]]").skip(1) {
        let value = |key: &str| {
            package
                .lines()
                .find_map(|l| l.strip_prefix(key)?.strip_prefix(" = \"")?.strip_suffix('"').map(str::to_owned))
                .unwrap_or_default()
        };
        let (source, checksum) = (value("source"), value("checksum"));
        if !checksum.is_empty() || source.starts_with("git+") && has_commit(&source) {
            out.entry((value("name"), value("version"))).or_default().push(format!("{source} {checksum}"));
        }
    }
    out
}

/// Whether a git source ends in a commit's full SHA. A `#` alone doesn't say so: version 3 of the lockfile writes the
/// one in a branch's name as it is.
fn has_commit(source: &str) -> bool {
    source.rsplit_once('#').is_some_and(|(_, sha)| matches!(sha.len(), 40 | 64) && sha.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// The files and the environment variables in rustc's dep-info: it has a line `<file>:` for each file, with the
/// spaces escaped, and `# env-dep:<name>=<value>` (no `=` when unset) for each variable.
fn dep_info_inputs(text: &str) -> (Vec<String>, Vec<String>) {
    let (mut files, mut variables) = (Vec::new(), Vec::new());
    for line in text.lines() {
        if let Some(variable) = line.strip_prefix("# env-dep:") {
            variables.push(variable.split('=').next().unwrap_or(variable).to_owned());
        } else if let Some(file) = line.strip_suffix(':').filter(|l| !l.starts_with('#')) {
            files.push(file.replace("\\ ", " "));
        }
    }
    (files, variables)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lockfile_pins_a_git_source_by_commit_and_a_download_by_checksum() {
        let sha = "0123456789abcdef0123456789abcdef01234567";
        let lock = "version = 4\n\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\ndependencies = [\n \"g\",\n]\n\n[[package]]\nname = \"g\"\nversion = \"1.0.0\"\nsource = \"git+https://example.com/g#abc\"\n\n[[package]]\nname = \"r\"\nversion = \"2.0.0\"\nsource = \"registry+https://example.com/index\"\nchecksum = \"12\"\n\n[[package]]\nname = \"loose\"\nversion = \"2.0.0\"\nsource = \"registry+https://example.com/index\"\n\n[[package]]\nname = \"b\"\nversion = \"1.0.0\"\nsource = \"git+https://example.com/b?branch=we#ird\"\n"
            .replace("#abc", &format!("#{sha}"));
        let base = Base { locked: locked(&lock), downloads: vec![PathBuf::from("/home/registry/src")], ..Base::default() };
        let downloaded = Path::new("/home/registry/src/index/r/src/lib.rs");
        assert_eq!(base.locked("g", "1.0.0", downloaded), Some(&[format!("git+https://example.com/g#{sha} ")][..]));
        assert_eq!(base.locked("r", "2.0.0", downloaded), Some(&["registry+https://example.com/index 12".to_owned()][..]));
        assert_eq!(base.locked("r", "2.0.1", downloaded), None);
        assert_eq!(base.locked("loose", "2.0.0", downloaded), None, "nothing says what its files are");
        assert_eq!(base.locked("b", "1.0.0", downloaded), None, "the `#` is the branch's, and there is no commit");
        assert_eq!(base.locked("app", "0.1.0", downloaded), None);
        assert_eq!(base.locked("r", "2.0.0", Path::new("/repo/vendor/r/src/lib.rs")), None, "vendored files can be edited");
    }

    #[test]
    fn dep_info_names_every_file_and_variable() {
        let text = "/t/a-1.d: src/lib.rs src/../my\\ file.rs\n\n/t/liba-1.rmeta: src/lib.rs src/../my\\ file.rs\n\nsrc/lib.rs:\nsrc/../my\\ file.rs:\n\n# env-dep:CARGO_PKG_NAME=a\n# env-dep:UNSET\n";
        assert_eq!(
            dep_info_inputs(text),
            (vec!["src/lib.rs".to_owned(), "src/../my file.rs".to_owned()], vec!["CARGO_PKG_NAME".to_owned(), "UNSET".to_owned()])
        );
    }

    #[test]
    fn the_cargo_lints_are_seen_in_a_manifest_and_in_source() {
        for manifest in
            ["[lints.clippy]\ncargo = \"warn\"", "[workspace.lints]\nclippy = { cargo.level = \"warn\" }", "[lints.clippy.cargo]"]
        {
            assert!(cargo_lints(manifest, true), "{manifest}");
        }
        assert!(cargo_lints("#![warn(clippy::cargo)]", false) && cargo_lints("#![deny(clippy::wildcard_dependencies)]", false));
        assert!(!cargo_lints("[package]\nname = \"cargo-thing\"\n# cargo reads this\n[lints.clippy]\nall = \"warn\"", true));
    }

    #[test]
    fn variables_that_configure_the_tools_are_told_from_the_ones_that_dont() {
        for name in ["CARGO_BUILD_RUSTFLAGS", "CARGO_PROFILE_DEV_PANIC", "CLIPPY_CONF_DIR", "RUSTFLAGS", "RUSTUP_TOOLCHAIN"] {
            assert!(configures(name), "{name}");
        }
        for name in ["CARGO_HOME", "CARGO_PKG_NAME", "CARGO_REGISTRY_TOKEN", "CARGO_TARGET_DIR", "HOME", "RUST_LOG"] {
            assert!(!configures(name), "{name}");
        }
    }

    /// A word decides, wherever it is: no macro hides a cfg or a variable.
    #[test]
    fn a_sets_cfg_or_variable_anywhere_makes_source_sensitive() {
        let env = BTreeMap::from([("PKG".to_owned(), "1".to_owned())]);
        let set = Set { name: "s".into(), cfg: vec!["no_sdk".into()], env, ..Set::default() };
        let sensitive = |text: &str| {
            let mut source = Source::default();
            source.text(Path::new("lib.rs"), text.as_bytes());
            source.sensitive(&set)
        };
        for text in ["#[cfg(no_sdk)]", "only_with!(no_sdk);", "std::env!( \"PKG\" )"] {
            assert!(sensitive(text), "{text}");
        }
        assert!(!sensitive("use std::fs;\n#[cfg(feature = \"x\")]\npub fn f(x: &[u8]) -> usize { x.len() }"));
    }

    #[test]
    fn what_a_dependent_sees_of_a_package_goes_by_all_its_files() {
        let (dir, lib) = (Path::new("/w/p"), Path::new("/w/p/src/lib.rs"));
        let sees = |files: &[(&str, &str)], src: &Path| {
            let mut source = Source::default();
            for (name, text) in files {
                source.rust.read(Path::new(name), text.as_bytes());
            }
            source.seen(dir, src).is_some()
        };
        let plain = ("src/lib.rs", "pub fn f() {}");
        let line = "const L: u32 = line!();";
        assert!(sees(&[plain], lib));
        for open in [line, "use other::*;", "not \" rust"] {
            assert!(!sees(&[plain, ("src/a.rs", open)], lib), "{open}");
            assert!(sees(&[plain, ("tests/a.rs", open)], lib), "{open}");
            assert!(!sees(&[plain, ("tests/a.rs", open)], Path::new("/w/p/lib.rs")), "its `mod tests` is there: {open}");
            assert!(!sees(&[("src/lib.rs", "#[path = \"../tests/a.rs\"] mod a;"), ("tests/a.rs", open)], lib), "{open}");
        }
        assert!(!sees(&[plain], Path::new("/w/p/src/lib.txt")), "it isn't scanned");
    }

    #[test]
    fn flags_that_change_what_a_dependent_sees_are_told() {
        for flags in ["--cfg test", "--cfg=test", "-Zcrate-attr=feature(x)", "@flags"] {
            assert!(opens(flags), "{flags}");
        }
        assert!(!opens("-C link-arg=-s --cfg special"));
    }

    #[test]
    fn a_platforms_name_or_type_makes_source_differ_between_targets() {
        let differs = |file: &str, text: &str| {
            let mut source = Source::default();
            source.text(Path::new(file), text.as_bytes());
            source.platform()
        };
        for text in [
            "#[cfg(windows)]\nfn f() {}",
            "#[cfg_attr(target_os = \"macos\", path = \"mac.rs\")]\nmod m;",
            "pub fn f(x: core::ffi::c_long) {}",
            "extern \"C\" {}",
            "use std::fs::File;",
            "use std as s;\npub type P = s::path::PathBuf;",
            "std::thread_local!(static X: u8 = 1);",
        ] {
            assert!(differs("lib.rs", text), "{text}");
        }
        assert!(!differs("lib.rs", "//! Reads the time of a process.\n#[cfg(feature = \"x\")]\npub fn f(x: &[u8]) -> usize { x.len() }"));
        assert!(!differs("lib.rs", "use std::collections::BTreeMap;\npub type M = BTreeMap<String, u8>;"));
        for text in [
            "[target.'cfg(unix)'.dependencies]\nx = \"1\"",
            " [ target . x86_64-pc-windows-msvc . dependencies ]",
            "target.'cfg(unix)'.x = 1",
        ] {
            assert!(differs("Cargo.toml", text), "{text}");
        }
        // Which target a set is for says nothing about the crate whose manifest it is in.
        let sets = "[[workspace.metadata.one-unit.clippy.sets]]\nname = \"windows\"\ntarget = \"x86_64-pc-windows-msvc\"\n";
        assert!(!differs("Cargo.toml", sets));
    }
}
