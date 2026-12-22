//! Which crates read a changed file from another crate's directory, or through a symlink. Reads the files that can say so.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Context;

use crate::affected;
use crate::repo::{self, Root, Workspace};
use one_unit::named::{Leads, Named, Place, Targets};

/// What reads some files, by the index of its node.
#[derive(Debug, Default)]
pub(crate) struct Readers {
    /// Something in the crate names the file: a string, its manifest or a symlink. Its tests can depend on it.
    pub(crate) sure: BTreeMap<usize, BTreeSet<PathBuf>>,
    /// An include here has a path that can't be read and that can be the file's, or the build script goes up to a path that it
    /// puts together. What rustc read tells, and what the script says to watch.
    pub(crate) may: BTreeSet<usize>,
    /// An include, a `#[path]` or the manifest names exactly this file, so rustc reads it unless a `cfg` or a feature is off.
    pub(crate) compiles: BTreeSet<(usize, PathBuf)>,
    /// The crate's build script names the file.
    pub(crate) scripts: BTreeSet<(usize, PathBuf)>,
    /// The other paths of these files that end in `.rs`, through a symlink.
    pub(crate) links: Vec<PathBuf>,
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
    /// By where the file is. A symlink to a file is one more, as rustc reads its paths from where the link is.
    read: Vec<(PathBuf, Named)>,
    /// The files of each build script, with its node.
    scripts: Vec<(usize, Vec<(PathBuf, Named)>)>,
}

impl<'a> Sources<'a> {
    /// The ones that can name one of `files`. Nothing below `ignore` can.
    pub(crate) fn read(
        top: &'a Path,
        workspace: &'a Workspace,
        listed: repo::Listed,
        files: &[&Path],
        ignore: &[PathBuf],
    ) -> anyhow::Result<Self> {
        let blind = repo::case_blind(top);
        let repo::Listed { rust, mut links, ignored } = listed;
        let mut candidates: Vec<PathBuf> = rust.into_iter().chain(ignored).collect();
        candidates.retain(|f| !ignore.iter().any(|i| f.starts_with(i)));
        // One that leads out of the repository is left out, such as a fixture's `cwd -> /`: a path back in through it would name
        // where the checkout is.
        let around = lower(top, blind);
        links.retain(|(_, to)| to.starts_with(&around));
        // Also where it ends, past the links on its way.
        let ends: Vec<Link> = links.iter().filter_map(|(link, _)| Some((link.clone(), lower(&link.canonicalize().ok()?, blind)))).collect();
        links.extend(ends);
        links.retain(|(_, to)| to.starts_with(&around));
        links.sort();
        links.dedup();
        let mut sources = Self { top, workspace, blind, links, read: Vec::new(), scripts: Vec::new() };

        let fold = |name: &str| if blind { name.to_lowercase() } else { name.to_owned() };
        let mut names = BTreeSet::new();
        for file in files {
            names.extend(sources.aliases(file)?.iter().filter_map(|a| Some(fold(a.path.file_name()?.to_str()?))));
        }
        let mut seen: BTreeSet<PathBuf> = candidates.iter().cloned().collect();
        let mut read = read_all(&candidates, &names, blind)?;
        while let Some((file, named)) = read.pop() {
            // An `include!` reads Rust from any file, and only the `.rs` ones were read.
            let takes = named.takes(&slashed(file.parent().unwrap_or(top)), "", false).into_iter().map(PathBuf::from);
            let others = takes.filter(|f| f.extension().is_none_or(|e| e != "rs") && f.starts_with(top) && f.is_file());
            for other in others.filter(|f| seen.insert(f.clone())) {
                read.extend(parse(&other)?.map(|named| (other, named)));
            }
            sources.read.push((file, named));
        }
        for Root { node, file, script } in &workspace.roots {
            if *script {
                sources.scripts.push((*node, script_files(file)?));
            }
        }
        Ok(sources)
    }

