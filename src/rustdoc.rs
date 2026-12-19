//! `one-unit rustdoc`: the lints `cargo doc` reports, for the crates a change reaches, without its output.
//!
//! `cargo doc --no-deps` renders every crate's HTML into one directory, and each rustdoc takes a lock on `target/doc/.lock`
//! while it merges its part of the shared search index: on a large workspace the crates wait for each other with the CPU
//! idle. The check needs the lints, not the HTML. So the cargo this starts has `RUSTDOC` naming this binary and
//! [`WRAP_ENV`] set, and for each crate [`wrap`] runs rustdoc itself:
//!
//! - **No output, so no lock.** `--output-format json --emit=dep-info=<file>`: every link and doc comment is checked, so
//!   every lint runs, and nothing is written but the dep-info.
//! - **Both lint sets.** Once as cargo asked and once more with `--document-private-items`, at the same time: the second
//!   lints the docs of private items too. A diagnostic both report is printed once.
//! - **Reuse.** A crate that passed is recorded under a key of the toolchain, rustdoc's arguments and the bytes of each
//!   crate it was given, with every file and environment variable it read (its dep-info), and answers at once while
//!   they are the same, even when a checkout made every mtime new, which is all cargo looks at.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::Context;
use serde_json::Value;

/// The environment variable that makes `one-unit` act as `rustdoc` for cargo, set only on the cargo it starts.
pub(crate) const WRAP_ENV: &str = "ONE_UNIT_RUSTDOC_WRAPPER";

/// Bumped when what a record means changes, so older ones are never read.
const RECORD_VERSION: &str = "1";

/// Runs `cargo doc --no-deps` on `packages` with `extra` cargo arguments, as above. Whether it passed.
pub(crate) fn run(packages: &[String], extra: &[OsString]) -> anyhow::Result<bool> {
    let exe = std::env::current_exe().context("can't tell, can't find one-unit's own path")?;
    let mut cmd = crate::cargo();
    cmd.args(["doc", "--no-deps", "--keep-going"]);
    for package in packages {
        cmd.args(["-p", package]);
    }
    cmd.args(extra).env("RUSTDOC", exe).env(WRAP_ENV, "1").env("RUSTDOCFLAGS", "-D warnings");
    Ok(cmd.stdin(Stdio::null()).status().context("start cargo")?.success())
}

/// What `one-unit` does when cargo runs it as `rustdoc`; `None` when it isn't ([`WRAP_ENV`] is not set).
pub(crate) fn wrapper() -> Option<u8> {
    std::env::var_os(WRAP_ENV)?;
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let text: Option<Vec<String>> = args.iter().map(|a| a.to_str().map(str::to_owned)).collect();
    let code = match text {
        Some(text) if text.iter().any(|a| a == "--crate-name") => wrap(&text),
        // `rustdoc -vV`, and anything this doesn't know: the real one, as it was asked.
        _ => real(&args).status().map(|s| s.code().unwrap_or(1)).map_err(anyhow::Error::from),
    };
    Some(match code {
        Ok(code) => u8::try_from(code).unwrap_or(1),
        Err(error) => {
            crate::say(&format!("{error:#}"));
            2
        }
    })
}

/// The real rustdoc, without this wrapper's variable so nothing it starts is a wrapper too.
fn real(args: &[OsString]) -> Command {
    let mut rustdoc = Command::new("rustdoc");
    rustdoc.args(args).env_remove(WRAP_ENV).stdin(Stdio::null());
    rustdoc
}

/// How one `rustdoc` ended.
struct Pass {
    code: i32,
    stdout: String,
    stderr: String,
}

