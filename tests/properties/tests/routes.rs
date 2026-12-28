//! Which app answers a path, whatever the text of the path and of the `base`.

use edger_core::WorkerManifest;
use edger_orchestrator::{resolve_route, ManifestIndex, PathParser, ResolvedRoute};
use tear_pbt::prelude::*;

const CONSOLE: [&str; 2] = ["cpanel", "webide"];

fn app(name: &str, version: &str, base: Option<&str>) -> WorkerManifest {
    WorkerManifest {
        name: name.into(),
        version: Some(version.into()),
        base: base.map(String::from),
        ..Default::default()
    }
}

fn index(apps: Vec<WorkerManifest>) -> ManifestIndex {
    let mut index = ManifestIndex::new();
    for app in apps {
        let directory = format!("/apps/{}@{}", app.name, app.version.as_ref().unwrap());
        index.insert(directory.into(), app).unwrap();
    }
    index
}

/// The name of the user app that answers by its `base`.
fn answers_by_base(index: &ManifestIndex, path: &str) -> Option<String> {
    match resolve_route(path, None, index) {
        Ok(ResolvedRoute::PluginBase { worker, .. }) => Some(worker.name),
        _ => None,
    }
}

/// Paths made of what a browser, a proxy or the router reads in another way than
/// it is written.
fn path() -> Gen<String> {
    let piece = gens::constant_from(vec![
        "/", "/", "//", ".", "..", "%2e", "%2E%2e", "\\", "%2f", "%5c", "%252f", "@", "@1.0.0",
        "cpanel", "webide", "%63panel", "cpanel@", "Cpanel", "api", "health", "x", " ", "?", "#",
    ]);
    gens::vec(piece, 0..=6).map(|pieces| pieces.concat())
}

fn address(path: &str) -> String {
    let slash = if path.starts_with('/') { "" } else { "/" };
    format!("http://edger.test{slash}{path}")
}

/// The path of a request for `text`, read as the server does. A `?` starts the
/// query, and some texts cannot be asked for.
fn request_path(text: &str) -> Option<String> {
    let uri: http::Uri = address(text).parse().ok()?;
    Some(uri.path().to_string())
}

/// The first segment of the path that a browser asks for when it is given `path`.
fn first_segment_in_a_browser(path: &str) -> Option<String> {
    let url = url::Url::parse(&address(path)).ok()?;
    let first = url.path().split('/').find(|segment| !segment.is_empty())?;
    Some(first.split('@').next().unwrap_or_default().to_string())
}

/// A base, and what comes below it: one of slashes only is the prefix of every
/// path that starts with more of them, and the console may be right below.
fn base_and_tail() -> Gen<(String, String)> {
    let slashes = gens::constant_from(vec!["//", "///"]).map(String::from);
    let console = gens::tuple((gens::constant_from(CONSOLE.to_vec()), path()))
        .map(|(name, rest)| format!("{name}{rest}"));
    gens::tuple((
        gens::frequency([(4, path()), (1, slashes)]),
        gens::frequency([(3, path()), (1, console)]),
    ))
}

/// No `base` takes a path that the router gives to the console or to the WebIDE.
#[tear_pbt::test(runs = 5_000)]
fn no_base_takes_a_path_of_the_console() {
    property(
        gens::tuple((base_and_tail(), gens::bool())),
        |cx, ((base, tail), below)| {
            let index = index(vec![app("shop", "1.0.0", Some(&base))]);
            // Most of the paths are below the base: another one never gets there.
            let asked = if below {
                format!("{}/{tail}", base.trim())
            } else {
                tail
            };
            let Some(asked) = request_path(&asked) else {
                return;
            };
            let answered = answers_by_base(&index, &asked).is_some();
            cx.collect(if answered {
                "answered by the base"
            } else {
                "not answered"
            });
            let console = PathParser::parse(&asked)
                .is_ok_and(|parsed| CONSOLE.contains(&parsed.name.as_str()));
            prop_assert!(!(answered && console));
        },
    )
    .cover("answered by the base", 10.0)
    .check();
}