    /// `path`, and every other path that a symlink in the repository gives it. A link counts once on each way, and of those that
    /// lead to a directory above themselves only one: past it, everything is below it again.
    fn aliases(&self, path: &Path) -> anyhow::Result<Vec<Alias>> {
        let mut aliases = vec![(Alias { path: path.to_owned(), around: false }, Vec::new())];
        let mut seen = BTreeSet::from([path.to_owned()]);
        let mut at = 0;
        while let Some((alias, used)) = aliases.get(at).cloned() {
            let place = lower(&alias.path, self.blind);
            for (i, (link, to)) in self.links.iter().enumerate().filter(|(i, (_, to))| place.starts_with(to) && !used.contains(i)) {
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

    /// Who reads one of `files`.
    pub(crate) fn readers(&self, files: &[&Path]) -> anyhow::Result<Readers> {
        let nodes = &self.workspace.nodes;
        let mut packages = BTreeMap::new();
        let mut package =
            |path: &Path| -> String { packages.entry(path.parent().map(Path::to_owned)).or_insert_with(|| self.package(path)).clone() };
        let mut readers = Readers::default();
        let mut targets = Targets::new(self.blind);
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
        while looked < targets.len() {
            looked = targets.len();
            let mut more = Vec::new();
            for (place, package, dir, named) in &sources {
                let leads = named.leads(Place { dir, package }, &targets);
                let Some(&first) = leads.keys().next() else { continue };
                more.push((slashed(place), package.clone(), origin[first]));
                // Found through a link to a directory above it, its `..` still goes up from where the directory is.
                let (dir, name) = (place.parent().unwrap_or(self.top), place.file_name().unwrap_or_default());
                for other in self.aliases(dir)?.into_iter().skip(1).map(|a| a.path.join(name)) {
                    readers.may.extend(affected::owner(nodes, &other));
                    more.push((slashed(&other), self.package(&other), origin[first]));
                }
                let Some(owner) = affected::owner(nodes, place) else { continue };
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
                    readers.sure.entry(owner).or_default().insert(file);
                }
            }
            for (place, package, file) in more {
                if targets.add(&place, &package, true) {
                    origin.push(file);
                }
            }
        }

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
        for (node, script) in &self.scripts {
            let Some(own) = &nodes[*node].dir else { continue };
            // What it tells cargo to watch says which files, once it ran.
            if files.iter().any(|f| !f.starts_with(own)) && script.iter().any(|(_, named)| named.climbs()) {
                readers.may.insert(*node);
            }
            for (file, named) in script {
                let dir = file.parent().unwrap_or(own);
                if let Some((target, _)) = targets.at(&slashed(file)).filter(|_| !file.starts_with(own)) {
                    readers.sure.entry(*node).or_default().insert(origin[target].to_owned());
                }
                for (target, read) in named.script_reads(&slashed(own), &slashed(dir), &targets) {
                    let file = origin[target];
                    readers.sure.entry(*node).or_default().insert(file.to_owned());
                    // One that only ends the same is another file, if the path leads to one from here.
                    if read.exact || !(own.join(&read.path).exists() || dir.join(&read.path).exists()) {
                        readers.scripts.insert((*node, file.to_owned()));
                    }
                }
            }
        }
        Ok(readers)
    }
}

/// Whether this is a text for people, by its name. Each crate of a workspace may have a symlink to the same one, and what reads
/// it names it.
fn is_notice(path: &Path) -> bool {
    let name = path.file_name().unwrap_or_default().to_string_lossy().to_lowercase();
    // Both ways to spell a license.
    let known = ["licen", "copying", "notice", "readme", "changelog"].iter().any(|n| name.starts_with(n));
    known && path.extension().is_none_or(|e| e != "rs")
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

/// A cheap test, before the lexer.
fn may_name(text: &[u8], names: &BTreeSet<String>, blind: bool) -> bool {
    let in_name = |b: &u8| b.is_ascii_alphanumeric() || b"_-.".contains(b) || *b >= 0x80;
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

/// The files of a build script, from its root: the modules and the `include!`s that can be read.
fn script_files(root: &Path) -> anyhow::Result<Vec<(PathBuf, Named)>> {
    let (mut files, mut left) = (Vec::new(), vec![root.to_owned()]);
    let mut seen: BTreeSet<PathBuf> = left.iter().cloned().collect();
    while let Some(file) = left.pop() {
        let Some(named) = parse(&file)? else { continue };
        let stem = file.file_stem().unwrap_or_default().to_string_lossy();
        let takes = named.takes(&slashed(file.parent().unwrap_or(root)), &stem, true);
        left.extend(takes.into_iter().map(PathBuf::from).filter(|f| f.is_file() && seen.insert(f.clone())));
        files.push((file, named));
    }
    Ok(files)
}

fn lower(path: &Path, blind: bool) -> PathBuf {
    if blind { path.to_string_lossy().to_lowercase().into() } else { path.to_owned() }
}

fn slashed(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}
