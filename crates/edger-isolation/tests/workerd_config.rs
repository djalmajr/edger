//! EDG-152: what a version may declare to run on workerd. No binary is needed:
//! the check comes before any process.
#![cfg(all(unix, feature = "multiproc"))]

use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;

use edger_core::{create_worker_ref, WorkerManifest};
use edger_isolation::workerd::{
    check_workerd_app, WorkerdApp, WorkerdFiles, WORKERD_CONFIG_INVALID,
};
use serde_json::{json, Value};

struct Version(tempfile::TempDir);

impl Version {
    /// `volume/version`, with a neighbor next to it.
    fn new() -> Self {
        let volume = tempfile::tempdir().unwrap();
        for dir in [
            "version/dist",
            "version/public",
            "version/migrations",
            "neighbor",
        ] {
            fs::create_dir_all(volume.path().join(dir)).unwrap();
        }
        fs::write(volume.path().join("neighbor/worker.js"), "").unwrap();
        fs::write(volume.path().join("version/dist/worker.js"), "").unwrap();
        Self(volume)
    }

    fn dir(&self) -> std::path::PathBuf {
        self.0.path().join("version")
    }

    fn check(&self, manifest: Value, files: WorkerdFiles) -> Result<Option<WorkerdApp>, String> {
        let mut manifest: WorkerManifest = serde_json::from_value(manifest).unwrap();
        manifest.name = "app".into();
        let worker = create_worker_ref(self.dir(), manifest).unwrap();
        check_workerd_app(&worker.dir, &worker.kind, &worker.config, files).map_err(|err| {
            assert_eq!(err.code, WORKERD_CONFIG_INVALID);
            err.message
        })
    }

    fn check_text(&self, config: &str) -> Result<WorkerdApp, String> {
        fs::write(self.dir().join("wrangler.json"), config).unwrap();
        self.check(manifest(), WorkerdFiles::Present)
            .map(|app| app.expect("a present version is complete"))
    }

    fn check_config(&self, config: &Value) -> Result<WorkerdApp, String> {
        self.check_text(&config.to_string())
    }
}

fn manifest() -> Value {
    json!({ "name": "app", "version": "1.0.0" })
}

fn config() -> Value {
    json!({
        "name": "app",
        "main": "dist/worker.js",
        "compatibility_date": "2026-12-01",
        "no_bundle": true,
    })
}

fn with(field: &str, value: Value) -> Value {
    let mut config = config();
    config[field] = value;
    config
}

#[track_caller]
fn refused(version: &Version, config: &Value, reason: &str) {
    let message = version.check_config(config).expect_err(&config.to_string());
    assert!(message.contains(reason), "{config}: {message}");
}

#[test]
fn a_complete_configuration_is_accepted() {
    let version = Version::new();
    let mut full = config();
    for (field, value) in [
        ("$schema", json!("any")),
        ("compatibility_flags", json!(["nodejs_compat"])),
        ("vars", json!({ "TEXT": "a", "OBJECT": { "a": [1, null] } })),
        ("secrets", json!({ "required": ["TOKEN"] })),
        (
            "assets",
            json!({
                "directory": "./public",
                "binding": "ASSETS",
                "html_handling": "auto-trailing-slash",
                "not_found_handling": "404-page",
                "run_worker_first": ["/api/*"],
            }),
        ),
    ] {
        full[field] = value;
    }
    let app = version.check_config(&full).unwrap();
    assert_eq!(app.secrets, ["TOKEN"]);
    assert_eq!(app.ignored, [""; 0]);
    full["assets"]["run_worker_first"] = json!(true);
    version.check_config(&full).unwrap();
}

#[test]
fn what_only_publishes_on_cloudflare_is_ignored_by_name() {
    let version = Version::new();
    let fields = [
        "observability",
        "routes",
        "route",
        "workers_dev",
        "preview_urls",
        "account_id",
        "limits",
        "placement",
    ];
    for field in fields {
        let app = version.check_config(&with(field, json!({}))).unwrap();
        assert_eq!(app.ignored, [field]);
    }
}

