//! Direct MCP tools for immutable experiment lineage and results.

use crate::{connect, lineage, lineage::Command};
use anyhow::{Context, Result, ensure};
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};

const MAX_STRING_LENGTH: usize = 4096;
const MAX_ARRAY_ITEMS: usize = 256;
const MAX_OBJECT_ITEMS: usize = 256;
const MAX_DEPTH: usize = 64;
const DEFAULT_LIMIT: u32 = 20;
const MAX_LIMIT: u32 = 100;

fn string_schema() -> Value {
    json!({"type":"string", "minLength":1, "maxLength":MAX_STRING_LENGTH})
}

fn strings_schema() -> Value {
    json!({"type":"array", "maxItems":MAX_ARRAY_ITEMS, "items":string_schema()})
}

fn object_schema() -> Value {
    json!({"type":"object", "maxProperties":MAX_OBJECT_ITEMS})
}

fn limit_schema() -> Value {
    json!({"type":"integer", "minimum":1, "maximum":MAX_LIMIT})
}

fn tool(
    name: &str,
    description: &str,
    properties: Value,
    required: &[&str],
    read_only: bool,
) -> Value {
    json!({
        "name": name,
        "description": description,
        "inputSchema": {
            "type": "object",
            "properties": properties,
            "required": required,
            "additionalProperties": false
        },
        "annotations": {
            "readOnlyHint": read_only,
            "destructiveHint": false,
            "idempotentHint": read_only,
            "openWorldHint": false
        }
    })
}

/// Definitions for the eight named experiment tools.
pub fn tool_definitions() -> Vec<Value> {
    vec![
        tool(
            "experiment_commit",
            "Create a setup revision from a parent and a settings delta.",
            json!({
                "parent": {"type":["string","null"], "maxLength":MAX_STRING_LENGTH},
                "set": object_schema(),
                "unset": strings_schema(),
                "requires": strings_schema()
            }),
            &["set"],
            false,
        ),
        tool(
            "experiment_checkout",
            "Resolve a revision to its effective setup.",
            json!({"revision":string_schema()}),
            &["revision"],
            true,
        ),
        tool(
            "experiment_diff",
            "Compare one revision with a base revision.",
            json!({
                "revision": string_schema(),
                "base": {"type":["string","null"], "maxLength":MAX_STRING_LENGTH}
            }),
            &["revision"],
            true,
        ),
        tool(
            "experiment_results",
            "List results recorded for the setup resolved by a revision.",
            json!({"revision":string_schema(), "limit":limit_schema()}),
            &["revision"],
            true,
        ),
        tool(
            "experiment_record",
            "Record a result verdict, metrics, and pinned evidence references.",
            json!({
                "revision": string_schema(),
                "verdict": string_schema(),
                "metrics": object_schema(),
                "refs": strings_schema()
            }),
            &["revision", "verdict", "metrics", "refs"],
            false,
        ),
        tool(
            "experiment_rebase",
            "Plan or apply a rebase of a revision lineage.",
            json!({
                "base": string_schema(),
                "tip": string_schema(),
                "onto": string_schema(),
                "apply": {"type":"boolean"}
            }),
            &["base", "tip", "onto"],
            false,
        ),
        tool(
            "experiment_log",
            "Read revision history from a lineage head.",
            json!({"head":string_schema(), "limit":limit_schema()}),
            &["head"],
            true,
        ),
        tool(
            "experiment_heads",
            "List current leaf revisions.",
            json!({"limit":limit_schema()}),
            &[],
            true,
        ),
    ]
}

fn string(value: &Value, name: &str) -> Result<String> {
    let value = value
        .as_str()
        .with_context(|| format!("{name} must be a string"))?;
    ensure!(
        value.chars().count() <= MAX_STRING_LENGTH,
        "{name} exceeds {MAX_STRING_LENGTH} characters"
    );
    ensure!(!value.trim().is_empty(), "{name} must not be empty");
    Ok(value.to_owned())
}

fn optional_string(value: Option<&Value>, name: &str) -> Result<Option<String>> {
    value
        .filter(|value| !value.is_null())
        .map(|value| string(value, name))
        .transpose()
}

