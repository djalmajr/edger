//! What a version declares for workerd, and the configuration EdgeR writes
//! from it (EDG-152).
//!
//! workerd never reads the `wrangler.json` of the app: with it, `assets` could
//! name a directory of another app, and without `no_bundle` workerd runs the
//! `node_modules/.bin/esbuild` of the package, outside any isolation. Only the
//! fields listed here are accepted, and a new file is written from them, with
//! absolute paths. A field that EdgeR does not apply is refused by its name:
//! nothing is accepted and then ignored, except what only matters to publish on
//! Cloudflare ([`PUBLISH_ONLY_FIELDS`]) or to generate the package
//! ([`BUILD_ONLY_FIELDS`]), and a field without a content ([`says_nothing`]).
//!
//! (EDG-165) The file may be in a folder of the package, as the build of
//! Cloudflare leaves it, and its paths are relative to that folder.

use std::collections::BTreeSet;
use std::fmt;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use edger_core::{
    validate_app_secret_name, ExecutionKind, IsolationError, WorkerConfig, WorkerHealthCheckMode,
    WorkerdDataUse,
};
use serde::de::{DeserializeSeed, Deserializer, Error as _, MapAccess, SeqAccess, Visitor};
use serde_json::{json, Map, Value};

use super::bindings::{DataBindings, WorkerdStore};
use super::d1::{migration_files, Migrations};
use super::network::NetworkRules;
use crate::guard_env::is_reserved_guard_env;
use crate::quoted::shortened;

/// The version cannot run on workerd: its configuration or its manifest has
/// something that is refused.
pub const WORKERD_CONFIG_INVALID: &str = "WORKERD_CONFIG_INVALID";

const CONFIG_FILES: [&str; 2] = ["wrangler.json", "wrangler.jsonc"];
const MANIFEST_FILES: [&str; 2] = ["manifest.yaml", "manifest.yml"];
const MAX_CONFIG_BYTES: u64 = 1024 * 1024;
/// As many as a manifest may declare.
const MAX_SECRETS: usize = 32;

/// Fields that only say how to publish on Cloudflare: ignored, with a `warn`.
const PUBLISH_ONLY_FIELDS: [&str; 8] = [
    "observability",
    "routes",
    "route",
    "workers_dev",
    "preview_urls",
    "account_id",
    "limits",
    "placement",
];

/// (EDG-165) Fields about how the package was built or is sent to Cloudflare:
/// without an effect in one that is built. EdgeR never runs the command of
/// `build`. They may have a path of the machine of the build, so no value of them
/// goes to a log or to an error.
const BUILD_ONLY_FIELDS: [&str; 17] = [
    "configPath",
    "userConfigPath",
    "topLevelName",
    "definedEnvironments",
    "targetEnvironment",
    "jsx_factory",
    "jsx_fragment",
    "dev",
    "python_modules",
    "upload_source_maps",
    "minify",
    "keep_names",
    "tsconfig",
    "build",
    "send_metrics",
    "dependencies_instrumentation",
    "keep_vars",
];

/// (EDG-166) The app has to reach them in another way: to remove the field is not enough.
const CLOUDFLARE_SERVICES: [&str; 2] = ["ai", "send_email"];

/// Fields that EdgeR means to support later.
const NOT_YET_FIELDS: [&str; 1] = ["workflows"];

/// Names that the workerd process, its libraries or its loader read from the
/// environment. The value of a secret goes there, so with one of these names it
/// would change the process itself: load a library, send the calls of the app
/// through a proxy, or send traces to a private address. A variable (`vars`, or
/// `env` of the manifest) never goes to the environment and may have any name.
const PROCESS_ENV_NAMES: [&str; 27] = [
    "PATH",
    "PWD",
    "HOME",
    "TMPDIR",
    "TMP",
    "SQLITE_TMPDIR",
    "NO_COLOR",
    "LLVM_SYMBOLIZER",
    "ALL_PROXY",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "GCONV_PATH",
    "GETCONF_DIR",
    "HOSTALIASES",
    "LANG",
    "LANGUAGE",
    "LOCALDOMAIN",
    "LOCPATH",
    "NIS_PATH",
    "NLSPATH",
    "RESOLV_HOST_CONF",
    "RES_OPTIONS",
    "TZDIR",
    "TZ",
];
const PROCESS_ENV_PREFIXES: [&str; 14] = [
    "LD_",
    "LC_",
    "DYLD_",
    "GLIBC_",
    "MALLOC_",
    "OPENSSL_",
    "RUST_",
    "TOKIO_",
    "WORKERD_",
    "OTEL_",
    "KJ_",
    "SIMDUTF_",
    "ICU_",
    "TCMALLOC_",
];

/// Whether the files of the version are already in place.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WorkerdFiles {
    /// Everything has to be there, as the process needs it.
    Present,
    /// A `release` command still has to run and may create them: what is there
    /// is judged, and what is missing is not an error.
    BeforeRelease,
}

