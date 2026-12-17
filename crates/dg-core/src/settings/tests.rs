//! Registry, layer, file and bridge tests, including the §28 conformance check
//! required by §27.3 / §27.8.

use std::collections::HashSet;

use serde_json::{Map, Value, json};

use super::layers::{self, EffectiveConfig, Layer, Layers};
use super::{bridge, file, registry, save, service, template};

/// Path of the architecture document, relative to this crate.
const DOC: &str = "../../DigitalGhost — سند معماری.md";

/// Extracts the `` `key` `` tokens of the first column of every §28 table row.
fn documented_keys() -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(DOC) else {
        return vec![];
    };
    let Some(start) = text.find("\n## 28.") else {
        return vec![];
    };
    let mut out = vec![];
    for line in text[start..].lines() {
        let trimmed = line.trim_start();
        if !trimmed.starts_with('|') {
            continue;
        }
        let cells: Vec<&str> = line.split('|').collect();
        if cells.len() < 3 {
            continue;
        }
        // `` `backoff.base_ms` / `backoff.cap_s` `` -> two keys.
        for token in cells[1].split('`').skip(1).step_by(2) {
            for part in token.split('/') {
                let key = part.trim();
                if !key.is_empty() {
                    out.push(key.to_owned());
                }
            }
        }
    }
    out
}

fn key_is_in_scope_of_phase_one(key: &str) -> bool {
    !key.contains('<') && !key.contains("ctx.warn") && !registry::is_deferred(key)
}

/// §27.3: every key documented in §28 (except later-phase and ranged ones) must exist.
#[test]
fn every_documented_key_is_registered() {
    let keys = documented_keys();
    if keys.is_empty() {
        // The document is not present (e.g. a published crate): skip.
        return;
    }
    let missing: Vec<String> = keys
        .iter()
        .filter(|k| key_is_in_scope_of_phase_one(k))
        .filter(|k| registry::get(k).is_none())
        .cloned()
        .collect();
    assert!(
        missing.is_empty(),
        "§28 keys missing from the registry: {missing:?}"
    );
    // And the reverse sanity check: nothing deferred sneaked into phase 1.
    for def in registry::REGISTRY.iter() {
        assert!(
            !registry::is_deferred(def.key),
            "`{}` belongs to a later phase",
            def.key
        );
    }
}

/// §27.3: duplicate keys, missing help and invalid defaults are CI failures.
#[test]
fn registry_is_sane() {
    let mut seen = HashSet::new();
    for def in registry::REGISTRY.iter() {
        assert!(seen.insert(def.key), "duplicate key `{}`", def.key);
        assert!(!def.help.trim().is_empty(), "`{}` has no help", def.key);
        assert!(
            !def.key.starts_with('.') && !def.key.ends_with('.'),
            "`{}` is malformed",
            def.key
        );
        let ok = layers::validate(def, &def.default);
        assert!(
            ok.is_ok(),
            "`{}` default {} is invalid for its type: {:?}",
            def.key,
            def.default,
            ok.err()
        );
        if def.sensitive {
            assert!(
                def.scopes.g && !def.scopes.p,
                "sensitive `{}` must be global-only",
                def.key
            );
        }
    }
}

/// §27.5: only the offending key falls back to its default; the rest load normally.
#[test]
fn an_invalid_value_falls_back_to_its_default() {
    let mut global = Map::new();
    global.insert("agent.max_steps_main".to_owned(), json!(1_000_000));
    global.insert("shell.default".to_owned(), json!("zsh"));
    global.insert("tools.parallel_max".to_owned(), json!(4));
    global.insert("no.such.setting".to_owned(), json!(1));
    let layers = Layers {
        global,
        ..Layers::default()
    };
    let (cfg, issues) = EffectiveConfig::build(&layers);
    assert_eq!(
        cfg.i("agent.max_steps_main"),
        200,
        "out-of-range value kept"
    );
    assert_eq!(cfg.s("shell.default"), "pwsh");
    assert_eq!(cfg.i("tools.parallel_max"), 4);
    assert_eq!(cfg.source("tools.parallel_max"), Layer::Global);
    let texts: Vec<String> = issues
        .iter()
        .map(|i| format!("{}: {}", i.key, i.message))
        .collect();
    assert!(texts.iter().any(|t| t.contains("agent.max_steps_main")));
    assert!(texts.iter().any(|t| t.contains("shell.default")));
    assert!(texts.iter().any(|t| t.contains("no.such.setting")));
}