#[test]
fn a_field_that_edger_does_not_apply_is_refused_by_name() {
    let version = Version::new();
    let reason = "workflows is not accepted yet";
    refused(&version, &with("workflows", json!([])), reason);
    for field in ["env", "build", "services", "unsafe", "Main", "minify"] {
        let reason = format!("{field:?} is not accepted");
        refused(&version, &with(field, json!({})), &reason);
    }
    // A name of the package is never repeated whole.
    let long = "x".repeat(5000);
    let message = version
        .check_config(&with(&long, json!(1)))
        .expect_err("unknown");
    assert!(message.len() < 400, "{}", message.len());
}

#[test]
fn only_a_built_package_is_accepted() {
    let version = Version::new();
    let mut missing = config();
    missing.as_object_mut().unwrap().remove("no_bundle");
    refused(&version, &missing, "wrangler deploy --dry-run --outdir");
    for value in [json!(false), json!("true"), json!(1), json!(null)] {
        refused(
            &version,
            &with("no_bundle", value),
            "no_bundle has to be true",
        );
    }
}

#[test]
fn main_and_assets_stay_in_the_version() {
    let version = Version::new();
    let volume = version.0.path().to_path_buf();
    symlink(
        volume.join("neighbor/worker.js"),
        version.dir().join("dist/linked.js"),
    )
    .unwrap();
    symlink(volume.join("neighbor"), version.dir().join("linked")).unwrap();
    symlink("dist/worker.js", version.dir().join("inside.js")).unwrap();
    let absolute = |path: &str| volume.join(path).display().to_string();

    for path in [
        "../neighbor/worker.js".to_owned(),
        "dist/../../neighbor/worker.js".to_owned(),
        // Even one that ends inside: the rule is about the text.
        "dist/../dist/worker.js".to_owned(),
        absolute("neighbor/worker.js"),
        absolute("version/dist/worker.js"),
        String::new(),
    ] {
        refused(
            &version,
            &with("main", json!(path)),
            "main has to be a relative path",
        );
    }
    for path in ["dist/linked.js", "linked/worker.js", "dist/none.js", "dist"] {
        refused(&version, &with("main", json!(path)), "main is not a file");
    }
    for path in ["dist/worker.js", "./dist//worker.js", "inside.js"] {
        version.check_config(&with("main", json!(path))).unwrap();
    }

    let assets = |path: &str| with("assets", json!({ "directory": path }));
    for path in [
        "../neighbor",
        "public/../../neighbor",
        &absolute("neighbor"),
    ] {
        refused(
            &version,
            &assets(path),
            "assets.directory has to be a relative path",
        );
    }
    for path in ["linked", "none", "dist/worker.js"] {
        refused(&version, &assets(path), "assets.directory is not a folder");
    }
    version.check_config(&assets("public")).unwrap();
}

#[test]
fn the_public_folder_has_nothing_of_the_app() {
    let assets = |directory: &str| with("assets", json!({ "directory": directory }));
    let with_link = |from: &str, to: &str| {
        let version = Version::new();
        fs::create_dir_all(version.dir().join("public/deep")).unwrap();
        fs::write(version.dir().join("manifest.yaml"), "").unwrap();
        symlink(to, version.dir().join(from)).unwrap();
        version
    };
    // The root, and the folder of the main file, by their names or by a link.
    for (directory, from, to) in [
        (".", "unused", "public"),
        ("./", "unused", "public"),
        ("dist", "unused", "public"),
        ("linked", "linked", "."),
        ("linked", "linked", "dist"),
        // A link of the public folder is followed when a file is served.
        ("public", "public/app.js", "../dist/worker.js"),
        ("public", "public/deep/all", "../.."),
        ("public", "public/deep/code", "../../dist"),
        ("public", "public/config", "../wrangler.json"),
        ("public", "public/manifest", "../manifest.yaml"),
    ] {
        let version = with_link(from, to);
        refused(
            &version,
            &assets(directory),
            "keep the public files in a folder of their own",
        );
    }
    // The main file is a link to one that is public.
    let version = with_link("main.js", "public/code.js");
    fs::write(version.dir().join("public/code.js"), "").unwrap();
    let mut config = assets("public");
    config["main"] = json!("main.js");
    refused(&version, &config, "contains the main file");

    // The other links are fine, one that comes back to its own folder included.
    for (from, to) in [
        ("public/deep/again", ".."),
        ("public/deep/other", "../../other"),
    ] {
        let version = with_link(from, to);
        fs::create_dir(version.dir().join("other")).unwrap();
        version.check_config(&assets("public")).unwrap();
    }
    // The text of the migrations, by the folder or by one of the files.
    let migrating = |directory: &str| {
        let mut config = assets("public");
        config["d1_databases"] =
            json!([{ "binding": "DB", "database_id": "one", "migrations_dir": directory }]);
        config
    };
    for (directory, from, to) in [
        ("public/deep", "unused", "public"),
        ("public", "unused", "public"),
        ("linked", "linked", "public/deep"),
        ("migrations", "public/sql", "../migrations"),
        ("migrations", "public/one", "../migrations/0001.sql"),
        ("migrations", "migrations/0002.sql", "../public/deep/a.txt"),
    ] {
        let version = with_link("other", "public");
        fs::write(version.dir().join("public/deep/a.txt"), "SELECT 1").unwrap();
        fs::write(version.dir().join("migrations/0001.sql"), "SELECT 1").unwrap();
        version.check_config(&migrating("migrations")).unwrap();
        symlink(to, version.dir().join(from)).unwrap();
        refused(&version, &migrating(directory), "contains a migration");
    }
    // One that the release still has to write.
    let version = with_link("unused", "public");
    let config = migrating("public/later").to_string();
    fs::write(version.dir().join("wrangler.json"), config).unwrap();
    let before = version.check(manifest(), WorkerdFiles::BeforeRelease);
    assert!(before.unwrap_err().contains("contains a migration"));

    // A name that only starts the same is another folder.
    let version = with_link("dist-public", "public");
    version.check_config(&assets("dist-public")).unwrap();
}

