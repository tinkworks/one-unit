//! The packages and features that cargo's arguments name, and whether the workspace has those features, from what `cargo
//! metadata` prints. No I/O.
//!
//! This is decided before cargo runs, never from what cargo prints: a crate's own `compile_error!` can say "does not
//! contain this feature" too, and that is a failure of the crate.

use std::cell::LazyCell;
use std::ffi::OsStr;
use std::path::Path;

use serde_json::Value;

/// What a cargo command line selects, and the features it asks for.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Asked {
    /// `-p`, as given.
    pub(crate) packages: Vec<String>,
    /// `--workspace`, or `--all`.
    pub(crate) workspace: bool,
    pub(crate) exclude: Vec<String>,
    /// `--features` and `-F`, one feature an item.
    pub(crate) features: Vec<String>,
    pub(crate) manifest_path: Option<String>,
}

impl Asked {
    /// From cargo's arguments, the subcommand's name included. None when one isn't UTF-8 or a flag lacks its value. What
    /// comes after `--` is not cargo's.
    pub(crate) fn read<'a>(args: impl IntoIterator<Item = &'a OsStr>) -> Option<Self> {
        let mut asked = Self::default();
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            let arg = arg.to_str()?;
            if arg == "--" {
                break;
            }
            let (flag, inline) = match arg.split_once('=') {
                Some((flag, value)) if flag.starts_with("--") => (flag, Some(value)),
                _ => (arg, None),
            };
            let mut value = || match inline {
                Some(value) => Some(value.to_owned()),
                None => args.next()?.to_str().map(str::to_owned),
            };
            match flag {
                "-p" | "--package" => asked.packages.push(value()?),
                "--workspace" | "--all" => asked.workspace = true,
                "--exclude" => asked.exclude.push(value()?),
                "-F" | "--features" => asked.features.extend(split(&value()?)),
                "--manifest-path" => asked.manifest_path = Some(value()?),
                _ if arg.starts_with("--") => {}
                _ => {
                    // cargo takes `-pNAME` and `-p=NAME`, and the same for `-F`. Any other cluster of short flags (`-vpb`)
                    // may hide one of them, so it can't be told.
                    let attached = |short: &str| arg.strip_prefix(short).map(|rest| rest.strip_prefix('=').unwrap_or(rest));
                    if let Some(package) = attached("-p").filter(|p| !p.is_empty()) {
                        asked.packages.push(package.to_owned());
                    } else if let Some(features) = attached("-F").filter(|f| !f.is_empty()) {
                        asked.features.extend(split(features));
                    } else if arg.starts_with('-') && arg.len() > 2 && (arg.contains('p') || arg.contains('F')) {
                        return None;
                    }
                }
            }
        }
        Some(asked)
    }
}

/// Features as cargo takes them: separated by commas or spaces.
fn split(features: &str) -> Vec<String> {
    features.split([',', ' ', '\t', '\n']).filter(|f| !f.is_empty()).map(str::to_owned).collect()
}

/// The first feature that cargo will refuse because no package it would give it to has it, such as at a commit from before
/// the feature was added. None when every one is there, or when that can't be told for sure.
///
/// `members` is `cargo metadata --no-deps`. `current` is the directory cargo starts in (or that of `--manifest-path`): with
/// resolver 1 its package takes the features too, so it counts as selected. `resolved` is `cargo metadata` with dependencies,
/// asked for only when a `dep/feature` names a dependency from outside the workspace.
pub(crate) fn missing(asked: &Asked, members: &Value, current: &Path, resolved: impl FnOnce() -> Option<Value>) -> Option<String> {
    let members = members["packages"].as_array()?;
    let mut pool = asked.packages.iter().map(|spec| named(members, spec)).collect::<Option<Vec<_>>>()?;
    if asked.workspace {
        // One that can't be told apart stays in: more packages only make a feature more likely to be there.
        let out: Vec<&Value> = asked.exclude.iter().filter_map(|spec| named(members, spec)).collect();
        pool.extend(members.iter().filter(|p| !out.iter().any(|o| std::ptr::eq(*o, *p))));
    }
    let here = members
        .iter()
        .filter(|p| dir(p).is_some_and(|d| current.starts_with(d)))
        .max_by_key(|p| dir(p).map(Path::as_os_str).map(OsStr::len));
    pool.extend(here);
    let resolved = LazyCell::new(resolved);
    for feature in &asked.features {
        // Cargo takes `dep:` only in a manifest.
        let there = if feature.starts_with("dep:") {
            Some(false)
        } else if let Some((dep, feature)) = feature.split_once('/') {
            in_dependency(&pool, members, dep.strip_suffix('?').unwrap_or(dep), feature, &resolved)
        } else {
            Some(pool.iter().any(|p| has(p, feature)))
        };
        if there == Some(false) {
            return Some(feature.clone());
        }
    }
    None
}

