//! The environment variables of an app version (EDG-60): where each value comes
//! from, which names can be set, and the text of a `.env` file. No I/O.

use std::collections::{BTreeMap, HashMap};
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::error::CoreError;

/// 16 KiB, as the value of a secret.
pub const MAX_ENV_VALUE_BYTES: usize = 16 * 1024;
/// Names and values together, for the start of a process has a limit too.
pub const MAX_ENV_TOTAL_BYTES: usize = 128 * 1024;
const MAX_ENV_NAME_BYTES: usize = 128;

/// The names of Deno that only the code of an app reads.
const DENO_NAMES_OF_AN_APP: [&str; 5] = [
    "DENO_AUTH_TOKENS",
    "DENO_DEPLOYMENT_ID",
    "DENO_ENV",
    "DENO_KV_ACCESS_TOKEN",
    "DENO_REGION",
];

/// What the system or Deno reads for itself when the process of an app starts, or
/// outside its sandbox (EDG-208). An app never gives these to its process, whatever
/// they come from: they would decide what the sandbox is. A new name of Deno is one
/// of them until somebody looks at it.
pub fn is_process_env_name(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    let of_deno = name.starts_with("DENO_") && !DENO_NAMES_OF_AN_APP.contains(&name.as_str());
    of_deno
        || name.starts_with("LD_")
        || name.starts_with("DYLD_")
        || ["GCONV_PATH", "GLIBC_TUNABLES", "NODE_V8_COVERAGE"].contains(&name.as_str())
}

/// Not a variable of the app: EdgeR or the process itself uses these.
pub fn is_reserved_env_name(name: &str) -> bool {
    is_process_env_name(name) || name.to_ascii_uppercase().starts_with("EDGER_")
}

fn is_env_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    name.len() <= MAX_ENV_NAME_BYTES
        && bytes
            .next()
            .is_some_and(|first| first.is_ascii_alphabetic() || first == b'_')
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

pub fn validate_env_name(name: &str) -> Result<(), CoreError> {
    if !is_env_name(name) {
        return Err(CoreError::validation(
            "name",
            "the name of a variable has letters, digits and _, does not start with a digit and has at most 128 characters",
        ));
    }
    if is_reserved_env_name(name) {
        return Err(CoreError::validation(
            "name",
            "the names of EdgeR (EDGER_) and the ones that the system or Deno reads (LD_, DENO_) are reserved",
        ));
    }
    Ok(())
}

/// The message never has the value.
pub fn validate_env_value(value: &str) -> Result<(), CoreError> {
    if value.len() > MAX_ENV_VALUE_BYTES {
        return Err(CoreError::validation(
            "value",
            format!("the value has at most {MAX_ENV_VALUE_BYTES} bytes (16 KiB)"),
        ));
    }
    if value.contains('\0') {
        return Err(CoreError::validation("value", "the value has a NUL"));
    }
    Ok(())
}

/// What EdgeR keeps next to the files of a version, which the package never brings
/// ready.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnvSettings {
    /// From the `.env` of the package.
    #[serde(default)]
    pub file: BTreeMap<String, String>,
    /// What the operator chose; `None` takes the variable away.
    #[serde(default)]
    pub operator: BTreeMap<String, Option<String>>,
}

impl EnvSettings {
    pub fn is_empty(&self) -> bool {
        self.file.is_empty() && self.operator.is_empty()
    }

    pub fn validate_size(&self) -> Result<(), CoreError> {
        let file = self
            .file
            .iter()
            .map(|(name, value)| name.len() + value.len());
        let operator = self.operator.iter();
        let operator =
            operator.map(|(name, value)| name.len() + value.as_ref().map_or(0, String::len));
        if file.chain(operator).sum::<usize>() > MAX_ENV_TOTAL_BYTES {
            return Err(CoreError::validation(
                "env",
                format!("the variables of a version have at most {MAX_ENV_TOTAL_BYTES} bytes together (128 KiB)"),
            ));
        }
        Ok(())
    }
}

/// Only the names: a `.env` often has what should be a secret.
impl fmt::Debug for EnvSettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EnvSettings")
            .field("file", &self.file.keys())
            .field("operator", &self.operator.keys())
            .finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum EnvSource {
    Operator,
    Manifest,
    File,
}