#[test]
fn a_value_of_the_wrong_type_is_refused() {
    let version = Version::new();
    for (field, value) in [
        ("name", json!(1)),
        ("main", json!(["dist/worker.js"])),
        ("main", json!(null)),
        ("compatibility_date", json!(20261201)),
        ("compatibility_date", json!("today")),
        ("compatibility_flags", json!("nodejs_compat")),
        ("compatibility_flags", json!([1])),
        ("vars", json!(["A"])),
        ("assets", json!("public")),
        ("assets", json!({ "binding": "ASSETS" })),
        ("assets", json!({ "directory": "public", "binding": 1 })),
        (
            "assets",
            json!({ "directory": "public", "run_worker_first": 1 }),
        ),
        ("assets", json!({ "directory": "public", "other": 1 })),
        ("secrets", json!(["TOKEN"])),
        ("secrets", json!({ "required": "TOKEN" })),
        ("secrets", json!({ "optional": [] })),
    ] {
        refused(&version, &with(field, value), field);
    }
    for field in ["main", "compatibility_date"] {
        let mut missing = config();
        missing.as_object_mut().unwrap().remove(field);
        refused(&version, &missing, &format!("{field} is missing"));
    }
}

#[test]
fn a_repeated_key_is_refused_wherever_it_is() {
    let version = Version::new();
    let good = config().to_string();
    let good = good.trim_end_matches('}');
    for repeated in [
        r#""main":"dist/worker.js"}"#,
        r#""no\u005fbundle":true}"#,
        r#""vars":{"A":"1","A":"2"}}"#,
        r#""vars":{"A":[{"b":1,"b":2}]}}"#,
        r#""assets":{"directory":"public","directory":"public"}}"#,
    ] {
        let message = version
            .check_text(&format!("{good},{repeated}"))
            .expect_err(repeated);
        assert!(message.contains("is repeated"), "{repeated}: {message}");
    }
    version.check_text(&format!("{good}}}")).unwrap();
}

#[test]
fn comments_are_read_and_nothing_hides_in_them() {
    let version = Version::new();
    let config = r#"{
        // a comment with "quotes" and a comma,
        "main": "dist/worker.js", /* and
        "main": "another", */
        "compatibility_date": "2026-12-01",
        "vars": { "URL": "https://example.com/*not a comment*/", "ESCAPED": "\"// text", },
        "no_bundle": true, // the last one
    }"#;
    version.check_text(config).unwrap();
    for broken in ["", "[]", "{", "{} {}", r#"{ "main": }"#, "/* never closed"] {
        version.check_text(broken).expect_err(broken);
    }
}