#[derive(Clone, Debug, PartialEq)]
struct Assets {
    /// Absolute, links followed.
    directory: PathBuf,
    /// The other accepted keys, as declared.
    options: Map<String, Value>,
}

/// An app that workerd can run, already checked.
#[derive(Clone, Debug, PartialEq)]
pub struct WorkerdApp {
    /// Absolute, links followed.
    main: PathBuf,
    main_place: PathBuf,
    compatibility_date: String,
    compatibility_flags: Vec<String>,
    /// `vars` of the app and `env` of the manifest, which wins.
    vars: Map<String, Value>,
    assets: Option<Assets>,
    /// Names of the vault secrets, from the manifest or from
    /// `secrets.required`.
    pub secrets: Vec<String>,
    /// Declared fields that EdgeR ignores.
    pub ignored: Vec<&'static str>,
    data: DataBindings,
    /// (EDG-163) By database, in the order of the configuration.
    pub(super) migrations: Vec<Migrations>,
}

/// (EDG-221) What a version would change in one database when it starts.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
pub struct DatabaseChange {
    /// The name that the app gives to the database.
    pub database: String,
    /// The files that are not known to have been applied, in their order.
    pub files: Vec<String>,
}

impl WorkerdApp {
    /// By the note of the app in `state_root`, which may know less than the
    /// databases, never more: a file said here can already be there, after a copy
    /// was restored for example. It reads a small file, without the lock.
    pub fn database_changes(
        &self,
        state_root: &Path,
        namespace: Option<&str>,
        name: &str,
    ) -> Vec<DatabaseChange> {
        let note = super::data::migrations_note(state_root, namespace, name);
        let applied = super::d1::Applied::parse(&note);
        let changes = self.migrations.iter().map(|of| DatabaseChange {
            database: of.binding.clone(),
            files: applied.missing(of),
        });
        changes.filter(|change| !change.files.is_empty()).collect()
    }
}

pub(super) fn invalid(message: impl Into<String>) -> IsolationError {
    IsolationError::new(WORKERD_CONFIG_INVALID, message)
}

/// The wrangler configuration of a version.
struct ConfigFile {
    /// As the messages call it.
    name: String,
    /// Absolute, links followed.
    path: PathBuf,
    /// Its folder, below the version: the paths that it declares start there.
    folder: PathBuf,
    text: String,
}

/// Whether the root of the version has a wrangler configuration, readable or not.
pub fn has_wrangler_file(worker_dir: &Path) -> bool {
    CONFIG_FILES
        .iter()
        .any(|name| worker_dir.join(name).symlink_metadata().is_ok())
}

/// Whether the engine applies to this kind of app: a static SPA and a WASM app
/// run as they do with any other engine.
pub fn runs_on_workerd(kind: &ExecutionKind) -> bool {
    kind.uses_process_backend()
}

/// Check the version in `worker_dir` and read what workerd needs. `None` only
/// for [`WorkerdFiles::BeforeRelease`], when a file is not there yet.
///
/// It blocks: call it outside the async runtime threads.
pub fn check_workerd_app(
    worker_dir: &Path,
    kind: &ExecutionKind,
    config: &WorkerConfig,
    files: WorkerdFiles,
) -> Result<Option<WorkerdApp>, IsolationError> {
    refuse_manifest(kind, config)?;
    let root = worker_dir
        .canonicalize()
        .map_err(|err| invalid(format!("the version directory cannot be read: {err}")))?;
    let place = config.wrangler_config.as_deref();
    let Some(file) = read_config_file(&root, place)? else {
        return match (files, place) {
            (WorkerdFiles::BeforeRelease, _) => Ok(None),
            (WorkerdFiles::Present, None) => Err(invalid(
                "the version has no wrangler.json or wrangler.jsonc in its root, which EDGER_JS_RUNTIME=workerd needs; wranglerConfig of the manifest names another place",
            )),
            // Never the one of the root instead.
            (WorkerdFiles::Present, Some(place)) => Err(invalid(format!(
                "wranglerConfig is not a file of the version: {:?}",
                shortened(place)
            ))),
        };
    };
    let declared = parse_config(&file.name, &file.text)?;
    resolve(&root, &file, declared, config, files)
}

/// What the manifest asks for and this engine does not apply. A rule that
/// protects something is never accepted and then ignored.
fn refuse_manifest(kind: &ExecutionKind, config: &WorkerConfig) -> Result<(), IsolationError> {
    let field = if *kind != ExecutionKind::FetchHandler {
        "kind (only fetch runs on workerd)"
    } else if config.egress.is_some() {
        "egress"
    } else if config.sse.is_some() {
        "sse"
    } else {
        let hosts = config.allow_net.as_deref().unwrap_or_default();
        return match NetworkRules::listed(hosts) {
            Ok(_) => Ok(()),
            Err(reason) => Err(invalid(format!("allowNet: {reason}"))),
        };
    };
    Err(invalid(format!(
        "the manifest declares {field}, which EDGER_JS_RUNTIME=workerd does not apply yet"
    )))
}

