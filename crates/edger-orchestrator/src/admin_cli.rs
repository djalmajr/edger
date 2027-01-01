//! `edger admin`: a client of the local Admin API, for use inside the pod
//! (`kubectl exec`). It never reads or writes EdgeR files directly; every
//! rule, lock and event of the API applies as usual. No tracing is started,
//! no database or volume is opened, and it never becomes a guardian.
//!
//! The command table below is the whole surface: each entry carries the
//! words, the method, the path template, the arguments (each with where it
//! goes: path, query, header or JSON body) and the columns of its list
//! output. A new named command is one entry here.

use std::collections::{BTreeMap, HashSet};
use std::ffi::OsString;
use std::io::{self, IsTerminal, Write};
use std::process::ExitCode;
use std::time::Duration;

use reqwest::header::{AUTHORIZATION, CONTENT_TYPE};
use reqwest::{Client, Method, StatusCode, Url};
use serde_json::{json, Map, Value};
use tokio::io::AsyncReadExt;

/// Where the input of a command comes from. Production reads the real
/// standard input once, on demand; tests hand the bytes in.
pub enum StdinSource {
    Live,
    Bytes(Vec<u8>),
}

async fn read_stdin(source: &StdinSource) -> io::Result<Vec<u8>> {
    match source {
        StdinSource::Live => {
            let mut bytes = Vec::new();
            tokio::io::stdin().read_to_end(&mut bytes).await?;
            Ok(bytes)
        }
        StdinSource::Bytes(bytes) => Ok(bytes.clone()),
    }
}

/// A credential that never shows up in a `Debug` dump.
struct Credential(String);

impl std::fmt::Debug for Credential {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("[redacted]")
    }
}

