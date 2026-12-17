//! Layer precedence, validation and the effective configuration (§27.2, §27.5).

use std::collections::HashMap;

use serde_json::{Map, Value, json};

use super::registry::{self, Merge, SettingDef, Ty};

/// Where a value came from, lowest priority first (§27.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Layer {
    /// Built-in registry default.
    Default,
    /// `DG_HOME/config.toml`.
    Global,
    /// `<project>/.DigitalGhost/project.toml` (only with Trust).
    Project,
    /// Session override from `sessions.meta_json`.
    Session,
    /// `DG_<KEY>` environment variable.
    Env,
    /// `--set key=value`.
    Cli,
}

impl Layer {
    /// Human-readable source name shown next to a value in the UI (§27.2).
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Global => "config.toml",
            Self::Project => "project.toml",
            Self::Session => "session",
            Self::Env => "environment",
            Self::Cli => "command line",
        }
    }
}

/// One raw value per layer.
#[derive(Default, Debug, Clone)]
pub struct Layers {
    /// From `config.toml`.
    pub global: Map<String, Value>,
    /// From `project.toml` (empty unless the project is trusted and unchanged).
    pub project: Map<String, Value>,
    /// From `sessions.meta_json["settings"]`.
    pub session: Map<String, Value>,
    /// From `DG_*` variables.
    pub env: Map<String, Value>,
    /// From `--set`.
    pub cli: Map<String, Value>,
}

/// A rejected key or value, reported to the user instead of silently dropped (§27.5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigIssue {
    /// The offending key.
    pub key: String,
    /// What was wrong with it.
    pub message: String,
}

/// Validates one raw value against a registry type, normalizing it (§27.5).
pub fn validate(def: &SettingDef, v: &Value) -> Result<Value, String> {
    validate_ty(&def.ty, v)
}

fn validate_ty(ty: &Ty, v: &Value) -> Result<Value, String> {
    match ty {
        Ty::Opt(inner) => {
            if v.is_null() {
                Ok(Value::Null)
            } else {
                validate_ty(inner, v)
            }
        }
        Ty::Bool => v
            .as_bool()
            .map(Value::Bool)
            .ok_or_else(|| "expected true or false".to_owned()),
        Ty::Int(lo, hi) => {
            let n = v.as_i64().ok_or("expected an integer")?;
            if (*lo..=*hi).contains(&n) {
                Ok(json!(n))
            } else {
                Err(format!("must be between {lo} and {hi}"))
            }
        }
        Ty::Float(lo, hi) => {
            let n = v.as_f64().ok_or("expected a number")?;
            if n >= *lo && n <= *hi {
                Ok(json!(n))
            } else {
                Err(format!("must be between {lo} and {hi}"))
            }
        }
        Ty::Str => v
            .as_str()
            .map(|s| json!(s))
            .ok_or_else(|| "expected a string".to_owned()),
        Ty::Enum(o) => v
            .as_str()
            .filter(|s| o.contains(s))
            .map(|s| json!(s))
            .ok_or_else(|| format!("expected one of {o:?}")),
        Ty::StrList => v
            .as_array()
            .filter(|a| a.iter().all(Value::is_string))
            .map(|_| v.clone())
            .ok_or_else(|| "expected a list of strings".to_owned()),
        Ty::Table => v
            .as_object()
            .map(|_| v.clone())
            .ok_or_else(|| "expected a table".to_owned()),
    }
}

/// Registry keys are leaves; any other table is walked so that
/// `[agent] max_steps_main = 3` becomes `agent.max_steps_main` (§27.4).
pub fn flatten(
    table: &Map<String, Value>,
    prefix: &str,
    out: &mut Vec<(String, Value)>,
    issues: &mut Vec<ConfigIssue>,
) {
    for (k, v) in table {
        let key = if prefix.is_empty() {
            k.clone()
        } else {
            format!("{prefix}.{k}")
        };
        let resolved = registry::get(&key)
            .map(|d| d.key)
            .or_else(|| registry::resolve_alias(&key));
        if let Some(canonical) = resolved {
            let canonical = canonical.to_owned();
            out.push((canonical, v.clone()));
        } else if let Value::Object(m) = v {
            flatten(m, &key, out, issues);
        } else {
            let hint = registry::nearest(&key)
                .map(|n| format!(" (did you mean `{n}`?)"))
                .unwrap_or_default();
            issues.push(ConfigIssue {
                key: key.clone(),
                message: format!("unknown setting `{key}`{hint}"),
            });
        }
    }
}

/// The merged configuration plus the winning layer per key (§27.2).
#[derive(Debug)]
pub struct EffectiveConfig {
    values: HashMap<&'static str, (Value, Layer)>,
}

