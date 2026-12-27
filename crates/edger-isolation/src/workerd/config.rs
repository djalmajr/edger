//! What a version declares for workerd, and the configuration EdgeR writes
//! from it (EDG-152).
//!
//! workerd never reads the `wrangler.json` of the app: with it, `assets` could
//! name a directory of another app, and without `no_bundle` workerd runs the
//! `node_modules/.bin/esbuild` of the package, outside any isolation. Only the
//! fields listed here are accepted, and a new file is written from them, with
//! absolute paths. A field that EdgeR does not apply is refused by its name:
//! nothing is accepted and then ignored, except what only matters to publish on
//! Cloudflare ([`PUBLISH_ONLY_FIELDS`]).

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

use super::bindings::DataBindings;
use super::d1::{migration_files, Migrations};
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
    main: PathBuf,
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

pub(super) fn invalid(message: impl Into<String>) -> IsolationError {
    IsolationError::new(WORKERD_CONFIG_INVALID, message)
}

/// Whether the version has a wrangler configuration, readable or not.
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
    let Some((name, text)) = read_config_file(&root)? else {
        return match files {
            WorkerdFiles::Present => Err(invalid(
                "the version has no wrangler.json or wrangler.jsonc in its root, which EDGER_JS_RUNTIME=workerd needs",
            )),
            WorkerdFiles::BeforeRelease => Ok(None),
        };
    };
    let declared = parse_config(name, &text)?;
    resolve(&root, declared, config, files)
}

/// What the manifest asks for and this engine does not apply. A rule that
/// protects something is never accepted and then ignored.
fn refuse_manifest(kind: &ExecutionKind, config: &WorkerConfig) -> Result<(), IsolationError> {
    let field = if *kind != ExecutionKind::FetchHandler {
        "kind (only fetch runs on workerd)"
    } else if config.allow_net.is_some() {
        "allowNet"
    } else if config.egress.is_some() {
        "egress"
    } else if config.sse.is_some() {
        "sse"
    } else {
        return Ok(());
    };
    Err(invalid(format!(
        "the manifest declares {field}, which EDGER_JS_RUNTIME=workerd does not apply yet"
    )))
}

fn read_config_file(root: &Path) -> Result<Option<(&'static str, String)>, IsolationError> {
    let present: Vec<_> = CONFIG_FILES
        .into_iter()
        .filter(|name| root.join(name).symlink_metadata().is_ok())
        .collect();
    let name = match present.as_slice() {
        [] => return Ok(None),
        [name] => *name,
        _ => {
            return Err(invalid(
                "the version has both wrangler.json and wrangler.jsonc; keep only one",
            ))
        }
    };
    let unreadable = |err: std::io::Error| invalid(format!("{name} cannot be read: {err}"));
    let path = inside(root, name).ok_or_else(|| {
        invalid(format!(
            "{name} has to be a file inside the version directory"
        ))
    })?;
    if !path.is_file() {
        return Err(invalid(format!("{name} is not a file")));
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(MAX_CONFIG_BYTES + 1).read_to_end(&mut bytes))
        .map_err(unreadable)?;
    if bytes.len() as u64 > MAX_CONFIG_BYTES {
        return Err(invalid(format!("{name} is larger than 1 MiB")));
    }
    let text = String::from_utf8(bytes).map_err(|_| invalid(format!("{name} is not UTF-8")))?;
    Ok(Some((name, text)))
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

fn resolve(
    root: &Path,
    mut declared: Map<String, Value>,
    config: &WorkerConfig,
    files: WorkerdFiles,
) -> Result<Option<WorkerdApp>, IsolationError> {
    declared.remove("$schema");
    let ignored = PUBLISH_ONLY_FIELDS
        .into_iter()
        .filter(|field| declared.remove(*field).is_some())
        .collect();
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
    if let Some(field) = declared.keys().next() {
        return Err(if NOT_YET_FIELDS.contains(&field.as_str()) {
            invalid(format!("{field} is not accepted yet by EdgeR"))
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
    let main = path_inside(root, "main", &declared_main, files, Path::is_file, "a file")?;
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
        .map(|assets| resolve_assets(root, assets, files))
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
    let of_app = main.clone().unwrap_or_else(|| root.join(&declared_main));
    let mut private = vec![("the main file", of_app)];
    let mut migrations = Vec::new();
    let mut complete = true;
    for of in std::mem::take(&mut data.d1_migrations) {
        let directory = path_inside(
            root,
            "d1_databases.migrations_dir",
            &of.directory,
            files,
            Path::is_dir,
            "a folder",
        )?;
        const PRIVATE: &str = "a migration";
        match directory {
            Some(directory) => {
                let files = migration_files(root, &directory)?;
                private.extend(files.iter().map(|file| (PRIVATE, file.path.clone())));
                private.push((PRIVATE, directory));
                migrations.push(Migrations {
                    database_id: of.database_id,
                    table: of.table,
                    files,
                });
            }
            None => {
                private.push((PRIVATE, root.join(&of.directory)));
                complete = false;
            }
        }
    }
    if let Some((Some(directory), _)) = &assets {
        refuse_public_sources(root, directory, private)?;
    }
    let assets = match assets {
        Some((Some(directory), options)) => Some(Assets { directory, options }),
        // Everything else was judged; the folder comes with the release.
        Some((None, _)) => return Ok(None),
        None => None,
    };
    let Some(main) = main.filter(|_| complete) else {
        return Ok(None);
    };
    Ok(Some(WorkerdApp {
        main,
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

type DeclaredAssets = (Option<PathBuf>, Map<String, Value>);

fn resolve_assets(
    root: &Path,
    assets: Value,
    files: WorkerdFiles,
) -> Result<DeclaredAssets, IsolationError> {
    let Value::Object(mut assets) = assets else {
        return Err(wrong_type("assets", "an object"));
    };
    let directory = assets
        .remove("directory")
        .ok_or_else(|| invalid("assets.directory is missing"))
        .and_then(|directory| string("assets.directory", directory))?;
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
    let directory = path_inside(
        root,
        "assets.directory",
        &directory,
        files,
        Path::is_dir,
        "a folder",
    )?;
    Ok((directory, assets))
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

/// The absolute path of `declared`, links followed. `None` when it is not there
/// yet and a release may create it.
fn path_inside(
    root: &Path,
    field: &str,
    declared: &str,
    files: WorkerdFiles,
    is_expected: fn(&Path) -> bool,
    expected: &str,
) -> Result<Option<PathBuf>, IsolationError> {
    let quoted = shortened(declared);
    let stays = !declared.is_empty()
        && Path::new(declared)
            .components()
            .all(|part| matches!(part, Component::Normal(_) | Component::CurDir));
    if !stays {
        return Err(invalid(format!(
            "{field} has to be a relative path inside the version, without \"..\": {quoted:?}"
        )));
    }
    if files == WorkerdFiles::BeforeRelease && root.join(declared).symlink_metadata().is_err() {
        return Ok(None);
    }
    match inside(root, declared) {
        Some(path) if is_expected(&path) => Ok(Some(path)),
        _ => Err(invalid(format!(
            "{field} is not {expected} of the version: {quoted:?}"
        ))),
    }
}

/// Where `relative` ends, links followed, when that exists below `root`
/// (canonical) and can be written in JSON.
fn inside(root: &Path, relative: &str) -> Option<PathBuf> {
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
    if let Some(key) = secrets.keys().next() {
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

    /// What the app needs the data folder for.
    pub fn data_use(&self) -> WorkerdDataUse {
        self.data.data_use()
    }
}