impl Credential {
    fn header_value(&self) -> Option<reqwest::header::HeaderValue> {
        reqwest::header::HeaderValue::from_str(&format!("Bearer {}", self.0)).ok()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum BodyKind {
    None,
    /// An empty body.
    Empty,
    /// `{"value": <stdin>}` for `secrets set`.
    Secret,
    /// The zip bytes of a file argument, or of standard input for `-`.
    Install,
    /// A JSON body built from the `BodyField` bindings of the table.
    Json,
    /// A download written to standard output or `--output`, in pieces.
    Download,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum OutputKind {
    Table,
    Fields,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum FieldKind {
    Text,
    Csv,
    U64,
    Bool,
}

#[derive(Clone, Copy)]
pub enum Binding {
    /// Percent-escaped into the `{placeholder}` of the path template.
    Path(&'static str),
    /// Percent-escaped into the query string.
    Query(&'static str),
    /// A flag that becomes `key=true` in the query string.
    QueryTrue(&'static str),
    /// Sent as a header.
    Header(&'static str),
    /// Sent as a field of the JSON body.
    BodyField(&'static str, FieldKind),
}

#[derive(Clone, Copy)]
pub struct Arg {
    /// The positional name (`app`) or the option token (`--version`).
    pub name: &'static str,
    pub takes_value: bool,
    /// Value options the API needs (e.g. `--quota-bytes`).
    pub required: bool,
    pub bindings: &'static [Binding],
}

pub struct Spec {
    pub group: &'static str,
    pub name: &'static str,
    pub usage: &'static str,
    pub method: &'static str,
    pub path: &'static str,
    pub args: &'static [Arg],
    pub destructive: bool,
    pub body: BodyKind,
    pub output: OutputKind,
    pub columns: &'static [&'static str],
    pub list_key: Option<&'static str>,
}

fn positional(args: &'static [Arg]) -> Vec<&'static Arg> {
    args.iter()
        .filter(|arg| !arg.takes_value && !arg.name.starts_with("--"))
        .collect()
}

const APP: Arg = Arg {
    name: "app",
    takes_value: false,
    required: true,
    bindings: &[Binding::Path("name")],
};
const VERSION: Arg = Arg {
    name: "version",
    takes_value: false,
    required: true,
    bindings: &[Binding::Query("version")],
};
const VERSION_OPT: Arg = Arg {
    name: "--version",
    takes_value: true,
    required: false,
    bindings: &[Binding::Query("version")],
};
const YES: Arg = Arg {
    name: "--yes",
    takes_value: false,
    required: false,
    bindings: &[],
};
const VARIABLE: Arg = Arg {
    name: "name",
    takes_value: false,
    required: true,
    bindings: &[Binding::Path("variable")],
};
const RECYCLE: Arg = Arg {
    name: "--recycle",
    takes_value: false,
    required: false,
    bindings: &[Binding::QueryTrue("recycle")],
};
const ID: Arg = Arg {
    name: "id",
    takes_value: false,
    required: true,
    bindings: &[Binding::Path("id")],
};

macro_rules! query_option {
    ($name:expr, $key:expr) => {
        Arg {
            name: $name,
            takes_value: true,
            required: false,
            bindings: &[Binding::Query($key)],
        }
    };
}

pub const COMMANDS: &[Spec] = &[
    Spec {
        group: "workers",
        name: "list",
        usage: "workers list [--json]",
        method: "GET",
        path: "/api/admin/workers",
        args: &[],
        destructive: false,
        body: BodyKind::None,
        output: OutputKind::Table,
        columns: &["name", "version", "status", "kind", "origin", "visibility"],
        list_key: Some("workers"),
    },
    Spec {
        group: "workers",
        name: "enable",
        usage: "workers enable <app> [--version <v>] [--json]",
        method: "POST",
        path: "/api/admin/workers/{name}/enable",
        args: &[APP, VERSION_OPT],
        destructive: false,
        body: BodyKind::None,
        output: OutputKind::Fields,
        columns: &[],
        list_key: None,
    },
    Spec {
        group: "workers",
        name: "disable",
        usage: "workers disable <app> [--version <v> | --all-versions] [--json]",
        method: "POST",
        path: "/api/admin/workers/{name}/disable",
        args: &[
            APP,
            VERSION_OPT,
            Arg {
                name: "--all-versions",
                takes_value: false,
                required: false,
                bindings: &[Binding::QueryTrue("all")],
            },
        ],
        destructive: false,
        body: BodyKind::None,
        output: OutputKind::Fields,
        columns: &[],
        list_key: None,
    },
    Spec {
        group: "workers",
        name: "promote",
        usage: "workers promote <app> <version> [--json]",
        method: "POST",
        path: "/api/admin/workers/{name}/promote",
        args: &[APP, VERSION],
        destructive: false,
        body: BodyKind::None,
        output: OutputKind::Fields,
        columns: &[],
        list_key: None,
    },
    Spec {
        group: "workers",
        name: "recycle",
        usage: "workers recycle <app> <version> [--json]",
        method: "POST",
        path: "/api/admin/workers/{name}/recycle",
        args: &[APP, VERSION],
        destructive: false,
        body: BodyKind::None,
        output: OutputKind::Fields,
        columns: &[],
        list_key: None,
    },
    Spec {
        group: "workers",
        name: "health",
        usage: "workers health <app> <version> [--json]",
        method: "POST",
        path: "/api/admin/workers/{name}/health-check",
        args: &[APP, VERSION],
        destructive: false,
        body: BodyKind::None,
        output: OutputKind::Fields,
        columns: &[],
        list_key: None,
    },
    Spec {
        group: "workers",
        name: "delete",
        usage: "workers delete <app> (--version <v> | --all-versions [--purge]) --yes [--json]",
        method: "DELETE",
        path: "/api/admin/workers/{name}",
        args: &[
            APP,
            VERSION_OPT,
            Arg {
                name: "--all-versions",
                takes_value: false,
                required: false,
                bindings: &[],
            },
            Arg {
                name: "--purge",
                takes_value: false,
                required: false,
                bindings: &[Binding::QueryTrue("purge")],
            },
            YES,
        ],
        destructive: true,
        body: BodyKind::None,
        output: OutputKind::Fields,
        columns: &[],
        list_key: None,
    },
    Spec {
        group: "workers",
        name: "inspect",
        usage: "workers inspect <file.zip|-> [--staged] [--json]",
        method: "POST",
        path: "/api/admin/workers/inspect",
        args: &[
            Arg {
                name: "file",
                takes_value: false,
                required: true,
                bindings: &[],
            },
            Arg {
                name: "--staged",
                takes_value: false,
                required: false,
                bindings: &[Binding::QueryTrue("staged")],
            },
        ],
        destructive: false,
        body: BodyKind::Install,
        output: OutputKind::Fields,
        columns: &[],
        list_key: None,
    },
    Spec {
        group: "workers",
        name: "install",
        usage: "workers install <file.zip|-> [--force --expected-revision <rev>] [--staged] [--json]",
        method: "POST",
        path: "/api/admin/workers/install",
        args: &[
            Arg {
                name: "file",
                takes_value: false,
                required: true,
                bindings: &[],
            },
            Arg {
                name: "--force",
                takes_value: false,
                required: false,
                bindings: &[Binding::QueryTrue("force")],
            },
            Arg {
                name: "--expected-revision",
                takes_value: true,
                required: false,
                bindings: &[Binding::Header("x-edger-expected-revision")],
            },
            Arg {
                name: "--staged",
                takes_value: false,
                required: false,
                bindings: &[Binding::QueryTrue("staged")],
            },
        ],
        destructive: false,
        body: BodyKind::Install,
        output: OutputKind::Fields,
        columns: &[],
        list_key: None,
    },
    Spec {
        group: "workers",
        name: "cleanup",
        usage: "workers cleanup [--keep <n>] [--yes] [--json]",
        method: "POST",
        path: "/api/admin/workers/cleanup",
        args: &[
            Arg {
                name: "--keep",
                takes_value: true,
                required: false,
                bindings: &[Binding::Query("keep")],
            },
            // Without it the answer is the list, and nothing leaves.
            Arg {
                name: "--yes",
                takes_value: false,
                required: false,
                bindings: &[Binding::QueryTrue("apply")],
            },
        ],
        destructive: false,
        body: BodyKind::None,
        output: OutputKind::Fields,
        columns: &[],
        list_key: None,
    },
    Spec {
        group: "workers",
        name: "rescan",
        usage: "workers rescan [--dry-run] [--json]",
        method: "POST",
        path: "/api/admin/workers/rescan",
        args: &[Arg {
            name: "--dry-run",
            takes_value: false,
            required: false,
            bindings: &[Binding::BodyField("dryRun", FieldKind::Bool)],
        }],
        destructive: false,
        body: BodyKind::Json,
        output: OutputKind::Fields,
        columns: &[],
        list_key: None,
    },
    Spec {
        group: "env",
        name: "list",
        usage: "env list <app> <version> [--json]",
        method: "GET",
        path: "/api/admin/workers/{name}/env",
        args: &[
            APP,
            VERSION,
        ],
        destructive: false,
        body: BodyKind::None,
        output: OutputKind::Table,
        columns: &["name", "value", "source"],
        list_key: Some("variables"),
    },
    Spec {
        group: "env",
        name: "set",
        usage: "env set <app> <version> <name> [--recycle] [--json]  (value on standard input)",
        method: "PUT",
        path: "/api/admin/workers/{name}/env/{variable}",
        args: &[
            APP,
            VERSION,
            VARIABLE,
            RECYCLE,
        ],
        destructive: false,
        body: BodyKind::Secret,
        output: OutputKind::Fields,
        columns: &[],
        list_key: None,
    },
    Spec {
        group: "env",
        name: "delete",
        usage: "env delete <app> <version> <name> [--recycle] --yes [--json]",
        method: "DELETE",
        path: "/api/admin/workers/{name}/env/{variable}",
        args: &[
            APP,
            VERSION,
            VARIABLE,
            RECYCLE,
            YES,
        ],
        destructive: true,
        body: BodyKind::None,
        output: OutputKind::Fields,
        columns: &[],
        list_key: None,
    },
    Spec {
        group: "env",
        name: "restore",
        usage: "env restore <app> <version> <name> [--recycle] [--json]",
        method: "POST",
        path: "/api/admin/workers/{name}/env/{variable}/restore",
        args: &[
            APP,
            VERSION,
            VARIABLE,
            RECYCLE,
        ],
        destructive: false,
        body: BodyKind::None,
        output: OutputKind::Fields,
        columns: &[],
        list_key: None,
    },
    // (EDG-221) O histórico de mudanças do app: quem, por onde, quando.
    Spec {
        group: "deployments",
        name: "list",
        usage: "deployments list <app> [--limit <n>] [--before <id>] [--json]",
        method: "GET",
        path: "/api/admin/workers/{name}/deployments",
        args: &[
            APP,
            query_option!("--limit", "limit"),
            query_option!("--before", "before"),
        ],
        destructive: false,
        body: BodyKind::None,
        output: OutputKind::Table,
        columns: &["id", "version", "action", "at", "via", "note"],
        list_key: Some("deployments"),
    },
    Spec {
        group: "deployments",
        name: "live",
        usage: "deployments live [--json]",
        method: "GET",
        path: "/api/admin/deployments",
        args: &[],
        destructive: false,
        body: BodyKind::None,
        output: OutputKind::Table,
        columns: &["app", "version", "default", "action", "at", "via"],
        list_key: Some("live"),
    },
    Spec {
        group: "secrets",
        name: "list",
        usage: "secrets list <app> [--json]",
        method: "GET",
        path: "/api/admin/workers/{name}/secrets",
        args: &[APP],
        destructive: false,
        body: BodyKind::None,
        output: OutputKind::Table,
        columns: &["name", "version", "createdAt", "updatedAt"],
        list_key: None,
    },
    Spec {
        group: "secrets",
        name: "set",
        usage: "secrets set <app> <name> [--recycle] [--json]  (value on standard input)",
        method: "PUT",
        path: "/api/admin/workers/{name}/secrets/{secret}",
        args: &[
            APP,
            Arg {
                name: "name",
                takes_value: false,
                required: true,
                bindings: &[Binding::Path("secret")],
            },
            RECYCLE,
        ],
        destructive: false,
        body: BodyKind::Secret,
        output: OutputKind::Fields,
        columns: &[],
        list_key: None,
    },
    Spec {
        group: "secrets",
        name: "restore",
        usage: "secrets restore <app> <name> <version> [--recycle] [--json]",
        method: "POST",
        path: "/api/admin/workers/{name}/secrets/{secret}/restore",
        args: &[
            APP,
            Arg {
                name: "name",
                takes_value: false,
                required: true,
                bindings: &[Binding::Path("secret")],
            },
            VERSION,
            RECYCLE,
        ],
        destructive: false,
        body: BodyKind::None,
        output: OutputKind::Fields,
        columns: &[],
        list_key: None,
    },
    Spec {
        group: "secrets",
        name: "bind",
        usage: "secrets bind <app> <name> <key> <field> [--version <n>] [--recycle] [--json]",
        method: "PUT",
        path: "/api/admin/workers/{name}/secrets/{secret}/reference",
        args: &[
            APP,
            Arg {
                name: "name",
                takes_value: false,
                required: true,
                bindings: &[Binding::Path("secret")],
            },
            Arg {
                name: "key",
                takes_value: false,
                required: true,
                bindings: &[Binding::BodyField("key", FieldKind::Text)],
            },
            Arg {
                name: "field",
                takes_value: false,
                required: true,
                bindings: &[Binding::BodyField("field", FieldKind::Text)],
            },
            Arg {
                name: "--version",
                takes_value: true,
                required: false,
                bindings: &[Binding::BodyField("version", FieldKind::U64)],
            },
            RECYCLE,
        ],
        destructive: false,
        body: BodyKind::Json,
        output: OutputKind::Fields,
        columns: &[],
        list_key: None,
    },
    Spec {
        group: "secrets",
        name: "rotate",
        usage: "secrets rotate <app> <name> [--recycle] [--json]",
        method: "POST",
        path: "/api/admin/workers/{name}/secrets/{secret}/rotate",
        args: &[
            APP,
            Arg {
                name: "name",
                takes_value: false,
                required: true,
                bindings: &[Binding::Path("secret")],
            },
            RECYCLE,
        ],
        destructive: false,
        body: BodyKind::None,
        output: OutputKind::Fields,
        columns: &[],
        list_key: None,
    },
    Spec {
        group: "secrets",
        name: "delete",
        usage: "secrets delete <app> <name> --yes [--json]",
        method: "DELETE",
        path: "/api/admin/workers/{name}/secrets/{secret}",
        args: &[
            APP,
            Arg {
                name: "name",
                takes_value: false,
                required: true,
                bindings: &[Binding::Path("secret")],
            },
            YES,
        ],
        destructive: true,
        body: BodyKind::None,
        output: OutputKind::Fields,
        columns: &[],
        list_key: None,
    },
    Spec {
        group: "keys",
        name: "list",
        usage: "keys list [--json]",
        method: "GET",
        path: "/api/admin/keys",
        args: &[],
        destructive: false,
        body: BodyKind::None,
        output: OutputKind::Table,
        columns: &["id", "name", "role", "keyPrefix", "createdAt"],
        list_key: Some("keys"),
    },
    Spec {
        group: "keys",
        name: "create",
        usage: "keys create <name> --permissions <a,b> [--namespaces <a,b>] [--workers <a,b>] [--hosts <a,b>] [--role <role>] [--expires-at <epoch>] [--rate-per-minute <n>] [--rate-burst <n>] [--json]",
        method: "POST",
        path: "/api/admin/keys",
        args: &[
            Arg {
                name: "name",
                takes_value: false,
                required: true,
                bindings: &[Binding::BodyField("name", FieldKind::Text)],
            },
            Arg {
                name: "--permissions",
                takes_value: true,
                required: true,
                bindings: &[Binding::BodyField("permissions", FieldKind::Csv)],
            },
            Arg {
                name: "--namespaces",
                takes_value: true,
                required: false,
                bindings: &[Binding::BodyField("namespaces", FieldKind::Csv)],
            },
            Arg {
                name: "--workers",
                takes_value: true,
                required: false,
                bindings: &[Binding::BodyField("workers", FieldKind::Csv)],
            },
            Arg {
                name: "--hosts",
                takes_value: true,
                required: false,
                bindings: &[Binding::BodyField("hosts", FieldKind::Csv)],
            },
            Arg {
                name: "--role",
                takes_value: true,
                required: false,
                bindings: &[Binding::BodyField("role", FieldKind::Text)],
            },
            Arg {
                name: "--expires-at",
                takes_value: true,
                required: false,
                bindings: &[Binding::BodyField("expiresAt", FieldKind::U64)],
            },
            Arg {
                name: "--rate-per-minute",
                takes_value: true,
                required: false,
                bindings: &[Binding::BodyField("rateLimit.perMinute", FieldKind::U64)],
            },
            Arg {
                name: "--rate-burst",
                takes_value: true,
                required: false,
                bindings: &[Binding::BodyField("rateLimit.burst", FieldKind::U64)],
            },
        ],
        destructive: false,
        body: BodyKind::Json,
        output: OutputKind::Fields,
        columns: &[],
        list_key: None,
    },
    Spec {
        group: "keys",
        name: "rotate",
        usage: "keys rotate <id> [--grace-seconds <seconds>] --yes [--json]",
        method: "POST",
        path: "/api/admin/keys/{id}/rotate",
        args: &[
            ID,
            Arg {
                name: "--grace-seconds",
                takes_value: true,
                required: false,
                bindings: &[Binding::BodyField("graceSeconds", FieldKind::U64)],
            },
            YES,
        ],
        destructive: true,
        body: BodyKind::Json,
        output: OutputKind::Fields,
        columns: &[],
        list_key: None,
    },
    Spec {
        group: "keys",
        name: "revoke",
        usage: "keys revoke <id> --yes [--json]",
        method: "POST",
        path: "/api/admin/keys/{id}/revoke",
        args: &[ID, YES],
        destructive: true,
        body: BodyKind::None,
        output: OutputKind::Fields,
        columns: &[],
        list_key: None,
    },
    Spec {
        group: "keys",
        name: "delete",
        usage: "keys delete <id> --yes [--json]",
        method: "DELETE",
        path: "/api/admin/keys/{id}",
        args: &[ID, YES],
        destructive: true,
        body: BodyKind::None,
        output: OutputKind::Fields,
        columns: &[],
        list_key: None,
    },
    Spec {
        group: "database",
        name: "show",
        usage: "database show <app> [--json]",
        method: "GET",
        path: "/api/admin/workers/{name}/database",
        args: &[APP],
        destructive: false,
        body: BodyKind::None,
        output: OutputKind::Fields,
        columns: &[],
        list_key: None,
    },
    Spec {
        group: "database",
        name: "create",
        usage: "database create <app> --quota-bytes <bytes> [--json]",
        method: "PUT",
        path: "/api/admin/workers/{name}/database",
        args: &[
            APP,
            Arg {
                name: "--quota-bytes",
                takes_value: true,
                required: true,
                bindings: &[Binding::BodyField("quotaBytes", FieldKind::U64)],
            },
        ],
        destructive: false,
        body: BodyKind::Json,
        output: OutputKind::Fields,
        columns: &[],
        list_key: None,
    },
    Spec {
        group: "database",
        name: "backup",
        usage: "database backup <app> [--json]",
        method: "POST",
        path: "/api/admin/workers/{name}/database/backup",
        args: &[APP],
        destructive: false,
        body: BodyKind::Empty,
        output: OutputKind::Fields,
        columns: &[],
        list_key: None,
    },
    Spec {
        group: "data",
        name: "show",
        usage: "data show <app> [--json]",
        method: "GET",
        path: "/api/admin/workers/{name}/data",
        args: &[APP],
        destructive: false,
        body: BodyKind::None,
        output: OutputKind::Fields,
        columns: &[],
        list_key: None,
    },
    Spec {
        group: "data",
        name: "backup",
        usage: "data backup <app> [--json]",
        method: "POST",
        path: "/api/admin/workers/{name}/data/backup",
        args: &[APP],
        destructive: false,
        body: BodyKind::Empty,
        output: OutputKind::Fields,
        columns: &[],
        list_key: None,
    },
    Spec {
        group: "data",
        name: "backups",
        usage: "data backups <app> [--json]",
        method: "GET",
        path: "/api/admin/workers/{name}/data/backups",
        args: &[APP],
        destructive: false,
        body: BodyKind::None,
        output: OutputKind::Table,
        columns: &["name", "bytes", "replaced"],
        list_key: Some("backups"),
    },
    Spec {
        group: "data",
        name: "restore",
        usage: "data restore <app> <copy> --yes [--json]",
        method: "POST",
        path: "/api/admin/workers/{name}/data/restore",
        args: &[
            APP,
            Arg {
                name: "copy",
                takes_value: false,
                required: true,
                bindings: &[Binding::BodyField("backup", FieldKind::Text)],
            },
            YES,
        ],
        destructive: true,
        body: BodyKind::Json,
        output: OutputKind::Fields,
        columns: &[],
        list_key: None,
    },
    Spec {
        group: "data",
        name: "delete",
        usage: "data delete <app> --yes [--json]",
        method: "DELETE",
        path: "/api/admin/workers/{name}/data",
        args: &[
            Arg {
                name: "app",
                takes_value: false,
                required: true,
                bindings: &[Binding::Path("name"), Binding::Query("confirm")],
            },
            YES,
        ],
        destructive: true,
        body: BodyKind::None,
        output: OutputKind::Fields,
        columns: &[],
        list_key: None,
    },
    Spec {
        group: "cron",
        name: "list",
        usage: "cron list [--json]",
        method: "GET",
        path: "/api/admin/cron/jobs",
        args: &[],
        destructive: false,
        body: BodyKind::None,
        output: OutputKind::Table,
        columns: &["worker", "schedule", "path", "method", "state", "version", "nextRunAt"],
        list_key: Some("jobs"),
    },
    Spec {
        group: "events",
        name: "list",
        usage: "events [--worker <app>] [--version <v>] [--limit <n>] [--since-ms <ms>] [--until-ms <ms>] [--level <level>] [--kind <kind>] [--outcome <outcome>] [--status <code>] [--namespace <ns>] [--json]",
        method: "GET",
        path: "/api/admin/observability/events",
        args: &[
            query_option!("--worker", "worker"),
            query_option!("--version", "version"),
            query_option!("--since-ms", "sinceMs"),
            query_option!("--until-ms", "untilMs"),
            query_option!("--limit", "limit"),
            query_option!("--level", "level"),
            query_option!("--kind", "kind"),
            query_option!("--outcome", "outcome"),
            query_option!("--status", "status"),
            query_option!("--namespace", "namespace"),
        ],
        destructive: false,
        body: BodyKind::None,
        output: OutputKind::Table,
        columns: &[
            "id",
            "atMs",
            "source",
            "kind",
            "level",
            "worker",
            "version",
            "outcome",
            "status",
            "durationMs",
        ],
        list_key: Some("events"),
    },
    Spec {
        group: "stats",
        name: "show",
        usage: "stats [--json]",
        method: "GET",
        path: "/metrics/stats",
        args: &[],
        destructive: false,
        body: BodyKind::None,
        output: OutputKind::Fields,
        columns: &[],
        list_key: None,
    },
    Spec {
        group: "state",
        name: "export",
        usage: "state export [--output <file>]",
        method: "GET",
        path: "/api/admin/state/export",
        args: &[Arg {
            name: "--output",
            takes_value: true,
            required: false,
            bindings: &[],
        }],
        destructive: false,
        body: BodyKind::Download,
        output: OutputKind::Fields,
        columns: &[],
        list_key: None,
    },
];

/// The base URL of the local server, from the same functions the server
/// itself uses. A "all" address becomes the loopback of the same family.
pub fn base_url_from_env() -> Result<String, String> {
    let port = crate::server::port_from_env();
    let bind = crate::server::parse_bind_os(std::env::var_os("EDGER_BIND").as_deref())?;
    let host = match bind {
        std::net::IpAddr::V4(ip) if ip.is_unspecified() => "127.0.0.1".to_string(),
        std::net::IpAddr::V6(ip) if ip.is_unspecified() => "[::1]".to_string(),
        std::net::IpAddr::V4(_) => bind.to_string(),
        std::net::IpAddr::V6(_) => format!("[{bind}]"),
    };
    Ok(format!("http://{host}:{port}"))
}

/// Percent-escape one path or query value: unreserved bytes pass through,
/// every other byte of the UTF-8 form becomes `%XX`.
pub fn percent_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(byte as char);
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// Drops what would break one line or hide text, so one row of JSON prints as
/// one line here (EDG-188). What counts is the SAME rule the note of the
/// history is validated by (EDG-221 F1, [`crate::deployments::breaks_one_line`]):
/// controls and the invisible direction and format characters go (the tab and
/// the newline of the CLI's own layout stay, the joiners U+200C/U+200D pass),
/// so a stored note and a printed row never disagree about what one line is.
/// The credential of the caller is also a secret in the caller's own command
/// line, so it never appears on the output either.
fn sanitize(text: &str, credential: Option<&Credential>) -> String {
    let mut out: String = text
        .chars()
        .filter(|ch| *ch == '\n' || *ch == '\t' || !crate::deployments::breaks_one_line(*ch))
        .collect();
    if let Some(credential) = credential {
        if !credential.0.is_empty() {
            out = out.replace(&credential.0, "[redacted]");
        }
    }
    out
}

/// Writes, returning the error. A closed standard output (`| head`) is
/// handled by the caller, not by panicking here.
fn write_checked(out: &mut dyn Write, bytes: &[u8]) -> io::Result<()> {
    out.write_all(bytes)?;
    out.flush()
}

/// On a write error: a closed standard output (`| head`) ends silently with
/// success; every other one is exit 1. Returns `None` when all went well.
fn finish_write(err: &mut dyn Write, result: io::Result<()>) -> Option<ExitCode> {
    match result {
        Ok(()) => None,
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Some(ExitCode::SUCCESS),
        Err(_) => Some(failure(err, "WRITE: failed to write the output")),
    }
}

/// A refusal of the API, or a failure of the connection or of a write.
fn failure(err: &mut dyn Write, message: &str) -> ExitCode {
    let _ = write_checked(err, format!("{message}\n").as_bytes());
    ExitCode::from(1)
}

fn usage_error(err: &mut dyn Write, message: &str) -> ExitCode {
    let _ = err.write_all(format!("usage: {message}\n").as_bytes());
    let _ = err.flush();
    ExitCode::from(2)
}

fn top_help() -> String {
    let mut out =
        String::from("Usage: edger admin <group> <command> [arguments] [--json]\n\nGroups:\n");
    let mut groups: Vec<&str> = Vec::new();
    for spec in COMMANDS {
        if !groups.contains(&spec.group) {
            groups.push(spec.group);
        }
    }
    for group in groups {
        out.push_str(&format!("  {group}\n"));
    }
    out.push_str(
        "\nCommands:\n  call <METHOD> </api/admin/...> [--body -]  (any other Admin API route)\n\nRun `edger admin <group> --help` for the commands of a group.\n",
    );
    out
}

fn group_help(group: &str) -> String {
    let mut out = format!("Usage: edger admin {group} <command> [arguments] [--json]\n\n");
    for spec in COMMANDS.iter().filter(|spec| spec.group == group) {
        out.push_str(&format!("  {}\n", spec.usage));
    }
    out
}

struct Parsed {
    positionals: Vec<String>,
    flags: HashSet<String>,
    values: BTreeMap<String, String>,
}

fn find_arg<'a>(spec: &'a Spec, name: &str) -> Option<&'a Arg> {
    spec.args.iter().find(|arg| arg.name == name)
}

fn parse_args(spec: &Spec, tokens: &[String]) -> Result<Parsed, String> {
    let mut parsed = Parsed {
        positionals: Vec::new(),
        flags: HashSet::new(),
        values: BTreeMap::new(),
    };
    // Never repeat what `secrets set` got: the value may be among it.
    let unknown = |name: &str| match spec.body {
        BodyKind::Secret => format!("unknown option for {}", spec.usage),
        _ => format!("unknown option {name} for {} {}", spec.group, spec.name),
    };
    let mut after_dashdash = false;
    let mut index = 0;
    while index < tokens.len() {
        let token = &tokens[index];
        if after_dashdash || !token.starts_with("--") {
            parsed.positionals.push(token.clone());
        } else if token == "--" {
            after_dashdash = true;
        } else if let Some((name, inline)) = token.split_once('=') {
            let Some(arg) = find_arg(spec, name) else {
                return Err(unknown(name));
            };
            if !arg.takes_value {
                return Err(format!("option {name} does not take a value"));
            }
            if parsed
                .values
                .insert(name.to_string(), inline.to_string())
                .is_some()
            {
                return Err(format!("option {name} given more than once"));
            }
        } else {
            let Some(arg) = find_arg(spec, token) else {
                return Err(unknown(token));
            };
            if arg.takes_value {
                index += 1;
                let Some(value) = tokens.get(index) else {
                    return Err(format!("option {token} needs a value"));
                };
                // `--version --all-versions` lost its value. One that does
                // start with `--` goes as `--version=--x`.
                if value.starts_with("--") {
                    return Err(format!("option {token} needs a value"));
                }
                if parsed.values.insert(token.clone(), value.clone()).is_some() {
                    return Err(format!("option {token} given more than once"));
                }
            } else {
                parsed.flags.insert(token.clone());
            }
        }
        index += 1;
    }
    let expected = positional(spec.args).len();
    if parsed.positionals.len() != expected {
        // Never repeat the arguments: a secret may be among them.
        return Err(format!(
            "{} expects {} argument(s), got {}",
            spec.usage,
            expected,
            parsed.positionals.len()
        ));
    }
    for (arg, value) in positional(spec.args).into_iter().zip(&parsed.positionals) {
        if arg
            .bindings
            .iter()
            .any(|binding| matches!(binding, Binding::Path(_) | Binding::Query(_)))
            && (value.is_empty() || value == "." || value == "..")
        {
            return Err(format!(
                "argument {} must not be empty, '.' or '..'",
                arg.name
            ));
        }
    }
    // `--version "$V"` with `V` unset is a mistake, never "every version".
    if let Some((name, _)) = parsed.values.iter().find(|(_, value)| value.is_empty()) {
        return Err(format!("option {name} must not be empty"));
    }
    if spec.group == "workers" && spec.name == "delete" {
        let has_version = parsed.values.contains_key("--version");
        let has_all = parsed.flags.contains("--all-versions");
        if has_version == has_all {
            return Err(
                "workers delete needs exactly one of --version <v> or --all-versions".into(),
            );
        }
        if has_version && parsed.flags.contains("--purge") {
            return Err("workers delete: --purge needs --all-versions".into());
        }
    }
    if spec.group == "workers" && spec.name == "install" {
        let force = parsed.flags.contains("--force");
        let revision = parsed.values.contains_key("--expected-revision");
        if force != revision {
            return Err("workers install: --force needs --expected-revision, and --expected-revision needs --force".into());
        }
    }
    Ok(parsed)
}

fn value_of<'a>(spec: &Spec, parsed: &'a Parsed, arg: &Arg) -> Option<&'a str> {
    if arg.takes_value {
        parsed.values.get(arg.name).map(String::as_str)
    } else {
        let index = positional(spec.args)
            .iter()
            .position(|positional| positional.name == arg.name)?;
        parsed.positionals.get(index).map(String::as_str)
    }
}

struct Planned {
    url: String,
    headers: Vec<(String, String)>,
    body: Option<(Vec<u8>, &'static str)>,
}

async fn plan_request(
    spec: &Spec,
    parsed: &Parsed,
    base: &str,
    stdin: &StdinSource,
) -> Result<Planned, String> {
    let mut path = spec.path.to_string();
    let mut query: Vec<(String, String)> = Vec::new();
    let mut headers: Vec<(String, String)> = Vec::new();
    for arg in spec.args {
        for binding in arg.bindings {
            match binding {
                Binding::Path(placeholder) => {
                    let value = value_of(spec, parsed, arg).unwrap_or("");
                    path = path.replace(&format!("{{{placeholder}}}"), &percent_encode(value));
                }
                Binding::Query(key) => {
                    if let Some(value) = value_of(spec, parsed, arg) {
                        query.push((key.to_string(), value.to_string()));
                    }
                }
                Binding::QueryTrue(key) => {
                    if parsed.flags.contains(arg.name) {
                        query.push((key.to_string(), "true".to_string()));
                    }
                }
                Binding::Header(name) => {
                    if let Some(value) = value_of(spec, parsed, arg) {
                        headers.push((name.to_string(), value.to_string()));
                    }
                }
                Binding::BodyField(..) => {}
            }
        }
    }
    if spec.body == BodyKind::Install {
        if let Some(file) = parsed.positionals.first() {
            if file != "-" {
                if let Some(name) = std::path::Path::new(file)
                    .file_name()
                    .and_then(|name| name.to_str())
                    // Only a hint for a package without a name.
                    .filter(|name| name.bytes().all(|byte| (0x20..=0x7e).contains(&byte)))
                {
                    headers.push(("x-edger-package-name".into(), name.to_string()));
                }
            }
        }
    }
    let mut url = format!("{base}{path}");
    if !query.is_empty() {
        url.push('?');
        url.push_str(
            &query
                .iter()
                .map(|(key, value)| format!("{}={}", percent_encode(key), percent_encode(value)))
                .collect::<Vec<_>>()
                .join("&"),
        );
    }
    Ok(Planned {
        url,
        headers,
        body: build_body(spec, parsed, stdin).await?,
    })
}

fn split_csv(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(str::to_string)
        .collect()
}

async fn build_body(
    spec: &Spec,
    parsed: &Parsed,
    stdin: &StdinSource,
) -> Result<Option<(Vec<u8>, &'static str)>, String> {
    match spec.body {
        BodyKind::None | BodyKind::Download => Ok(None),
        BodyKind::Empty => Ok(Some((Vec::new(), "application/octet-stream"))),
        BodyKind::Secret => {
            let raw = read_stdin(stdin)
                .await
                .map_err(|_| "cannot read standard input".to_string())?;
            let mut value = String::from_utf8(raw)
                .map_err(|_| format!("{} set needs a UTF-8 value on standard input", spec.group))?;
            if value.ends_with('\n') {
                value.pop();
            }
            // A variable can be empty.
            if value.is_empty() && spec.group == "secrets" {
                return Err("secrets set needs a non-empty value on standard input".to_string());
            }
            Ok(Some((
                serde_json::to_vec(&json!({ "value": value })).unwrap(),
                "application/json",
            )))
        }
        BodyKind::Install => {
            let bytes = if parsed.positionals.first().map(String::as_str) == Some("-") {
                read_stdin(stdin)
                    .await
                    .map_err(|_| "cannot read standard input".to_string())?
            } else {
                std::fs::read(parsed.positionals.first().unwrap())
                    .map_err(|_| format!("cannot read {}", parsed.positionals[0]))?
            };
            Ok(Some((bytes, "application/zip")))
        }
        BodyKind::Json => {
            let mut fields = Map::new();
            for arg in spec.args {
                for binding in arg.bindings {
                    if let Binding::BodyField(key, kind) = binding {
                        enum Raw {
                            Text(String),
                            Flag(bool),
                        }
                        let raw: Option<Raw> = if *kind == FieldKind::Bool {
                            Some(Raw::Flag(parsed.flags.contains(arg.name)))
                        } else {
                            value_of(spec, parsed, arg).map(|value| Raw::Text(value.to_string()))
                        };
                        let Some(raw) = raw else {
                            if arg.required {
                                return Err(format!("{} needs {}", spec.usage, arg.name));
                            }
                            continue;
                        };
                        let value = match (kind, raw) {
                            (FieldKind::Text, Raw::Text(text)) => json!(text),
                            (FieldKind::Csv, Raw::Text(text)) => json!(split_csv(&text)),
                            (FieldKind::U64, Raw::Text(text)) => {
                                json!(text
                                    .parse::<u64>()
                                    .map_err(|_| { format!("{} must be an integer", arg.name) })?)
                            }
                            (FieldKind::Bool, Raw::Flag(flag)) => json!(flag),
                            _ => unreachable!(),
                        };
                        // `outer.inner` is a field of an object.
                        match key.split_once('.') {
                            Some((outer, inner)) => {
                                fields.entry(outer).or_insert_with(|| json!({}))[inner] = value;
                            }
                            None => {
                                fields.insert(key.to_string(), value);
                            }
                        }
                    }
                }
            }
            Ok(Some((
                serde_json::to_vec(&Value::Object(fields)).unwrap(),
                "application/json",
            )))
        }
    }
}

/// One value in one line, so that no text of the API looks like another row or
/// field.
fn cell(value: Option<&Value>, credential: Option<&Credential>) -> String {
    let text = match value {
        None | Some(Value::Null) => "-".to_string(),
        Some(Value::String(text)) => sanitize(text, credential),
        Some(Value::Bool(flag)) => flag.to_string(),
        Some(Value::Number(number)) => number.to_string(),
        Some(other) => sanitize(&other.to_string(), credential),
    };
    text.replace(['\n', '\t'], " ")
}

fn render_table(
    spec: &Spec,
    body: &Value,
    credential: Option<&Credential>,
    out: &mut dyn Write,
) -> io::Result<()> {
    let rows: Vec<Value> = match &spec.list_key {
        Some(key) => body
            .get(*key)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        None => body.as_array().cloned().unwrap_or_default(),
    };
    let mut table: Vec<Vec<String>> = Vec::new();
    table.push(
        spec.columns
            .iter()
            .map(|column| column.to_string())
            .collect(),
    );
    for row in &rows {
        table.push(
            spec.columns
                .iter()
                .map(|column| cell(row.get(*column), credential))
                .collect(),
        );
    }
    let widths: Vec<usize> = spec
        .columns
        .iter()
        .enumerate()
        .map(|(index, _)| {
            table
                .iter()
                .map(|row| row.get(index).map_or(0, |cell| cell.chars().count()))
                .max()
                .unwrap_or(0)
        })
        .collect();
    let mut text = String::new();
    for row in &table {
        for (index, cell) in row.iter().enumerate() {
            if index + 1 < row.len() {
                text.push_str(cell);
                text.push_str(&" ".repeat(widths[index].saturating_sub(cell.chars().count()) + 2));
            } else {
                text.push_str(cell);
            }
        }
        text.push('\n');
    }
    write_checked(out, sanitize(&text, credential).as_bytes())
}

fn render_fields(
    body: &Value,
    credential: Option<&Credential>,
    out: &mut dyn Write,
) -> io::Result<()> {
    let mut text = String::new();
    match body {
        Value::Object(map) => {
            for (key, value) in map {
                text.push_str(&format!("{}: {}\n", key, cell(Some(value), credential)));
            }
        }
        Value::Array(items) => {
            for item in items {
                text.push_str(&format!("{}\n", cell(Some(item), credential)));
            }
        }
        _ => text.push_str(&format!("{}\n", cell(Some(body), credential))),
    }
    write_checked(out, sanitize(&text, credential).as_bytes())
}

fn api_error(status: StatusCode, body: &[u8], credential: Option<&Credential>) -> String {
    if let Ok(parsed) = serde_json::from_slice::<Value>(body) {
        if let (Some(code), Some(message)) = (
            parsed.get("code").and_then(Value::as_str),
            parsed.get("message").and_then(Value::as_str),
        ) {
            return format!(
                "{}: {}",
                sanitize(code, credential),
                sanitize(message, credential)
            );
        }
    }
    if body.is_empty() {
        format!("HTTP {}", status.as_u16())
    } else {
        // Redact before the cut: half a credential would not be found.
        let text = sanitize(&String::from_utf8_lossy(body), credential);
        let first: String = text
            .lines()
            .next()
            .unwrap_or("")
            .chars()
            .take(200)
            .collect();
        format!("HTTP {}: {first}", status.as_u16())
    }
}

fn build_client() -> Result<Client, String> {
    Client::builder()
        .no_proxy()
        .retry(reqwest::retry::never())
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .build()
        .map_err(|_| "CONNECTION: cannot build the HTTP client".to_string())
}

async fn fetch(
    credential: Option<&Credential>,
    method: &str,
    url: String,
    headers: &[(String, String)],
    body: Option<(Vec<u8>, &str)>,
) -> Result<reqwest::Response, String> {
    let method =
        Method::from_bytes(method.as_bytes()).map_err(|_| format!("bad method {method}"))?;
    let mut request = build_client()?.request(method, &url);
    if let Some(credential) = credential {
        let Some(value) = credential.header_value() else {
            return Err("invalid credential".to_string());
        };
        request = request.header(AUTHORIZATION, value);
    }
    for (name, value) in headers {
        request = request.header(name.as_str(), value.as_str());
    }
    if let Some((bytes, content_type)) = body {
        request = request.header(CONTENT_TYPE, content_type).body(bytes);
    }
    request
        .send()
        .await
        .map_err(|error| match error.is_builder() {
            true => "an argument has characters that cannot go in a request".to_string(),
            false => "CONNECTION: cannot reach the local server".to_string(),
        })
}

/// Handles a response that is not a download. `table` is the command whose
/// answer is a list; any other one is shown as fields.
async fn handle_response(
    response: reqwest::Response,
    json: bool,
    table: Option<&Spec>,
    credential: Option<&Credential>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> ExitCode {
    let status = response.status();
    let Ok(bytes) = response.bytes().await else {
        return failure(err, "CONNECTION: the response was cut off");
    };
    if !status.is_success() {
        return failure(err, &api_error(status, &bytes, credential));
    }
    let result = if json {
        // The body as received: no text decoding, no substitution.
        write_checked(out, &bytes)
    } else if bytes.is_empty() {
        Ok(())
    } else if std::str::from_utf8(&bytes).is_err() {
        // A file that `call` downloads: decoded as text, it would be damaged.
        write_checked(out, &bytes)
    } else {
        match (serde_json::from_slice::<Value>(&bytes), table) {
            (Ok(value), Some(spec)) => render_table(spec, &value, credential, out),
            (Ok(value), None) => render_fields(&value, credential, out),
            (Err(_), _) => {
                let mut text = sanitize(&String::from_utf8_lossy(&bytes), credential);
                if !text.ends_with('\n') {
                    text.push('\n');
                }
                write_checked(out, text.as_bytes())
            }
        }
    };
    finish_write(err, result).unwrap_or(ExitCode::SUCCESS)
}

/// Writes a download piece by piece, so a state export never sits whole in
/// memory. A download that does not end leaves no `--output` file.
async fn save_download(
    mut response: reqwest::Response,
    output: Option<&str>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> ExitCode {
    let mut file = match output.map(create_private_file).transpose() {
        Ok(file) => file,
        Err(_) => {
            return failure(
                err,
                &format!("WRITE: cannot create {}", output.unwrap_or_default()),
            )
        }
    };
    let message = loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                let written = match &mut file {
                    Some(file) => file.write_all(&chunk),
                    None => write_checked(out, &chunk),
                };
                if written.is_err() {
                    break "WRITE: failed to write the download";
                }
            }
            Ok(None) => return ExitCode::SUCCESS,
            Err(_) => break "CONNECTION: the download was cut off",
        }
    };
    if let Some(output) = output {
        let _ = std::fs::remove_file(output);
    }
    failure(err, message)
}

/// A new file that only its owner reads: an export has the keys and the
/// encrypted vault.
fn create_private_file(path: &str) -> io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}

fn describe_destructive(spec: &Spec, parsed: &Parsed) -> String {
    let value = |index: usize| {
        parsed
            .positionals
            .get(index)
            .map(String::as_str)
            .unwrap_or("")
    };
    match (spec.group, spec.name) {
        ("workers", "delete") => {
            if let Some(version) = parsed.values.get("--version") {
                format!("the worker {} version {version}", value(0))
            } else if parsed.flags.contains("--purge") {
                format!(
                    "all versions, the data and the secrets of the worker {}",
                    value(0)
                )
            } else if parsed.flags.contains("--all-versions") {
                format!("all versions of the worker {}", value(0))
            } else {
                format!("the worker {}", value(0))
            }
        }
        ("secrets", "delete") => format!("the secret {} of the worker {}", value(1), value(0)),
        ("env", "delete") => format!(
            "the variable {} of the worker {} version {}",
            value(2),
            value(0),
            value(1)
        ),
        ("keys", "delete" | "revoke") => format!("the API key {}", value(0)),
        ("keys", "rotate") => format!("the secret of the API key {}", value(0)),
        ("data", "delete") => format!("the workerd data of the worker {}", value(0)),
        _ => spec.usage.to_string(),
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_command(
    spec: &Spec,
    parsed: &Parsed,
    json: bool,
    base: &str,
    credential: Option<&Credential>,
    stdin: &StdinSource,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> ExitCode {
    if spec.destructive && !parsed.flags.contains("--yes") {
        return usage_error(
            err,
            &format!(
                "{} would delete data; pass --yes to confirm",
                describe_destructive(spec, parsed)
            ),
        );
    }
    if spec.body == BodyKind::Download {
        if let Some(output) = parsed.values.get("--output") {
            if std::fs::symlink_metadata(output).is_ok() {
                return usage_error(err, &format!("--output {output} already exists"));
            }
        } else if io::stdout().is_terminal() {
            return usage_error(
                err,
                "state export writes a binary download: redirect standard output or pass --output <file>",
            );
        }
    }
    let planned = match plan_request(spec, parsed, base, stdin).await {
        Ok(planned) => planned,
        Err(message) => return usage_error(err, &message),
    };
    let response = match fetch(
        credential,
        spec.method,
        planned.url,
        &planned.headers,
        planned.body,
    )
    .await
    {
        Ok(response) => response,
        Err(message) => return failure(err, &message),
    };
    if spec.body == BodyKind::Download && response.status().is_success() {
        let output = parsed.values.get("--output").map(String::as_str);
        return save_download(response, output, out, err).await;
    }
    let table = (spec.output == OutputKind::Table).then_some(spec);
    handle_response(response, json, table, credential, out, err).await
}

fn check_call_path(base: &str, path: &str) -> Result<(), String> {
    if path.contains('#') {
        return Err("call paths must not contain #".into());
    }
    let (path_part, _query) = path.split_once('?').unwrap_or((path, ""));
    // `%2f` belongs to a name with a namespace (`@scope%2Fapp`), so the parts
    // around it follow the rule of the other ones.
    let decoded = path_part
        .to_ascii_lowercase()
        .replace("%2f", "/")
        .replace("%2e", ".");
    if decoded.contains('\\') || decoded.contains("%5c") {
        return Err("call only accepts paths starting with /api/admin/".into());
    }
    if decoded
        .split('/')
        .skip(1)
        .any(|part| matches!(part, "" | "." | ".."))
    {
        return Err("call paths must not have an empty, '.' or '..' part".into());
    }
    let url = Url::parse(&format!("{base}{path_part}"))
        .map_err(|_| "call path is not a valid URL path".to_string())?;
    if url.path() != path_part || !url.path().starts_with("/api/admin/") {
        return Err("call only accepts paths starting with /api/admin/".into());
    }
    Ok(())
}

async fn run_call(
    tokens: &[String],
    json: bool,
    base: &str,
    credential: Option<&Credential>,
    stdin: &StdinSource,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> ExitCode {
    let mut positionals: Vec<String> = Vec::new();
    let mut body_flag: Option<String> = None;
    let mut after_dashdash = false;
    let mut index = 0;
    while index < tokens.len() {
        let token = &tokens[index];
        if after_dashdash || !token.starts_with("--") {
            positionals.push(token.clone());
        } else if token == "--" {
            after_dashdash = true;
        } else if let Some((name, inline)) = token.split_once('=') {
            if name != "--body" {
                return usage_error(err, &format!("unknown option {name} for call"));
            }
            body_flag = Some(inline.to_string());
        } else if token == "--body" {
            index += 1;
            let Some(value) = tokens.get(index) else {
                return usage_error(err, "call --body needs a value");
            };
            body_flag = Some(value.clone());
        } else {
            return usage_error(err, &format!("unknown option {token} for call"));
        }
        index += 1;
    }
    if positionals.len() != 2 {
        return usage_error(err, "call <METHOD> </api/admin/...> [--body -]");
    }
    let (method, path) = (positionals[0].as_str(), positionals[1].as_str());
    if method.is_empty() || !method.chars().all(|ch| ch.is_ascii_uppercase()) {
        return usage_error(err, "call method must be uppercase, e.g. GET");
    }
    if let Err(message) = check_call_path(base, path) {
        return usage_error(err, &message);
    }
    let body = match body_flag.as_deref() {
        None => None,
        Some("-") => match read_stdin(stdin).await {
            Ok(bytes) => {
                let content_type = if bytes.starts_with(b"PK\x03\x04") {
                    "application/zip"
                } else if serde_json::from_slice::<Value>(&bytes).is_ok() {
                    "application/json"
                } else {
                    "application/octet-stream"
                };
                Some((bytes, content_type))
            }
            Err(_) => return failure(err, "cannot read standard input"),
        },
        Some(_) => return usage_error(err, "call --body only accepts - (standard input)"),
    };
    match fetch(credential, method, format!("{base}{path}"), &[], body).await {
        Ok(response) => handle_response(response, json, None, credential, out, err).await,
        Err(message) => failure(err, &message),
    }
}

/// Runs `edger admin <args>` against the local server, writing to `out` and
/// `err`. `base` and `credential` are injected so tests can point at a fake
/// server; production derives them from the environment.
pub async fn execute(
    args: &[String],
    base: &str,
    credential: Option<String>,
    stdin: &StdinSource,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> ExitCode {
    let credential = credential.map(Credential);
    let credential = credential.as_ref();
    let mut json = false;
    let mut help = false;
    let mut rest: Vec<String> = Vec::new();
    let mut after_dashdash = false;
    for token in args {
        if after_dashdash || token == "--" {
            after_dashdash = true;
            rest.push(token.clone());
        } else {
            match token.as_str() {
                "--json" => json = true,
                "--help" | "-h" => help = true,
                _ => rest.push(token.clone()),
            }
        }
    }
    if help {
        let group = rest.first().map(String::as_str).unwrap_or("");
        let text = if COMMANDS.iter().any(|spec| spec.group == group) {
            group_help(group)
        } else {
            top_help()
        };
        return finish_write(err, write_checked(out, text.as_bytes())).unwrap_or(ExitCode::SUCCESS);
    }
    if rest.is_empty() {
        let _ = write_checked(out, top_help().as_bytes());
        return usage_error(err, "edger admin needs <group> <command>");
    }
    if rest[0] == "call" {
        return run_call(&rest[1..], json, base, credential, stdin, out, err).await;
    }
    // `events` and `stats` are single-word commands; every other group takes
    // a subcommand word.
    let (spec, tokens): (&Spec, &[String]) = match rest[0].as_str() {
        "events" => {
            let Some(spec) = COMMANDS
                .iter()
                .find(|spec| spec.name == "list" && spec.group == "events")
            else {
                return usage_error(err, "unknown command events");
            };
            (spec, &rest[1..])
        }
        "stats" => {
            let Some(spec) = COMMANDS
                .iter()
                .find(|spec| spec.name == "show" && spec.group == "stats")
            else {
                return usage_error(err, "unknown command stats");
            };
            (spec, &rest[1..])
        }
        _ => {
            if rest.len() < 2 {
                let _ = write_checked(out, top_help().as_bytes());
                return usage_error(err, "edger admin needs <group> <command>");
            }
            let Some(spec) = COMMANDS
                .iter()
                .find(|spec| spec.group == rest[0] && spec.name == rest[1])
            else {
                return usage_error(err, &format!("unknown command {} {}", rest[0], rest[1]));
            };
            (spec, &rest[2..])
        }
    };
    let parsed = match parse_args(spec, tokens) {
        Ok(parsed) => parsed,
        Err(message) => return usage_error(err, &message),
    };
    run_command(spec, &parsed, json, base, credential, stdin, out, err).await
}

pub fn run(args: impl Iterator<Item = OsString>) -> ExitCode {
    let args: Result<Vec<String>, _> = args.map(OsString::into_string).collect();
    let Ok(args) = args else {
        eprintln!("usage: the arguments must be UTF-8");
        return ExitCode::from(2);
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(_) => {
            eprintln!("CONNECTION: cannot start the admin client");
            return ExitCode::from(1);
        }
    };
    runtime.block_on(async move {
        let base = match base_url_from_env() {
            Ok(base) => base,
            Err(message) => {
                eprintln!("usage: {message}");
                return ExitCode::from(2);
            }
        };
        let credential = match crate::auth::read_root_credential_from_env() {
            Ok(credential) => credential,
            Err(message) => {
                eprintln!("{message}");
                return ExitCode::from(1);
            }
        };
        let mut out = io::stdout();
        let mut err = io::stderr();
        execute(
            &args,
            &base,
            credential,
            &StdinSource::Live,
            &mut out,
            &mut err,
        )
        .await
    })
}