/// The place that the manifest declares, below the version. `None` when nothing is
/// there.
fn declared_config(root: &Path, declared: &str) -> Result<Option<PathBuf>, IsolationError> {
    let refused = |what: &str| invalid(format!("wranglerConfig {what}: {:?}", shortened(declared)));
    let place = place_below(Path::new(""), declared)
        .ok_or_else(|| refused("has to be a relative path inside the version"))?;
    if !CONFIG_FILES.iter().any(|name| place.ends_with(name)) {
        return Err(refused(
            "has to be the path of a wrangler.json or wrangler.jsonc",
        ));
    }
    match root.join(&place).symlink_metadata() {
        Err(_) => Ok(None),
        // The file that it names would have any name.
        Ok(found) if found.is_symlink() => Err(refused("is a link and not a file")),
        Ok(_) => Ok(Some(place)),
    }
}

/// The only one in the root of the version.
fn config_in_root(root: &Path) -> Result<Option<PathBuf>, IsolationError> {
    let present: Vec<_> = CONFIG_FILES
        .into_iter()
        .filter(|name| root.join(name).symlink_metadata().is_ok())
        .collect();
    match present.as_slice() {
        [] => Ok(None),
        [name] => Ok(Some(PathBuf::from(name))),
        _ => Err(invalid(
            "the version has both wrangler.json and wrangler.jsonc; keep only one",
        )),
    }
}

fn read_config_file(
    root: &Path,
    declared: Option<&str>,
) -> Result<Option<ConfigFile>, IsolationError> {
    let place = match declared {
        Some(declared) => declared_config(root, declared)?,
        None => config_in_root(root)?,
    };
    let Some(place) = place else {
        return Ok(None);
    };
    let name = shortened(&place.to_string_lossy()).to_string();
    let unreadable = |err: std::io::Error| invalid(format!("{name} cannot be read: {err}"));
    let path = inside(root, &place).ok_or_else(|| {
        invalid(format!(
            "{name} has to be a file inside the version directory"
        ))
    })?;
    if !path.is_file() {
        return Err(invalid(format!("{name} is not a file")));
    }
    let mut bytes = Vec::new();
    std::fs::File::open(&path)
        .and_then(|file| file.take(MAX_CONFIG_BYTES + 1).read_to_end(&mut bytes))
        .map_err(unreadable)?;
    if bytes.len() as u64 > MAX_CONFIG_BYTES {
        return Err(invalid(format!("{name} is larger than 1 MiB")));
    }
    let text = String::from_utf8(bytes).map_err(|_| invalid(format!("{name} is not UTF-8")))?;
    let folder = place.parent().unwrap_or(Path::new("")).to_owned();
    Ok(Some(ConfigFile {
        name,
        path,
        folder,
        text,
    }))
}

fn parse_config(name: &str, text: &str) -> Result<Map<String, Value>, IsolationError> {
    let json = without_comments(text.trim_start_matches('\u{feff}'));
    let mut deserializer = serde_json::Deserializer::from_str(&json);
    let value = UniqueKeys
        .deserialize(&mut deserializer)
        .and_then(|value| deserializer.end().map(|()| value))
        .map_err(|err| invalid(format!("{name} is not valid: {err}")))?;
    match value {
        Value::Object(fields) => Ok(fields),
        _ => Err(invalid(format!("{name} is not a JSON object"))),
    }
}

/// JSONC as JSON: comments and trailing commas become spaces, so the position
/// in an error is the one of the file.
fn without_comments(text: &str) -> String {
    let mut out: Vec<char> = Vec::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut in_string = false;
    // The last comma after which only spaces came.
    let mut comma = None;
    while let Some(ch) = chars.next() {
        if in_string {
            out.push(ch);
            match ch {
                '\\' => out.extend(chars.next()),
                '"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match (ch, chars.peek()) {
            ('/', Some('/')) => {
                out.push(' ');
                while let Some(ch) = chars.next_if(|ch| *ch != '\n') {
                    out.push(if ch == '\r' { ch } else { ' ' });
                }
            }
            ('/', Some('*')) => {
                out.extend([' ', ' ']);
                chars.next();
                let mut star = false;
                for ch in chars.by_ref() {
                    out.push(if ch == '\n' { ch } else { ' ' });
                    if star && ch == '/' {
                        break;
                    }
                    star = ch == '*';
                }
            }
            _ => {
                match ch {
                    ',' => comma = Some(out.len()),
                    '}' | ']' => {
                        if let Some(at) = comma.take() {
                            out[at] = ' ';
                        }
                    }
                    _ if ch.is_whitespace() => {}
                    _ => comma = None,
                }
                in_string = ch == '"';
                out.push(ch);
            }
        }
    }
    out.into_iter().collect()
}

/// A JSON value in which no object repeats a key: with a repeated one, what was
/// checked here might not be what another reader takes.
struct UniqueKeys;

impl<'de> DeserializeSeed<'de> for UniqueKeys {
    type Value = Value;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Value, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for UniqueKeys {
    type Value = Value;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a JSON value")
    }

    fn visit_bool<E>(self, value: bool) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_i64<E>(self, value: i64) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_u64<E>(self, value: u64) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_f64<E>(self, value: f64) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_str<E>(self, value: &str) -> Result<Value, E> {
        Ok(value.into())
    }

    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut items: A) -> Result<Value, A::Error> {
        let mut list = Vec::new();
        while let Some(item) = items.next_element_seed(UniqueKeys)? {
            list.push(item);
        }
        Ok(list.into())
    }

    fn visit_map<A: MapAccess<'de>>(self, mut entries: A) -> Result<Value, A::Error> {
        let mut object = Map::new();
        while let Some(key) = entries.next_key::<String>()? {
            if object.contains_key(&key) {
                return Err(A::Error::custom(format!(
                    "the key {:?} is repeated",
                    shortened(&key)
                )));
            }
            let value = entries.next_value_seed(UniqueKeys)?;
            object.insert(key, value);
        }
        Ok(object.into())
    }
}