#[test]
fn one_file_in_the_root_holds_the_configuration() {
    let version = Version::new();
    let missing = version
        .check(manifest(), WorkerdFiles::Present)
        .unwrap_err();
    assert!(missing.contains("no wrangler.json"), "{missing}");

    let jsonc = version.dir().join("wrangler.jsonc");
    fs::write(&jsonc, config().to_string()).unwrap();
    version.check(manifest(), WorkerdFiles::Present).unwrap();
    refused(&version, &config(), "both wrangler.json and wrangler.jsonc");
    fs::remove_file(&jsonc).unwrap();
    version.check_config(&config()).unwrap();

    let outside = version.0.path().join("neighbor/wrangler.json");
    fs::write(&outside, config().to_string()).unwrap();
    fs::remove_file(version.dir().join("wrangler.json")).unwrap();
    symlink(&outside, version.dir().join("wrangler.json")).unwrap();
    let linked = version
        .check(manifest(), WorkerdFiles::Present)
        .unwrap_err();
    assert!(linked.contains("inside the version"), "{linked}");
}

#[test]
fn a_rule_of_the_manifest_that_does_not_apply_is_refused() {
    let version = Version::new();
    version.check_config(&config()).unwrap();
    let check = |field: &str, value: Value| {
        let mut manifest = manifest();
        manifest[field] = value;
        version.check(manifest, WorkerdFiles::Present)
    };
    for (field, value, name) in [
        ("allowNet", json!([]), "allowNet"),
        ("allowNet", json!(["example.com"]), "allowNet"),
        (
            "sse",
            json!({ "subscribe": ["/events"], "publish": ["/publish"] }),
            "sse",
        ),
        ("kind", json!("routes"), "kind"),
    ] {
        let message = check(field, value).unwrap_err();
        assert!(message.contains(name), "{field}: {message}");
    }
    let guarded = json!({
        "name": "app", "version": "1.0.0", "allowNet": [], "egress": { "enabled": true },
    });
    version.check(guarded, WorkerdFiles::Present).unwrap_err();
    let fullstack = json!({
        "name": "app", "version": "1.0.0", "kind": "fullstack", "adapter": "hono",
        "ssrEntrypoint": "dist/worker.js",
    });
    let message = version.check(fullstack, WorkerdFiles::Present).unwrap_err();
    assert!(message.contains("kind"), "{message}");
    check("egress", json!({ "enabled": false })).unwrap();
    check("kind", json!("fetch")).unwrap();
}

/// `egress` without `allowNet` cannot come from a manifest, which refuses it;
/// the rule does not depend on that.
#[test]
fn the_egress_guard_alone_is_refused_too() {
    let version = Version::new();
    version.check_config(&config()).unwrap();
    let manifest: WorkerManifest = serde_json::from_value(json!({
        "name": "app", "version": "1.0.0", "allowNet": [], "egress": { "enabled": true },
    }))
    .unwrap();
    let mut worker = create_worker_ref(version.dir(), manifest).unwrap();
    worker.config.allow_net = None;
    let error = check_workerd_app(
        &worker.dir,
        &worker.kind,
        &worker.config,
        WorkerdFiles::Present,
    )
    .unwrap_err();
    assert!(error.message.contains("egress"), "{}", error.message);
}