/// One crate: its lints in both sets, or the record that it passed.
fn wrap(args: &[String]) -> anyhow::Result<i32> {
    let cache = out_dir(args).and_then(|out| out.parent().map(|dir| dir.join("one-unit-rustdoc")));
    let version = String::from_utf8_lossy(&real(&[OsString::from("-vV")]).output().context("start rustdoc")?.stdout).into_owned();
    let key = key(args, &version);
    if let Some(cache) = &cache
        && fresh(&cache.join(&key))
    {
        return Ok(0);
    }
    if let Some(dir) = &cache {
        std::fs::create_dir_all(dir).with_context(|| format!("can't tell, can't create {}", dir.display()))?;
    }
    let scratch = |name: &str| cache.as_ref().map(|dir| dir.join(format!("scratch-{key}-{name}")));
    let depfile = scratch("plain.d");
    let private = args.iter().any(|a| a == "--document-private-items");
    let died = || anyhow::anyhow!("a rustdoc thread panicked");
    let (plain, with_private) = std::thread::scope(|scope| {
        let one = scope.spawn(|| one_pass(args, scratch("plain").as_deref(), depfile.as_deref(), false));
        let two = (!private).then(|| scope.spawn(|| one_pass(args, scratch("private").as_deref(), None, true)));
        (one.join().unwrap_or_else(|_| Err(died())), two.map(|t| t.join().unwrap_or_else(|_| Err(died()))))
    });
    let (plain, with_private) = (plain?, with_private.transpose()?);
    for name in ["plain", "private"] {
        if let Some(dir) = scratch(name) {
            drop(std::fs::remove_dir_all(dir));
        }
    }
    let passes: Vec<&Pass> = std::iter::once(&plain).chain(with_private.as_ref()).collect();
    let (stdout, stderr) = merge(&passes);
    print!("{stdout}");
    eprint!("{stderr}");
    let code = passes.iter().map(|p| p.code).find(|c| *c != 0).unwrap_or(0);
    if code == 0
        && let (Some(cache), Some(depfile)) = (&cache, &depfile)
    {
        // A record that can't be written only means the next run lints this crate again.
        drop(record(&cache.join(&key), depfile));
        drop(std::fs::remove_file(depfile));
    }
    Ok(code)
}

/// The directory cargo gave rustdoc for its HTML.
fn out_dir(args: &[String]) -> Option<PathBuf> {
    let at = args.iter().position(|a| a == "-o" || a == "--out-dir")?;
    args.get(at.checked_add(1)?).map(PathBuf::from)
}

/// rustdoc's arguments for one pass: cargo's, with the output elsewhere and nothing rendered.
fn pass_args(args: &[String], out: Option<&Path>, depfile: Option<&Path>, private: bool) -> Vec<String> {
    let mut given = Vec::with_capacity(args.len() + 8);
    let mut skip = false;
    for arg in args {
        if std::mem::take(&mut skip) {
            continue;
        }
        if arg == "-o" || arg == "--out-dir" {
            skip = true;
        } else {
            given.push(arg.clone());
        }
    }
    given.extend(["-Zunstable-options", "--output-format", "json"].map(str::to_owned));
    // With only dep-info to emit, rustdoc still checks everything and writes nothing else.
    given.push(match depfile {
        Some(file) => format!("--emit=dep-info={}", file.display()),
        None => "--emit=dep-info=/dev/null".to_owned(),
    });
    if let Some(out) = out {
        given.extend(["-o".to_owned(), out.display().to_string()]);
    }
    if private {
        given.push("--document-private-items".to_owned());
    }
    given
}

fn one_pass(args: &[String], out: Option<&Path>, depfile: Option<&Path>, private: bool) -> anyhow::Result<Pass> {
    let given: Vec<OsString> = pass_args(args, out, depfile, private).into_iter().map(OsString::from).collect();
    // Flags that aren't stable, on the stable toolchain the repository pins.
    let out = real(&given).env("RUSTC_BOOTSTRAP", "1").output().context("start rustdoc")?;
    Ok(Pass {
        code: out.status.code().unwrap_or(1),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    })
}

/// What a diagnostic is, for printing it once: its lint (or message) and where it points.
fn identity(line: &str) -> Option<(String, String)> {
    let diagnostic: Value = serde_json::from_str(line).ok()?;
    let message = diagnostic.get("message")?.as_str()?;
    diagnostic.get("level")?;
    let code = diagnostic.pointer("/code/code").and_then(Value::as_str).unwrap_or(message);
    let spans = diagnostic.get("spans").and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
    let primary: Vec<String> = spans
        .iter()
        .filter(|s| s.get("is_primary").and_then(Value::as_bool).unwrap_or(false))
        .map(|s| format!("{}:{}:{}", s["file_name"].as_str().unwrap_or(""), s["byte_start"], s["byte_end"]))
        .collect();
    Some((code.to_owned(), primary.join(",")))
}

