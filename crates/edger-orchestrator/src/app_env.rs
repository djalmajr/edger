//! The variables of an app version that are not in its manifest (EDG-60): what the
//! operator chose and what the `.env` of the package brought, in one file of the
//! version directory. It goes with the version, as the other marks of EdgeR, and
//! a package never brings it.
//!
//! The rules of the values are in `edger_core::env_vars`.

use std::collections::BTreeSet;
use std::os::fd::OwnedFd;
use std::path::Path;

use edger_core::env_vars::{is_reserved_env_name, parse_dotenv, EnvSettings};
use edger_core::{CoreError, WorkerConfig};
use edger_isolation::version_dir::{self, DirError};
use serde::Serialize;
use std::io::Read;

use crate::deploy::{deploy_io, fold_reserved_name};

pub(crate) const ENV_FILE: &str = ".edger-env";
const DOTENV: &str = ".env";
const MAX_DOTENV_BYTES: u64 = 256 * 1024;

/// The file itself or the temporary one of a write, in any case.
pub(crate) fn is_env_file_name(name: &str) -> bool {
    let folded = fold_reserved_name(name);
    folded == ENV_FILE || (folded.starts_with(".edger-env-") && folded.ends_with(".tmp"))
}

/// What a package or an upload did with its `.env`; names, never values.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportedEnv {
    pub imported: Vec<String>,
    /// They had a value already, which stays.
    pub kept: Vec<String>,
    /// Reserved names, and the ones that the app declares as secrets.
    pub ignored: Vec<String>,
}

fn open(dir: &Path) -> Result<OwnedFd, CoreError> {
    version_dir::open_version_dir(dir)
        .map_err(|error| deploy_io(format!("failed to open {}: {error}", dir.display())))
}

/// `None` without the file. A link there is an error: it is never followed.
fn read_text(dir: &OwnedFd, name: &str, limit: u64) -> Result<Option<Vec<u8>>, CoreError> {
    let failed = |error| deploy_io(format!("failed to read {name}: {error}"));
    let file = match version_dir::open_file(dir, name.as_ref()).map_err(DirError::into_io) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        file => file.map_err(failed)?,
    };
    let mut text = Vec::new();
    file.take(limit + 1)
        .read_to_end(&mut text)
        .map_err(failed)?;
    if text.len() as u64 > limit {
        return Err(CoreError::validation(
            name,
            format!("the file has more than {limit} bytes"),
        ));
    }
    Ok(Some(text))
}

/// A version whose file cannot be read does not run without what the operator
/// chose: it could be the address of its database.
pub(crate) fn read_settings(dir: &Path) -> Result<EnvSettings, CoreError> {
    let settings = match version_dir::open_version_dir(dir) {
        // An index can have a directory that is not there (tests, a version that
        // left): the other marks say nothing then, and neither does this one.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Default::default()),
        opened => opened
            .map_err(|error| deploy_io(format!("failed to open {}: {error}", dir.display())))?,
    };
    let Some(text) = read_text(&settings, ENV_FILE, 4 * 1024 * 1024)? else {
        return Ok(EnvSettings::default());
    };
    // The error of the parser could quote a value.
    serde_json::from_slice(&text)
        .map_err(|_| deploy_io(format!("{} is not valid", dir.join(ENV_FILE).display())))
}

pub(crate) fn write_settings(dir: &Path, settings: &EnvSettings) -> Result<(), CoreError> {
    settings.validate_size()?;
    let failed = |error| {
        deploy_io(format!(
            "failed to write {}: {error}",
            dir.join(ENV_FILE).display()
        ))
    };
    let opened = open(dir)?;
    if settings.is_empty() {
        let removed = rustix::fs::unlinkat(&opened, ENV_FILE, rustix::fs::AtFlags::empty());
        return match removed.map_err(std::io::Error::from) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(failed(error)),
            _ => {
                version_dir::sync_dir(&opened);
                Ok(())
            }
        };
    }
    let text = serde_json::to_string(settings).map_err(|error| deploy_io(error.to_string()))?;
    version_dir::publish_private_file(&opened, ENV_FILE, &text).map_err(failed)
}

/// The load of a version, from the directory it is in.
pub(crate) fn apply(config: &mut WorkerConfig, dir: &Path) -> Result<(), CoreError> {
    let settings = read_settings(dir)?;
    if !settings.is_empty() {
        config.set_env(settings);
    }
    Ok(())
}

/// The `.env` in the root of `files`, when there is one, into `settings`. A name
/// that has a value already keeps it. Nothing is written: an error is a refusal.
pub(crate) fn import(
    files: &Path,
    config: &WorkerConfig,
    settings: &mut EnvSettings,
) -> Result<Option<ImportedEnv>, CoreError> {
    let opened = open(files)?;
    let kind = version_dir::entry_kind(&opened, DOTENV.as_ref())
        .map_err(|error| deploy_io(format!("failed to look at {DOTENV}: {}", error.into_io())))?;
    if !kind.is_some_and(|kind| kind.is_file()) {
        return Ok(None);
    }
    let text = read_text(&opened, DOTENV, MAX_DOTENV_BYTES)?.unwrap_or_default();
    let text = std::str::from_utf8(&text)
        .map_err(|_| CoreError::validation(DOTENV, "the file is not UTF-8 text"))?;
    let mut result = ImportedEnv::default();
    for (name, value) in parse_dotenv(text)? {
        if is_reserved_env_name(&name) || config.secrets.contains(&name) {
            result.ignored.push(name);
        } else if settings.file.contains_key(&name)
            || settings.operator.contains_key(&name)
            || config.env_sources.manifest.contains_key(&name)
        {
            result.kept.push(name);
        } else {
            settings.file.insert(name.clone(), value);
            result.imported.push(name);
        }
    }
    settings.validate_size()?;
    Ok(Some(result))
}

/// [`import`], and the files are left as the version keeps them: without the
/// `.env`, and with the file of EdgeR.
pub(crate) fn import_into(
    files: &Path,
    config: &WorkerConfig,
    mut settings: EnvSettings,
) -> Result<Option<ImportedEnv>, CoreError> {
    let imported = import(files, config, &mut settings)?;
    write_settings(files, &settings)?;
    if imported.is_some() {
        // The app gets it as variables, and the file is not left to be read.
        rustix::fs::unlinkat(open(files)?, DOTENV, rustix::fs::AtFlags::empty())
            .map_err(|error| deploy_io(format!("failed to remove {DOTENV}: {error}")))?;
    }
    Ok(imported)
}

/// A package does not bring the file of EdgeR.
pub(crate) fn purge(dir: &Path) -> Result<(), CoreError> {
    crate::deploy::purge_marker(dir, ENV_FILE, is_env_file_name)
}

/// What a new version starts with: the choices of the operator in the version at
/// `previous`. The `.env` of that package stays with it.
pub(crate) fn inherited(previous: &Path, config: &WorkerConfig) -> Result<EnvSettings, CoreError> {
    let secrets: BTreeSet<_> = config.secrets.iter().collect();
    let mut operator = read_settings(previous)?.operator;
    operator.retain(|name, _| !secrets.contains(name));
    Ok(EnvSettings {
        operator,
        ..Default::default()
    })
}