#[test]
fn the_two_lists_of_secrets_have_to_agree() {
    let version = Version::new();
    let check = |declared: Option<Value>, required: Option<Value>| {
        let mut config = config();
        if let Some(required) = required {
            config["secrets"] = json!({ "required": required });
        }
        fs::write(version.dir().join("wrangler.json"), config.to_string()).unwrap();
        let mut manifest = manifest();
        if let Some(declared) = declared {
            manifest["secrets"] = declared;
        }
        version
            .check(manifest, WorkerdFiles::Present)
            .map(|app| app.unwrap().secrets)
    };
    let ab = || Some(json!(["A", "B"]));
    assert_eq!(check(None, None).unwrap(), [""; 0]);
    assert_eq!(check(ab(), None).unwrap(), ["A", "B"]);
    assert_eq!(check(None, ab()).unwrap(), ["A", "B"]);
    assert_eq!(check(Some(json!(["B", "A"])), ab()).unwrap(), ["A", "B"]);
    for required in [json!(["A"]), json!(["A", "B", "C"]), json!([])] {
        let message = check(ab(), Some(required)).unwrap_err();
        assert!(message.contains("different secrets"), "{message}");
    }
    for name in [
        "lower",
        "EDGER_X",
        "",
        "LD_PRELOAD",
        "HTTPS_PROXY",
        "WORKERD_CLUSTER_KEY",
        "PATH",
    ] {
        let message = check(None, Some(json!([name]))).unwrap_err();
        assert!(message.contains("secret"), "{name}: {message}");
    }
    for name in [
        "OTEL_EXPORTER_OTLP_ENDPOINT",
        "OTEL_X",
        "KJ_CLEAN_SHUTDOWN",
        "SIMDUTF_FORCE_IMPLEMENTATION",
        "OPENSSL_CONF",
        "LC_ALL",
        "ICU_DATA",
        "TCMALLOC_X",
        "SQLITE_TMPDIR",
        "TMP",
        "NO_COLOR",
        "LLVM_SYMBOLIZER",
        "LANG",
        "PWD",
        "RUST_BACKTRACE",
        "TOKIO_WORKER_THREADS",
    ] {
        // In either list.
        for (declared, required) in [(None, Some(json!([name]))), (Some(json!([name])), None)] {
            let message = check(declared, required).unwrap_err();
            assert!(
                message.contains(name) && message.contains("is reserved"),
                "{message}"
            );
            assert!(message.contains("use another name"), "{message}");
        }
        // Not a way around it: these are no names of a secret at all.
        for name in [name.to_lowercase(), format!(" {name}"), format!("{name} ")] {
            let message = check(None, Some(json!([name]))).unwrap_err();
            assert!(message.contains("must match"), "{name:?}: {message}");
        }
    }
    // Only the start of the name counts.
    assert_eq!(
        check(None, Some(json!(["MY_OTEL_KEY", "KJX"]))).unwrap(),
        ["KJX", "MY_OTEL_KEY"]
    );
    let many: Vec<_> = (0..33).map(|at| format!("S{at}")).collect();
    check(None, Some(json!(many))).unwrap_err();
}

#[test]
fn a_name_is_bound_once() {
    let version = Version::new();
    let mut twice = with("vars", json!({ "TOKEN": "text" }));
    twice["secrets"] = json!({ "required": ["TOKEN"] });
    refused(&version, &twice, "TOKEN is declared both");

    for other in ["TOKEN", "TEXT"] {
        let mut twice = with("vars", json!({ "TEXT": "text" }));
        twice["secrets"] = json!({ "required": ["TOKEN"] });
        twice["assets"] = json!({ "directory": "public", "binding": other });
        refused(&version, &twice, "assets.binding");
    }

    let mut manifest = manifest();
    manifest["env"] = json!({ "TOKEN": "text" });
    let config = with("secrets", json!({ "required": ["TOKEN"] }));
    fs::write(version.dir().join("wrangler.json"), config.to_string()).unwrap();
    version.check(manifest, WorkerdFiles::Present).unwrap_err();
}

#[test]
fn before_the_release_only_what_is_missing_is_forgiven() {
    let version = Version::new();
    let before = |config: Option<Value>| {
        let path = version.dir().join("wrangler.json");
        let _ = fs::remove_file(&path);
        if let Some(config) = config {
            fs::write(&path, config.to_string()).unwrap();
        }
        version.check(manifest(), WorkerdFiles::BeforeRelease)
    };
    assert_eq!(before(None), Ok(None));
    assert_eq!(before(Some(with("main", json!("dist/later.js")))), Ok(None));
    let assets = with("assets", json!({ "directory": "later" }));
    assert_eq!(before(Some(assets)), Ok(None));
    let mut together = with("assets", json!({ "directory": "dist" }));
    together["main"] = json!("dist/later.js");
    assert!(before(Some(together)).unwrap_err().contains("is public"));
    assert!(before(Some(config())).unwrap().is_some());

    before(Some(with("main", json!("../neighbor/worker.js")))).unwrap_err();
    before(Some(with("main", json!("dist")))).unwrap_err();
    before(Some(with("no_bundle", json!(false)))).unwrap_err();
    before(Some(with("workflows", json!([])))).unwrap_err();
}