/// Nor does a `base` answer at the address where a browser goes when somebody
/// follows a link to the console, however the `base` was written.
#[tear_pbt::test(runs = 20_000)]
fn no_base_is_the_console_in_a_browser() {
    property(path(), |cx, base| {
        let index = index(vec![app("shop", "1.0.0", Some(&base))]);
        let answered =
            request_path(base.trim()).is_some_and(|path| answers_by_base(&index, &path).is_some());
        let console = first_segment_in_a_browser(&base)
            .is_some_and(|first| CONSOLE.contains(&first.as_str()));
        cx.collect(if answered {
            "answered by the base"
        } else {
            "not answered"
        });
        cx.collect(if console { "console" } else { "another place" });
        prop_assert!(!(answered && console));
    })
    // Found by this test (EDG-188), and one more of its kind.
    .example("../cpanel//..".to_string())
    .example("/x%2fy/../cpanel".to_string())
    .cover("answered by the base", 10.0)
    .cover("console", 5.0)
    .check();
}

/// The routes of the control plane stay with it whatever the `base` of an app.
#[tear_pbt::test(runs = 2_000)]
fn no_base_takes_a_route_of_the_control_plane() {
    let fixed = gens::constant_from(vec!["/health", "/ready", "/api", "/.well-known"]);
    let base = gens::tuple((fixed.clone(), path()));
    property(
        gens::tuple((base, fixed, path())),
        |_cx, ((like, rest), fixed, tail)| {
            let index = index(vec![
                app("shop", "1.0.0", Some(like)),
                app("other", "1.0.0", Some(&format!("{like}{rest}"))),
                app("root", "1.0.0", Some("/")),
            ]);
            let asked = match fixed {
                "/health" | "/ready" => fixed.to_string(),
                _ => format!("{fixed}/{tail}"),
            };
            prop_assert!(matches!(
                resolve_route(&asked, None, &index),
                Ok(ResolvedRoute::Reserved { .. })
            ));
        },
    )
    .check();
}

fn version() -> Gen<String> {
    let number = || gens::constant_from(vec!["0", "1", "2", "10"]);
    let end = gens::constant_from(vec![
        "", "", "", "-rc", "-rc.1", "-rc.2", "-rc.10", "-1", "+a", "+b", "+1", "+01", "-rc.1+a",
    ]);
    gens::tuple((number(), number(), number(), end))
        .map(|(major, minor, patch, end)| format!("{major}.{minor}.{patch}{end}"))
}

fn served(versions: &[String]) -> Option<String> {
    index(
        versions
            .iter()
            .map(|version| app("shop", version, None))
            .collect(),
    )
    .resolve_public_worker("shop", None)
    .ok()
    .map(|worker| worker.version)
}

/// The version that answers without a version in the address depends on which
/// versions are there, never on the order in which they were read, and a version
/// that did not answer changes nothing when it leaves.
#[tear_pbt::test(runs = 2_000)]
fn the_order_of_the_versions_does_not_choose_the_one_that_answers() {
    let versions = gens::unique_vec(version(), 1..=5);
    property(
        gens::tuple((versions, gens::usize_range(0..=4))),
        |_cx, (versions, turn)| {
            let chosen = served(&versions);
            prop_assert!(chosen
                .as_ref()
                .is_some_and(|chosen| versions.contains(chosen)));
            let mut turned = versions.clone();
            turned.rotate_left(turn % versions.len());
            prop_assert_eq!(&served(&turned), &chosen);
            turned.reverse();
            prop_assert_eq!(&served(&turned), &chosen);
            for (position, version) in versions.iter().enumerate() {
                if Some(version) == chosen.as_ref() {
                    continue;
                }
                let mut fewer = versions.clone();
                fewer.remove(position);
                prop_assert_eq!(&served(&fewer), &chosen);
            }
        },
    )
    .check();
}
