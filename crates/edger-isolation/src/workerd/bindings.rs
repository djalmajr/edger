//! The fields of a `wrangler.json` that make an app keep data, or run without a
//! visit (EDG-153). As with the others, only what is named here is accepted, and
//! only what workerd was seen to apply is named.
//!
//! `preview_database_id` and its kin are refused because workerd, which takes
//! itself for a development server, would open that one instead.

use std::collections::BTreeSet;

use edger_core::{IsolationError, WorkerdDataUse};
use serde_json::{json, Map, Value};

use super::config::{invalid, left_over, string, strings, wrong_type};
use super::{cron, d1};
use crate::quoted::shortened;

/// As many as the `cron[]` of a manifest may have.
const MAX_CRONS: usize = 32;
const MAX_NAME: usize = 256;

type Fields = Map<String, Value>;

/// What the app declares, already checked and with nothing else in it.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct DataBindings {
    /// Of the file for workerd, without `triggers`.
    fields: Fields,
    crons: Vec<String>,
    /// The names that the app gives to them, repeated ones included.
    names: Vec<String>,
    /// A Durable Object, whose alarm may fire, or the consumer of a queue.
    wakes: bool,
    /// The databases with a `migrations_dir`, not looked at yet.
    pub(super) d1_migrations: Vec<DeclaredMigrations>,
}

/// (EDG-163) What the app says about the migrations of one database.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct DeclaredMigrations {
    pub binding: String,
    pub database_id: String,
    pub directory: String,
    pub table: String,
}

/// (EDG-221) One place where an app keeps data.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkerdStore {
    /// `d1`, `r2`, `kv`, `durable_object` or `queue`.
    pub kind: &'static str,
    /// The binding.
    pub name: String,
}

impl DataBindings {
    pub(super) fn stores(&self) -> Vec<WorkerdStore> {
        [
            ("d1", "/d1_databases", "binding"),
            ("r2", "/r2_buckets", "binding"),
            ("kv", "/kv_namespaces", "binding"),
            ("durable_object", "/durable_objects/bindings", "name"),
            ("queue", "/queues/producers", "binding"),
        ]
        .into_iter()
        .flat_map(|(kind, place, name)| {
            let fields = place[1..].split_once('/');
            let list = match fields {
                Some((field, inner)) => self.fields.get(field).and_then(|it| it.get(inner)),
                None => self.fields.get(&place[1..]),
            };
            let items = list.and_then(Value::as_array).into_iter().flatten();
            items.filter_map(move |item| {
                Some(WorkerdStore {
                    kind,
                    name: item.get(name)?.as_str()?.to_owned(),
                })
            })
        })
        .collect()
    }

    /// Take the fields out of `declared`.
    pub(super) fn take(declared: &mut Fields) -> Result<Self, IsolationError> {
        let mut data = Self::default();
        for (field, id) in [
            ("d1_databases", "database_id"),
            ("kv_namespaces", "id"),
            ("r2_buckets", "bucket_name"),
        ] {
            let Some(value) = declared.remove(field) else {
                continue;
            };
            let mut stores = Vec::new();
            for mut item in objects(field, value)? {
                let binding = data.binding(field, "binding", &mut item)?;
                // (EDG-165) As workerd and Wrangler do without an id, so the data
                // are where they would be.
                let named = item.contains_key(id);
                let store = match named {
                    true => name(field, id, &mut item)?,
                    false => binding.clone(),
                };
                if field == "d1_databases" {
                    // Only for people: the database is found by its id.
                    optional_string(field, "database_name", &mut item)?;
                    let directory = optional_string(field, "migrations_dir", &mut item)?;
                    let table = match item.contains_key("migrations_table") {
                        true => name(field, "migrations_table", &mut item)?,
                        false => d1::DEFAULT_TABLE.to_owned(),
                    };
                    // The names that SQLite and workerd keep for themselves.
                    let lower = table.to_ascii_lowercase();
                    if ["sqlite_", "_cf_"]
                        .iter()
                        .any(|kept| lower.starts_with(kept))
                    {
                        return Err(invalid(format!(
                            "{field}.migrations_table {:?} is a reserved name",
                            shortened(&table)
                        )));
                    }
                    data.d1_migrations
                        .extend(directory.map(|directory| DeclaredMigrations {
                            binding: binding.clone(),
                            database_id: store.clone(),
                            directory,
                            table,
                        }));
                }
                nothing_else(field, &item)?;
                stores.push((named, binding, store));
            }
            refuse_shared_by_name(field, id, &stores)?;
            let stores = stores
                .into_iter()
                .map(|(_, binding, store)| json!({ "binding": binding, id: store }));
            data.set(field, stores.collect());
        }
        data.take_objects(declared)?;
        data.take_queues(declared)?;
        if let Some(triggers) = declared.remove("triggers") {
            let mut triggers = object("triggers", triggers)?;
            let crons = triggers
                .remove("crons")
                .map(|c| strings("triggers.crons", c));
            data.crons = crons.transpose()?.unwrap_or_default();
            nothing_else("triggers", &triggers)?;
        }
        if data.crons.len() > MAX_CRONS {
            return Err(invalid(format!(
                "triggers.crons has more than {MAX_CRONS} expressions"
            )));
        }
        for expression in &data.crons {
            cron::check(expression).map_err(|reason| {
                invalid(format!(
                    "triggers.crons {:?}: {reason}",
                    shortened(expression)
                ))
            })?;
        }
        Ok(data)
    }