#[test]
fn a_version_directory_that_is_not_there_is_an_error() {
    let manifest = serde_json::from_value(manifest()).unwrap();
    let worker = create_worker_ref(Path::new("/nonexistent/version").into(), manifest).unwrap();
    for files in [WorkerdFiles::Present, WorkerdFiles::BeforeRelease] {
        check_workerd_app(&worker.dir, &worker.kind, &worker.config, files).unwrap_err();
    }
}

/// Every field that keeps data, or that runs without a visit (EDG-153).
fn with_data() -> Value {
    let mut config = config();
    for (field, value) in [
        (
            "d1_databases",
            json!([{
                "binding": "DB",
                "database_name": "any",
                "database_id": "../other",
                "migrations_dir": "migrations",
            }]),
        ),
        ("kv_namespaces", json!([{ "binding": "KV", "id": "a/b" }])),
        (
            "r2_buckets",
            json!([{ "binding": "R2", "bucket_name": "files" }]),
        ),
        (
            "durable_objects",
            json!({ "bindings": [{ "name": "ROOM", "class_name": "Room" }] }),
        ),
        (
            "migrations",
            json!([
                { "tag": "v1", "new_sqlite_classes": ["Hall"], "new_classes": ["Old"] },
                {
                    "tag": "v2",
                    "renamed_classes": [{ "from": "Hall", "to": "Room" }],
                    "deleted_classes": ["Old"],
                },
            ]),
        ),
        (
            "queues",
            json!({
                "producers": [{ "binding": "QUEUE", "queue": "jobs" }],
                "consumers": [{
                    "queue": "jobs",
                    "max_batch_size": 5,
                    "max_batch_timeout": 0,
                    "max_retries": 2,
                    "retry_delay": 1,
                    "max_concurrency": 1,
                    "dead_letter_queue": "dead",
                }],
            }),
        ),
        ("triggers", json!({ "crons": ["*/5 * * * *"] })),
    ] {
        config[field] = value;
    }
    config
}

#[test]
fn the_fields_that_keep_data_are_accepted() {
    let version = Version::new();
    let used = |config: &Value| version.check_config(config).unwrap().data_use();
    let all = used(&with_data());
    assert!(all.stores && all.wakes && all.crons, "{all:?}");
    assert!(!used(&config()).opens_folder(true));

    let only = |field: &str| with(field, with_data()[field].clone());
    for field in ["d1_databases", "kv_namespaces", "r2_buckets"] {
        let data = used(&only(field));
        assert!(data.opens_folder(false), "{field}");
        assert!(!data.needs_process(true), "{field}");
    }
    for field in ["durable_objects", "queues"] {
        assert!(used(&only(field)).needs_process(false), "{field}");
    }
    let mut producer = only("queues");
    producer["queues"]
        .as_object_mut()
        .unwrap()
        .remove("consumers");
    let data = used(&producer);
    assert!(data.opens_folder(false) && !data.needs_process(true));
    // Turned off for the installation, a cron needs nothing.
    let crons = used(&only("triggers"));
    assert!(crons.opens_folder(true) && crons.needs_process(true));
    assert!(!crons.opens_folder(false) && !crons.needs_process(false));
    // Nothing declared is nothing kept.
    for (field, value) in [
        ("kv_namespaces", json!([])),
        ("queues", json!({})),
        ("durable_objects", json!({ "bindings": [] })),
        ("triggers", json!({ "crons": [] })),
        ("migrations", json!([])),
    ] {
        assert!(!used(&with(field, value)).opens_folder(true), "{field}");
    }
}