fn validate_json(value: &Value, path: &str, depth: usize) -> Result<()> {
    ensure!(depth <= MAX_DEPTH, "{path} is nested too deeply");
    match value {
        Value::Null | Value::Bool(_) => Ok(()),
        Value::Number(number) => {
            if number.is_f64() {
                ensure!(
                    number.as_f64().is_some_and(f64::is_finite),
                    "{path} must contain only finite JSON numbers"
                );
            }
            Ok(())
        }
        Value::String(value) => {
            ensure!(
                value.chars().count() <= MAX_STRING_LENGTH,
                "{path} contains a string longer than {MAX_STRING_LENGTH} characters"
            );
            Ok(())
        }
        Value::Array(values) => {
            ensure!(
                values.len() <= MAX_ARRAY_ITEMS,
                "{path} has more than {MAX_ARRAY_ITEMS} items"
            );
            for (index, value) in values.iter().enumerate() {
                validate_json(value, &format!("{path}[{index}]"), depth + 1)?;
            }
            Ok(())
        }
        Value::Object(values) => {
            ensure!(
                values.len() <= MAX_OBJECT_ITEMS,
                "{path} has more than {MAX_OBJECT_ITEMS} properties"
            );
            for (key, value) in values {
                ensure!(
                    key.chars().count() <= MAX_STRING_LENGTH,
                    "{path} has a key longer than {MAX_STRING_LENGTH} characters"
                );
                validate_json(value, &format!("{path}.{key}"), depth + 1)?;
            }
            Ok(())
        }
    }
}

fn object<'a>(value: &'a Value, name: &str) -> Result<&'a Map<String, Value>> {
    let object = value
        .as_object()
        .with_context(|| format!("{name} must be an object"))?;
    validate_json(value, name, 0)?;
    Ok(object)
}

fn strings(value: Option<&Value>, name: &str) -> Result<Vec<String>> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let values = value
        .as_array()
        .with_context(|| format!("{name} must be an array of strings"))?;
    ensure!(
        values.len() <= MAX_ARRAY_ITEMS,
        "{name} has more than {MAX_ARRAY_ITEMS} items"
    );
    values
        .iter()
        .enumerate()
        .map(|(index, value)| string(value, &format!("{name}[{index}]")))
        .collect()
}

fn limit(value: Option<&Value>, name: &str) -> Result<u32> {
    let Some(value) = value else {
        return Ok(DEFAULT_LIMIT);
    };
    let parsed = value
        .as_number()
        .filter(|number| number.is_u64())
        .and_then(serde_json::Number::as_u64)
        .and_then(|number| u32::try_from(number).ok())
        .filter(|number| (1..=MAX_LIMIT).contains(number));
    parsed.with_context(|| format!("{name} must be an integer from 1 to {MAX_LIMIT}"))
}