/// Whether `line` is rustc's closing count (`aborting due to 3 previous errors`, `5 warnings emitted`), which the merged
/// output says once.
fn is_count(line: &str) -> bool {
    let Ok(diagnostic) = serde_json::from_str::<Value>(line) else { return false };
    let spans = diagnostic.get("spans").and_then(Value::as_array).is_some_and(Vec::is_empty);
    let message = diagnostic.get("message").and_then(Value::as_str).unwrap_or("");
    spans
        && diagnostic.pointer("/code/code").is_none_or(Value::is_null)
        && (message.starts_with("aborting due to ") || message.ends_with(" emitted"))
}

/// The passes' output as one: each line once (a diagnostic once however each pass worded it), the first pass's first, and
/// one count of the errors at the end.
fn merge(passes: &[&Pass]) -> (String, String) {
    let mut seen = std::collections::BTreeSet::new();
    let mut stdout = String::new();
    for line in passes.iter().flat_map(|p| p.stdout.lines()) {
        if seen.insert(line.to_owned()) {
            stdout.push_str(line);
            stdout.push('\n');
        }
    }
    let mut stderr = String::new();
    let mut errors = 0_usize;
    for line in passes.iter().flat_map(|p| p.stderr.lines()) {
        if is_count(line) {
            continue;
        }
        let new = match identity(line) {
            Some((code, at)) => seen.insert(format!("{code}\0{at}")),
            None => seen.insert(line.to_owned()),
        };
        if new {
            if serde_json::from_str::<Value>(line).is_ok_and(|d| d.get("level").and_then(Value::as_str) == Some("error")) {
                errors += 1;
            }
            stderr.push_str(line);
            stderr.push('\n');
        }
    }
    if errors > 0 {
        let message = format!("aborting due to {errors} previous error{}", if errors == 1 { "" } else { "s" });
        let count = serde_json::json!({
            "$message_type": "diagnostic",
            "message": message,
            "code": null,
            "level": "error",
            "spans": [],
            "children": [],
            "rendered": format!("error: {message}\n\n"),
        });
        stderr.push_str(&count.to_string());
        stderr.push('\n');
    }
    (stdout, stderr)
}

/// 128 bits of two `SipHash` runs over `bytes`: a cache key, never a defense. A collision costs a crate its lint once, and the
/// two runs differ in their first byte.
fn digest(bytes: &[u8]) -> String {
    let run = |salt: u8| {
        let mut hasher = DefaultHasher::new();
        salt.hash(&mut hasher);
        bytes.hash(&mut hasher);
        hasher.finish()
    };
    format!("{:016x}{:016x}", run(0), run(1))
}

/// The digest of a file's bytes, or `None` when it can't be read.
fn hash_file(path: &Path) -> Option<String> {
    std::fs::read(path).ok().map(|bytes| digest(&bytes))
}

/// The key of a crate's passing record: the toolchain and this version, rustdoc's arguments but where it writes and where
/// it looks (`-o`, `-L`), and for each `--extern` the crate's name and the bytes of the file it names, since cargo's file
/// names say which build it is, not what it holds.
fn key(args: &[String], toolchain: &str) -> String {
    let mut all = Vec::new();
    let mut part = |text: &str| {
        all.extend_from_slice(text.as_bytes());
        all.push(0);
    };
    part(RECORD_VERSION);
    part(env!("CARGO_PKG_VERSION"));
    part(toolchain);
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "-o" | "--out-dir" | "-L" => {
                rest.next();
            }
            "--extern" => {
                let given = rest.next().map_or("", String::as_str);
                match given.split_once('=') {
                    Some((name, path)) => {
                        part(name);
                        part(&hash_file(Path::new(path)).unwrap_or_else(|| "missing".to_owned()));
                    }
                    None => part(given),
                }
            }
            joined if joined.starts_with("-L") || (joined.starts_with("-o") && joined.len() > 2) => {}
            other => part(other),
        }
    }
    digest(&all)
}

