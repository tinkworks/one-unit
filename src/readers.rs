//! Which crates read a changed file from another crate's directory, or through a symlink. Reads the files that can say so.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Context;

use crate::affected;
use crate::repo::{self, Root, Workspace, slashed};
use one_unit::named::{GIVEN, LISTS, Leads, Named, Place, Targets};

/// What reads some files, by the index of its node.
#[derive(Debug, Default)]
pub(crate) struct Readers {
    /// Something in the crate names the file: a string, its manifest or a symlink. Its tests can depend on it.
    pub(crate) sure: BTreeMap<usize, BTreeSet<PathBuf>>,
    /// Those of `sure` whose code doesn't name the file: it lists directories, and one above the file can be among them.
    pub(crate) lists: BTreeSet<(usize, PathBuf)>,
    /// An include here has a path that can't be read and that can be the file's, or the build script goes up to a path that it
    /// puts together, or has the file below its package. What rustc read tells, and what the script says to watch.
    pub(crate) may: BTreeSet<usize>,
    /// An include, a `#[path]` or the manifest names exactly this file, so rustc reads it unless a `cfg` or a feature is off.
    pub(crate) compiles: BTreeSet<(usize, PathBuf)>,
    /// The crate's build script names the file.
    pub(crate) scripts: BTreeSet<(usize, PathBuf)>,
    /// The crate hands the file's path to a macro that may be a procedural one.
    pub(crate) handed: BTreeSet<(usize, PathBuf)>,
    /// The other paths of these files that end in `.rs`, through a symlink.
    pub(crate) links: Vec<PathBuf>,
    /// The Rust files with a string that leads to the file. The tests of who compiles one can open it when they run.
    pub(crate) through: BTreeSet<PathBuf>,
}

/// A symlink, and a path it leads to, in lower case where the disk ignores case.
type Link = (PathBuf, PathBuf);

/// A path that leads to a file.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Alias {
    path: PathBuf,
    /// By a symlink to a directory above that symlink, which leads to everything there.
    around: bool,
}

/// More paths than this lead to one file only where links to directories hold each other's.
const MAX_ALIASES: usize = 10_000;

/// The files of a workspace that can name another crate's, each read once.
pub(crate) struct Sources<'a> {
    top: &'a Path,
    workspace: &'a Workspace,
    blind: bool,
    links: Vec<Link>,
    /// The links that lead to each path.
    links_to: BTreeMap<PathBuf, Vec<usize>>,
    /// By where the file is. A symlink to a file is one more, as rustc reads its paths from where the link is.
    read: Vec<(PathBuf, Named)>,
    /// The files of each build script, with its node.
    scripts: Vec<(usize, Vec<(PathBuf, Named)>)>,
}

