//! The sets of `[[workspace.metadata.one-unit.clippy.sets]]`, read strictly: a key or a value that means nothing is an error, as
//! it would otherwise be a set that lints something else than it says. No I/O.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context as _, bail, ensure};
use serde_json::{Map, Value};

use super::Set;

const KEYS: [&str; 8] = ["name", "target", "features", "no-default-features", "profile", "cfg", "env", "workspace"];

/// The sets in `metadata`, a workspace's as `cargo metadata` prints it, in their order. Without any it is an error.
pub fn sets(metadata: &Value) -> anyhow::Result<Vec<Set>> {
    let clippy = &metadata["one-unit"]["clippy"];
    if let Some(other) = clippy.as_object().and_then(|table| table.keys().find(|key| *key != "sets")) {
        bail!("`{other}` below `one-unit.clippy` means nothing: the only key there is `sets`");
    }
    let listed = clippy["sets"].as_array().filter(|sets| !sets.is_empty());
    let listed = listed.context("no sets: name them in Cargo.toml with [[workspace.metadata.one-unit.clippy.sets]] (see the README)")?;
    let sets: Vec<Set> = listed.iter().map(set).collect::<anyhow::Result<_>>()?;
    let mut names = BTreeSet::new();
    if let Some(twice) = sets.iter().find(|set| !names.insert(&set.name)) {
        bail!("two clippy sets are named `{}`", twice.name);
    }
    Ok(sets)
}

fn set(value: &Value) -> anyhow::Result<Set> {
    let table = value.as_object().context("a clippy set isn't a table")?;
    let name = text(table, "name")?.context("a clippy set has no `name`")?;
    let read = || -> anyhow::Result<Set> {
        if let Some(other) = table.keys().find(|key| !KEYS.contains(&key.as_str())) {
            bail!("`{other}` means nothing: a key is one of {}", KEYS.join(", "));
        }
        let env = match table.get("env") {
            None => BTreeMap::new(),
            Some(env) => {
                let one = |(name, value): (&String, &Value)| Some((name.clone(), value.as_str()?.to_owned()));
                env.as_object().and_then(|env| env.iter().map(one).collect()).context("`env` isn't a table of strings")?
            }
        };
        let no_default_features = match table.get("no-default-features") {
            None => false,
            Some(value) => value.as_bool().context("`no-default-features` isn't true or false")?,
        };
        let workspace = text(table, "workspace")?.unwrap_or_default();
        ensure!(
            std::path::Path::new(&workspace).components().all(|part| matches!(part, std::path::Component::Normal(_))),
            "`workspace` isn't a directory below the root's"
        );
        Ok(Set {
            name: name.clone(),
            target: text(table, "target")?,
            features: texts(table, "features")?,
            no_default_features,
            profile: text(table, "profile")?,
            cfg: texts(table, "cfg")?,
            env,
            workspace,
            ..Set::default()
        })
    };
    read().with_context(|| format!("the clippy set `{name}`"))
}

fn text(table: &Map<String, Value>, key: &str) -> anyhow::Result<Option<String>> {
    let Some(value) = table.get(key) else { return Ok(None) };
    let text = value.as_str().filter(|text| !text.is_empty());
    Ok(Some(text.with_context(|| format!("`{key}` isn't a string with something in it"))?.to_owned()))
}

fn texts(table: &Map<String, Value>, key: &str) -> anyhow::Result<Vec<String>> {
    let Some(value) = table.get(key) else { return Ok(Vec::new()) };
    let one = |text: &Value| text.as_str().filter(|text| !text.is_empty()).map(str::to_owned);
    let texts = value.as_array().and_then(|texts| texts.iter().map(one).collect());
    texts.with_context(|| format!("`{key}` isn't a list of strings"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn read(sets_: Value) -> Result<Vec<Set>, String> {
        sets(&json!({"one-unit": {"clippy": {"sets": sets_}}})).map_err(|e| format!("{e:#}"))
    }

    #[test]
    fn a_set_has_every_key_the_manifest_gives_it() {
        let all = json!({"name": "win", "target": "x86_64-pc-windows-msvc", "features": ["a", "b/c"], "no-default-features": true,
            "profile": "ci", "cfg": ["no_sdk"], "env": {"K": "v"}, "workspace": "tools/fuzz"});
        let expected = Set {
            name: "win".into(),
            target: Some("x86_64-pc-windows-msvc".into()),
            features: vec!["a".into(), "b/c".into()],
            no_default_features: true,
            profile: Some("ci".into()),
            cfg: vec!["no_sdk".into()],
            env: BTreeMap::from([("K".into(), "v".into())]),
            workspace: "tools/fuzz".into(),
            ..Set::default()
        };
        assert_eq!(read(json!([all, {"name": "host"}])), Ok(vec![expected, Set { name: "host".into(), ..Set::default() }]));
    }

    #[test]
    fn what_means_nothing_is_an_error() {
        for (sets, says) in [
            (json!([]), "no sets"),
            (json!("x"), "no sets"),
            (json!([1]), "isn't a table"),
            (json!([{"target": "x"}]), "no `name`"),
            (json!([{"name": "a"}, {"name": "a"}]), "two clippy sets are named `a`"),
            (json!([{"name": "a", "feature": ["x"]}]), "`feature` means nothing"),
            (json!([{"name": "a", "features": "x"}]), "`features` isn't a list"),
            (json!([{"name": "a", "features": ["x", 1]}]), "`features` isn't a list"),
            (json!([{"name": "a", "target": ""}]), "`target` isn't a string"),
            (json!([{"name": "a", "no-default-features": "yes"}]), "isn't true or false"),
            (json!([{"name": "a", "env": {"K": 1}}]), "`env` isn't a table"),
            (json!([{"name": "a", "workspace": "../x"}]), "`workspace` isn't a directory below"),
            (json!([{"name": "a", "workspace": "/x"}]), "`workspace` isn't a directory below"),
        ] {
            let why = read(sets.clone()).expect_err(&sets.to_string());
            assert!(why.contains(says), "{sets}: {why}");
        }
        assert!(sets(&json!({"one-unit": {"clippy": {"set": []}}})).is_err());
        assert!(sets(&Value::Null).is_err());
    }
}