    fn take_objects(&mut self, declared: &mut Fields) -> Result<(), IsolationError> {
        const FIELD: &str = "durable_objects.bindings";
        if let Some(objects_field) = declared.remove("durable_objects") {
            let mut declared = object("durable_objects", objects_field)?;
            let mut bindings = Vec::new();
            for mut item in list_of(FIELD, declared.remove("bindings"))? {
                let binding = self.binding(FIELD, "name", &mut item)?;
                let class = name(FIELD, "class_name", &mut item)?;
                check_class(FIELD, &class)?;
                nothing_else(FIELD, &item)?;
                bindings.push(json!({ "name": binding, "class_name": class }));
            }
            nothing_else("durable_objects", &declared)?;
            if !bindings.is_empty() {
                self.wakes = true;
                self.fields
                    .insert("durable_objects".into(), json!({ "bindings": bindings }));
            }
        }
        let mut migrations = Vec::new();
        for mut item in list_of("migrations", declared.remove("migrations"))? {
            let mut kept = Fields::new();
            if let Some(tag) = optional_string("migrations", "tag", &mut item)? {
                kept.insert("tag".into(), tag.into());
            }
            for key in ["new_classes", "new_sqlite_classes", "deleted_classes"] {
                let Some(classes) = item.remove(key) else {
                    continue;
                };
                let field = format!("migrations.{key}");
                let classes = strings(&field, classes)?;
                classes
                    .iter()
                    .try_for_each(|class| check_class(&field, class))?;
                kept.insert(key.into(), classes.into());
            }
            if let Some(renamed) = item.remove("renamed_classes") {
                const FIELD: &str = "migrations.renamed_classes";
                let mut classes = Vec::new();
                for mut item in objects(FIELD, renamed)? {
                    let from = name(FIELD, "from", &mut item)?;
                    let to = name(FIELD, "to", &mut item)?;
                    check_class(FIELD, &from)?;
                    check_class(FIELD, &to)?;
                    nothing_else(FIELD, &item)?;
                    classes.push(json!({ "from": from, "to": to }));
                }
                kept.insert("renamed_classes".into(), classes.into());
            }
            nothing_else("migrations", &item)?;
            migrations.push(kept.into());
        }
        if self.wakes {
            self.set("migrations", migrations);
        }
        Ok(())
    }

    fn take_queues(&mut self, declared: &mut Fields) -> Result<(), IsolationError> {
        let Some(queues) = declared.remove("queues") else {
            return Ok(());
        };
        let mut queues = object("queues", queues)?;
        let mut kept = Fields::new();
        const PRODUCERS: &str = "queues.producers";
        let mut producers = Vec::new();
        for mut item in list_of(PRODUCERS, queues.remove("producers"))? {
            let binding = self.binding(PRODUCERS, "binding", &mut item)?;
            let queue = name(PRODUCERS, "queue", &mut item)?;
            nothing_else(PRODUCERS, &item)?;
            producers.push(json!({ "binding": binding, "queue": queue }));
        }
        if !producers.is_empty() {
            kept.insert("producers".into(), producers.into());
        }
        const CONSUMERS: &str = "queues.consumers";
        let mut consumers = Vec::new();
        let mut consumed = BTreeSet::new();
        for mut item in list_of(CONSUMERS, queues.remove("consumers"))? {
            let mut consumer = Fields::new();
            let queue = name(CONSUMERS, "queue", &mut item)?;
            if !consumed.insert(queue.clone()) {
                return Err(invalid(format!(
                    "{CONSUMERS}: the queue {:?} has more than one consumer",
                    shortened(&queue)
                )));
            }
            consumer.insert("queue".into(), queue.into());
            if item.contains_key("dead_letter_queue") {
                let queue = name(CONSUMERS, "dead_letter_queue", &mut item)?;
                consumer.insert("dead_letter_queue".into(), queue.into());
            }
            for key in [
                "max_batch_size",
                "max_batch_timeout",
                "max_retries",
                "retry_delay",
                "max_concurrency",
            ] {
                match item.remove(key) {
                    None => {}
                    Some(value) if value.as_u64().is_some_and(|n| n <= u32::MAX.into()) => {
                        consumer.insert(key.into(), value);
                    }
                    Some(_) => {
                        return Err(wrong_type(&format!("{CONSUMERS}.{key}"), "a whole number"))
                    }
                }
            }
            nothing_else(CONSUMERS, &item)?;
            consumers.push(Value::from(consumer));
        }
        if !consumers.is_empty() {
            self.wakes = true;
            kept.insert("consumers".into(), consumers.into());
        }
        nothing_else("queues", &queues)?;
        if !kept.is_empty() {
            self.fields.insert("queues".into(), kept.into());
        }
        Ok(())
    }