/// (EDG-165) A build writes every field that it knows, most of them empty. A
/// text, a number or a boolean is a content, whatever its value.
fn says_nothing(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::Array(items) => items.is_empty(),
        Value::Object(fields) => fields.values().all(says_nothing),
        Value::Bool(_) | Value::Number(_) | Value::String(_) => false,
    }
}

/// The first field that EdgeR does not take and that asks for something.
pub(super) fn left_over(rest: &Map<String, Value>) -> Option<&str> {
    rest.iter()
        .find(|(_, value)| !says_nothing(value))
        .map(|(field, _)| field.as_str())
}

/// The rules say how a build reads the files that the app imports. In a built
/// package only the ones that workerd has anyway are true.
fn refuse_other_rules(rules: &Value) -> Result<(), IsolationError> {
    let default = json!([{ "type": "ESModule", "globs": ["**/*.js", "**/*.mjs"] }]);
    if says_nothing(rules) || *rules == default {
        return Ok(());
    }
    Err(invalid(
        "rules is accepted only with the type ESModule for **/*.js and **/*.mjs: EdgeR does not apply another rule to a package that is already built",
    ))
}

fn resolve(
    root: &Path,
    file: &ConfigFile,
    mut declared: Map<String, Value>,
    config: &WorkerConfig,
    files: WorkerdFiles,
) -> Result<Option<WorkerdApp>, IsolationError> {
    declared.remove("$schema");
    let ignored = PUBLISH_ONLY_FIELDS
        .into_iter()
        .filter(|field| declared.remove(*field).is_some())
        .collect();
    for field in BUILD_ONLY_FIELDS {
        declared.remove(field);
    }
    if let Some(rules) = declared.remove("rules") {
        refuse_other_rules(&rules)?;
    }
    if let Some(name) = declared.remove("name") {
        string("name", name)?;
    }
    let main = declared.remove("main");
    let compatibility_date = declared.remove("compatibility_date");
    let compatibility_flags = declared.remove("compatibility_flags");
    let vars = declared.remove("vars");
    let no_bundle = declared.remove("no_bundle");
    let assets = declared.remove("assets");
    let secrets = declared.remove("secrets");
    let mut data = DataBindings::take(&mut declared)?;
    if let Some(field) = left_over(&declared) {
        return Err(if NOT_YET_FIELDS.contains(&field) {
            invalid(format!("{field} is not accepted yet by EdgeR"))
        } else if CLOUDFLARE_SERVICES.contains(&field) {
            invalid(format!(
                "{field:?} is a service of Cloudflare, which EdgeR does not have: remove it from the configuration, and call the service over HTTP in the app, with its key in `secrets`"
            ))
        } else {
            invalid(format!(
                "{:?} is not accepted; remove it from the configuration",
                shortened(field)
            ))
        });
    }

    if no_bundle != Some(Value::Bool(true)) {
        return Err(invalid(
            "no_bundle has to be true: EdgeR runs a package that is already built. Build it with `wrangler deploy --dry-run --outdir dist`, point main to the file in dist and set no_bundle to true",
        ));
    }
    let declared_main = string(
        "main",
        main.ok_or_else(|| invalid("main is missing: the file of the app, already built"))?,
    )?;
    let paths = Paths {
        root,
        folder: &file.folder,
        files,
    };
    let main = paths.find("main", &declared_main, Path::is_file, "a file")?;
    let compatibility_date = compatibility_date
        .ok_or_else(|| invalid("compatibility_date is missing, such as \"2026-12-01\""))
        .and_then(|date| string("compatibility_date", date))?;
    if !is_date(&compatibility_date) {
        return Err(invalid(format!(
            "compatibility_date {:?} is not a date, such as \"2026-12-01\"",
            shortened(&compatibility_date)
        )));
    }
    let compatibility_flags = match compatibility_flags {
        Some(flags) => strings("compatibility_flags", flags)?,
        None => Vec::new(),
    };
    let required = secrets.map(required_secrets).transpose()?;
    let secrets = agreed_secrets(&config.secrets, required)?;

    let mut vars = match vars {
        Some(Value::Object(vars)) => vars,
        Some(_) => return Err(wrong_type("vars", "an object")),
        None => Map::new(),
    };
    for (name, value) in &config.env {
        vars.insert(name.clone(), Value::String(value.clone()));
    }
    vars.retain(|name, _| !is_reserved_guard_env(name));
    if let Some(name) = secrets.iter().find(|name| vars.contains_key(*name)) {
        return Err(invalid(format!(
            "{name} is declared both as a secret and in vars or in the env of the manifest"
        )));
    }

    let assets = assets
        .map(|assets| resolve_assets(&paths, assets))
        .transpose()?;
    let binding = assets
        .as_ref()
        .and_then(|(_, options)| options.get("binding"))
        .and_then(Value::as_str);
    if let Some(binding) = binding {
        if vars.contains_key(binding) || secrets.iter().any(|name| name == binding) {
            return Err(invalid(format!(
                "assets.binding {:?} is also the name of a variable or of a secret",
                shortened(binding)
            )));
        }
    }
    let others = vars.keys().chain(&secrets).map(String::as_str);
    data.refuse_repeated_names(others.chain(binding))?;
    let on_deploy = config
        .health_check
        .as_ref()
        .is_some_and(|check| check.mode == WorkerHealthCheckMode::OnDeploy);
    if on_deploy && data.data_use().opens_folder(true) {
        return Err(invalid(
            "the manifest declares a healthCheck on deploy, and a version with data only runs after it is the default; use mode: manual",
        ));
    }
    // One that the release still has to write is judged by its name.
    let of_app = main.found.clone().unwrap_or_else(|| main.place.clone());
    let mut private = vec![("the main file", of_app)];
    let mut migrations = Vec::new();
    let mut complete = true;
    for of in std::mem::take(&mut data.d1_migrations) {
        let directory = paths.find(
            "d1_databases.migrations_dir",
            &of.directory,
            Path::is_dir,
            "a folder",
        )?;
        const PRIVATE: &str = "a migration";
        match directory.found {
            Some(directory) => {
                let files = migration_files(root, &directory)?;
                private.extend(files.iter().map(|file| (PRIVATE, file.path.clone())));
                private.push((PRIVATE, directory));
                migrations.push(Migrations {
                    binding: of.binding,
                    database_id: of.database_id,
                    table: of.table,
                    files,
                });
            }
            None => {
                private.push((PRIVATE, directory.place));
                complete = false;
            }
        }
    }
    if let Some((Some(directory), _)) = &assets {
        private.push(("the wrangler configuration", file.path.clone()));
        refuse_public_sources(root, directory, private)?;
    }
    let assets = match assets {
        Some((Some(directory), options)) => Some(Assets { directory, options }),
        // Everything else was judged; the folder comes with the release.
        Some((None, _)) => return Ok(None),
        None => None,
    };
    let main_at = main.place;
    let Some(main) = main.found.filter(|_| complete) else {
        return Ok(None);
    };
    Ok(Some(WorkerdApp {
        main,
        main_place: main_at,
        compatibility_date,
        compatibility_flags,
        vars,
        assets,
        secrets,
        ignored,
        data,
        migrations,
    }))
}