/// §27.7: a project can only add protected paths and cannot set sensitive keys.
#[test]
fn project_layer_applies_only_project_scoped_keys() {
    let mut project = Map::new();
    project.insert("agent.max_steps_main".to_owned(), json!(3));
    project.insert(
        "permissions.protected_paths_extra".to_owned(),
        json!([".secret/**"]),
    );
    project.insert("defaults.mode".to_owned(), json!("unrestricted"));
    project.insert("net.proxy".to_owned(), json!("none"));
    project.insert("tools.parallel_max".to_owned(), json!(2));
    let layers = Layers {
        project,
        ..Layers::default()
    };
    let (cfg, issues) = EffectiveConfig::build(&layers);

    assert_eq!(cfg.i("agent.max_steps_main"), 3);
    assert_eq!(cfg.source("agent.max_steps_main"), Layer::Project);
    assert_eq!(
        cfg.list("permissions.protected_paths_extra"),
        vec![".secret/**"]
    );
    // Sensitive keys never come from a project file.
    assert_eq!(cfg.s("defaults.mode"), "safe");
    assert_eq!(cfg.s("net.proxy"), "system");
    // A global-only, non-sensitive key is refused too.
    assert_eq!(cfg.i("tools.parallel_max"), 8);
    for k in ["defaults.mode", "net.proxy", "tools.parallel_max"] {
        assert!(
            issues
                .iter()
                .any(|i| i.key == k && i.message.contains("not allowed")),
            "`{k}` must be reported as not allowed: {issues:?}"
        );
    }
}

/// §27.2: a project may add to `protected_paths_extra`, never replace.
#[test]
fn append_keys_merge_instead_of_replacing() {
    let mut global = Map::new();
    global.insert(
        "permissions.protected_paths_extra".to_owned(),
        json!(["a/**"]),
    );
    let mut project = Map::new();
    project.insert(
        "permissions.protected_paths_extra".to_owned(),
        json!(["b/**", "a/**"]),
    );
    let layers = Layers {
        global,
        project,
        ..Layers::default()
    };
    let (cfg, _) = EffectiveConfig::build(&layers);
    assert_eq!(
        cfg.list("permissions.protected_paths_extra"),
        vec!["a/**", "b/**"]
    );
}

/// §27.2: `DG_<KEY>` becomes the dotted key; `DG_HOME`/`DG_LOG` are not settings.
#[test]
fn environment_layer_maps_double_underscore_to_dots() {
    let env = layers::env_layer(
        [
            ("DG_AGENT__MAX_STEPS_MAIN".to_owned(), "3".to_owned()),
            ("DG_SHELL__DEFAULT".to_owned(), "bash".to_owned()),
            ("DG_HOME".to_owned(), "C:/x".to_owned()),
            ("DG_LOG".to_owned(), "1".to_owned()),
            ("PATH".to_owned(), "x".to_owned()),
        ]
        .into_iter(),
    );
    assert_eq!(env.get("agent.max_steps_main"), Some(&json!(3)));
    assert_eq!(env.get("shell.default"), Some(&json!("bash")));
    assert_eq!(env.len(), 2);
}

/// §27.2 item 6: `--set key=value` and free text (`DG_...=bash`).
#[test]
fn cli_set_pairs_parse() {
    let (map, errors) = file::parse_set(&[
        "agent.max_steps_main=3".to_owned(),
        "shell.default=bash".to_owned(),
        "broken".to_owned(),
    ]);
    assert_eq!(map.get("agent.max_steps_main"), Some(&json!(3)));
    assert_eq!(map.get("shell.default"), Some(&json!("bash")));
    assert_eq!(errors.len(), 1);
}