impl<'a> Sources<'a> {
    /// The ones that can name one of `files`.
    pub(crate) fn read(top: &'a Path, workspace: &'a Workspace, listed: &repo::Listed, files: &[&Path]) -> anyhow::Result<Self> {
        let blind = repo::case_blind(top);
        let candidates: Vec<PathBuf> = listed.rust.iter().chain(&listed.ignored).cloned().collect();
        let mut links = listed.links.clone();
        // One that leads out of the repository is left out, such as a fixture's `cwd -> /`, but not one that names the checkout
        // another way. Only a path that ends as one here is looked up: a disk that isn't there can take long to say so.
        let around = lower(top, blind);
        links.retain(|(_, to)| to.starts_with(&around) || ends_here(top, to));
        // Also where it ends, past the links on its way.
        let ends: Vec<Link> = links.iter().filter_map(|(link, to)| Some((link.clone(), lower(&end(link, to)?, blind)))).collect();
        links.extend(ends);
        links.retain(|(_, to)| to.starts_with(&around));
        links.sort();
        links.dedup();
        let mut links_to: BTreeMap<PathBuf, Vec<usize>> = BTreeMap::new();
        for (i, (_, to)) in links.iter().enumerate() {
            links_to.entry(to.clone()).or_default().push(i);
        }
        let mut sources = Self { top, workspace, blind, links, links_to, read: Vec::new(), scripts: Vec::new() };

        let fold = |name: &str| if blind { name.to_lowercase() } else { name.to_owned() };
        let mut names = BTreeSet::new();
        for file in files {
            names.extend(sources.aliases(file)?.iter().filter_map(|a| Some(fold(a.path.file_name()?.to_str()?))));
        }
        let mut seen: BTreeSet<PathBuf> = candidates.iter().cloned().collect();
        let mut read = read_all(&candidates, &names, blind)?;
        // Any file can hold Rust, and only the `.rs` ones were read.
        let is_other = |f: &PathBuf| f.extension().is_none_or(|e| e != "rs") && f.starts_with(top) && f.is_file();
        for Root { file, .. } in workspace.roots.iter().filter(|r| is_other(&r.file)) {
            read.extend(parse(file)?.filter(|_| seen.insert(file.clone())).map(|named| (file.clone(), named)));
        }
        while let Some((file, named)) = read.pop() {
            for other in sources.takes(&file, &named).into_iter().filter(|f| is_other(f) && seen.insert(f.clone())) {
                read.extend(parse(&other)?.map(|named| (other, named)));
            }
            sources.read.push((file, named));
        }
        for Root { node, file, script } in &workspace.roots {
            if *script {
                let files = sources.script_files(file)?;
                sources.scripts.push((*node, files));
            }
        }
        Ok(sources)
    }

    /// The files that `file` takes in as Rust. Not each is there.
    fn takes(&self, file: &Path, named: &Named) -> Vec<PathBuf> {
        let place = Place { dir: &slashed(file.parent().unwrap_or(self.top)), package: &self.package(file) };
        named.takes(place, &file.file_stem().unwrap_or_default().to_string_lossy()).into_iter().map(PathBuf::from).collect()
    }

    /// The files of a build script or of a module, from its root: the modules and the `include!`s that can be read.
    pub(crate) fn script_files(&self, root: &Path) -> anyhow::Result<Vec<(PathBuf, Named)>> {
        let (mut files, mut left) = (Vec::new(), vec![root.to_owned()]);
        let mut seen: BTreeSet<PathBuf> = left.iter().cloned().collect();
        while let Some(file) = left.pop() {
            let Some(named) = parse(&file)? else { continue };
            left.extend(self.takes(&file, &named).into_iter().filter(|f| f.is_file() && seen.insert(f.clone())));
            files.push((file, named));
        }
        Ok(files)
    }