impl EffectiveConfig {
    /// Builds the effective configuration and reports every rejected entry.
    #[must_use]
    pub fn build(layers: &Layers) -> (Self, Vec<ConfigIssue>) {
        let mut values: HashMap<&'static str, (Value, Layer)> = registry::REGISTRY
            .iter()
            .map(|d| (d.key, (d.default.clone(), Layer::Default)))
            .collect();
        let mut issues = vec![];
        for (layer, map) in [
            (Layer::Global, &layers.global),
            (Layer::Project, &layers.project),
            (Layer::Session, &layers.session),
            (Layer::Env, &layers.env),
            (Layer::Cli, &layers.cli),
        ] {
            let mut flat = vec![];
            flatten(map, "", &mut flat, &mut issues);
            for (key, raw) in flat {
                let Some(def) = registry::get(&key) else {
                    continue;
                };
                let allowed = match layer {
                    Layer::Global => def.scopes.g,
                    // A project may only add to protected paths, never a sensitive key (§27.7).
                    Layer::Project => def.scopes.p && !def.sensitive,
                    Layer::Session => def.scopes.s && !def.sensitive,
                    _ => true,
                };
                if !allowed {
                    issues.push(ConfigIssue {
                        key: key.clone(),
                        message: format!("`{key}` is not allowed in this layer"),
                    });
                    continue;
                }
                match validate(def, &raw) {
                    Err(m) => issues.push(ConfigIssue { key, message: m }),
                    Ok(v) => {
                        let Some(slot) = values.get_mut(def.key) else {
                            continue;
                        };
                        slot.0 = match (def.merge, &slot.0, &v) {
                            (Merge::Append, Value::Array(a), Value::Array(b)) => {
                                let mut m = a.clone();
                                for x in b {
                                    if !m.contains(x) {
                                        m.push(x.clone());
                                    }
                                }
                                Value::Array(m)
                            }
                            (Merge::Deep, Value::Object(a), Value::Object(b)) => {
                                let mut m = a.clone();
                                m.extend(b.clone());
                                Value::Object(m)
                            }
                            _ => v,
                        };
                        slot.1 = layer;
                    }
                }
            }
        }
        (Self { values }, issues)
    }

    /// True when the key is registered (used by the drift test).
    #[must_use]
    pub fn has(&self, key: &str) -> bool {
        self.values.contains_key(key)
    }

    /// The effective value of `key`. Panics on an unregistered key: every access
    /// must go through the registry (§27.3).
    #[must_use]
    pub fn value(&self, key: &str) -> &Value {
        &self
            .values
            .get(key)
            .unwrap_or_else(|| panic!("unregistered setting `{key}`"))
            .0
    }

    /// The layer the effective value came from.
    #[must_use]
    pub fn source(&self, key: &str) -> Layer {
        self.values.get(key).map_or(Layer::Default, |v| v.1)
    }

    /// Bool accessor.
    #[must_use]
    pub fn b(&self, k: &str) -> bool {
        self.value(k).as_bool().unwrap_or(false)
    }

    /// Integer accessor.
    #[must_use]
    pub fn i(&self, k: &str) -> i64 {
        self.value(k).as_i64().unwrap_or(0)
    }

    /// Non-negative integer accessor.
    #[must_use]
    pub fn u(&self, k: &str) -> u64 {
        u64::try_from(self.i(k)).unwrap_or(0)
    }

    /// Float accessor.
    #[must_use]
    pub fn f(&self, k: &str) -> f64 {
        self.value(k).as_f64().unwrap_or(0.0)
    }

    /// String accessor.
    #[must_use]
    pub fn s(&self, k: &str) -> String {
        self.value(k).as_str().unwrap_or_default().to_owned()
    }

    /// Optional string accessor.
    #[must_use]
    pub fn opt_s(&self, k: &str) -> Option<String> {
        self.value(k).as_str().map(str::to_owned)
    }

    /// Optional float accessor.
    #[must_use]
    pub fn opt_f(&self, k: &str) -> Option<f64> {
        self.value(k).as_f64()
    }

    /// Optional integer accessor.
    #[must_use]
    pub fn opt_u(&self, k: &str) -> Option<u64> {
        self.value(k).as_u64()
    }

    /// String-list accessor.
    #[must_use]
    pub fn list(&self, k: &str) -> Vec<String> {
        self.value(k)
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// All keys with their effective value and source layer.
    #[must_use]
    pub fn entries(&self) -> Vec<(&'static str, Value, Layer)> {
        let mut out: Vec<_> = self
            .values
            .iter()
            .map(|(k, (v, l))| (*k, v.clone(), *l))
            .collect();
        out.sort_by_key(|(k, _, _)| *k);
        out
    }

    /// True when `key` still holds its registry default.
    #[must_use]
    pub fn is_default(&self, key: &str) -> bool {
        self.source(key) == Layer::Default
    }
}

/// `DG_AGENT__MAX_STEPS_MAIN=3` becomes `agent.max_steps_main` (§27.2).
/// `DG_HOME` and `DG_LOG` are not settings.
#[must_use]
pub fn env_layer(vars: impl Iterator<Item = (String, String)>) -> Map<String, Value> {
    let mut m = Map::new();
    for (k, v) in vars {
        let Some(rest) = k.strip_prefix("DG_") else {
            continue;
        };
        if matches!(rest, "HOME" | "LOG") {
            continue;
        }
        let key = rest.to_lowercase().replace("__", ".");
        if key.is_empty() {
            continue;
        }
        m.insert(key, serde_json::from_str(&v).unwrap_or(Value::String(v)));
    }
    m
}