/// Whether the package or dependency `dep` that a selected package names has `feature`, if that can be told.
fn in_dependency(
    pool: &[&Value],
    members: &[Value],
    dep: &str,
    feature: &str,
    resolved: &LazyCell<Option<Value>, impl FnOnce() -> Option<Value>>,
) -> Option<bool> {
    let mut unsure = false;
    for package in pool {
        if package["name"] == dep && has(package, feature) {
            return Some(true);
        }
        let deps = package["dependencies"].as_array().into_iter().flatten();
        for d in deps.filter(|d| d["rename"].as_str().or(d["name"].as_str()) == Some(dep)) {
            let member = d["path"].as_str().and_then(|path| members.iter().find(|m| dir(m) == Some(Path::new(path))));
            match member.map(|m| has(m, feature)).or_else(|| from_resolved(resolved.as_ref()?, package, dep, feature)) {
                Some(true) => return Some(true),
                // Cargo may let a feature of a dev- or build-dependency, or one for another platform, go.
                Some(false) => unsure |= !d["kind"].is_null() || !d["target"].is_null(),
                None => unsure = true,
            }
        }
    }
    (!unsure).then_some(false)
}

/// Whether the dependency `dep` of `package` has `feature`, in the resolved graph.
fn from_resolved(resolved: &Value, package: &Value, dep: &str, feature: &str) -> Option<bool> {
    let node = resolved["resolve"]["nodes"].as_array()?.iter().find(|n| n["id"] == package["id"])?;
    let extern_name = dep.replace('-', "_");
    let id = &node["deps"].as_array()?.iter().find(|d| d["name"] == extern_name.as_str())?["pkg"];
    let found = resolved["packages"].as_array()?.iter().find(|p| p["id"] == *id)?;
    Some(has(found, feature))
}

/// The directory of a package's manifest.
fn dir(package: &Value) -> Option<&Path> {
    package["manifest_path"].as_str().and_then(|m| Path::new(m).parent())
}

fn has(package: &Value, feature: &str) -> bool {
    package["features"].as_object().is_some_and(|features| features.contains_key(feature))
}