    /// The files that hold Rust and aren't named `.rs`: the root of a target, or what an `include!` or a `#[path]` takes in.
    pub(crate) fn unnamed(&self) -> impl Iterator<Item = PathBuf> + '_ {
        let other = |f: &&PathBuf| f.extension().is_none_or(|e| e != "rs");
        self.read.iter().map(|(file, _)| file).filter(other).cloned()
    }

    /// The files of each build script, by the directory of its package.
    pub(crate) fn scripts(&self) -> BTreeMap<PathBuf, BTreeSet<PathBuf>> {
        let of = |(node, files): &(usize, Vec<(PathBuf, Named)>)| {
            let dir = self.workspace.nodes[*node].dir.clone()?;
            Some((dir, files.iter().map(|(file, _)| file.clone()).collect()))
        };
        self.scripts.iter().filter_map(of).collect()
    }

    /// Whether cargo loaded the package in `dir`.
    pub(crate) fn loaded(&self, dir: &Path) -> bool {
        self.workspace.nodes.iter().any(|n| n.dir.as_deref() == Some(dir))
    }

    /// The manifests of the packages that have a target with its root file at `path`.
    pub(crate) fn targets_at(&self, path: &Path) -> Vec<PathBuf> {
        let path = lower(path, self.blind);
        let at = self.workspace.roots.iter().filter(|r| lower(&r.file, self.blind) == path);
        at.filter_map(|r| Some(self.workspace.nodes[r.node].dir.as_ref()?.join("Cargo.toml"))).collect()
    }

    /// The files that a crate takes in as Rust from another one's directory, with their modules, and the directories of those
    /// that do. `home` says which crate a file is in.
    pub(crate) fn taken(&self, home: impl Fn(&Path) -> PathBuf) -> anyhow::Result<BTreeMap<PathBuf, BTreeSet<PathBuf>>> {
        let mut taken: BTreeMap<PathBuf, BTreeSet<PathBuf>> = BTreeMap::new();
        for (file, named) in &self.read {
            let by = home(file);
            for root in self.takes(file, named).into_iter().map(|f| repo::normal(&f)).filter(|f| home(f) != by && f.is_file()) {
                for (file, _) in self.script_files(&root)? {
                    taken.entry(file).or_default().insert(by.clone());
                }
            }
        }
        Ok(taken)
    }

    /// `path`, and every other path that a symlink in the repository gives it. A link counts once on each way, and of those that
    /// lead to a directory above themselves only one: past it, everything is below it again.
    fn aliases(&self, path: &Path) -> anyhow::Result<Vec<Alias>> {
        let mut aliases = vec![(Alias { path: path.to_owned(), around: false }, Vec::new())];
        let mut seen = BTreeSet::from([path.to_owned()]);
        let mut at = 0;
        while let Some((alias, used)) = aliases.get(at).cloned() {
            let place = lower(&alias.path, self.blind);
            let mut links: Vec<usize> = place.ancestors().filter_map(|to| self.links_to.get(to)).flatten().copied().collect();
            links.sort_unstable();
            for i in links.into_iter().filter(|i| !used.contains(i)) {
                let (link, to) = &self.links[i];
                let around = lower(link, self.blind).starts_with(to);
                if around && alias.around {
                    continue;
                }
                let rest: PathBuf = alias.path.components().skip(to.components().count()).collect();
                let path = if rest.as_os_str().is_empty() { link.clone() } else { link.join(rest) };
                if seen.insert(path.clone()) {
                    anyhow::ensure!(aliases.len() < MAX_ALIASES, "can't tell, too many symlinks lead to {}", aliases[0].0.path.display());
                    aliases.push((Alias { path, around: around || alias.around }, [&used[..], &[i]].concat()));
                }
            }
            at += 1;
        }
        Ok(aliases.into_iter().map(|(alias, _)| alias).collect())
    }

    /// The directory of the package that `path` is in, by the manifests above it.
    fn package(&self, path: &Path) -> String {
        let mut above = path.ancestors().skip(1).take_while(|d| d.starts_with(self.top));
        slashed(above.find(|d| d.join("Cargo.toml").is_file()).unwrap_or(self.top))
    }

    /// Who reads one of `files`, which are all there or all `gone`.
    pub(crate) fn readers(&self, files: &[&Path], gone: bool) -> anyhow::Result<Readers> {
        let nodes = &self.workspace.nodes;
        let expanders = affected::users_of(nodes, &self.workspace.proc_macros);
        let mut packages = BTreeMap::new();
        let mut package =
            |path: &Path| -> String { packages.entry(path.parent().map(Path::to_owned)).or_insert_with(|| self.package(path)).clone() };
        let mut readers = Readers::default();
        // One that is gone breaks the build of another platform, and nothing says so there.
        let built_for = self.workspace.targets.iter().filter(|_| !gone).map(String::as_str);
        let mut targets = Targets::new(self.blind).inside(&slashed(self.top)).built_for(built_for);
        // The changed file that each target stands for.
        let mut origin: Vec<&Path> = Vec::new();
        for &file in files {
            for (i, Alias { path: place, around }) in self.aliases(file)?.into_iter().enumerate() {
                // One that is gone may have been a link to a directory.
                let (path, package) = (slashed(&place), package(&place));
                let new = if file.is_file() { targets.add(&path, &package, false) } else { targets.add_whole(&path, &package) };
                if new {
                    origin.push(file);
                }
                let is_rust = place.extension().is_some_and(|e| e == "rs");
                let owner = affected::owner(nodes, &place).filter(|_| i > 0);
                if around {
                    // Only a `mod` could name it without a string, and hardly does.
                    readers.may.extend(owner.filter(|_| is_rust));
                } else if i > 0 {
                    let is_notice = |o: &usize| nodes[*o].dir.as_deref() == place.parent() && is_notice(&place);
                    if let Some(owner) = owner.filter(|o| !is_notice(o)) {
                        readers.sure.entry(owner).or_default().insert(file.to_owned());
                    }
                    if is_rust {
                        readers.links.push(place);
                    }
                }
            }
        }
        let sources: Vec<_> =
            self.read.iter().map(|(place, named)| (place, package(place), slashed(place.parent().unwrap_or(self.top)), named)).collect();
        // Who compiles a file that names one is a reader too, and so on.
        let mut looked = 0;
        let mut named_by = BTreeSet::new();
        while looked < targets.len() {
            looked = targets.len();
            let mut more = Vec::new();
            for (place, package, dir, named) in &sources {
                let owner = affected::owner(nodes, place);
                let mut leads = named.leads(Place { dir, package }, &targets);
                for (_, _, file) in self.workspace.given.iter().filter(|(node, variable, _)| Some(*node) == owner && named.asks(variable)) {
                    if let Some((target, false)) = targets.at(&slashed(file)) {
                        leads.entry(target).and_modify(|l| *l = Leads::Text.max(*l)).or_insert(Leads::Text);
                    }
                }
                let Some(&first) = leads.keys().next() else { continue };
                if let Some(owner) = owner.filter(|owner| expanders.contains(owner)) {
                    let handed = named.handed(Place { dir, package }, &targets);
                    readers.handed.extend(handed.into_iter().map(|target| (owner, origin[target].to_owned())));
                }
                let opens = leads.iter().any(|(&target, leads)| matches!(leads, Leads::Lists | Leads::Text) && targets.changed(target));
                readers.through.extend(opens.then(|| (*place).clone()));
                more.push((slashed(place), package.clone(), origin[first]));
                // Found through a link to a directory above it, its `..` still goes up from where the directory is.
                let (dir, name) = (place.parent().unwrap_or(self.top), place.file_name().unwrap_or_default());
                for other in self.aliases(dir)?.into_iter().skip(1).map(|a| a.path.join(name)) {
                    readers.may.extend(affected::owner(nodes, &other));
                    readers.through.extend(opens.then(|| other.clone()));
                    more.push((slashed(&other), self.package(&other), origin[first]));
                }
                let Some(owner) = owner else { continue };
                let own = nodes[owner].dir.as_deref().is_some_and(|d| slashed(d) == *package);
                for (target, leads) in leads {
                    let file = origin[target].to_owned();
                    if let Leads::May { elsewhere } = leads {
                        readers.may.insert(owner);
                        if elsewhere {
                            readers.may.extend(affected::users_of(nodes, &BTreeSet::from([owner])));
                        }
                        continue;
                    }
                    if leads == Leads::Compiles && own && targets.changed(target) {
                        readers.compiles.insert((owner, file.clone()));
                    }
                    let by = if leads == Leads::Lists { &mut readers.lists } else { &mut named_by };
                    by.insert((owner, file.clone()));
                    readers.sure.entry(owner).or_default().insert(file);
                }
            }
            for (place, package, file) in more {
                if targets.add(&place, &package, true) {
                    origin.push(file);
                }
            }
        }
        readers.lists.retain(|at| !named_by.contains(at));

        for Root { node, file, .. } in self.workspace.roots.iter().filter(|r| affected::owner(nodes, &r.file) != Some(r.node)) {
            let at = targets.at(&slashed(file));
            if let Some((target, compiled)) = at {
                readers.sure.entry(*node).or_default().insert(origin[target].to_owned());
                if !compiled {
                    readers.compiles.insert((*node, origin[target].to_owned()));
                }
            }
            if targets.below(&slashed(file.parent().unwrap_or(self.top))) {
                readers.may.insert(*node);
            }
        }
        self.read_by_scripts(files, &targets, &origin, &mut readers);
        Ok(readers)
    }

    /// Adds the packages whose build scripts read one of `files`. Each of `targets` stands for the file at its place in `origin`.
    fn read_by_scripts(&self, files: &[&Path], targets: &Targets, origin: &[&Path], readers: &mut Readers) {
        let nodes = &self.workspace.nodes;
        for (node, script) in &self.scripts {
            let Some(own) = &nodes[*node].dir else { continue };
            let is_own = |file: &Path| affected::owner(nodes, file) == Some(*node);
            // One goes up to a file of another package, or that is in a directory below its own. What it tells cargo to watch says
            // which files, once it ran.
            let climbs = script.iter().any(|(_, named)| named.climbs());
            let goes_up = climbs || script.iter().any(|(_, named)| named.goes_up());
            let all: Vec<&Named> = script.iter().map(|(_, named)| named).collect();
            for file in files.iter().filter(|f| !is_own(f)) {
                let below = file.starts_with(own);
                if climbs || below {
                    readers.may.insert(*node);
                }
                let is_rust = file.extension().is_some_and(|e| e == "rs");
                if !is_rust && (goes_up || below) && Named::put_together(&all, &slashed(file), self.blind) {
                    readers.sure.entry(*node).or_default().insert((*file).to_owned());
                    readers.scripts.insert((*node, (*file).to_owned()));
                }
            }
            for (file, named) in script {
                let dir = file.parent().unwrap_or(own);
                if let Some((target, _)) = targets.at(&slashed(file)).filter(|_| !is_own(file)) {
                    readers.sure.entry(*node).or_default().insert(origin[target].to_owned());
                }
                for (target, read) in named.script_reads(&slashed(own), &slashed(dir), targets) {
                    let file = origin[target];
                    if is_own(file) {
                        continue;
                    }
                    readers.sure.entry(*node).or_default().insert(file.to_owned());
                    // One that only ends the same is another file, if the path leads to one from here.
                    if read.exact || !(own.join(&read.path).exists() || dir.join(&read.path).exists()) {
                        readers.scripts.insert((*node, file.to_owned()));
                    }
                }
            }
        }
    }
}