/// Writes the files and environment variables the crate read, with what they held.
fn record(path: &Path, depfile: &Path) -> anyhow::Result<()> {
    let text = std::fs::read_to_string(depfile).context("read rustdoc's dep-info")?;
    let (files, env) = parse_depfile(&text);
    let mut hashes = BTreeMap::new();
    for file in files {
        let hash = hash_file(Path::new(&file)).with_context(|| format!("{file} was read and can't be hashed"))?;
        hashes.insert(file, Value::from(hash));
    }
    let temp = path.with_extension(format!("{}.tmp", std::process::id()));
    std::fs::write(&temp, serde_json::json!({ "files": hashes, "env": env }).to_string()).context("write the record")?;
    std::fs::rename(&temp, path).context("keep the record")?;
    Ok(())
}

/// Whether a record exists and everything it names is as it was.
fn fresh(path: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(path) else { return false };
    let Ok(record) = serde_json::from_str::<Value>(&text) else { return false };
    let (Some(files), Some(env)) = (record.get("files").and_then(Value::as_object), record.get("env").and_then(Value::as_object)) else {
        return false;
    };
    files.iter().all(|(file, hash)| hash.as_str().is_some_and(|hash| hash_file(Path::new(file)).as_deref() == Some(hash)))
        && env.iter().all(|(name, value)| std::env::var(name).ok().as_deref() == value.as_str())
}

