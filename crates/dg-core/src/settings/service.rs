//! The live configuration service: load, reload, external edits, and writes (§27.5).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use serde_json::{Map, Value};

use super::layers::{ConfigIssue, EffectiveConfig, Layer, Layers};
use super::{file, save};

/// Owns the parsed `config.toml`, the effective configuration and the write path.
#[derive(Debug)]
pub struct ConfigService {
    dg_home: PathBuf,
    path: PathBuf,
    effective: RwLock<Arc<EffectiveConfig>>,
    global: RwLock<Map<String, Value>>,
    env: Map<String, Value>,
    cli: Map<String, Value>,
    issues: RwLock<Vec<ConfigIssue>>,
    syntax_error: RwLock<Option<String>>,
    read_only: AtomicBool,
    backed_up: AtomicBool,
    backup_keep: RwLock<u32>,
}

impl ConfigService {
    /// Loads `DG_HOME/config.toml` and merges the environment and CLI layers.
    #[must_use]
    pub fn load(dg_home: &Path, cli_overrides: Map<String, Value>) -> Self {
        let path = dg_home.join("config.toml");
        let loaded = file::load(&path);
        let env = super::layers::env_layer(std::env::vars());
        let mut issues = vec![];
        if let Some(e) = loaded.syntax_error.clone().or(loaded.read_error.clone()) {
            issues.push(ConfigIssue {
                key: "<file>".to_owned(),
                message: e,
            });
        }
        let service = Self {
            dg_home: dg_home.to_path_buf(),
            path,
            effective: RwLock::new(Arc::new(EffectiveConfig::build(&Layers::default()).0)),
            global: RwLock::new(loaded.map.clone()),
            env,
            cli: cli_overrides,
            issues: RwLock::new(issues),
            syntax_error: RwLock::new(loaded.syntax_error.clone()),
            read_only: AtomicBool::new(loaded.syntax_error.is_some()),
            backed_up: AtomicBool::new(false),
            backup_keep: RwLock::new(10),
        };
        service.rebuild();
        service
    }