/// Whether this is a text for people, by its name. Each crate of a workspace may have a symlink to the same one, and what reads
/// it names it.
fn is_notice(path: &Path) -> bool {
    let name = path.file_name().unwrap_or_default().to_string_lossy().to_lowercase();
    // Both ways to spell a license.
    let known = ["licen", "copying", "notice", "readme", "changelog"].iter().any(|n| name.starts_with(n));
    known && path.extension().is_none_or(|e| e == "md" || e == "txt")
}

/// Those of `files` that can name one of `names`: they have an include, a `path = "..."` or one of the names in them.
fn read_all(files: &[PathBuf], names: &BTreeSet<String>, blind: bool) -> anyhow::Result<Vec<(PathBuf, Named)>> {
    let threads = std::thread::available_parallelism().map_or(1, usize::from).min(8);
    let read = |files: &[PathBuf]| -> anyhow::Result<Vec<(PathBuf, Named)>> {
        let one = |file: &PathBuf| {
            let text = match text(file) {
                Ok(text) => text?,
                Err(e) => return Some(Err(e)),
            };
            may_name(&text, names, blind).then(|| Ok((file.clone(), Named::of(&String::from_utf8_lossy(&text)))))
        };
        files.iter().filter_map(one).collect()
    };
    std::thread::scope(|scope| {
        let parts: Vec<_> = files.chunks(files.len().div_ceil(threads).max(1)).map(|part| scope.spawn(|| read(part))).collect();
        // A thread that panicked read nothing, and that is no answer.
        let parts = parts.into_iter().map(|part| part.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic)));
        Ok(parts.collect::<anyhow::Result<Vec<_>>>()?.concat())
    })
}