#[test]
fn what_workerd_does_not_apply_to_the_data_is_refused_by_name() {
    let version = Version::new();
    for (path, value, reason) in [
        ("/d1_databases/0/remote", json!(true), "\"remote\""),
        (
            "/d1_databases/0/preview_database_id",
            json!("x"),
            "preview_database_id",
        ),
        (
            "/d1_databases/0/migrations_table",
            json!("SQLite_x"),
            "migrations_table",
        ),
        (
            "/d1_databases/0/migrations_table",
            json!("_cf_KV"),
            "migrations_table",
        ),
        (
            "/d1_databases/0/migrations_table",
            json!(""),
            "migrations_table",
        ),
        (
            "/d1_databases/0/migrations_pattern",
            json!("migrations/*/x.sql"),
            "migrations_pattern",
        ),
        ("/d1_databases/0/migrations_dir", json!(1), "migrations_dir"),
        ("/d1_databases/0/database_id", json!(""), "database_id"),
        ("/d1_databases/0/database_id", json!("a\nb"), "database_id"),
        (
            "/d1_databases/0/database_id",
            json!("a".repeat(300)),
            "database_id",
        ),
        ("/kv_namespaces/0/preview_id", json!("x"), "preview_id"),
        ("/kv_namespaces/0/remote", json!(false), "\"remote\""),
        ("/r2_buckets/0/jurisdiction", json!("eu"), "jurisdiction"),
        (
            "/r2_buckets/0/preview_bucket_name",
            json!("x"),
            "preview_bucket_name",
        ),
        (
            "/durable_objects/bindings/0/script_name",
            json!("x"),
            "script_name",
        ),
        (
            "/durable_objects/bindings/0/environment",
            json!("x"),
            "environment",
        ),
        (
            "/durable_objects/bindings/0/class_name",
            json!("../x"),
            "class",
        ),
        (
            "/durable_objects/bindings/0/class_name",
            json!("a b"),
            "class",
        ),
        (
            "/durable_objects/bindings/0/class_name",
            json!("1a"),
            "class",
        ),
        (
            "/durable_objects/bindings/0/class_name",
            json!("Área"),
            "class",
        ),
        ("/durable_objects/other", json!(1), "other"),
        (
            "/migrations/0/transferred_classes",
            json!([]),
            "transferred_classes",
        ),
        ("/migrations/0/new_sqlite_classes", json!(["../x"]), "class"),
        ("/migrations/1/renamed_classes/0/from", json!("/"), "class"),
        ("/queues/producers/0/remote", json!(true), "\"remote\""),
        (
            "/queues/producers/0/delivery_delay",
            json!(1),
            "delivery_delay",
        ),
        ("/queues/consumers/0/type", json!("http_pull"), "\"type\""),
        ("/queues/consumers/0/max_retries", json!(-1), "max_retries"),
        (
            "/queues/consumers/0/max_batch_size",
            json!("5"),
            "max_batch_size",
        ),
        (
            "/queues/consumers/1",
            json!({ "queue": "jobs" }),
            "more than one consumer",
        ),
        ("/triggers/other", json!(1), "other"),
        ("/triggers/crons", json!(["bad"]), "triggers.crons"),
        ("/triggers/crons", json!(["0 0 31 2 *"]), "never matches"),
        (
            "/triggers/crons",
            json!(vec!["* * * * *"; 33]),
            "more than 32",
        ),
    ] {
        let mut config = with_data();
        let (parent, key) = path.rsplit_once('/').unwrap();
        match config.pointer_mut(parent).unwrap() {
            Value::Array(items) => items.push(value),
            parent => parent[key] = value,
        }
        refused(&version, &config, reason);
    }
    for (field, key) in [
        ("/d1_databases/0", "binding"),
        ("/d1_databases/0", "database_id"),
        ("/kv_namespaces/0", "id"),
        ("/r2_buckets/0", "bucket_name"),
        ("/durable_objects/bindings/0", "class_name"),
        ("/queues/producers/0", "queue"),
    ] {
        let mut config = with_data();
        let item = config.pointer_mut(field).unwrap();
        item.as_object_mut().unwrap().remove(key);
        refused(&version, &config, &format!("{key} is missing"));
    }
}

#[test]
fn a_data_binding_has_a_name_of_its_own() {
    let version = Version::new();
    let mut twice = with_data();
    twice["kv_namespaces"][0]["binding"] = json!("DB");
    refused(&version, &twice, "\"DB\" is the name of more than one");
    let mut variable = with_data();
    variable["vars"] = json!({ "ROOM": "x" });
    refused(&version, &variable, "\"ROOM\" is the name of more than one");
    let mut secret = with_data();
    secret["secrets"] = json!({ "required": ["QUEUE"] });
    refused(&version, &secret, "\"QUEUE\" is the name of more than one");
    let mut assets = with_data();
    assets["assets"] = json!({ "directory": "./public", "binding": "R2" });
    refused(&version, &assets, "\"R2\" is the name of more than one");
}