fn validate_arguments(name: &str, arguments: &Value) -> Result<Value> {
    let properties: &[&str] = match name {
        "experiment_commit" => &["parent", "set", "unset", "requires"],
        "experiment_checkout" => &["revision"],
        "experiment_diff" => &["revision", "base"],
        "experiment_results" => &["revision", "limit"],
        "experiment_record" => &["revision", "verdict", "metrics", "refs"],
        "experiment_rebase" => &["base", "tip", "onto", "apply"],
        "experiment_log" => &["head", "limit"],
        "experiment_heads" => &["limit"],
        _ => anyhow::bail!("unknown tool: {name}"),
    };
    let args = arguments
        .as_object()
        .context("tool arguments must be a JSON object")?;
    let mut unknown: Vec<_> = args
        .keys()
        .filter(|key| !properties.contains(&key.as_str()))
        .cloned()
        .collect();
    unknown.sort();
    ensure!(
        unknown.is_empty(),
        "unknown argument: {}",
        unknown.join(", ")
    );
    let required: &[&str] = match name {
        "experiment_commit" => &["set"],
        "experiment_checkout" | "experiment_diff" | "experiment_results" => &["revision"],
        "experiment_record" => &["revision", "verdict", "metrics", "refs"],
        "experiment_rebase" => &["base", "tip", "onto"],
        "experiment_log" => &["head"],
        "experiment_heads" => &[],
        _ => unreachable!(),
    };
    let missing: Vec<_> = required
        .iter()
        .filter(|key| !args.contains_key(**key))
        .copied()
        .collect();
    ensure!(
        missing.is_empty(),
        "missing required argument: {}",
        missing.join(", ")
    );

    match name {
        "experiment_commit" => {
            optional_string(args.get("parent"), "parent")?;
            let set = object(
                args.get("set").context("missing required argument: set")?,
                "set",
            )?;
            for key in set.keys() {
                ensure!(!key.trim().is_empty(), "set keys must not be empty");
            }
            let unset = strings(args.get("unset"), "unset")?;
            let requires = strings(args.get("requires"), "requires")?;
            ensure!(
                unset
                    .iter()
                    .collect::<std::collections::BTreeSet<_>>()
                    .len()
                    == unset.len(),
                "unset must not contain duplicate keys"
            );
            let mut conflicts: Vec<_> = unset
                .iter()
                .filter(|key| set.contains_key(*key))
                .cloned()
                .collect();
            conflicts.sort();
            ensure!(
                conflicts.is_empty(),
                "keys cannot appear in both set and unset: {}",
                conflicts.join(", ")
            );
            let _ = requires;
        }
        "experiment_checkout" => {
            string(args.get("revision").expect("required above"), "revision")?;
        }
        "experiment_diff" => {
            string(args.get("revision").expect("required above"), "revision")?;
            optional_string(args.get("base"), "base")?;
        }
        "experiment_results" => {
            string(args.get("revision").expect("required above"), "revision")?;
            limit(args.get("limit"), "limit")?;
        }
        "experiment_record" => {
            string(args.get("revision").expect("required above"), "revision")?;
            string(args.get("verdict").expect("required above"), "verdict")?;
            object(args.get("metrics").expect("required above"), "metrics")?;
            strings(args.get("refs"), "refs")?;
        }
        "experiment_rebase" => {
            for key in ["base", "tip", "onto"] {
                string(args.get(key).expect("required above"), key)?;
            }
            if let Some(apply) = args.get("apply") {
                ensure!(apply.is_boolean(), "apply must be a boolean");
            }
        }
        "experiment_log" => {
            string(args.get("head").expect("required above"), "head")?;
            limit(args.get("limit"), "limit")?;
        }
        "experiment_heads" => {
            limit(args.get("limit"), "limit")?;
        }
        _ => unreachable!(),
    }
    Ok(arguments.clone())
}

fn command(name: &str, args: &Value) -> Result<Command> {
    let args = args
        .as_object()
        .context("validated arguments are not an object")?;
    let get_string = |key: &str| string(args.get(key).context("missing validated field")?, key);
    let get_limit = |key: &str| limit(args.get(key), key);
    Ok(match name {
        "experiment_commit" => Command::Commit {
            parent: optional_string(args.get("parent"), "parent")?,
            set: serde_json::to_string(args.get("set").context("missing set")?)?,
            unset: strings(args.get("unset"), "unset")?,
            requires: strings(args.get("requires"), "requires")?,
        },
        "experiment_checkout" => Command::Checkout {
            revision: get_string("revision")?,
        },
        "experiment_diff" => Command::Diff {
            revision: get_string("revision")?,
            base: optional_string(args.get("base"), "base")?,
        },
        "experiment_results" => Command::Results {
            revision: get_string("revision")?,
            limit: get_limit("limit")?,
        },
        "experiment_record" => Command::Record {
            revision: get_string("revision")?,
            verdict: get_string("verdict")?,
            metrics: serde_json::to_string(args.get("metrics").context("missing metrics")?)?,
            refs: strings(args.get("refs"), "refs")?,
        },
        "experiment_rebase" => Command::Rebase {
            base: get_string("base")?,
            tip: get_string("tip")?,
            onto: get_string("onto")?,
            apply: args.get("apply").and_then(Value::as_bool).unwrap_or(false),
        },
        "experiment_log" => Command::Log {
            head: get_string("head")?,
            limit: get_limit("limit")?,
        },
        "experiment_heads" => Command::Heads {
            limit: get_limit("limit")?,
        },
        _ => anyhow::bail!("unknown tool: {name}"),
    })
}