/// A cheap test, before the lexer: also for what can lead to a file without its name.
fn may_name(text: &[u8], names: &BTreeSet<String>, blind: bool) -> bool {
    let in_name = |b: &u8| b.is_ascii_alphanumeric() || b"_-.".contains(b) || *b >= 0x80;
    // A string can spell the name with an escape, or on two lines.
    if text.array_windows().any(|w| matches!(w, [b'\\', b'x' | b'u' | b'\n' | b'\r'])) {
        return true;
    }
    // A name with a blank or the like in it isn't one word below.
    let odd = names.iter().any(|n| !n.bytes().all(|b| in_name(&b)));
    let mut at = 0;
    while at < text.len() {
        let end = text[at..].iter().position(|b| !in_name(b)).map_or(text.len(), |n| at + n);
        let word = &text[at..end];
        at = end + 1;
        if word.len() < 2 {
            continue;
        }
        if word.split(|b| b"-.".contains(b)).any(|w| w.starts_with(b"include") && [&b""[..], b"_str", b"_bytes"].contains(&&w[7..])) {
            return true;
        }
        if word.ends_with(b"path") && is_set(text[end..].trim_ascii_start()) {
            return true;
        }
        if blind && !word.is_ascii() {
            return true;
        }
        if let Ok(word) = std::str::from_utf8(word) {
            if GIVEN.contains(&word) || LISTS.contains(&word) {
                return true;
            }
            let known = if blind { names.contains(&word.to_ascii_lowercase()) } else { names.contains(word) };
            if known {
                return true;
            }
        }
    }
    odd && names.iter().any(|n| text.windows(n.len()).any(|w| if blind { w.eq_ignore_ascii_case(n.as_bytes()) } else { w == n.as_bytes() }))
}