/// §27.5: a syntax error keeps the last good configuration and never rewrites the file.
#[test]
fn a_syntax_error_keeps_the_file_and_the_defaults() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "[agent]\nmax_steps_main = \n").expect("write broken config");
    let before = std::fs::read_to_string(&path).expect("read");

    let cfg = service::ConfigService::load(dir.path(), Map::new());
    assert!(cfg.is_read_only(), "a broken file must be read-only");
    assert!(cfg.startup_issues().iter().any(|i| i.key == "<file>"));
    assert_eq!(cfg.effective().i("agent.max_steps_main"), 200);

    let err = cfg
        .set_global("agent.max_steps_main", json!(3))
        .expect_err("saving must be refused");
    assert!(err.contains("syntax error"), "{err}");
    assert_eq!(
        std::fs::read_to_string(&path).expect("read"),
        before,
        "the file must not be rewritten"
    );
}

/// §27.5: `set_key` keeps unrelated comments and ordering, `reset_key` removes the key.
#[test]
fn saving_keeps_comments_and_reset_removes_the_key() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("config.toml");
    std::fs::write(
        &path,
        "# my header\n[agent]\nmax_steps_main = 3 # keep me\n\n[shell]\ndefault = 'bash'\n",
    )
    .expect("write");
    save::set_key(&path, "tools.parallel_max", &json!(4)).expect("set");
    let text = std::fs::read_to_string(&path).expect("read");
    assert!(text.contains("# my header"));
    assert!(text.contains("# keep me"));
    assert!(text.contains("[shell]"));
    assert!(text.contains("parallel_max = 4"));

    save::reset_key(&path, "agent.max_steps_main").expect("reset");
    let text = std::fs::read_to_string(&path).expect("read");
    assert!(!text.contains("max_steps_main"));
    assert!(text.contains("# my header"));
}

/// §27.4: the generated template lists every key commented out, and the schema parses.
#[test]
fn template_and_schema_cover_the_registry() {
    let tpl = template::dump_template();
    assert!(tpl.contains("config_version = 1"));
    for def in registry::REGISTRY.iter() {
        let field = def.key.rsplit('.').next().unwrap_or(def.key);
        assert!(
            tpl.contains(&format!("# {field} = ")) || tpl.contains(&format!("{} = ", def.key)),
            "`{}` is missing from the template",
            def.key
        );
    }
    let schema: Value = serde_json::from_str(&template::schema_json()).expect("valid schema");
    let props = schema["properties"].as_object().expect("properties");
    assert_eq!(props.len(), registry::REGISTRY.len());
    assert!(props.contains_key("agent.max_steps_main"));
}

/// The bridge must never read an unregistered key: `value()` panics otherwise.
#[test]
fn bridge_reads_only_registered_keys() {
    let cfg = EffectiveConfig::build(&Layers::default()).0;
    let _ = bridge::provider_settings(&cfg);
    let _ = bridge::tool_settings(&cfg);
    let _ = bridge::agent_settings(&cfg);
}

/// §27.2: every layer wins over the one below it, in the documented order.
#[test]
fn layers_win_in_order() {
    let mut global = Map::new();
    global.insert("tools.parallel_max".to_owned(), json!(2));
    let mut session = Map::new();
    session.insert("tools.parallel_max".to_owned(), json!(4));
    let mut env = Map::new();
    env.insert("tools.parallel_max".to_owned(), json!(6));
    let mut cli = Map::new();
    cli.insert("tools.parallel_max".to_owned(), json!(8));
    let layers = Layers {
        global,
        session,
        env,
        cli,
        ..Layers::default()
    };
    let (cfg, _) = EffectiveConfig::build(&layers);
    assert_eq!(cfg.i("tools.parallel_max"), 8);
    assert_eq!(cfg.source("tools.parallel_max"), Layer::Cli);
    assert!(!cfg.is_default("tools.parallel_max"));
}

/// §27.3: aliases resolve to the current key name.
#[test]
fn aliases_resolve_when_declared() {
    // No phase-1 key declares an alias yet; the mechanism must still be a no-op-safe.
    assert_eq!(registry::resolve_alias("agent.max_steps_main.nope"), None);
    assert!(registry::nearest("agent.max_steps_mains").is_some());
}