    /// Recomputes the effective configuration from the current layers.
    fn rebuild(&self) {
        let layers = Layers {
            global: self.global_layer(),
            project: Map::new(),
            session: Map::new(),
            env: self.env.clone(),
            cli: self.cli.clone(),
        };
        let (effective, mut issues) = EffectiveConfig::build(&layers);
        if let Some(e) = self
            .syntax_error
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            issues.push(ConfigIssue {
                key: "<file>".to_owned(),
                message: e,
            });
        }
        *self.backup_keep.write().unwrap_or_else(|e| e.into_inner()) =
            effective.u("config.backup_keep") as u32;
        *self.effective.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(effective);
        *self.issues.write().unwrap_or_else(|e| e.into_inner()) = issues;
    }

    /// Re-reads the file and rebuilds everything; returns the new issue list.
    pub fn reload(&self) -> Vec<ConfigIssue> {
        let loaded = file::load(&self.path);
        *self.syntax_error.write().unwrap_or_else(|e| e.into_inner()) = loaded.syntax_error.clone();
        self.read_only
            .store(loaded.syntax_error.is_some(), Ordering::SeqCst);
        if loaded.is_ok() {
            *self.global.write().unwrap_or_else(|e| e.into_inner()) = loaded.map;
        }
        self.rebuild();
        self.startup_issues()
    }

    /// The effective configuration.
    #[must_use]
    pub fn effective(&self) -> Arc<EffectiveConfig> {
        Arc::clone(&self.effective.read().unwrap_or_else(|e| e.into_inner()))
    }

    /// The `config.toml` layer.
    #[must_use]
    pub fn global_layer(&self) -> Map<String, Value> {
        self.global
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// The environment layer.
    #[must_use]
    pub fn env_layer(&self) -> Map<String, Value> {
        self.env.clone()
    }

    /// The `--set` layer.
    #[must_use]
    pub fn cli_layer(&self) -> Map<String, Value> {
        self.cli.clone()
    }

    /// Problems found while loading (syntax errors and rejected keys).
    #[must_use]
    pub fn startup_issues(&self) -> Vec<ConfigIssue> {
        self.issues
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// True when the file is broken and must not be written (§27.5).
    #[must_use]
    pub fn is_read_only(&self) -> bool {
        self.read_only.load(Ordering::SeqCst)
    }

    /// Path of `config.toml`.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Writes `config.toml` with every registry key commented out, if it is absent.
    pub fn write_template_if_missing(&self) -> Result<bool, String> {
        if self.path.exists() {
            return Ok(false);
        }
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("could not create {}: {e}", parent.display()))?;
        }
        dg_tools::guard::write_atomic(&self.path, super::template::dump_template().as_bytes())
            .map_err(|e| format!("could not write {}: {e}", self.path.display()))?;
        Ok(true)
    }

    /// Backs the file up once per run, before the first write (§27.5).
    pub fn backup_once(&self) {
        if self.backed_up.swap(true, Ordering::SeqCst) {
            return;
        }
        let keep = *self.backup_keep.read().unwrap_or_else(|e| e.into_inner());
        let _ = save::backup(&self.path, &self.dg_home, keep);
    }

    /// Sets a global key and re-reads the layers.
    pub fn set_global(&self, key: &str, value: Value) -> Result<(), String> {
        if self.is_read_only() {
            return Err(
                "config.toml has a syntax error; fix the file before saving settings".to_owned(),
            );
        }
        let def = super::registry::get(key)
            .ok_or_else(|| format!("`{key}` is not a registered setting"))?;
        if !def.scopes.g {
            return Err(format!("`{key}` cannot be set globally"));
        }
        super::layers::validate(def, &value)?;
        self.backup_once();
        save::set_key(&self.path, key, &value)?;
        self.reload();
        Ok(())
    }

    /// Removes a key from the file so the registry default applies again.
    pub fn reset_global(&self, key: &str) -> Result<(), String> {
        if self.is_read_only() {
            return Err(
                "config.toml has a syntax error; fix the file before saving settings".to_owned(),
            );
        }
        self.backup_once();
        save::reset_key(&self.path, key)?;
        self.reload();
        Ok(())
    }

    /// Watches the file for external edits (debounce 500ms, §27.5).
    ///
    /// `on_change` receives the keys whose effective value changed, so `dg-core`
    /// can publish `SettingsChanged` to the live sessions and honour `apply`.
    pub fn spawn_watcher(self: &Arc<Self>, on_change: impl Fn(&[String]) + Send + 'static) {
        let me = Arc::clone(self);
        let path = self.path.clone();
        let dir = path
            .parent()
            .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
        std::thread::Builder::new()
            .name("dg-config-watch".to_owned())
            .spawn(move || {
                use notify::{RecursiveMode, Watcher};
                let (tx, rx) = std::sync::mpsc::channel();
                let Ok(mut watcher) = notify::recommended_watcher(move |res| {
                    let _ = tx.send(res);
                }) else {
                    return;
                };
                if watcher.watch(&dir, RecursiveMode::NonRecursive).is_err() {
                    return;
                }
                loop {
                    match rx.recv() {
                        Ok(Ok(event)) => {
                            if !event.paths.iter().any(|p| p == &path) {
                                continue;
                            }
                            // Debounce: editors write several times per save.
                            while rx.recv_timeout(Duration::from_millis(500)).is_ok() {}
                            let before = me.effective();
                            me.reload();
                            let after = me.effective();
                            let mut changed = vec![];
                            for (key, value, _) in after.entries() {
                                if before.value(key) != &value {
                                    changed.push(key.to_owned());
                                }
                            }
                            if !changed.is_empty() {
                                on_change(&changed);
                            }
                        }
                        Ok(Err(_)) => {}
                        Err(_) => return,
                    }
                }
            })
            .ok();
    }

    /// Marks a key as coming from a specific layer (used by tests and `dg-cli`).
    #[must_use]
    pub fn source_of(&self, key: &str) -> Layer {
        self.effective().source(key)
    }
}
