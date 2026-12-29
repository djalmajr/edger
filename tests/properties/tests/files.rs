//! What a version directory has, and what its files name, never reaches what is
//! outside of it. The judge is the operating system, which follows the real links.
#![cfg(unix)]

use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use edger_core::{create_worker_ref, parse_worker_config, WorkerManifest};
use edger_isolation::refuse_outside_links;
use edger_isolation::static_spa::serve_static_spa;
use edger_isolation::workerd::{check_workerd_app, WorkerdApp, WorkerdFiles};
use serde_json::{json, Map, Value};
use tear_pbt::prelude::*;

const FILES: [&str; 8] = [
    "version/index.html",
    "version/manifest.yaml",
    "version/w.js",
    "version/a/index.html",
    "version/a/w.js",
    "version/a/b/w.js",
    "outside/index.html",
    "outside/w.js",
];

/// A link of the version: its folder, its name, and where it points, from the
/// volume when it is absolute.
#[derive(Clone, Debug)]
struct Link {
    folder: &'static str,
    name: &'static str,
    absolute: bool,
    target: String,
}

/// A link of the version, as `ln -s target folder/name` makes it.
fn to(folder: &'static str, name: &'static str, target: &str) -> Link {
    Link {
        folder,
        name,
        absolute: false,
        target: target.into(),
    }
}