/// Whether a string follows a `=` here, on this line or the next, or a comment is in between.
fn is_set(text: &[u8]) -> bool {
    match text {
        [b'=', rest @ ..] => matches!(rest.trim_ascii_start(), [b'"' | b'/', ..] | [b'r', b'"' | b'#', ..]),
        _ => text.starts_with(b"//") || text.starts_with(b"/*"),
    }
}

/// What is in a file. None if there is none: a deleted one, or a symlink to nothing or to a directory. One that can't be read
/// could name anything, so that is no answer.
fn text(file: &Path) -> anyhow::Result<Option<Vec<u8>>> {
    if !file.is_file() {
        return Ok(None);
    }
    fs::read(file).map(Some).with_context(|| format!("can't tell, can't read {}", file.display()))
}

fn parse(file: &Path) -> anyhow::Result<Option<Named>> {
    // Lossy: what isn't UTF-8 is no Rust, but the rest of the file still counts.
    Ok(text(file)?.map(|text| Named::of(&String::from_utf8_lossy(&text))))
}

/// Whether `path` ends as one below `top` does, or in the name of `top`. The last part may be gone.
fn ends_here(top: &Path, path: &Path) -> bool {
    let parts: Vec<_> = path.iter().skip(1).collect();
    let here = |end: &[&std::ffi::OsStr]| {
        let end = top.join(end.iter().collect::<PathBuf>());
        end.symlink_metadata().is_ok() || end.parent().is_some_and(|dir| dir != top && dir.is_dir())
    };
    let name = top.file_name().unwrap_or_default();
    parts.last().is_some_and(|last| last.eq_ignore_ascii_case(name)) || (0..parts.len()).any(|i| here(&parts[i..]))
}

/// Where a symlink ends that leads `to` there, also when no file is there now.
fn end(link: &Path, to: &Path) -> Option<PathBuf> {
    link.canonicalize().ok().or_else(|| Some(to.parent()?.canonicalize().ok()?.join(to.file_name()?)))
}

fn lower(path: &Path, blind: bool) -> PathBuf {
    if blind { path.to_string_lossy().to_lowercase().into() } else { path.to_owned() }
}