const ASSETS_OPTIONS: [&str; 4] = [
    "binding",
    "html_handling",
    "not_found_handling",
    "run_worker_first",
];

type DeclaredAssets = (Option<PathBuf>, Map<String, Value>);

fn resolve_assets(paths: &Paths, assets: Value) -> Result<DeclaredAssets, IsolationError> {
    let Value::Object(mut assets) = assets else {
        return Err(wrong_type("assets", "an object"));
    };
    let directory = assets
        .remove("directory")
        .ok_or_else(|| invalid("assets.directory is missing"))
        .and_then(|directory| string("assets.directory", directory))?;
    assets.retain(|key, value| ASSETS_OPTIONS.contains(&key.as_str()) || !says_nothing(value));
    for (key, value) in &assets {
        match key.as_str() {
            "binding" | "html_handling" | "not_found_handling" => {
                string(&format!("assets.{key}"), value.clone())?;
            }
            "run_worker_first" if value.is_boolean() => {}
            "run_worker_first" => {
                strings("assets.run_worker_first", value.clone())
                    .map_err(|_| wrong_type("assets.run_worker_first", "a boolean or a list"))?;
            }
            _ => {
                return Err(invalid(format!(
                    "assets.{:?} is not accepted; remove it from the configuration",
                    shortened(key)
                )))
            }
        }
    }
    let directory = paths.find("assets.directory", &directory, Path::is_dir, "a folder")?;
    Ok((directory.found, assets))
}