    fn set(&mut self, field: &str, items: Vec<Value>) {
        if !items.is_empty() {
            self.fields.insert(field.into(), items.into());
        }
    }

    /// The name that the app uses, in `key`.
    fn binding(
        &mut self,
        field: &str,
        key: &str,
        item: &mut Fields,
    ) -> Result<String, IsolationError> {
        let binding = name(field, key, item)?;
        self.names.push(binding.clone());
        Ok(binding)
    }

    /// Every name of `env` once: with a repeated one, workerd does not start.
    pub(super) fn refuse_repeated_names<'a>(
        &'a self,
        others: impl Iterator<Item = &'a str>,
    ) -> Result<(), IsolationError> {
        let mut seen: BTreeSet<&str> = others.collect();
        match self.names.iter().find(|name| !seen.insert(name)) {
            Some(name) => Err(invalid(format!(
                "{:?} is the name of more than one binding, variable or secret",
                shortened(name)
            ))),
            None => Ok(()),
        }
    }

    pub(super) fn data_use(&self) -> WorkerdDataUse {
        WorkerdDataUse {
            stores: !self.fields.is_empty(),
            wakes: self.wakes,
            crons: !self.crons.is_empty(),
        }
    }

    /// Add them to the file for workerd.
    pub(super) fn render(&self, file: &mut Value, with_crons: bool) {
        for (field, value) in &self.fields {
            file[field] = value.clone();
        }
        if with_crons && !self.crons.is_empty() {
            file["triggers"] = json!({ "crons": self.crons });
        }
    }
}

/// Two bindings with one declared id share it because the app says so. One without
/// an id would share the one of another by the accident of its name. `stores` has
/// whether the id is declared, the binding and the id.
fn refuse_shared_by_name(
    field: &str,
    id: &str,
    stores: &[(bool, String, String)],
) -> Result<(), IsolationError> {
    for (_, unnamed, _) in stores.iter().filter(|(named, ..)| !named) {
        let other = stores
            .iter()
            .find(|(named, _, store)| *named && store == unnamed);
        if let Some((_, other, _)) = other {
            return Err(invalid(format!(
                "{field}: {:?} has no {id}, so its name is used, and that is the {id} of {:?}; declare the {id} of both",
                shortened(unnamed),
                shortened(other)
            )));
        }
    }
    Ok(())
}

fn object(field: &str, value: Value) -> Result<Fields, IsolationError> {
    match value {
        Value::Object(fields) => Ok(fields),
        _ => Err(wrong_type(field, "an object")),
    }
}

fn objects(field: &str, value: Value) -> Result<Vec<Fields>, IsolationError> {
    let Value::Array(items) = value else {
        return Err(wrong_type(field, "a list of objects"));
    };
    items
        .into_iter()
        .map(|item| object(field, item).map_err(|_| wrong_type(field, "a list of objects")))
        .collect()
}

fn list_of(field: &str, value: Option<Value>) -> Result<Vec<Fields>, IsolationError> {
    value.map_or(Ok(Vec::new()), |value| objects(field, value))
}

/// A required name.
fn name(field: &str, key: &str, item: &mut Fields) -> Result<String, IsolationError> {
    let what = format!("{field}.{key}");
    let value = item
        .remove(key)
        .ok_or_else(|| invalid(format!("{what} is missing")))?;
    let value = string(&what, value)?;
    if value.is_empty() || value.len() > MAX_NAME || value.contains(char::is_control) {
        return Err(invalid(format!(
            "{what} has to have 1 to {MAX_NAME} bytes, without control characters"
        )));
    }
    Ok(value)
}

fn optional_string(
    field: &str,
    key: &str,
    item: &mut Fields,
) -> Result<Option<String>, IsolationError> {
    item.remove(key)
        .map(|value| string(&format!("{field}.{key}"), value))
        .transpose()
}

fn nothing_else(field: &str, rest: &Fields) -> Result<(), IsolationError> {
    match left_over(rest) {
        None => Ok(()),
        Some(key) => Err(invalid(format!(
            "{field}.{:?} is not accepted; remove it from the configuration",
            shortened(key)
        ))),
    }
}

/// The class is part of the name of a folder.
fn check_class(field: &str, class: &str) -> Result<(), IsolationError> {
    let first = |byte: u8| byte.is_ascii_alphabetic() || byte == b'_' || byte == b'$';
    let valid = class.len() <= 128
        && class.bytes().next().is_some_and(first)
        && class
            .bytes()
            .all(|byte| first(byte) || byte.is_ascii_digit());
    if valid {
        Ok(())
    } else {
        Err(invalid(format!(
            "{field}: {:?} is not the name of a class, with ASCII letters, digits, _ and $",
            shortened(class)
        )))
    }
}
