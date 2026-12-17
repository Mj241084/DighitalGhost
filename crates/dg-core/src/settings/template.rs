//! The commented `config.toml` template and `config.schema.json` (§27.3, §27.4).

use serde_json::{Map, Value, json};

use super::registry::{self, Ty};

/// Type mapping for the generated JSON Schema.
fn schema_type(ty: &Ty) -> (&'static str, bool) {
    match ty {
        Ty::Bool => ("boolean", false),
        Ty::Int(..) => ("integer", false),
        Ty::Float(..) => ("number", false),
        Ty::Str | Ty::Enum(_) => ("string", false),
        Ty::StrList => ("array", false),
        Ty::Table => ("object", false),
        Ty::Opt(inner) => {
            let (t, _) = schema_type(inner);
            (t, true)
        }
    }
}

/// Generates `config.schema.json` from the registry (editor autocomplete, §27.3).
#[must_use]
pub fn schema_json() -> String {
    let mut properties = Map::new();
    for def in registry::REGISTRY.iter() {
        let (ty, nullable) = schema_type(&def.ty);
        let inner = match &def.ty {
            Ty::Opt(i) => (**i).clone(),
            other => other.clone(),
        };
        let mut prop = Map::new();
        if nullable {
            prop.insert("type".to_owned(), json!([ty, "null"]));
        } else {
            prop.insert("type".to_owned(), json!(ty));
        }
        match &inner {
            Ty::Int(lo, hi) => {
                prop.insert("minimum".to_owned(), json!(lo));
                prop.insert("maximum".to_owned(), json!(hi));
            }
            Ty::Float(lo, hi) => {
                prop.insert("minimum".to_owned(), json!(lo));
                prop.insert("maximum".to_owned(), json!(hi));
            }
            Ty::Enum(options) => {
                prop.insert("enum".to_owned(), json!(options));
            }
            _ => {}
        }
        if !def.default.is_null() {
            prop.insert("default".to_owned(), def.default.clone());
        }
        prop.insert("description".to_owned(), json!(def.help));
        prop.insert(
            "x-scopes".to_owned(),
            json!({
                "global": def.scopes.g,
                "project": def.scopes.p,
                "session": def.scopes.s,
            }),
        );
        prop.insert(
            "x-apply".to_owned(),
            json!(match def.apply {
                registry::Apply::Live => "live",
                registry::Apply::NewSession => "new_session",
                registry::Apply::Restart => "restart",
            }),
        );
        prop.insert("x-sensitive".to_owned(), json!(def.sensitive));
        properties.insert(def.key.to_owned(), Value::Object(prop));
    }
    let schema = json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "title": "DigitalGhost configuration",
        "type": "object",
        "additionalProperties": true,
        "properties": properties,
    });
    serde_json::to_string_pretty(&schema).unwrap_or_else(|_| "{}".to_owned())
}

fn toml_literal(v: &Value) -> String {
    match v {
        Value::Null => "\"\"".to_owned(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => format!("'{}'", s.replace('\'', "''")),
        Value::Array(_) | Value::Object(_) => {
            // Inline TOML for the few list/table defaults, written as a TOML array/table.
            toml_value(v)
        }
    }
}

fn toml_value(v: &Value) -> String {
    match v {
        Value::Array(a) => {
            let items: Vec<String> = a.iter().map(toml_literal).collect();
            format!("[{}]", items.join(", "))
        }
        Value::Object(m) => {
            let items: Vec<String> = m
                .iter()
                .map(|(k, val)| format!("{k} = {}", toml_literal(val)))
                .collect();
            format!("{{ {} }}", items.join(", "))
        }
        other => toml_literal(other),
    }
}

/// Builds the fully commented `config.toml` shown on first run and by `--dump-config`.
#[must_use]
pub fn dump_template() -> String {
    let mut out = String::from(
        "# DigitalGhost configuration. Every key is listed here commented out;\n\
         # uncomment the ones you want to change. Unknown keys are reported and kept.\n\
         config_version = 1\n\n",
    );
    let mut current_table = String::new();
    for def in registry::REGISTRY.iter() {
        let Some((table, field)) = def.key.rsplit_once('.') else {
            out.push_str(&format!(
                "# {}\n{} = {}\n\n",
                def.help,
                def.key,
                toml_literal(&def.default)
            ));
            continue;
        };
        if table != current_table {
            out.push_str(&format!("[{table}]\n"));
            current_table = table.to_owned();
        }
        let scopes = scope_chip(def);
        out.push_str(&format!("# {} ({scopes})\n", def.help));
        out.push_str(&format!("# {field} = {}\n", toml_value(&def.default)));
    }
    out
}

fn scope_chip(def: &registry::SettingDef) -> String {
    let mut parts = vec![];
    if def.sensitive {
        parts.push("global only".to_owned());
    }
    if def.scopes.p {
        parts.push("project".to_owned());
    }
    if def.scopes.s {
        parts.push("session".to_owned());
    }
    parts.join(", ")
}