/// Everything below the folder of the assets is served to anyone, links
/// followed: refuse one that has the code, the migrations (`private`) or the
/// configuration of the app.
fn refuse_public_sources(
    root: &Path,
    directory: &Path,
    mut private: Vec<(&'static str, PathBuf)>,
) -> Result<(), IsolationError> {
    for name in CONFIG_FILES.into_iter().chain(MANIFEST_FILES) {
        if let Ok(path) = root.join(name).canonicalize() {
            private.push((name, path));
        }
    }
    let mut seen = BTreeSet::new();
    let mut pending = vec![directory.to_path_buf()];
    while let Some(place) = pending.pop() {
        if let Some((what, _)) = private.iter().find(|(_, path)| path.starts_with(&place)) {
            return Err(invalid(format!(
                "assets.directory contains {what}, and everything in it is public; keep the public files in a folder of their own"
            )));
        }
        if !place.is_dir() || !seen.insert(place.clone()) {
            continue;
        }
        let unreadable =
            |err: std::io::Error| invalid(format!("assets.directory cannot be read: {err}"));
        for entry in std::fs::read_dir(&place).map_err(unreadable)? {
            let entry = entry.map_err(unreadable)?;
            let kind = entry.file_type().map_err(unreadable)?;
            if kind.is_dir() {
                pending.push(entry.path());
            } else if kind.is_symlink() {
                // One that leaves the version is refused by `outside_links`.
                pending.extend(
                    entry
                        .path()
                        .canonicalize()
                        .ok()
                        .filter(|path| path.starts_with(root)),
                );
            }
        }
    }
    Ok(())
}

/// What the paths of the configuration are judged with.
struct Paths<'a> {
    root: &'a Path,
    /// The one of the configuration, below `root`.
    folder: &'a Path,
    files: WorkerdFiles,
}

struct Found {
    /// By the text alone, absolute.
    place: PathBuf,
    /// Links followed. `None` when it is not there yet and a release may create
    /// it.
    found: Option<PathBuf>,
}

impl Paths<'_> {
    fn find(
        &self,
        field: &str,
        declared: &str,
        is_expected: fn(&Path) -> bool,
        expected: &str,
    ) -> Result<Found, IsolationError> {
        let quoted = shortened(declared);
        let place = place_below(self.folder, declared).ok_or_else(|| {
            invalid(format!(
                "{field} has to be a relative path that stays inside the version: {quoted:?}"
            ))
        })?;
        let absolute = self.root.join(&place);
        if self.files == WorkerdFiles::BeforeRelease && absolute.symlink_metadata().is_err() {
            return Ok(Found {
                place: absolute,
                found: None,
            });
        }
        match inside(self.root, &place) {
            Some(path) if is_expected(&path) => Ok(Found {
                place: absolute,
                found: Some(path),
            }),
            _ => Err(invalid(format!(
                "{field} is not {expected} of the version: {quoted:?}"
            ))),
        }
    }
}