/// A Makefile dep-info as rustc writes it: `target: file file ...` (a space in a name as `\ `), a line `file:` for each,
/// and `# env-dep:NAME=value` for each variable the crate read (without `=value` when it was not set).
fn parse_depfile(text: &str) -> (Vec<String>, BTreeMap<String, Value>) {
    let mut files = Vec::new();
    let mut env = BTreeMap::new();
    for line in text.lines() {
        if let Some(var) = line.strip_prefix("# env-dep:") {
            match var.split_once('=') {
                Some((name, value)) => env.insert(name.to_owned(), Value::from(value)),
                None => env.insert(var.to_owned(), Value::Null),
            };
        } else if files.is_empty()
            && let Some((_, deps)) = line.split_once(": ")
        {
            let mut current = String::new();
            let mut chars = deps.chars().peekable();
            while let Some(c) = chars.next() {
                match c {
                    '\\' if chars.peek() == Some(&' ') => {
                        current.push(' ');
                        chars.next();
                    }
                    ' ' if !current.is_empty() => files.push(std::mem::take(&mut current)),
                    ' ' => {}
                    c => current.push(c),
                }
            }
            if !current.is_empty() {
                files.push(current);
            }
        }
    }
    (files, env)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn diagnostic(level: &str, code: &str, start: u32, message: &str) -> String {
        serde_json::json!({
            "message": message,
            "code": {"code": code, "explanation": null},
            "level": level,
            "spans": [{"file_name": "src/lib.rs", "byte_start": start, "byte_end": start + 3, "is_primary": true}],
            "children": [],
            "rendered": format!("{level}: {message}\n"),
        })
        .to_string()
    }

    fn pass_with(code: i32, lines: &[String]) -> Pass {
        Pass { code, stdout: String::new(), stderr: lines.iter().flat_map(|l| [l.as_str(), "\n"]).collect() }
    }

    #[test]
    fn a_diagnostic_both_passes_report_is_printed_once_and_a_private_only_one_is_kept() {
        let link = diagnostic("error", "rustdoc::private_intra_doc_links", 10, "links to private item `A`");
        let link_private = diagnostic("error", "rustdoc::private_intra_doc_links", 10, "links to private item `A` (worded again)");
        let html = diagnostic("error", "rustdoc::invalid_html_tags", 40, "unclosed HTML tag `b`");
        let count = r#"{"message":"aborting due to 1 previous error","code":null,"level":"error","spans":[],"children":[],"rendered":"x"}"#;
        let plain = pass_with(1, &[link.clone(), count.to_owned()]);
        let private = pass_with(1, &[link_private, html.clone(), count.to_owned()]);
        let (_, stderr) = merge(&[&plain, &private]);
        let lines: Vec<&str> = stderr.lines().collect();
        assert_eq!(lines.len(), 3, "{stderr}");
        assert_eq!(lines[0], link, "the first pass's wording stays");
        assert_eq!(lines[1], html);
        assert!(lines[2].contains("aborting due to 2 previous errors"), "{}", lines[2]);
    }

    #[test]
    fn two_lints_at_one_place_or_one_lint_in_two_places_are_two_diagnostics() {
        let a = diagnostic("error", "rustdoc::bare_urls", 1, "a");
        let b = diagnostic("error", "rustdoc::bare_urls", 9, "a");
        let c = diagnostic("error", "rustdoc::invalid_html_tags", 1, "a");
        let (_, stderr) = merge(&[&pass_with(1, &[a, b, c])]);
        assert_eq!(stderr.lines().count(), 4, "{stderr}");
    }

    #[test]
    fn a_clean_run_says_nothing_and_lines_that_are_not_diagnostics_pass_once() {
        let note = r#"{"artifact":"a.json","emit":"metadata"}"#.to_owned();
        let (_, stderr) = merge(&[&pass_with(0, std::slice::from_ref(&note)), &pass_with(0, std::slice::from_ref(&note))]);
        assert_eq!(stderr, format!("{note}\n"));
        assert_eq!(merge(&[&pass_with(0, &[])]), (String::new(), String::new()));
    }

    #[test]
    fn a_pass_writes_nothing_and_checks_everything() {
        let args: Vec<String> =
            ["--edition=2024", "--crate-name", "a", "src/lib.rs", "-o", "/t/doc", "-L", "dependency=/t/deps", "--cfg", "x"]
                .map(str::to_owned)
                .to_vec();
        let plain = pass_args(&args, Some(Path::new("/t/one-unit-rustdoc/s")), Some(Path::new("/t/s.d")), false);
        assert_eq!(plain.iter().filter(|a| *a == "-o").count(), 1);
        assert!(!plain.contains(&"/t/doc".to_owned()), "{plain:?}");
        assert!(plain.contains(&"--emit=dep-info=/t/s.d".to_owned()) && plain.contains(&"json".to_owned()), "{plain:?}");
        assert!(!plain.contains(&"--document-private-items".to_owned()));
        assert!(plain.contains(&"dependency=/t/deps".to_owned()), "-L stays, the dependencies are looked for there");
        let private = pass_args(&args, None, None, true);
        assert!(private.contains(&"--document-private-items".to_owned()) && !private.contains(&"-o".to_owned()), "{private:?}");
    }

    #[test]
    fn the_key_follows_what_rustdoc_reads_not_where_it_writes_or_looks() {
        let args = |out: &str, deps: &str| -> Vec<String> {
            ["--crate-name", "a", "-o", out, "-L", deps, "--extern", "b=/t/deps/libb.rmeta", "--cfg", "x"].map(str::to_owned).to_vec()
        };
        let base = key(&args("/t/doc", "dependency=/t/deps"), "rustdoc 1");
        assert_eq!(base, key(&args("/u/doc", "dependency=/u/deps"), "rustdoc 1"));
        assert_ne!(base, key(&args("/t/doc", "dependency=/t/deps"), "rustdoc 2"), "the toolchain");
        let mut cfg = args("/t/doc", "dependency=/t/deps");
        cfg.pop();
        cfg.push("y".to_owned());
        assert_ne!(base, key(&cfg, "rustdoc 1"), "a flag");
        // What a dependency holds, and a record's life, are `tests/cli.rs`'s: they need files.
    }

    #[test]
    fn dep_info_names_the_files_and_variables_a_crate_read() {
        let text =
            "/t/a.json: src/lib.rs src/my\\ mod.rs\n\nsrc/lib.rs:\nsrc/my\\ mod.rs:\n# env-dep:CARGO_PKG_NAME=a\n# env-dep:UNSET_ONE\n";
        let (files, env) = parse_depfile(text);
        assert_eq!(files, ["src/lib.rs", "src/my mod.rs"]);
        assert_eq!(env.get("CARGO_PKG_NAME"), Some(&Value::from("a")));
        assert_eq!(env.get("UNSET_ONE"), Some(&Value::Null));
    }
}