#[derive(Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EnvVariable {
    pub name: String,
    /// `None` for one of the package that the operator took away.
    pub value: Option<String>,
    pub source: EnvSource,
    /// The package has a value of its own under the one of the operator.
    pub in_package: bool,
}

/// A value has one source: the operator, else the manifest, else the `.env`.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct EnvSources {
    pub manifest: BTreeMap<String, String>,
    pub settings: EnvSettings,
}

impl fmt::Debug for EnvSources {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EnvSources")
            .field("manifest", &self.manifest.keys())
            .field("settings", &self.settings)
            .finish()
    }
}

impl EnvSources {
    /// Without what the operator set: for the `release` command, which runs outside
    /// the sandbox and only root can bring.
    pub fn of_the_package(&self) -> HashMap<String, String> {
        let file = self.settings.file.iter();
        file.chain(&self.manifest)
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect()
    }

    /// What a process gets. A declared secret is never a variable, nor is a name
    /// that is of the process itself: a version already on disk can have one.
    pub fn effective(&self, secrets: &[String]) -> HashMap<String, String> {
        let mut env = self.of_the_package();
        for (name, value) in &self.settings.operator {
            match value {
                Some(value) => env.insert(name.clone(), value.clone()),
                None => env.remove(name),
            };
        }
        env.retain(|name, _| !secrets.contains(name) && !is_process_env_name(name));
        env
    }

    /// Every variable by name, the ones that were taken away too.
    pub fn list(&self) -> Vec<EnvVariable> {
        let mut variables = BTreeMap::new();
        let mut add = |name: &String, value: Option<&String>, source| {
            let in_package = source != EnvSource::Operator || variables.contains_key(name);
            let variable = EnvVariable {
                name: name.clone(),
                value: value.cloned(),
                source,
                in_package,
            };
            variables.insert(name.clone(), variable);
        };
        for (name, value) in &self.settings.file {
            add(name, Some(value), EnvSource::File);
        }
        for (name, value) in &self.manifest {
            add(name, Some(value), EnvSource::Manifest);
        }
        for (name, value) in &self.settings.operator {
            add(name, value.as_ref(), EnvSource::Operator);
        }
        // What was taken away and the package does not have (any more) is nothing.
        let mut variables: Vec<_> = variables.into_values().collect();
        variables.retain(|variable| {
            (variable.value.is_some() || variable.in_package)
                && !is_process_env_name(&variable.name)
        });
        variables
    }
}

/// The variables of a `.env` file, in the format that the libraries of the same
/// name read, as data: nothing is run, and `$NAME` stays as it is written.
///
/// `NAME=value` in each line, with or without `export`. A value without quotes
/// loses the spaces around it and a comment, which is a `#` after a space. Between
/// quotes (`'`, `"` or `` ` ``) it can have more than one line, and only `"` knows
/// `\n`, `\r`, `\t`, `\\`, `\"` and `\$`. The last of two equal names counts.
///
/// An error says the line and never what is in it.
pub fn parse_dotenv(text: &str) -> Result<BTreeMap<String, String>, CoreError> {
    let mut rest = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut variables = BTreeMap::new();
    loop {
        rest = rest.trim_start();
        if rest.is_empty() {
            return Ok(variables);
        }
        let line = text[..text.len() - rest.len()].matches('\n').count() + 1;
        let refused = |what: &str| CoreError::validation(".env", format!("line {line}: {what}"));
        if rest.starts_with('#') {
            rest = after_the_line(rest);
            continue;
        }
        let end = rest.find('\n').unwrap_or(rest.len());
        let Some(equals) = rest[..end].find('=') else {
            return Err(refused("expected NAME=value"));
        };
        let name = rest[..equals].trim_end();
        let name = match name.strip_prefix("export") {
            Some(after) if after.starts_with([' ', '\t']) => after.trim_start(),
            _ => name,
        };
        if !is_env_name(name) {
            return Err(refused("the name of the variable is not valid"));
        }
        let value = rest[equals + 1..].trim_start_matches([' ', '\t']);
        let value = match value.chars().next() {
            Some(quote @ ('"' | '\'' | '`')) => {
                let (value, after) = quoted(&value[1..], quote)
                    .ok_or_else(|| refused("the quotes are not closed"))?;
                let end = after.find('\n').unwrap_or(after.len());
                let trailing = after[..end].trim();
                if !trailing.is_empty() && !trailing.starts_with('#') {
                    return Err(refused("there is text after the closing quotes"));
                }
                rest = &after[end..];
                value
            }
            _ => {
                rest = &rest[end..];
                let value = &value[..value.find('\n').unwrap_or(value.len())];
                without_comment(value).trim().to_string()
            }
        };
        validate_env_value(&value).map_err(|error| refused(&error.message))?;
        variables.insert(name.to_string(), value);
    }
}