/// `declared`, which is relative to `folder`, as a path of the version without
/// any `..`. `None` for an absolute one and for one that leaves the version, even
/// if it comes back. Only the text counts here, as in a build: [`inside`] then
/// follows the links.
fn place_below(folder: &Path, declared: &str) -> Option<PathBuf> {
    if declared.is_empty() {
        return None;
    }
    let mut place = folder.to_owned();
    for part in Path::new(declared).components() {
        match part {
            Component::Normal(name) => place.push(name),
            Component::CurDir => {}
            Component::ParentDir if place.pop() => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(place)
}

/// Where `relative` ends, links followed, when that exists below `root`
/// (canonical) and can be written in JSON.
fn inside(root: &Path, relative: &Path) -> Option<PathBuf> {
    root.join(relative)
        .canonicalize()
        .ok()
        .filter(|path| path.starts_with(root) && path.to_str().is_some())
}

fn required_secrets(secrets: Value) -> Result<Vec<String>, IsolationError> {
    let Value::Object(mut secrets) = secrets else {
        return Err(wrong_type("secrets", "an object"));
    };
    let required = secrets.remove("required");
    if let Some(key) = left_over(&secrets) {
        return Err(invalid(format!(
            "secrets.{:?} is not accepted; remove it from the configuration",
            shortened(key)
        )));
    }
    required.map_or(Ok(Vec::new()), |names| strings("secrets.required", names))
}

/// The secrets of the app. Declared in both places, the two lists have to name
/// the same ones: otherwise one of them would be wrong, and nobody would know.
fn agreed_secrets(
    manifest: &[String],
    required: Option<Vec<String>>,
) -> Result<Vec<String>, IsolationError> {
    let names = match required {
        Some(required) => {
            let same = manifest.iter().collect::<BTreeSet<_>>() == required.iter().collect();
            if !manifest.is_empty() && !same {
                return Err(invalid(
                    "secrets.required and the secrets of the manifest name different secrets",
                ));
            }
            required
        }
        None => manifest.to_vec(),
    };
    let names: Vec<String> = names
        .into_iter()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if names.len() > MAX_SECRETS {
        return Err(invalid(format!(
            "secrets.required has more than {MAX_SECRETS} names"
        )));
    }
    for name in &names {
        validate_app_secret_name(name).map_err(|err| {
            invalid(format!(
                "secrets.required {:?}: {}",
                shortened(name),
                err.message
            ))
        })?;
        if PROCESS_ENV_NAMES.contains(&name.as_str())
            || PROCESS_ENV_PREFIXES
                .iter()
                .any(|prefix| name.starts_with(prefix))
        {
            return Err(invalid(format!(
                "the secret name {name} is reserved, because the workerd process itself reads it; use another name"
            )));
        }
    }
    Ok(names)
}

pub(super) fn wrong_type(field: &str, expected: &str) -> IsolationError {
    invalid(format!("{field} has to be {expected}"))
}

pub(super) fn string(field: &str, value: Value) -> Result<String, IsolationError> {
    match value {
        Value::String(text) => Ok(text),
        _ => Err(wrong_type(field, "a string")),
    }
}

pub(super) fn strings(field: &str, value: Value) -> Result<Vec<String>, IsolationError> {
    let Value::Array(items) = value else {
        return Err(wrong_type(field, "a list of strings"));
    };
    items
        .into_iter()
        .map(|item| string(field, item).map_err(|_| wrong_type(field, "a list of strings")))
        .collect()
}

fn is_date(value: &str) -> bool {
    value.len() == 10
        && value.bytes().enumerate().all(|(at, byte)| match at {
            4 | 7 => byte == b'-',
            _ => byte.is_ascii_digit(),
        })
}

impl WorkerdApp {
    /// Where `main` is, absolute, with the links that are in its path.
    pub fn main_place(&self) -> &Path {
        &self.main_place
    }

    /// The file that workerd reads. `secrets` are the names whose value is in
    /// the environment of the process: with one missing, workerd does not
    /// start. No value of a secret is ever here.
    ///
    /// The name is the same for every app, whatever the package says: workerd
    /// uses it in the folders of the Durable Objects.
    pub(super) fn render(&self, secrets: &[&str], with_crons: bool) -> String {
        let mut file = json!({
            "name": "app",
            "main": self.main,
            "no_bundle": true,
            "compatibility_date": self.compatibility_date,
            "compatibility_flags": self.compatibility_flags,
            "vars": self.vars,
            "secrets": { "required": secrets },
        });
        if let Some(assets) = &self.assets {
            let mut options = assets.options.clone();
            options.insert("directory".into(), json!(assets.directory));
            file["assets"] = options.into();
        }
        self.data.render(&mut file, with_crons);
        file.to_string()
    }

    /// (EDG-221) What the app keeps its data in, by the name that its code uses.
    pub fn stores(&self) -> Vec<WorkerdStore> {
        self.data.stores()
    }

    /// What the app needs the data folder for.
    pub fn data_use(&self) -> WorkerdDataUse {
        self.data.data_use()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use edger_core::{create_worker_ref, WorkerManifest};

    /// What workerd reads, with the version as `@`, for a package with every
    /// field in the root of the version.
    #[test]
    fn the_file_for_workerd_has_only_what_was_checked() {
        let version = tempfile::tempdir().unwrap();
        let root = version.path().canonicalize().unwrap();
        for dir in ["dist", "public", "migrations"] {
            std::fs::create_dir(root.join(dir)).unwrap();
        }
        std::fs::write(root.join("dist/worker.js"), "").unwrap();
        let config = json!({
            "$schema": "any", "name": "any", "account_id": "any",
            "main": "./dist/worker.js",
            "compatibility_date": "2026-12-01",
            "compatibility_flags": ["nodejs_compat"],
            "no_bundle": true,
            "vars": { "A": "1", "B": { "c": [null, false] } },
            "secrets": { "required": ["TOKEN"] },
            "assets": {
                "directory": "public/", "binding": "ASSETS", "html_handling": "none",
                "not_found_handling": "404-page", "run_worker_first": ["/api/*"],
            },
            "d1_databases": [{
                "binding": "DB", "database_name": "x", "database_id": "one",
                "migrations_dir": "migrations", "migrations_table": "t",
            }],
            "kv_namespaces": [{ "binding": "KV", "id": "two" }],
            "r2_buckets": [{ "binding": "R2", "bucket_name": "three" }],
            "durable_objects": { "bindings": [{ "name": "ROOM", "class_name": "Room" }] },
            "migrations": [{ "tag": "v1", "new_sqlite_classes": ["Room"] }],
            "queues": {
                "producers": [{ "binding": "QUEUE", "queue": "jobs" }],
                "consumers": [{ "queue": "jobs", "max_retries": 2 }],
            },
            "triggers": { "crons": ["0 3 * * *"] },
        });
        std::fs::write(root.join("wrangler.json"), config.to_string()).unwrap();
        let manifest: WorkerManifest =
            serde_json::from_value(json!({ "name": "app", "env": { "A": "2" } })).unwrap();
        let worker = create_worker_ref(root.clone(), manifest).unwrap();
        let app = check_workerd_app(&root, &worker.kind, &worker.config, WorkerdFiles::Present)
            .unwrap()
            .unwrap();
        let written = app
            .render(&["TOKEN"], true)
            .replace(root.to_str().unwrap(), "@");
        let expected = concat!(
            r#"{"assets":{"binding":"ASSETS","directory":"@/public","html_handling":"none","#,
            r#""not_found_handling":"404-page","run_worker_first":["/api/*"]},"#,
            r#""compatibility_date":"2026-12-01","compatibility_flags":["nodejs_compat"],"#,
            r#""d1_databases":[{"binding":"DB","database_id":"one"}],"#,
            r#""durable_objects":{"bindings":[{"class_name":"Room","name":"ROOM"}]},"#,
            r#""kv_namespaces":[{"binding":"KV","id":"two"}],"main":"@/dist/worker.js","#,
            r#""migrations":[{"new_sqlite_classes":["Room"],"tag":"v1"}],"name":"app","#,
            r#""no_bundle":true,"queues":{"consumers":[{"max_retries":2,"queue":"jobs"}],"#,
            r#""producers":[{"binding":"QUEUE","queue":"jobs"}]},"#,
            r#""r2_buckets":[{"binding":"R2","bucket_name":"three"}],"#,
            r#""secrets":{"required":["TOKEN"]},"triggers":{"crons":["0 3 * * *"]},"#,
            r#""vars":{"A":"2","B":{"c":[null,false]}}}"#,
        );
        assert_eq!(written, expected);
    }

    #[test]
    fn a_database_is_named_by_its_binding_and_each_app_has_its_own_note() {
        let version = tempfile::tempdir().unwrap();
        let root = version.path().canonicalize().unwrap();
        for (path, text) in [
            ("worker.js", ""),
            ("main/0001.sql", "SELECT 1"),
            ("main/0002.sql", "SELECT 1"),
            ("log/0001.sql", "SELECT 1"),
        ] {
            std::fs::create_dir_all(root.join(path).parent().unwrap()).unwrap();
            std::fs::write(root.join(path), text).unwrap();
        }
        let config = json!({
            "main": "worker.js", "compatibility_date": "2026-12-01", "no_bundle": true,
            "d1_databases": [
                { "binding": "DB", "database_id": "one", "migrations_dir": "main" },
                {
                    "binding": "LOG", "database_id": "two",
                    "migrations_dir": "log", "migrations_table": "t",
                },
            ],
        });
        std::fs::write(root.join("wrangler.json"), config.to_string()).unwrap();
        let manifest: WorkerManifest = serde_json::from_value(json!({ "name": "app" })).unwrap();
        let worker = create_worker_ref(root.clone(), manifest).unwrap();
        let app = check_workerd_app(&root, &worker.kind, &worker.config, WorkerdFiles::Present)
            .unwrap()
            .unwrap();

        let state = tempfile::tempdir().unwrap();
        let data = state.path().join(".edger/workerd-data");
        let changes = |namespace: Option<&str>, name: &str| {
            let changes = app.database_changes(state.path(), namespace, name);
            serde_json::to_value(changes).unwrap()
        };
        let all = json!([
            { "database": "DB", "files": ["0001.sql", "0002.sql"] },
            { "database": "LOG", "files": ["0001.sql"] },
        ]);
        assert_eq!(changes(None, "app"), all);
        assert!(!data.exists(), "a look creates nothing");

        let folder = data.join("app");
        std::fs::create_dir_all(&folder).unwrap();
        let note = folder.join(".edger-migrations");
        // The second database has the file under another table.
        let applied =
            json!({ "one": { "d1_migrations": ["0001.sql"] }, "two": { "x": ["0001.sql"] } });
        std::fs::write(&note, applied.to_string()).unwrap();
        let rest = json!([
            { "database": "DB", "files": ["0002.sql"] },
            { "database": "LOG", "files": ["0001.sql"] },
        ]);
        assert_eq!(changes(None, "app"), rest);
        assert_eq!(changes(None, "other"), all);
        assert_eq!(changes(Some("@s"), "@s/app"), all);
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&folder, data.join("linked")).unwrap();
            assert_eq!(changes(None, "linked"), all);
        }
        std::fs::write(&note, "{").unwrap();
        assert_eq!(changes(None, "app"), all);
    }
}