fn paths(db_arg: &Path, root_arg: &Path, create_parent: bool) -> Result<(PathBuf, PathBuf)> {
    let root = root_arg.canonicalize()?;
    ensure!(root.is_dir(), "--root must name an existing directory");

    let db = if db_arg.exists() {
        db_arg.canonicalize()?
    } else {
        let absolute = if db_arg.is_absolute() {
            db_arg.to_path_buf()
        } else {
            std::env::current_dir()?.join(db_arg)
        };
        let file_name = absolute
            .file_name()
            .context("--db must name a file")?
            .to_os_string();
        let parent = absolute.parent().context("--db must name a file")?;
        if parent.is_dir() {
            parent.canonicalize()?.join(file_name)
        } else {
            ensure!(create_parent, "--db parent directory must already exist");
            absolute
        }
    };
    ensure!(!db.is_dir(), "--db must name a file, not a directory");
    if create_parent {
        ensure!(
            db.parent()
                .is_some_and(|parent| !parent.exists() || parent.is_dir()),
            "--db parent path is not a directory"
        );
    } else {
        ensure!(
            db.parent().is_some_and(Path::is_dir),
            "--db parent directory must already exist"
        );
    }
    Ok((db, root))
}

/// Validate and execute one named tool against the configured experiment store.
pub fn call_tool(
    db_path: &Path,
    source_root: &Path,
    name: &str,
    arguments: &Value,
) -> Result<Value> {
    let arguments = validate_arguments(name, arguments)?;
    let command = command(name, &arguments)?;
    let write = matches!(name, "experiment_commit" | "experiment_record")
        || (name == "experiment_rebase"
            && arguments
                .get("apply")
                .and_then(Value::as_bool)
                .unwrap_or(false));
    let (db_path, root) = paths(db_path, source_root, write)?;
    let mut db = connect(&db_path, write)?;
    lineage::execute(&mut db, &root, command)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::{
        fs,
        sync::atomic::{AtomicU64, Ordering},
        time::{SystemTime, UNIX_EPOCH},
    };

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    struct TempRoot(PathBuf);

    impl TempRoot {
        fn new() -> Self {
            let unique = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("system clock before epoch")
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "research-relay-mcp-{}-{unique}-{}",
                std::process::id(),
                NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).expect("create temporary test root");
            Self(path)
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn first_commit_creates_a_missing_database_parent() {
        let temp = TempRoot::new();
        let root = temp.0.join("evidence");
        fs::create_dir(&root).unwrap();
        let db = temp.0.join("state/nested/experiments.sqlite3");

        let result = call_tool(&db, &root, "experiment_commit", &json!({"set":{"x":1}})).unwrap();

        assert!(result["id"].as_str().is_some_and(|id| id.len() == 64));
        assert!(db.is_file());
    }

    #[test]
    fn read_only_call_does_not_create_a_missing_database_parent() {
        let temp = TempRoot::new();
        let root = temp.0.join("evidence");
        fs::create_dir(&root).unwrap();
        let parent = temp.0.join("missing/nested");
        let db = parent.join("experiments.sqlite3");

        assert!(call_tool(&db, &root, "experiment_heads", &json!({})).is_err());
        assert!(!parent.exists());
    }

    #[test]
    fn tool_limits_use_the_python_default_and_reject_non_integers() {
        assert_eq!(limit(None, "limit").unwrap(), DEFAULT_LIMIT);
        for invalid in [json!(0), json!(101), json!(1.0), json!(true), json!(-1)] {
            assert!(limit(Some(&invalid), "limit").is_err());
        }
        assert_eq!(limit(Some(&json!(100)), "limit").unwrap(), 100);
    }
}
