//! Writing `config.toml` from the settings UI / CLI (§27.5).
//!
//! Edits go through `toml_edit` so comments and ordering survive, the write is
//! atomic, and the first write of every run is preceded by a backup.

use std::path::{Path, PathBuf};

use serde_json::Value;
use toml_edit::{Array, DocumentMut, Item, Table, Value as TomlValue};

/// Converts a JSON value into a `toml_edit` item. `null` has no TOML form and is
/// reported as an error so the caller can use [`reset_key`] instead.
fn json_to_item(v: &Value) -> Result<Item, String> {
    Ok(match v {
        Value::Null => {
            return Err("null cannot be stored in TOML; reset the key instead".to_owned());
        }
        Value::Bool(b) => Item::Value(TomlValue::from(*b)),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Item::Value(TomlValue::from(i))
            } else if let Some(f) = n.as_f64() {
                Item::Value(TomlValue::from(f))
            } else {
                return Err(format!("unsupported number {n}"));
            }
        }
        Value::String(s) => Item::Value(TomlValue::from(s.as_str())),
        Value::Array(a) => {
            let mut out = Array::new();
            for x in a {
                match json_to_item(x)? {
                    Item::Value(tv) => out.push(tv),
                    _ => return Err("nested tables are not allowed inside a list".to_owned()),
                }
            }
            Item::Value(TomlValue::Array(out))
        }
        Value::Object(m) => {
            let mut t = Table::new();
            for (k, val) in m {
                t.insert(k, json_to_item(val)?);
            }
            Item::Table(t)
        }
    })
}

fn set_at(table: &mut Table, path: &[&str], item: Item) -> Result<(), String> {
    let Some((head, rest)) = path.split_first() else {
        return Err("empty key".to_owned());
    };
    if rest.is_empty() {
        table.insert(head, item);
        return Ok(());
    }
    if !matches!(table.get(head), Some(Item::Table(_))) {
        table.insert(head, Item::Table(Table::new()));
    }
    match table.get_mut(head) {
        Some(Item::Table(t)) => {
            t.set_implicit(false);
            set_at(t, rest, item)
        }
        _ => Err(format!("`{head}` is not a table")),
    }
}

fn remove_at(table: &mut Table, path: &[&str]) -> bool {
    let Some((head, rest)) = path.split_first() else {
        return false;
    };
    if rest.is_empty() {
        return table.remove(head).is_some();
    }
    match table.get_mut(head) {
        Some(Item::Table(t)) => remove_at(t, rest),
        _ => false,
    }
}

fn read_document(path: &Path) -> Result<DocumentMut, String> {
    if !path.exists() {
        return Ok(DocumentMut::new());
    }
    std::fs::read_to_string(path)
        .map_err(|e| format!("could not read {}: {e}", path.display()))?
        .parse::<DocumentMut>()
        .map_err(|e| format!("{} is not valid TOML: {e}", path.display()))
}

fn write_document(path: &Path, doc: &DocumentMut) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("could not create {}: {e}", parent.display()))?;
    }
    dg_tools::guard::write_atomic(path, doc.to_string().as_bytes())
        .map_err(|e| format!("could not write {}: {e}", path.display()))
}

/// Sets one key, creating intermediate tables. Comments and ordering are preserved.
pub fn set_key(path: &Path, key: &str, value: &Value) -> Result<(), String> {
    let mut doc = read_document(path)?;
    let item = json_to_item(value)?;
    let segments: Vec<&str> = key.split('.').collect();
    set_at(doc.as_table_mut(), &segments, item)?;
    write_document(path, &doc)
}

/// Removes one key from the file (`Reset` in the UI, §27.5).
pub fn reset_key(path: &Path, key: &str) -> Result<(), String> {
    if !path.exists() {
        return Ok(());
    }
    let mut doc = read_document(path)?;
    let segments: Vec<&str> = key.split('.').collect();
    if remove_at(doc.as_table_mut(), &segments) {
        write_document(path, &doc)?;
    }
    Ok(())
}

/// Copies `config.toml` to `DG_HOME/backups/config-<ts>.toml`, keeping `keep` files.
pub fn backup(path: &Path, dg_home: &Path, keep: u32) -> Option<PathBuf> {
    if !path.exists() || keep == 0 {
        return None;
    }
    let dir = dg_home.join("backups");
    std::fs::create_dir_all(&dir).ok()?;
    let target = dir.join(format!(
        "config-{}.toml",
        jiff::Zoned::now().strftime("%Y%m%d-%H%M%S")
    ));
    let bytes = std::fs::read(path).ok()?;
    std::fs::write(&target, bytes).ok()?;
    prune_backups(&dir, keep);
    Some(target)
}

fn prune_backups(dir: &Path, keep: u32) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("config-") && n.ends_with(".toml"))
        })
        .collect();
    if files.len() <= keep as usize {
        return;
    }
    files.sort();
    let remove = files.len() - keep as usize;
    for f in files.into_iter().take(remove) {
        let _ = std::fs::remove_file(f);
    }
}