#[test]
fn a_health_check_on_deploy_cannot_open_the_data() {
    let version = Version::new();
    let check = |config: &Value, mode: &str| {
        fs::write(version.dir().join("wrangler.json"), config.to_string()).unwrap();
        let mut manifest = manifest();
        manifest["healthCheck"] = json!({ "path": "/", "mode": mode });
        version.check(manifest, WorkerdFiles::Present)
    };
    let refused = check(&with_data(), "on-deploy").unwrap_err();
    assert!(refused.contains("healthCheck"), "{refused}");
    check(&with_data(), "manual").unwrap();
    check(&config(), "on-deploy").unwrap();
}

fn with_migrations(directory: &str) -> Value {
    with(
        "d1_databases",
        json!([{ "binding": "DB", "database_id": "one", "migrations_dir": directory }]),
    )
}

#[test]
fn the_folder_of_the_migrations_stays_in_the_version() {
    let version = Version::new();
    fs::write(version.0.path().join("neighbor/0001.sql"), "SELECT 1").unwrap();
    symlink("../neighbor", version.dir().join("linked")).unwrap();
    let field = "migrations_dir";
    for directory in [
        "",
        "..",
        "../neighbor",
        "/etc",
        "a/../../neighbor",
        "linked",
        "none",
    ] {
        refused(&version, &with_migrations(directory), field);
    }
    refused(&version, &with_migrations("dist/worker.js"), "a folder");
    for directory in ["migrations", "./migrations", "."] {
        version.check_config(&with_migrations(directory)).unwrap();
    }
    // The release may still write it, and a wrong one is refused at once.
    let before = |directory: &str| {
        fs::write(
            version.dir().join("wrangler.json"),
            with_migrations(directory).to_string(),
        )
        .unwrap();
        version.check(manifest(), WorkerdFiles::BeforeRelease)
    };
    assert_eq!(before("none").unwrap(), None);
    assert!(before("migrations").unwrap().is_some());
    before("../neighbor").unwrap_err();
}

#[test]
fn a_migration_that_would_not_run_as_it_is_is_refused() {
    let version = Version::new();
    let directory = version.dir().join("migrations");
    let config = with_migrations("migrations");
    let neighbor = version.0.path().join("neighbor/0001.sql");
    fs::write(&neighbor, "SELECT 1").unwrap();
    // What Cloudflare does not take for a migration is not looked at.
    fs::create_dir(directory.join("folder.sql")).unwrap();
    fs::write(directory.join(".hidden.sql"), [0xff]).unwrap();
    fs::write(directory.join("readme.md"), [0xff]).unwrap();
    for good in ["0001_a.sql", "0002_b.sql", "0010_c.sql", "later.sql"] {
        fs::write(directory.join(good), "SELECT 1; -- \u{e9}").unwrap();
    }
    version.check_config(&config).unwrap();

    let bad = directory.join("0003.sql");
    for (content, reason) in [
        (vec![b'-', 0xff], "UTF-8"),
        (b"SELECT 1;\0SELECT 2".to_vec(), "NUL"),
        (vec![b' '; 10 * 1024 * 1024 + 1], "10 MiB"),
    ] {
        fs::write(&bad, content).unwrap();
        refused(&version, &config, reason);
    }
    fs::remove_file(&bad).unwrap();
    symlink(&neighbor, &bad).unwrap();
    refused(&version, &config, "0003.sql");
    fs::remove_file(&bad).unwrap();
    symlink("0001_a.sql", &bad).unwrap();
    version.check_config(&config).unwrap();
    rustix::fs::mknodat(
        rustix::fs::CWD,
        directory.join("0004.sql"),
        rustix::fs::FileType::Fifo,
        rustix::fs::Mode::RWXU,
        0,
    )
    .unwrap();
    refused(&version, &config, "not a file");
    fs::remove_file(directory.join("0004.sql")).unwrap();

    let odd = directory.join("0005\n.sql");
    fs::write(&odd, "").unwrap();
    refused(&version, &config, "control characters");
    fs::remove_file(&odd).unwrap();
    // By name `11` comes before `2`, and Cloudflare goes by the number.
    for name in ["11_x.sql", "9_y.sql"] {
        fs::write(directory.join(name), "").unwrap();
    }
    refused(&version, &config, "same length");
}