fn words(more: &[&'static str]) -> Gen<&'static str> {
    let mut words = vec![
        "..",
        "..",
        ".",
        "a",
        "a",
        "b",
        "w.js",
        "l",
        "m",
        "index.html",
    ];
    words.extend(more);
    gens::constant_from(words)
}

fn link() -> Gen<Link> {
    let part = gens::constant_from(vec![
        "a",
        "a",
        "a/b",
        "l",
        "m",
        "b",
        "w.js",
        "l/w.js",
        "m/w.js",
        "l/..",
        "m/..",
        "a/..",
        "version",
        "version",
        "outside",
        "outside/w.js",
        "missing",
        ".",
    ]);
    gens::tuple((
        gens::constant_from(vec!["", "a", "a/b"]),
        gens::constant_from(vec!["l", "m", "b"]),
        gens::bool_with_prob(0.2),
        gens::usize_range(0..=4),
        gens::vec(part, 0..=2),
    ))
    .map(|(folder, name, absolute, climbs, parts)| {
        let mut target = vec![".."; if absolute { 0 } else { climbs }];
        target.extend(parts);
        if target.is_empty() {
            target.push(".");
        }
        Link {
            folder,
            name,
            absolute,
            target: target.join("/"),
        }
    })
}

struct Volume(tempfile::TempDir);

impl Volume {
    /// Each file has its own place as its content.
    fn new(links: &[Link]) -> Self {
        let volume = tempfile::tempdir().unwrap();
        for file in FILES {
            let path = volume.path().join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, file).unwrap();
        }
        for link in links {
            let target = if link.absolute {
                volume.path().join(&link.target)
            } else {
                PathBuf::from(&link.target)
            };
            // A place that is taken keeps what it has.
            let _ = symlink(
                target,
                volume
                    .path()
                    .join("version")
                    .join(link.folder)
                    .join(link.name),
            );
        }
        Self(volume)
    }

    /// The version, links followed.
    fn version(&self) -> PathBuf {
        self.0.path().join("version").canonicalize().unwrap()
    }
}

/// Every link below `folder`, without going through any.
fn links_below(folder: &Path, found: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(folder).unwrap() {
        let entry = entry.unwrap();
        let kind = entry.file_type().unwrap();
        if kind.is_symlink() {
            found.push(entry.path());
        } else if kind.is_dir() {
            links_below(&entry.path(), found);
        }
    }
}

/// Where a link ends, also when nothing is there: the folder of the last name is
/// the one that the system finds. `None` for a cycle and without that folder.
fn end_of(link: &Path) -> Option<PathBuf> {
    let mut at = link.to_path_buf();
    for _ in 0..40 {
        if let Ok(end) = at.canonicalize() {
            return Some(end);
        }
        let folder = at.parent()?;
        at = match fs::read_link(&at) {
            Ok(target) => folder.join(target),
            Err(_) => return Some(folder.canonicalize().ok()?.join(at.file_name()?)),
        };
    }
    None
}

/// An app does not start with a link that ends outside, however many links are on
/// the way and even if nothing is there, and starts when all of them end inside.
#[tear_pbt::test(runs = 1_000)]
fn a_link_that_leaves_the_version_is_always_seen() {
    property(gens::vec(link(), 1..=4), |cx, links| {
        let volume = Volume::new(&links);
        let version = volume.version();
        let mut found = Vec::new();
        links_below(&version, &mut found);
        let ends: Vec<_> = found.iter().map(|link| end_of(link)).collect();
        let leaves = ends.iter().flatten().any(|end| !end.starts_with(&version));
        let all_inside = !leaves && ends.iter().all(Option::is_some);
        let broken = ends.iter().flatten().any(|end| !end.exists());
        if leaves {
            cx.collect(if broken { "leaves, broken" } else { "leaves" });
        }
        if all_inside {
            cx.collect(if broken { "inside, broken" } else { "inside" });
        }
        let accepted = refuse_outside_links(&version).is_ok();
        prop_assert!(!(leaves && accepted), "accepted");
        prop_assert!(!all_inside || accepted, "refused");
    })
    .cover("leaves", 5.0)
    .cover("leaves, broken", 2.0)
    .cover("inside", 5.0)
    .cover("inside, broken", 2.0)
    .check();
}

/// A visit to a static app only gets files of the folder that it publishes.
#[tear_pbt::test(runs = 1_000)]
fn a_static_app_only_answers_with_its_own_files() {
    let pieces = gens::vec(
        words(&[
            "/",
            "%2e%2e",
            "\\",
            "outside",
            "manifest.yaml",
            "b",
            "l",
            "m",
            "%2f",
        ]),
        0..=4,
    );
    let there = gens::constant_from(vec![
        "w.js",
        "a/w.js",
        "b/w.js",
        "a/b/w.js",
        "l",
        "l/w.js",
        "m/w.js",
        "a/l/w.js",
        "b/m/w.js",
        "l/m",
        "manifest.yaml",
    ]);
    let start = gens::constant_from(vec!["/", "/", "", "//"]);
    let separator = gens::constant_from(vec!["/", "/", "/", ""]);
    let any = gens::tuple((pieces, separator)).map(|(pieces, separator)| pieces.join(separator));
    let path = gens::tuple((start, gens::one_of([any, there.map(String::from)])))
        .map(|(start, path)| format!("{start}{path}"));
    let public = gens::constant_from(vec!["", "a/"]);
    property(
        gens::tuple((gens::vec(link(), 0..=3), public, path)),
        |cx, (links, public, path)| {
            let volume = Volume::new(&links);
            let mut config = parse_worker_config(&WorkerManifest {
                entrypoint: Some(format!("{public}index.html")),
                ..Default::default()
            });
            config.worker_dir = Some(volume.version());
            let Ok(answer) = serve_static_spa(&path, None, &config) else {
                cx.collect("refused");
                let folder = volume.version().join(public);
                let mut at = folder.clone();
                let stays = path.split('/').filter(|name| !name.is_empty()).all(|name| {
                    at.push(name);
                    name != ".." && end_of(&at).is_some_and(|end| end.starts_with(&folder))
                });
                prop_assert!(!stays, "refused, and nothing on the way leaves");
                return;
            };
            let body = String::from_utf8(answer.body.unwrap().to_vec()).unwrap();
            if !body.ends_with("index.html") {
                cx.collect("a file");
            }
            prop_assert!(body.starts_with(&format!("version/{public}")), "{body}");
        },
    )
    // Out of the public folder, and still in the version.
    .example((vec![to("a", "l", "../w.js")], "a/", "l".into()))
    .cover("a file", 3.0)
    .check();
}

/// The version as workerd would run it, with its configuration in `place`.
fn check(version: &Path, place: Option<&str>, config: &Value) -> Result<WorkerdApp, String> {
    let file = version.join(place.unwrap_or("wrangler.json"));
    fs::write(&file, config.to_string()).unwrap();
    let mut manifest = json!({ "name": "app", "version": "1.0.0" });
    if let Some(place) = place {
        manifest["wranglerConfig"] = place.into();
    }
    let manifest: WorkerManifest = serde_json::from_value(manifest).unwrap();
    let worker = create_worker_ref(version.to_path_buf(), manifest).unwrap();
    let app = check_workerd_app(
        &worker.dir,
        &worker.kind,
        &worker.config,
        WorkerdFiles::Present,
    );
    fs::remove_file(file).unwrap();
    app.map(Option::unwrap).map_err(|err| err.message)
}

fn wrangler(main: &str) -> Value {
    json!({ "main": main, "compatibility_date": "2026-12-01", "no_bundle": true })
}

fn declared_path() -> Gen<String> {
    let any = gens::tuple((
        gens::bool_with_prob(0.05),
        gens::vec(words(&["outside", "version"]), 1..=5),
        gens::bool_with_prob(0.7),
    ))
    .map(|(absolute, mut parts, file)| {
        if file {
            parts.push("w.js");
        }
        format!("{}{}", if absolute { "/" } else { "" }, parts.join("/"))
    });
    let through_a_link = gens::constant_from(vec![
        "l",
        "l/w.js",
        "m/w.js",
        "a/l",
        "a/l/w.js",
        "../l/w.js",
        "../a/m/w.js",
        "../../l/w.js",
    ]);
    gens::one_of([any, through_a_link.map(String::from)])
}

/// The path of `declared` from the root of the version, read as an address: `..`
/// takes the name before it away, whatever that name is on the disk.
fn from_the_root(folder: &str, declared: &str) -> Option<String> {
    let folder = url::Url::parse(&format!("http://t/version/{folder}")).unwrap();
    let path = folder.join(declared).unwrap().path().to_string();
    let path = path.strip_prefix("/version/")?;
    Some(path.trim_end_matches('/').to_string())
}

/// Whether `declared` goes above the version at any point, even if it comes back.
fn climbs_out(folder: &str, declared: &str) -> bool {
    let mut depth = folder.matches('/').count();
    declared.split('/').any(|part| {
        match part {
            "." => {}
            ".." if depth == 0 => return true,
            ".." => depth -= 1,
            _ => depth += 1,
        }
        false
    })
}

/// However the path of the main file is written, and wherever the configuration
/// is, the app is the one with the plain path of that file, inside the version.
#[tear_pbt::test(runs = 1_000)]
fn the_main_file_is_the_one_that_its_path_names() {
    let folder = gens::constant_from(vec!["", "a/", "a/b/"]);
    property(
        gens::tuple((gens::vec(link(), 0..=2), folder, declared_path())),
        |cx, (links, folder, main)| {
            // A link in the place of a folder would move the configuration.
            let links: Vec<_> = links.into_iter().filter(|link| link.name != "b").collect();
            let volume = Volume::new(&links);
            let version = volume.version();
            let place = format!("{folder}wrangler.json");
            let declared = (!folder.is_empty()).then_some(place.as_str());
            let end = from_the_root(folder, &main)
                .and_then(|path| version.join(path).canonicalize().ok())
                .filter(|end| end.starts_with(&version) && end.is_file());
            let leaves = main.starts_with('/') || climbs_out(folder, &main);
            let read = check(&version, declared, &wrangler(&main));
            let Some(end) = end.filter(|_| !leaves) else {
                prop_assert!(
                    read.is_err(),
                    "accepted, and it is not a file of the version"
                );
                return;
            };
            cx.collect("accepted");
            let plain = end.strip_prefix(&version).unwrap().to_str().unwrap();
            let same = check(&version, None, &wrangler(plain)).unwrap();
            prop_assert!(read.is_ok(), "{read:?}");
            let read = read.unwrap();
            // Only the place is as it was written, links included.
            let place = read.main_place();
            prop_assert!(place.starts_with(&version), "{read:?}");
            prop_assert!(place.canonicalize().is_ok_and(|to| to == end), "{read:?}");
            let without_place = |app: &WorkerdApp| {
                let place = format!("main_place: {:?}", app.main_place());
                format!("{app:?}").replacen(&place, "", 1)
            };
            prop_assert!(without_place(&read) == without_place(&same), "{read:?}");
        },
    )
    .example((vec![to("", "l", "../outside")], "", "l/w.js".into()))
    .example((vec![], "", "../version/w.js".into()))
    .example((vec![], "a/", "b/../../w.js".into()))
    .example((vec![to("a", "l", "../../outside/w.js")], "a/", "l".into()))
    .cover("accepted", 5.0)
    .check();
}

/// Everything that can be read below `folder`, links followed while they stay in
/// the version.
fn public_files(version: &Path, folder: PathBuf, found: &mut BTreeSet<PathBuf>) {
    if !found.insert(folder.clone()) || !folder.is_dir() {
        return;
    }
    for entry in fs::read_dir(folder).unwrap() {
        if let Ok(end) = entry.unwrap().path().canonicalize() {
            if end.starts_with(version) {
                public_files(version, end, found);
            }
        }
    }
}

/// No visitor can read the code nor the configuration of an app, whatever links
/// its public folder has.
#[tear_pbt::test(runs = 1_000)]
fn the_public_folder_never_has_the_code_or_the_configuration() {
    let folder = gens::constant_from(vec!["", "p/", "p/q/"]);
    let public = gens::constant_from(vec!["p", "p/q", "p/r", ".", "a", "a/b"]);
    let main = gens::constant_from(vec!["w.js", "a/w.js", "p/w.js", "p/q/w.js", "a/b/w.js"]);
    let place = gens::constant_from(vec!["p/l", "p/q/l", "p/r/l", "p/r/m"]);
    let target = gens::constant_from(vec![
        "..",
        "../..",
        "../../a",
        "../a",
        "../q",
        "../r",
        "../a/b",
        "../../w.js",
        "../w.js",
        "m",
        "../../p",
        "../../manifest.yaml",
        "../wrangler.json",
    ]);
    let links = gens::vec(gens::tuple((place, target)), 0..=3);
    property(
        gens::tuple((folder, public, main, links)),
        |cx, (folder, public, main, links)| {
            let volume = Volume::new(&[]);
            let version = volume.version();
            for file in ["p/w.js", "p/q/w.js", "p/r/page.html"] {
                fs::create_dir_all(version.join(file).parent().unwrap()).unwrap();
                fs::write(version.join(file), "").unwrap();
            }
            for (place, target) in links {
                let _ = symlink(target, version.join(place));
            }
            let place = format!("{folder}wrangler.json");
            // From the folder of the configuration to the root.
            let up = "../".repeat(folder.matches('/').count());
            let mut config = wrangler(&format!("{up}{main}"));
            config["assets"] = json!({ "directory": format!("{up}{public}") });
            let declared = (!folder.is_empty()).then_some(place.as_str());
            let accepted = check(&version, declared, &config).is_ok();

            fs::write(version.join(&place), "").unwrap();
            let mut found = BTreeSet::new();
            public_files(
                &version,
                version.join(public).canonicalize().unwrap(),
                &mut found,
            );
            let private = [main, "manifest.yaml", &place]
                .iter()
                .any(|file| found.contains(&version.join(file)));
            if accepted {
                cx.collect("accepted");
            }
            if private {
                cx.collect("refused");
            }
            prop_assert_eq!(&accepted, &!private);
        },
    )
    .cover("accepted", 5.0)
    .cover("refused", 5.0)
    .check();
}

/// What may be between two parts of a configuration with comments.
fn space() -> Gen<&'static str> {
    gens::constant_from(vec![
        "",
        "",
        " ",
        "\n",
        "\t\r\n",
        "/**/",
        "// x\n",
        "// \" } , /*\n",
        "/* , } \" // */",
        "/* * / **/",
        "/*\n*/",
        "//\r\n",
        "// ü\n",
    ])
}