fn after_the_line(text: &str) -> &str {
    text.find('\n').map_or("", |end| &text[end..])
}

fn without_comment(value: &str) -> &str {
    let mut before = ' ';
    for (at, now) in value.char_indices() {
        if now == '#' && before.is_whitespace() {
            return &value[..at];
        }
        before = now;
    }
    value
}

/// The value up to `quote`, and what comes after it.
fn quoted(text: &str, quote: char) -> Option<(String, &str)> {
    let mut value = String::new();
    let mut chars = text.char_indices();
    while let Some((at, now)) = chars.next() {
        if now == quote {
            return Some((value, &text[at + 1..]));
        }
        if now != '\\' || quote != '"' {
            value.push(now);
            continue;
        }
        match chars.next()?.1 {
            'n' => value.push('\n'),
            'r' => value.push('\r'),
            't' => value.push('\t'),
            same @ ('\\' | '"' | '$') => value.push(same),
            other => value.extend(['\\', other]),
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    fn parsed(text: &str) -> Vec<(String, String)> {
        parse_dotenv(text).unwrap().into_iter().collect()
    }

    fn pairs(expected: &[(&str, &str)]) -> Vec<(String, String)> {
        let pair = |(name, value): &(&str, &str)| (name.to_string(), value.to_string());
        expected.iter().map(pair).collect()
    }

    #[test]
    fn a_dotenv_is_read_as_its_libraries_do() {
        let text = "\u{feff}# a comment\r\n\r\nA=1\r\n  B = two words  # why\r\nexport C=x#y\r\n\
                    D=\r\nE='single \\n $A #'\r\nF=\"a\\nb\\\\ \\\"q\\\" \\$A \\d\" # after\r\n\
                    G=`it's \"both\"`\r\nexport=no\r\nA=last";
        assert_eq!(
            parsed(text),
            pairs(&[
                ("A", "last"),
                ("B", "two words"),
                ("C", "x#y"),
                ("D", ""),
                ("E", "single \\n $A #"),
                ("F", "a\nb\\ \"q\" $A \\d"),
                ("G", "it's \"both\""),
                ("export", "no"),
            ])
        );
        assert_eq!(
            parsed("K='one\ntwo'\nL=$(id) ${K}"),
            pairs(&[("K", "one\ntwo"), ("L", "$(id) ${K}")])
        );
        assert_eq!(parsed("A=#none\nB=é # x"), pairs(&[("A", ""), ("B", "é")]));
        assert_eq!(parsed(" \n\t"), []);
    }

    #[test]
    fn an_error_says_the_line_and_never_the_text() {
        for (text, line) in [
            ("A=1\nsecret-text\n", 2),
            ("A='1\n2'\n\n1B=secret-text", 4),
            ("A.B=secret-text", 1),
            ("=secret-text", 1),
            ("A=1\nB=\"secret-text\n\n", 2),
            ("A=\"secret-text\\", 1),
            ("A='x' secret-text", 1),
            ("A=secret-text\0", 1),
        ] {
            let error = parse_dotenv(text).unwrap_err();
            assert_eq!(error.code, "VALIDATION_ERROR", "{text:?}");
            assert!(error.message.contains(&format!("line {line}:")), "{error}");
            assert!(!error.message.contains("secret-text"), "{error}");
        }
        let long = format!("A={}", "x".repeat(MAX_ENV_VALUE_BYTES + 1));
        parse_dotenv(&long).unwrap_err();
    }

    fn sources() -> EnvSources {
        let owned = |pairs: &[(&str, &str)]| {
            let pair = |(name, value): &(&str, &str)| (name.to_string(), value.to_string());
            pairs.iter().map(pair).collect::<BTreeMap<_, _>>()
        };
        let operator = [
            ("A", Some("operator")),
            ("B", None),
            ("GONE", None),
            ("NEW", Some("")),
        ];
        EnvSources {
            manifest: owned(&[("A", "manifest"), ("B", "manifest"), ("C", "manifest")]),
            settings: EnvSettings {
                file: owned(&[("C", "file"), ("D", "file"), ("SECRET", "file")]),
                operator: operator
                    .map(|(name, value)| (name.to_string(), value.map(str::to_string)))
                    .into(),
            },
        }
    }

    #[test]
    fn the_operator_comes_before_the_manifest_and_the_manifest_before_the_file() {
        let sources = sources();
        let sorted = |env: HashMap<String, String>| env.into_iter().collect::<BTreeMap<_, _>>();
        let effective = sorted(sources.effective(&["SECRET".to_string()]));
        let expected = pairs(&[
            ("A", "operator"),
            ("C", "manifest"),
            ("D", "file"),
            ("NEW", ""),
        ]);
        assert_eq!(effective.into_iter().collect::<Vec<_>>(), expected);
        let package = sorted(sources.of_the_package());
        assert_eq!(package["A"], "manifest");
        assert_eq!(package["B"], "manifest");
        assert!(!package.contains_key("NEW"));

        let listed: Vec<_> = sources
            .list()
            .into_iter()
            .map(|it| (it.name, it.value.is_some(), it.source, it.in_package))
            .collect();
        let row =
            |name: &str, value, source, in_package| (name.to_string(), value, source, in_package);
        assert_eq!(
            listed,
            [
                row("A", true, EnvSource::Operator, true),
                row("B", false, EnvSource::Operator, true),
                row("C", true, EnvSource::Manifest, true),
                row("D", true, EnvSource::File, true),
                row("NEW", true, EnvSource::Operator, false),
                row("SECRET", true, EnvSource::File, true),
            ]
        );
        assert!(
            !format!("{sources:?}").contains("manifest\""),
            "{sources:?}"
        );
    }

    #[test]
    fn the_names_of_edger_and_the_ones_that_no_shell_takes_are_refused() {
        for name in ["A", "_a1", "Path"] {
            validate_env_name(name).unwrap();
        }
        let long = "A".repeat(129);
        for name in [
            "",
            "1A",
            "A-B",
            "A B",
            "É",
            "EDGER_X",
            "edger_x",
            "deno_dir",
            "LD_PRELOAD",
            &long,
        ] {
            validate_env_name(name).unwrap_err();
        }
    }

    #[test]
    fn a_name_that_the_process_reads_for_itself_is_never_a_variable() {
        let of_the_process = [
            "LD_PRELOAD",
            "ld_library_path",
            "DYLD_INSERT_LIBRARIES",
            "GLIBC_TUNABLES",
            "GCONV_PATH",
            "DENO_DIR",
            "DENO_V8_FLAGS",
            "DENO_A_NEW_ONE",
            "NODE_V8_COVERAGE",
        ];
        let of_the_app = [
            "DENO_ENV",
            "DENO",
            "NODE_ENV",
            "OLD_X",
            "HOME",
            "MY_LD_PRELOAD",
        ];
        let manifest = of_the_process.iter().chain(&of_the_app);
        let sources = EnvSources {
            manifest: manifest
                .map(|name| (name.to_string(), "x".to_string()))
                .collect(),
            ..Default::default()
        };
        let expected = BTreeSet::from(of_the_app.map(str::to_string));
        assert_eq!(
            sources.effective(&[]).into_keys().collect::<BTreeSet<_>>(),
            expected
        );
        let listed: BTreeSet<_> = sources.list().into_iter().map(|it| it.name).collect();
        assert_eq!(listed, expected);
    }
}