/// The member that a package ID spec names: `name`, `name@version` or the whole ID. None for a pattern, a name two members
/// have, or one that isn't a member, such as a dependency.
fn named<'a>(members: &'a [Value], spec: &str) -> Option<&'a Value> {
    if spec.contains(['*', '?', '[']) {
        return None;
    }
    if let Some(member) = members.iter().find(|p| p["id"] == spec) {
        return Some(member);
    }
    let (name, version) = spec.split_once('@').map_or((spec, None), |(name, version)| (name, Some(version)));
    let fits = |v: &str| version.is_none_or(|want| v == want || v.strip_prefix(want).is_some_and(|rest| rest.starts_with('.')));
    let mut found = members.iter().filter(|p| p["name"] == name && p["version"].as_str().is_some_and(fits));
    let one = found.next()?;
    found.next().is_none().then_some(one)
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use serde_json::json;

    use super::*;

    fn read(args: &[&str]) -> Asked {
        let args: Vec<OsString> = args.iter().map(OsString::from).collect();
        Asked::read(args.iter().map(OsString::as_os_str)).unwrap()
    }

    /// `a` (features `trap`, and `c` for its optional dependency) uses `b` (`bf`) and `c`, members by path, and `serde` from
    /// a registry; `c` has none.
    fn members() -> Value {
        let dep = |name: &str, path: Option<&str>| json!({"name": name, "rename": null, "path": path, "kind": null, "target": null});
        json!({"packages": [
            {"name": "a", "version": "0.1.0", "id": "path+file:///w/a#0.1.0", "manifest_path": "/w/a/Cargo.toml",
             "features": {"trap": [], "c": ["dep:c"]},
             "dependencies": [dep("b", Some("/w/b")), dep("c", Some("/w/c")), dep("serde", None)]},
            {"name": "b", "version": "0.1.0", "id": "path+file:///w/b#0.1.0", "manifest_path": "/w/b/Cargo.toml",
             "features": {"bf": []}, "dependencies": []},
            {"name": "c", "version": "0.2.0", "id": "path+file:///w/c#0.2.0", "manifest_path": "/w/c/Cargo.toml",
             "features": {}, "dependencies": []},
        ]})
    }

    fn resolved() -> Value {
        json!({
            "packages": [{"id": "registry+x#serde@1.0.0", "features": {"std": []}}],
            "resolve": {"nodes": [{"id": "path+file:///w/a#0.1.0", "deps": [{"name": "serde", "pkg": "registry+x#serde@1.0.0"}]}]},
        })
    }

    fn missing_in(args: &[&str], current: &str) -> Option<String> {
        missing(&read(args), &members(), Path::new(current), || Some(resolved()))
    }

    fn unresolved() -> Option<Value> {
        panic!("only a dependency from outside the workspace needs the resolved graph")
    }

    #[test]
    fn reads_every_form_of_the_flags() {
        let asked = read(&[
            "check",
            "-p",
            "a",
            "--package=b",
            "-pc",
            "-F",
            "x,y",
            "--features",
            "z w",
            "--features=v",
            "-Fu",
            "--exclude",
            "e",
            "--all",
            "--manifest-path=m",
            "--",
            "--features",
            "no",
        ]);
        let want = Asked {
            packages: ["a", "b", "c"].map(String::from).into(),
            workspace: true,
            exclude: vec!["e".into()],
            features: ["x", "y", "z", "w", "v", "u"].map(String::from).into(),
            manifest_path: Some("m".into()),
        };
        assert_eq!(asked, want);
        assert_eq!(read(&["clippy", "--all-features", "--profile", "p", "-q"]), Asked::default());
        assert_eq!(Asked::read([OsStr::new("--features")]), None);
        // `-F=x` and `-p=b` are the feature `x` and the package `b`, as cargo reads them.
        let eq = read(&["check", "-F=cee", "-p=b"]);
        assert_eq!((eq.features, eq.packages), (vec!["cee".to_owned()], vec!["b".to_owned()]));
        // A cluster that may hide `-p` or `-F` can't be told.
        assert_eq!(Asked::read(["check", "-vpb"].map(OsStr::new)), None);
        assert_eq!(Asked::read(["check", "-vFx"].map(OsStr::new)), None);
    }

    #[test]
    fn a_feature_no_selected_package_has_is_missing() {
        for (args, want) in [
            (&["-p", "a", "--features", "nosuch"][..], Some("nosuch")),
            (&["-p", "a", "--features", "trap,nosuch,n2"], Some("nosuch")),
            (&["-p", "a", "-p", "b", "--features", "nosuch"], Some("nosuch")),
            (&["-p", "a", "--features", "default"], Some("default")),
            (&["-p", "a", "--features", "bf"], Some("bf")),
            (&["-p", "a", "--features", "dep:c"], Some("dep:c")),
            (&["-p", "a", "--all-features", "--features", "nosuch"], Some("nosuch")),
            (&["--workspace", "-p", "a", "--exclude", "b", "--features", "bf"], Some("bf")),
            (&["-p", "a", "--features", "trap"], None),
            (&["-p", "a", "--features", "c"], None),
            (&["-p", "a", "-p", "b", "--features", "bf"], None),
            (&["--workspace", "-p", "a", "--features", "bf"], None),
            (&["-p", "a@0.1", "--features", "trap"], None),
            (&["-p", "path+file:///w/a#0.1.0", "--features", "nosuch"], Some("nosuch")),
            (&["-p", "a", "--all-features"], None),
        ] {
            assert_eq!(missing(&read(args), &members(), Path::new("/w"), unresolved).as_deref(), want, "{args:?}");
        }
    }

    #[test]
    fn a_feature_of_a_package_or_dependency_is_looked_for_in_it() {
        for (args, want) in [
            (&["-p", "a", "--features", "b/bf"][..], None),
            (&["-p", "a", "--features", "b?/bf"], None),
            (&["-p", "a", "--features", "a/trap"], None),
            (&["-p", "a", "--features", "b/nosuch"], Some("b/nosuch")),
            (&["-p", "a", "--features", "c/x"], Some("c/x")),
            (&["-p", "a", "--features", "a/nosuch"], Some("a/nosuch")),
            (&["-p", "a", "--features", "zz/x"], Some("zz/x")),
            (&["-p", "b", "--features", "a/trap"], Some("a/trap")),
        ] {
            assert_eq!(missing(&read(args), &members(), Path::new("/w"), unresolved).as_deref(), want, "{args:?}");
        }
        assert_eq!(missing_in(&["-p", "a", "--features", "serde/std"], "/w"), None);
        assert_eq!(missing_in(&["-p", "a", "--features", "serde/nosuch"], "/w").as_deref(), Some("serde/nosuch"));
        // Without the graph, nothing is said of a dependency from a registry.
        assert_eq!(missing(&read(&["-p", "a", "--features", "serde/nosuch"]), &members(), Path::new("/w"), || None), None);
    }

    #[test]
    fn what_cant_be_told_is_not_missing() {
        for args in
            [&["-p", "a*", "--features", "nosuch"][..], &["-p", "serde", "--features", "nosuch"], &["-p", "a@9", "--features", "nosuch"]]
        {
            assert_eq!(missing(&read(args), &members(), Path::new("/w"), unresolved), None, "{args:?}");
        }
        // A dev-dependency's feature may be let go.
        let mut members = members();
        members["packages"][0]["dependencies"][0]["kind"] = json!("dev");
        assert_eq!(missing(&read(&["-p", "a", "--features", "b/nosuch"]), &members, Path::new("/w"), unresolved), None);
        // Nor when the workspace doesn't load.
        assert_eq!(missing(&read(&["-p", "a", "--features", "nosuch"]), &Value::Null, Path::new("/w"), unresolved), None);
    }

    /// With resolver 1, the package of the directory cargo starts in takes the features as well.
    #[test]
    fn the_package_where_cargo_starts_counts() {
        assert_eq!(missing_in(&["-p", "a", "--features", "bf"], "/w/b/src"), None);
        assert_eq!(missing_in(&["-p", "a", "--features", "bf"], "/w/c").as_deref(), Some("bf"));
    }
}