fn text() -> Gen<String> {
    let piece = gens::constant_from(vec![
        "//", "/*", "*/", "/", "*", "\\", "\"", ",", ",}", ",]", "}", "ü", "\n", "x", " ",
    ]);
    gens::vec(piece, 0..=5).map(|pieces| pieces.concat())
}

fn value() -> Gen<Value> {
    let leaf = gens::one_of([
        text().map(Value::from),
        gens::constant_from(vec![json!(null), json!(true), json!(-1.5), json!(0)]),
    ]);
    gens::recursive_with_depth(leaf, 2, |inner| {
        let fields = gens::vec(gens::tuple((text(), inner.clone())), 0..=3);
        gens::one_of([
            gens::vec(inner, 0..=3).map(Value::from),
            fields.map(|fields| Value::Object(fields.into_iter().collect())),
        ])
    })
}

/// Writes `value` with one of `spaces` between every two parts, and with a comma
/// after the last item when `comma` says so.
struct Writer<'a> {
    spaces: std::iter::Cycle<std::slice::Iter<'a, &'static str>>,
    commas: std::iter::Cycle<std::slice::Iter<'a, bool>>,
    out: String,
}

impl Writer<'_> {
    fn part(&mut self, text: &str) {
        self.out.push_str(self.spaces.next().unwrap());
        self.out.push_str(text);
        self.out.push_str(self.spaces.next().unwrap());
    }

    fn list<T>(&mut self, ends: [&str; 2], items: Vec<T>, write: impl Fn(&mut Self, T)) {
        self.part(ends[0]);
        let last = items.len();
        for (at, item) in items.into_iter().enumerate() {
            write(self, item);
            if at + 1 < last || *self.commas.next().unwrap() {
                self.part(",");
            }
        }
        self.part(ends[1]);
    }

    fn value(&mut self, value: &Value) {
        match value {
            Value::Array(items) => {
                self.list(["[", "]"], items.iter().collect(), Self::value);
            }
            Value::Object(fields) => {
                self.list(["{", "}"], fields.iter().collect(), |out, (key, value)| {
                    out.part(&Value::from(key.as_str()).to_string());
                    out.part(":");
                    out.value(value);
                });
            }
            _ => self.part(&value.to_string()),
        }
    }
}

