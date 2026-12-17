//! Background maintenance: retention, garbage collection and the weekly
//! `checkpoint + optimize` (§4.6, §27.5).

use std::sync::Arc;
use std::time::Duration;

use dg_store::Store;

use crate::settings::ConfigService;

/// Starts the maintenance task. It waits 30 seconds so it never slows startup.
pub fn spawn(store: Store, cfg: Arc<ConfigService>) {
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(30)).await;
        let e = cfg.effective();
        let retention_days = e.u("outputs.retention_days") as u32;
        let max_mb = e.u("outputs.max_mb");

        // outputs/ + reports/ per project, oldest first.
        if let Ok(projects) = store.list_projects().await {
            for p in projects {
                let root = std::path::PathBuf::from(&p.path);
                if tokio::task::spawn_blocking(move || {
                    dg_store::gc_outputs(&root, retention_days, max_mb)
                })
                .await
                .is_err()
                {
                    break;
                }
            }
        }

        let _ = dg_store::gc_snapshots(&store, e.u("snapshots.retention_days") as u32).await;
        let _ = dg_store::gc_diffs(&store).await;
        let _ = dg_store::gc_orphan_secrets(&store).await;
        // Retry paths that could not be cleaned up in an earlier run.
        if let Ok(Some(_)) = store.kv_get("orphans", "retry").await {
            let _ = store.kv_set("orphans", "retry", "{}").await;
        }

        maybe_checkpoint(&store, &e).await;
    });
}

/// Runs `checkpoint + optimize` when `db.checkpoint_days` have passed
/// (`kv_state ns=maintenance`, §27.5).
async fn maybe_checkpoint(store: &Store, cfg: &crate::settings::EffectiveConfig) {
    let now = dg_types::now_ms();
    let interval_ms = i64::try_from(cfg.u("db.checkpoint_days"))
        .unwrap_or(7)
        .saturating_mul(24 * 60 * 60 * 1000);
    let last = store
        .kv_get("maintenance", "last_checkpoint_ms")
        .await
        .ok()
        .flatten()
        .and_then(|s| s.trim_matches('"').parse::<i64>().ok())
        .unwrap_or(0);
    if now.saturating_sub(last) < interval_ms {
        return;
    }
    if store.checkpoint_and_optimize().await.is_ok() {
        let _ = store
            .kv_set("maintenance", "last_checkpoint_ms", &now.to_string())
            .await;
    }
}