/// Comments and commas after the last item change nothing in a configuration, and
/// what looks like them inside a text is kept.
#[tear_pbt::test(runs = 1_000)]
fn comments_do_not_change_the_configuration() {
    property(
        gens::tuple((
            value(),
            gens::vec(space(), 1..=12),
            gens::vec(gens::bool(), 1..=4),
        )),
        |_cx, (value, spaces, commas)| {
            let volume = Volume::new(&[]);
            let version = volume.version();
            let mut config = wrangler("w.js");
            let mut vars = Map::new();
            vars.insert("VALUE".into(), value);
            config["vars"] = vars.into();
            let plain = check(&version, None, &config).unwrap();

            let mut writer = Writer {
                spaces: spaces.iter().cycle(),
                commas: commas.iter().cycle(),
                out: String::new(),
            };
            writer.value(&config);
            fs::write(version.join("wrangler.jsonc"), &writer.out).unwrap();
            let manifest: WorkerManifest =
                serde_json::from_value(json!({ "name": "app" })).unwrap();
            let worker = create_worker_ref(version.clone(), manifest).unwrap();
            let read = check_workerd_app(
                &worker.dir,
                &worker.kind,
                &worker.config,
                WorkerdFiles::Present,
            );
            match read {
                Ok(Some(app)) => prop_assert!(app == plain, "{}", writer.out),
                Ok(None) => prop_assert!(false, "nothing was read"),
                Err(err) => prop_assert!(false, "{}: {}", err.message, writer.out),
            }
        },
    )
    .check();
}
