//! Repository methods: endpoints, models, chains, usage, file states, snapshots,
//! shells, permission rules/log, trusted files, kv_state.

use dg_types::{
    DgError, EndpointId, KeyId, ModelId, PermissionCategory, PermissionRule, Prices, ProjectId,
    Result, RuleDecision, RuleScope, RunId, SessionId, ShellId, TurnId, UsageQuery, UsageRecord,
    UsageReport, UsageTotals, build_usage_report,
};
use rusqlite::{OptionalExtension, params};

use crate::rows::*;
use crate::{Durability, Store};

fn storage(e: rusqlite::Error) -> DgError {
    DgError::Storage(e.to_string())
}

fn row_to_endpoint(r: &rusqlite::Row<'_>) -> rusqlite::Result<EndpointRow> {
    Ok(EndpointRow {
        id: r.get::<_, String>(0)?.into(),
        name: r.get(1)?,
        protocol: r.get(2)?,
        base_url: r.get(3)?,
        headers_json: r.get(4)?,
        quirks_json: r.get(5)?,
        enabled: r.get::<_, i64>(6)? != 0,
        created_at: r.get(7)?,
    })
}

const ENDPOINT_COLS: &str =
    "id, name, protocol, base_url, headers_json, quirks_json, enabled, created_at";

fn row_to_key(r: &rusqlite::Row<'_>) -> rusqlite::Result<EndpointKey> {
    Ok(EndpointKey {
        id: r.get::<_, String>(0)?.into(),
        endpoint_id: r.get::<_, String>(1)?.into(),
        label: r.get(2)?,
        secret_id: r.get(3)?,
        enabled: r.get::<_, i64>(4)? != 0,
        status: r.get(5)?,
        cooldown_until: r.get(6)?,
        last_error: r.get(7)?,
    })
}

const KEY_COLS: &str =
    "id, endpoint_id, label, secret_id, enabled, status, cooldown_until, last_error";

fn row_to_model(r: &rusqlite::Row<'_>) -> rusqlite::Result<ModelRow> {
    Ok(ModelRow {
        id: r.get::<_, String>(0)?.into(),
        endpoint_id: r.get::<_, String>(1)?.into(),
        remote_id: r.get(2)?,
        display_name: r.get(3)?,
        context_window: r
            .get::<_, Option<i64>>(4)?
            .map(|v| u32::try_from(v).unwrap_or(0)),
        max_output: r
            .get::<_, Option<i64>>(5)?
            .map(|v| u32::try_from(v).unwrap_or(0)),
        supports_tools: r.get::<_, i64>(6)? != 0,
        supports_vision: r.get::<_, i64>(7)? != 0,
        supports_reasoning: r.get::<_, i64>(8)? != 0,
        effort_levels_json: r.get(9)?,
        effort_map_json: r.get(10)?,
        price_in: r.get(11)?,
        price_out: r.get(12)?,
        price_cache_read: r.get(13)?,
        price_cache_write: r.get(14)?,
        hidden: r.get::<_, i64>(15)? != 0,
        overrides_json: r.get(16)?,
        fetched_at: r.get(17)?,
    })
}

const MODEL_COLS: &str = "id, endpoint_id, remote_id, display_name, context_window, max_output, supports_tools, supports_vision, supports_reasoning, effort_levels_json, effort_map_json, price_in, price_out, price_cache_read, price_cache_write, hidden, overrides_json, fetched_at";

fn row_to_chain(r: &rusqlite::Row<'_>) -> rusqlite::Result<ChainStep> {
    Ok(ChainStep {
        profile: r.get(0)?,
        position: r.get::<_, i64>(1)?.try_into().unwrap_or(0),
        model_id: r.get::<_, String>(2)?.into(),
        effort: r.get(3)?,
        key_ids_json: r.get(4)?,
        max_failures: r.get::<_, i64>(5)?.try_into().unwrap_or(3),
        timeout_s: r
            .get::<_, Option<i64>>(6)?
            .map(|v| u32::try_from(v).unwrap_or(0)),
        params_json: r.get(7)?,
    })
}

fn row_to_usage(r: &rusqlite::Row<'_>) -> rusqlite::Result<UsageRow> {
    Ok(UsageRow {
        id: r.get(0)?,
        session_id: r.get(1)?,
        run_id: r.get(2)?,
        profile: r.get(3)?,
        ts: r.get(4)?,
        endpoint_id: r.get(5)?,
        model_id: r.get(6)?,
        key_id: r.get(7)?,
        usage: dg_types::RawUsage {
            input_uncached: u64::try_from(r.get::<_, i64>(8)?).unwrap_or(0),
            cache_read: u64::try_from(r.get::<_, i64>(9)?).unwrap_or(0),
            cache_write: u64::try_from(r.get::<_, i64>(10)?).unwrap_or(0),
            output: u64::try_from(r.get::<_, i64>(11)?).unwrap_or(0),
            reasoning: u64::try_from(r.get::<_, i64>(12)?).unwrap_or(0),
        },
        cost_usd: r.get(13)?,
        latency_ms: r
            .get::<_, Option<i64>>(14)?
            .map(|v| u64::try_from(v).unwrap_or(0)),
        ok: r.get::<_, i64>(15)? != 0,
        error_class: r.get(16)?,
        attempt: u32::try_from(r.get::<_, i64>(17)?).unwrap_or(1),
        estimated: r.get::<_, i64>(18)? != 0,
    })
}

const USAGE_COLS: &str = "id, session_id, run_id, profile, ts, endpoint_id, model_id, key_id, input_uncached, cache_read, cache_write, output, reasoning, cost_usd, latency_ms, ok, error_class, attempt, estimated";

fn row_to_file_state(r: &rusqlite::Row<'_>) -> rusqlite::Result<FileStateRow> {
    let ranges_json: String = r.get(5)?;
    let ranges: Vec<(u32, u32)> = serde_json::from_str(&ranges_json).unwrap_or_default();
    Ok(FileStateRow {
        run_id: r.get::<_, String>(0)?.into(),
        path: r.get(1)?,
        hash: r.get(2)?,
        mtime_ns: r.get(3)?,
        size: r.get(4)?,
        ranges,
        total_lines: u32::try_from(r.get::<_, i64>(6)?).unwrap_or(0),
        complete: r.get::<_, i64>(7)? != 0,
        origin: r.get(8)?,
        updated_at: r.get(9)?,
    })
}

const FILE_STATE_COLS: &str =
    "run_id, path, hash, mtime_ns, size, ranges_json, total_lines, complete, origin, updated_at";

fn row_to_snapshot(r: &rusqlite::Row<'_>) -> rusqlite::Result<SnapshotRow> {
    Ok(SnapshotRow {
        id: r.get(0)?,
        session_id: r.get::<_, String>(1)?.into(),
        turn_id: r.get::<_, String>(2)?.into(),
        path: r.get(3)?,
        path_display: r.get(4)?,
        existed: r.get::<_, i64>(5)? != 0,
        blob_sha256: r.get(6)?,
        created_at: r.get(7)?,
        after_sha256: r.get(8)?,
        after_set: r.get::<_, i64>(9)? != 0,
    })
}

const SNAPSHOT_COLS: &str = "id, session_id, turn_id, path, path_display, existed, blob_sha256, created_at, after_sha256, after_set";

fn row_to_shell(r: &rusqlite::Row<'_>) -> rusqlite::Result<ShellRow> {
    Ok(ShellRow {
        id: r.get::<_, String>(0)?.into(),
        session_id: r.get::<_, String>(1)?.into(),
        run_id: r.get::<_, Option<String>>(2)?.map(Into::into),
        kind: r.get(3)?,
        command: r.get(4)?,
        cwd: r.get(5)?,
        flavor: r.get(6)?,
        status: r.get(7)?,
        exit_code: r.get(8)?,
        pid: r
            .get::<_, Option<i64>>(9)?
            .map(|v| u32::try_from(v).unwrap_or(0)),
        log_path: r.get(10)?,
        started_at: r.get(11)?,
        ended_at: r.get(12)?,
    })
}

const SHELL_COLS: &str = "id, session_id, run_id, kind, command, cwd, flavor, status, exit_code, pid, log_path, started_at, ended_at";

fn row_to_rule(r: &rusqlite::Row<'_>) -> rusqlite::Result<RuleRow> {
    let scope: String = r.get(1)?;
    let category: String = r.get(3)?;
    let decision: String = r.get(5)?;
    Ok(RuleRow {
        id: r.get(0)?,
        scope: RuleScope::from_name(&scope).unwrap_or(RuleScope::Global),
        scope_id: r.get(2)?,
        category: PermissionCategory::from_name(&category)
            .unwrap_or(PermissionCategory::ShellOther),
        pattern: r.get(4)?,
        decision: RuleDecision::from_name(&decision).unwrap_or(RuleDecision::Deny),
        created_at: r.get(6)?,
    })
}

fn row_to_permission_log(r: &rusqlite::Row<'_>) -> rusqlite::Result<PermissionLogRow> {
    Ok(PermissionLogRow {
        id: r.get(0)?,
        session_id: r.get::<_, String>(1)?.into(),
        run_id: r.get::<_, Option<String>>(2)?.map(Into::into),
        tool: r.get(3)?,
        category: r.get(4)?,
        summary: r.get(5)?,
        decision: r.get(6)?,
        decided_by: r.get(7)?,
        requested_at: r.get(8)?,
        decided_at: r.get(9)?,
    })
}

fn row_to_trusted(r: &rusqlite::Row<'_>) -> rusqlite::Result<TrustedFile> {
    Ok(TrustedFile {
        project_id: r.get::<_, String>(0)?.into(),
        rel_path: r.get(1)?,
        kind: r.get(2)?,
        content_hash: r.get(3)?,
        decision: r.get(4)?,
        decided_at: r.get(5)?,
    })
}

impl Store {
    // ------------------------------------------------------------------
    // Endpoints, keys, models, chains
    // ------------------------------------------------------------------

    /// Inserts or updates an endpoint row.
    pub async fn upsert_endpoint(&self, ep: EndpointRow) -> Result<EndpointRow> {
        self.write(Durability::Immediate, move |conn| {
            conn.execute(
                "INSERT INTO endpoints(id, name, protocol, base_url, headers_json, quirks_json, enabled, created_at)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT(id) DO UPDATE SET
                   name = excluded.name, protocol = excluded.protocol, base_url = excluded.base_url,
                   headers_json = excluded.headers_json, quirks_json = excluded.quirks_json,
                   enabled = excluded.enabled",
                params![
                    ep.id.as_str(),
                    ep.name,
                    ep.protocol,
                    ep.base_url,
                    ep.headers_json,
                    ep.quirks_json,
                    i64::from(ep.enabled),
                    ep.created_at
                ],
            )
            .map_err(storage)?;
            Ok(ep)
        })
        .await
    }

    /// Fetches an endpoint by id.
    pub async fn get_endpoint(&self, id: &EndpointId) -> Result<Option<EndpointRow>> {
        let id = id.clone();
        self.read(move |conn| {
            conn.query_row(
                &format!("SELECT {ENDPOINT_COLS} FROM endpoints WHERE id = ?1"),
                params![id.as_str()],
                row_to_endpoint,
            )
            .optional()
            .map_err(storage)
        })
        .await
    }

    /// Fetches an endpoint by unique name.
    pub async fn get_endpoint_by_name(&self, name: &str) -> Result<Option<EndpointRow>> {
        let name = name.to_owned();
        self.read(move |conn| {
            conn.query_row(
                &format!("SELECT {ENDPOINT_COLS} FROM endpoints WHERE name = ?1"),
                params![name],
                row_to_endpoint,
            )
            .optional()
            .map_err(storage)
        })
        .await
    }

    /// Lists all endpoints.
    pub async fn list_endpoints(&self) -> Result<Vec<EndpointRow>> {
        self.read(|conn| {
            let mut stmt = conn
                .prepare(&format!(
                    "SELECT {ENDPOINT_COLS} FROM endpoints ORDER BY created_at"
                ))
                .map_err(storage)?;
            let rows = stmt.query_map([], row_to_endpoint).map_err(storage)?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(storage)?);
            }
            Ok(out)
        })
        .await
    }

    /// Inserts an endpoint key.
    pub async fn insert_endpoint_key(
        &self,
        endpoint_id: &EndpointId,
        label: &str,
        secret_id: &str,
    ) -> Result<EndpointKey> {
        let endpoint_id = endpoint_id.clone();
        let label = label.to_owned();
        let secret_id = secret_id.to_owned();
        self.write(Durability::Immediate, move |conn| {
            let id = KeyId::new(dg_types::new_ulid());
            conn.execute(
                "INSERT INTO endpoint_keys(id, endpoint_id, label, secret_id, enabled, status, cooldown_until, last_error)
                 VALUES(?1, ?2, ?3, ?4, 1, 'ok', NULL, NULL)",
                params![id.as_str(), endpoint_id.as_str(), label, secret_id],
            )
            .map_err(storage)?;
            Ok(EndpointKey {
                id,
                endpoint_id,
                label,
                secret_id,
                enabled: true,
                status: "ok".to_owned(),
                cooldown_until: None,
                last_error: None,
            })
        })
        .await
    }

    /// Lists keys of an endpoint in insertion order.
    pub async fn list_endpoint_keys(&self, endpoint_id: &EndpointId) -> Result<Vec<EndpointKey>> {
        let endpoint_id = endpoint_id.clone();
        self.read(move |conn| {
            let mut stmt = conn
                .prepare(&format!(
                    "SELECT {KEY_COLS} FROM endpoint_keys WHERE endpoint_id = ?1 ORDER BY rowid"
                ))
                .map_err(storage)?;
            let rows = stmt
                .query_map(params![endpoint_id.as_str()], row_to_key)
                .map_err(storage)?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(storage)?);
            }
            Ok(out)
        })
        .await
    }

    /// Updates key health (`ok` / `cooldown` / `invalid`).
    pub async fn update_key_status(
        &self,
        key_id: &KeyId,
        status: &str,
        cooldown_until: Option<i64>,
        last_error: Option<String>,
    ) -> Result<()> {
        let key_id = key_id.clone();
        let status = status.to_owned();
        self.write(Durability::Immediate, move |conn| {
            conn.execute(
                "UPDATE endpoint_keys SET status = ?1, cooldown_until = ?2, last_error = ?3 WHERE id = ?4",
                params![status, cooldown_until, last_error, key_id.as_str()],
            )
            .map_err(storage)?;
            Ok(())
        })
        .await
    }

    /// Inserts or updates a model row.
    pub async fn upsert_model(&self, m: ModelRow) -> Result<ModelRow> {
        self.write(Durability::Immediate, move |conn| {
            conn.execute(
                "INSERT INTO models(id, endpoint_id, remote_id, display_name, context_window, max_output,
                    supports_tools, supports_vision, supports_reasoning, effort_levels_json, effort_map_json,
                    price_in, price_out, price_cache_read, price_cache_write, hidden, overrides_json, fetched_at)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)
                 ON CONFLICT(id) DO UPDATE SET
                    endpoint_id = excluded.endpoint_id, remote_id = excluded.remote_id,
                    display_name = excluded.display_name, context_window = excluded.context_window,
                    max_output = excluded.max_output, supports_tools = excluded.supports_tools,
                    supports_vision = excluded.supports_vision, supports_reasoning = excluded.supports_reasoning,
                    effort_levels_json = excluded.effort_levels_json, effort_map_json = excluded.effort_map_json,
                    price_in = excluded.price_in, price_out = excluded.price_out,
                    price_cache_read = excluded.price_cache_read, price_cache_write = excluded.price_cache_write,
                    hidden = excluded.hidden, overrides_json = excluded.overrides_json,
                    fetched_at = excluded.fetched_at",
                params![
                    m.id.as_str(),
                    m.endpoint_id.as_str(),
                    m.remote_id,
                    m.display_name,
                    m.context_window.map(i64::from),
                    m.max_output.map(i64::from),
                    i64::from(m.supports_tools),
                    i64::from(m.supports_vision),
                    i64::from(m.supports_reasoning),
                    m.effort_levels_json,
                    m.effort_map_json,
                    m.price_in,
                    m.price_out,
                    m.price_cache_read,
                    m.price_cache_write,
                    i64::from(m.hidden),
                    m.overrides_json,
                    m.fetched_at
                ],
            )
            .map_err(storage)?;
            Ok(m)
        })
        .await
    }

    /// Fetches a model by id.
    pub async fn get_model(&self, id: &ModelId) -> Result<Option<ModelRow>> {
        let id = id.clone();
        self.read(move |conn| {
            conn.query_row(
                &format!("SELECT {MODEL_COLS} FROM models WHERE id = ?1"),
                params![id.as_str()],
                row_to_model,
            )
            .optional()
            .map_err(storage)
        })
        .await
    }

    /// Lists models of an endpoint.
    pub async fn list_models(&self, endpoint_id: &EndpointId) -> Result<Vec<ModelRow>> {
        let endpoint_id = endpoint_id.clone();
        self.read(move |conn| {
            let mut stmt = conn
                .prepare(&format!(
                    "SELECT {MODEL_COLS} FROM models WHERE endpoint_id = ?1 ORDER BY remote_id"
                ))
                .map_err(storage)?;
            let rows = stmt
                .query_map(params![endpoint_id.as_str()], row_to_model)
                .map_err(storage)?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(storage)?);
            }
            Ok(out)
        })
        .await
    }

    /// Lists all models.
    pub async fn list_all_models(&self) -> Result<Vec<ModelRow>> {
        self.read(|conn| {
            let mut stmt = conn
                .prepare(&format!(
                    "SELECT {MODEL_COLS} FROM models ORDER BY endpoint_id, remote_id"
                ))
                .map_err(storage)?;
            let rows = stmt.query_map([], row_to_model).map_err(storage)?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(storage)?);
            }
            Ok(out)
        })
        .await
    }

    /// Returns the ordered fallback chain for a profile.
    pub async fn get_chain(&self, profile: &str) -> Result<Vec<ChainStep>> {
        let profile = profile.to_owned();
        self.read(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT profile, position, model_id, effort, key_ids_json, max_failures, timeout_s, params_json
                     FROM chains WHERE profile = ?1 ORDER BY position",
                )
                .map_err(storage)?;
            let rows = stmt
                .query_map(params![profile], row_to_chain)
                .map_err(storage)?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(storage)?);
            }
            Ok(out)
        })
        .await
    }

    /// Replaces the entire chain for a profile (positions renumbered from 0).
    pub async fn set_chain(&self, profile: &str, steps: Vec<ChainStep>) -> Result<()> {
        let profile = profile.to_owned();
        self.write(Durability::Immediate, move |conn| {
            conn.execute("DELETE FROM chains WHERE profile = ?1", params![profile])
                .map_err(storage)?;
            for (idx, step) in steps.into_iter().enumerate() {
                conn.execute(
                    "INSERT INTO chains(profile, position, model_id, effort, key_ids_json, max_failures, timeout_s, params_json)
                     VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    params![
                        profile,
                        i64::try_from(idx).unwrap_or(0),
                        step.model_id.as_str(),
                        step.effort,
                        step.key_ids_json,
                        i64::from(step.max_failures),
                        step.timeout_s.map(i64::from),
                        step.params_json
                    ],
                )
                .map_err(storage)?;
            }
            Ok(())
        })
        .await
    }

    // ------------------------------------------------------------------
    // Usage
    // ------------------------------------------------------------------

    /// Inserts a usage row (Batched) and returns its id.
    pub async fn insert_usage(&self, row: NewUsageRow) -> Result<i64> {
        self.write(Durability::Batched, move |conn| {
            conn.execute(
                "INSERT INTO usage(session_id, run_id, profile, ts, endpoint_id, model_id, key_id,
                    input_uncached, cache_read, cache_write, output, reasoning, cost_usd, latency_ms,
                    ok, error_class, attempt, estimated)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)",
                params![
                    row.session_id,
                    row.run_id,
                    row.profile,
                    row.ts,
                    row.endpoint_id,
                    row.model_id,
                    row.key_id,
                    i64::try_from(row.usage.input_uncached).unwrap_or(i64::MAX),
                    i64::try_from(row.usage.cache_read).unwrap_or(i64::MAX),
                    i64::try_from(row.usage.cache_write).unwrap_or(i64::MAX),
                    i64::try_from(row.usage.output).unwrap_or(i64::MAX),
                    i64::try_from(row.usage.reasoning).unwrap_or(i64::MAX),
                    row.cost_usd,
                    row.latency_ms.map(|v| i64::try_from(v).unwrap_or(i64::MAX)),
                    i64::from(row.ok),
                    row.error_class,
                    i64::from(row.attempt),
                    i64::from(row.estimated)
                ],
            )
            .map_err(storage)?;
            Ok(conn.last_insert_rowid())
        })
        .await
    }

    /// Queries usage rows.
    pub async fn list_usage(&self, query: UsageQuery) -> Result<Vec<UsageRow>> {
        self.read(move |conn| {
            let mut sql = format!("SELECT {USAGE_COLS} FROM usage WHERE 1=1");
            let mut args: Vec<rusqlite::types::Value> = Vec::new();
            if let Some(session) = query.session_id {
                sql.push_str(" AND session_id = ?");
                args.push(rusqlite::types::Value::Text(session));
            }
            if let Some(from) = query.from_ts {
                sql.push_str(" AND ts >= ?");
                args.push(rusqlite::types::Value::Integer(from));
            }
            if let Some(to) = query.to_ts {
                sql.push_str(" AND ts <= ?");
                args.push(rusqlite::types::Value::Integer(to));
            }
            sql.push_str(" ORDER BY ts, id");
            let mut stmt = conn.prepare(&sql).map_err(storage)?;
            let rows = stmt
                .query_map(rusqlite::params_from_iter(args.iter()), row_to_usage)
                .map_err(storage)?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(storage)?);
            }
            Ok(out)
        })
        .await
    }

    /// Builds the full usage report for a query.
    pub async fn usage_report(&self, query: UsageQuery) -> Result<UsageReport> {
        let rows = self.list_usage(query).await?;
        let models = self.list_all_models().await?;
        let prices: std::collections::HashMap<String, Prices> = models
            .into_iter()
            .map(|m| (m.id.to_string(), model_prices(&m)))
            .collect();
        let records: Vec<UsageRecord> = rows.iter().map(UsageRow::to_record).collect();
        Ok(build_usage_report(&records, &|id| prices.get(id).copied()))
    }

    /// Session-level usage totals (for the `UsageRecorded` event).
    pub async fn usage_totals(&self, session_id: &str) -> Result<UsageTotals> {
        let rows = self
            .list_usage(UsageQuery {
                session_id: Some(session_id.to_owned()),
                ..Default::default()
            })
            .await?;
        let mut totals = UsageTotals::default();
        for row in &rows {
            totals.add(&row.to_record(), false);
        }
        Ok(totals)
    }

    // ------------------------------------------------------------------
    // File states
    // ------------------------------------------------------------------

    /// Fetches the guard state for `(run_id, path)`.
    pub async fn get_file_state(&self, run_id: &RunId, path: &str) -> Result<Option<FileStateRow>> {
        let run_id = run_id.clone();
        let path = path.to_owned();
        self.read(move |conn| {
            conn.query_row(
                &format!(
                    "SELECT {FILE_STATE_COLS} FROM file_states WHERE run_id = ?1 AND path = ?2"
                ),
                params![run_id.as_str(), path],
                row_to_file_state,
            )
            .optional()
            .map_err(storage)
        })
        .await
    }

    /// Most recent guard state of `path` across all runs of a session (used by revert conflict checks).
    pub async fn latest_file_state_in_session(
        &self,
        session_id: &SessionId,
        path: &str,
    ) -> Result<Option<FileStateRow>> {
        let (s, p) = (session_id.clone(), path.to_owned());
        self.read(move |conn| {
            conn.query_row(
                &format!(
                    "SELECT {FILE_STATE_COLS} FROM file_states fs \
                     JOIN agent_runs r ON r.id = fs.run_id \
                     WHERE r.session_id = ?1 AND fs.path = ?2 \
                     ORDER BY fs.updated_at DESC LIMIT 1"
                ),
                params![s.as_str(), p],
                row_to_file_state,
            )
            .optional()
            .map_err(storage)
        })
        .await
    }

    /// Inserts or updates a guard state (Immediate for read-your-writes).
    pub async fn upsert_file_state(&self, state: FileStateRow) -> Result<()> {
        self.write(Durability::Immediate, move |conn| {
            let ranges_json = serde_json::to_string(&state.ranges)
                .map_err(|e| DgError::Storage(e.to_string()))?;
            conn.execute(
                "INSERT INTO file_states(run_id, path, hash, mtime_ns, size, ranges_json, total_lines, complete, origin, updated_at)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                 ON CONFLICT(run_id, path) DO UPDATE SET
                    hash = excluded.hash, mtime_ns = excluded.mtime_ns, size = excluded.size,
                    ranges_json = excluded.ranges_json, total_lines = excluded.total_lines,
                    complete = excluded.complete, origin = excluded.origin, updated_at = excluded.updated_at",
                params![
                    state.run_id.as_str(),
                    state.path,
                    state.hash,
                    state.mtime_ns,
                    state.size,
                    ranges_json,
                    i64::from(state.total_lines),
                    i64::from(state.complete),
                    state.origin,
                    state.updated_at
                ],
            )
            .map_err(storage)?;
            Ok(())
        })
        .await
    }

    /// Lists the most recent guard states of a run (for external-change detection).
    pub async fn list_file_states(&self, run_id: &RunId, limit: u32) -> Result<Vec<FileStateRow>> {
        let run_id = run_id.clone();
        self.read(move |conn| {
            let mut stmt = conn
                .prepare(&format!(
                    "SELECT {FILE_STATE_COLS} FROM file_states WHERE run_id = ?1 ORDER BY updated_at DESC LIMIT ?2"
                ))
                .map_err(storage)?;
            let rows = stmt
                .query_map(params![run_id.as_str(), i64::from(limit)], row_to_file_state)
                .map_err(storage)?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(storage)?);
            }
            Ok(out)
        })
        .await
    }

    /// Marks guard states incomplete (used after compaction, §6.5).
    pub async fn mark_file_states_incomplete(
        &self,
        run_id: &RunId,
        paths: &[String],
    ) -> Result<()> {
        let run_id = run_id.clone();
        let paths = paths.to_vec();
        self.write(Durability::Immediate, move |conn| {
            let now = dg_types::now_ms();
            for path in &paths {
                conn.execute(
                    "UPDATE file_states SET complete = 0, updated_at = ?1 WHERE run_id = ?2 AND path = ?3",
                    params![now, run_id.as_str(), path],
                )
                .map_err(storage)?;
            }
            Ok(())
        })
        .await
    }

    /// Deletes a guard state row (used when a file is removed or reverted to absent).
    pub async fn delete_file_state(&self, run_id: &RunId, path: &str) -> Result<()> {
        let run_id = run_id.clone();
        let path = path.to_owned();
        self.write(Durability::Immediate, move |conn| {
            conn.execute(
                "DELETE FROM file_states WHERE run_id = ?1 AND path = ?2",
                params![run_id.as_str(), path],
            )
            .map_err(storage)?;
            Ok(())
        })
        .await
    }

    // ------------------------------------------------------------------
    // Snapshots
    // ------------------------------------------------------------------

    /// Inserts a snapshot row with `Durable` semantics (`INSERT OR IGNORE` on `(turn_id, path)`).
    /// Returns true when a new row was inserted.
    pub async fn insert_snapshot(&self, snap: SnapshotRow) -> Result<bool> {
        self.write(Durability::Durable, move |conn| {
            let changed = conn
                .execute(
                    "INSERT OR IGNORE INTO snapshots(id, session_id, turn_id, path, path_display, existed, blob_sha256, created_at)
                     VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    params![
                        snap.id,
                        snap.session_id.as_str(),
                        snap.turn_id.as_str(),
                        snap.path,
                        snap.path_display,
                        i64::from(snap.existed),
                        snap.blob_sha256,
                        snap.created_at
                    ],
                )
                .map_err(storage)?;
            Ok(changed > 0)
        })
        .await
    }

    /// Records the hash the write of this turn produced for `(turn_id, path)` (§8.3,
    /// §4.4 migration 2). `after_sha256 = None` means "the turn removed the file".
    pub async fn set_snapshot_after(
        &self,
        turn_id: &TurnId,
        path: &str,
        after_sha256: Option<String>,
    ) -> Result<()> {
        let turn_id = turn_id.clone();
        let path = path.to_owned();
        self.write(Durability::Immediate, move |conn| {
            conn.execute(
                "UPDATE snapshots SET after_sha256 = ?3, after_set = 1 WHERE turn_id = ?1 AND path = ?2",
                params![turn_id.as_str(), path, after_sha256],
            )
            .map_err(storage)?;
            Ok(())
        })
        .await
    }

    /// Fetches the snapshot for `(turn_id, path)`.
    pub async fn get_snapshot(&self, turn_id: &TurnId, path: &str) -> Result<Option<SnapshotRow>> {
        let turn_id = turn_id.clone();
        let path = path.to_owned();
        self.read(move |conn| {
            conn.query_row(
                &format!("SELECT {SNAPSHOT_COLS} FROM snapshots WHERE turn_id = ?1 AND path = ?2"),
                params![turn_id.as_str(), path],
                row_to_snapshot,
            )
            .optional()
            .map_err(storage)
        })
        .await
    }

    /// Lists snapshots of a turn.
    pub async fn list_turn_snapshots(&self, turn_id: &TurnId) -> Result<Vec<SnapshotRow>> {
        let turn_id = turn_id.clone();
        self.read(move |conn| {
            let mut stmt = conn
                .prepare(&format!(
                    "SELECT {SNAPSHOT_COLS} FROM snapshots WHERE turn_id = ?1 ORDER BY created_at, id"
                ))
                .map_err(storage)?;
            let rows = stmt
                .query_map(params![turn_id.as_str()], row_to_snapshot)
                .map_err(storage)?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(storage)?);
            }
            Ok(out)
        })
        .await
    }

    /// Lists all snapshots of a session.
    pub async fn list_session_snapshots(&self, session_id: &SessionId) -> Result<Vec<SnapshotRow>> {
        let session_id = session_id.clone();
        self.read(move |conn| {
            let mut stmt = conn
                .prepare(&format!(
                    "SELECT {SNAPSHOT_COLS} FROM snapshots WHERE session_id = ?1 ORDER BY created_at, id"
                ))
                .map_err(storage)?;
            let rows = stmt
                .query_map(params![session_id.as_str()], row_to_snapshot)
                .map_err(storage)?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(storage)?);
            }
            Ok(out)
        })
        .await
    }

    // ------------------------------------------------------------------
    // Shells
    // ------------------------------------------------------------------

    /// Inserts a shell row (Immediate).
    pub async fn insert_shell(&self, shell: ShellRow) -> Result<()> {
        self.write(Durability::Immediate, move |conn| {
            conn.execute(
                "INSERT INTO shells(id, session_id, run_id, kind, command, cwd, flavor, status, exit_code, pid, log_path, started_at, ended_at)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                params![
                    shell.id.as_str(),
                    shell.session_id.as_str(),
                    shell.run_id.as_ref().map(|r| r.as_str()),
                    shell.kind,
                    shell.command,
                    shell.cwd,
                    shell.flavor,
                    shell.status,
                    shell.exit_code,
                    shell.pid.map(i64::from),
                    shell.log_path,
                    shell.started_at,
                    shell.ended_at
                ],
            )
            .map_err(storage)?;
            Ok(())
        })
        .await
    }

    /// Updates shell status/exit code (Batched).
    pub async fn update_shell_status(
        &self,
        id: &ShellId,
        status: &str,
        exit_code: Option<i32>,
        ended_at: Option<i64>,
    ) -> Result<()> {
        let id = id.clone();
        let status = status.to_owned();
        self.write(Durability::Batched, move |conn| {
            conn.execute(
                "UPDATE shells SET status = ?1, exit_code = ?2, ended_at = ?3 WHERE id = ?4",
                params![status, exit_code, ended_at, id.as_str()],
            )
            .map_err(storage)?;
            Ok(())
        })
        .await
    }

    /// Updates a shell's kind and status (Batched); used when a foreground run is
    /// promoted to a background shell (§9.2).
    pub async fn update_shell_kind(&self, id: &ShellId, kind: &str, status: &str) -> Result<()> {
        let id = id.clone();
        let kind = kind.to_owned();
        let status = status.to_owned();
        self.write(Durability::Batched, move |conn| {
            conn.execute(
                "UPDATE shells SET kind = ?1, status = ?2 WHERE id = ?3",
                params![kind, status, id.as_str()],
            )
            .map_err(storage)?;
            Ok(())
        })
        .await
    }

    /// Fetches a shell row.
    pub async fn get_shell(&self, id: &ShellId) -> Result<Option<ShellRow>> {
        let id = id.clone();
        self.read(move |conn| {
            conn.query_row(
                &format!("SELECT {SHELL_COLS} FROM shells WHERE id = ?1"),
                params![id.as_str()],
                row_to_shell,
            )
            .optional()
            .map_err(storage)
        })
        .await
    }

    /// Lists shells of a session.
    pub async fn list_shells(&self, session_id: &SessionId) -> Result<Vec<ShellRow>> {
        let session_id = session_id.clone();
        self.read(move |conn| {
            let mut stmt = conn
                .prepare(&format!(
                    "SELECT {SHELL_COLS} FROM shells WHERE session_id = ?1 ORDER BY started_at"
                ))
                .map_err(storage)?;
            let rows = stmt
                .query_map(params![session_id.as_str()], row_to_shell)
                .map_err(storage)?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(storage)?);
            }
            Ok(out)
        })
        .await
    }

    // ------------------------------------------------------------------
    // Permission rules and log
    // ------------------------------------------------------------------

    /// Inserts a permission rule.
    pub async fn insert_permission_rule(&self, rule: RuleRow) -> Result<()> {
        self.write(Durability::Immediate, move |conn| {
            conn.execute(
                "INSERT INTO permission_rules(id, scope, scope_id, category, pattern, decision, created_at)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    rule.id,
                    rule.scope.as_str(),
                    rule.scope_id,
                    rule.category.as_str(),
                    rule.pattern,
                    rule.decision.as_str(),
                    rule.created_at
                ],
            )
            .map_err(storage)?;
            Ok(())
        })
        .await
    }

    /// Lists rules applicable to a session (global + project + session).
    pub async fn list_permission_rules(
        &self,
        session_id: &str,
        project_id: &str,
    ) -> Result<Vec<PermissionRule>> {
        let session_id = session_id.to_owned();
        let project_id = project_id.to_owned();
        self.read(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT id, scope, scope_id, category, pattern, decision, created_at
                     FROM permission_rules
                     WHERE scope = 'global'
                        OR (scope = 'project' AND scope_id = ?1)
                        OR (scope = 'session' AND scope_id = ?2)
                     ORDER BY created_at",
                )
                .map_err(storage)?;
            let rows = stmt
                .query_map(params![project_id, session_id], row_to_rule)
                .map_err(storage)?;
            let mut out = Vec::new();
            for r in rows {
                let row = r.map_err(storage)?;
                out.push(rule_from_row(row));
            }
            Ok(out)
        })
        .await
    }

    /// Deletes a permission rule.
    pub async fn delete_permission_rule(&self, id: &str) -> Result<()> {
        let id = id.to_owned();
        self.write(Durability::Immediate, move |conn| {
            conn.execute("DELETE FROM permission_rules WHERE id = ?1", params![id])
                .map_err(storage)?;
            Ok(())
        })
        .await
    }

    /// Inserts a permission log row (Immediate per §4.7).
    pub async fn insert_permission_log(&self, row: PermissionLogRow) -> Result<()> {
        self.write(Durability::Immediate, move |conn| {
            conn.execute(
                "INSERT INTO permission_log(id, session_id, run_id, tool, category, summary, decision, decided_by, requested_at, decided_at)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    row.id,
                    row.session_id.as_str(),
                    row.run_id.as_ref().map(|r| r.as_str()),
                    row.tool,
                    row.category,
                    row.summary,
                    row.decision,
                    row.decided_by,
                    row.requested_at,
                    row.decided_at
                ],
            )
            .map_err(storage)?;
            Ok(())
        })
        .await
    }

    /// Lists permission log rows of a session.
    pub async fn list_permission_log(
        &self,
        session_id: &SessionId,
    ) -> Result<Vec<PermissionLogRow>> {
        let session_id = session_id.clone();
        self.read(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT id, session_id, run_id, tool, category, summary, decision, decided_by, requested_at, decided_at
                     FROM permission_log WHERE session_id = ?1 ORDER BY requested_at, id",
                )
                .map_err(storage)?;
            let rows = stmt
                .query_map(params![session_id.as_str()], row_to_permission_log)
                .map_err(storage)?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(storage)?);
            }
            Ok(out)
        })
        .await
    }

    // ------------------------------------------------------------------
    // Trusted files (§27.7)
    // ------------------------------------------------------------------

    /// Inserts or updates a trusted file row.
    pub async fn upsert_trusted_file(&self, file: TrustedFile) -> Result<()> {
        self.write(Durability::Immediate, move |conn| {
            conn.execute(
                "INSERT INTO trusted_files(project_id, rel_path, kind, content_hash, decision, decided_at)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(project_id, rel_path) DO UPDATE SET
                    kind = excluded.kind, content_hash = excluded.content_hash,
                    decision = excluded.decision, decided_at = excluded.decided_at",
                params![
                    file.project_id.as_str(),
                    file.rel_path,
                    file.kind,
                    file.content_hash,
                    file.decision,
                    file.decided_at
                ],
            )
            .map_err(storage)?;
            Ok(())
        })
        .await
    }

    /// Fetches a trusted file row.
    pub async fn get_trusted_file(
        &self,
        project_id: &ProjectId,
        rel_path: &str,
    ) -> Result<Option<TrustedFile>> {
        let project_id = project_id.clone();
        let rel_path = rel_path.to_owned();
        self.read(move |conn| {
            conn.query_row(
                "SELECT project_id, rel_path, kind, content_hash, decision, decided_at
                 FROM trusted_files WHERE project_id = ?1 AND rel_path = ?2",
                params![project_id.as_str(), rel_path],
                row_to_trusted,
            )
            .optional()
            .map_err(storage)
        })
        .await
    }

    /// Lists trusted file rows of a project.
    pub async fn list_trusted_files(&self, project_id: &ProjectId) -> Result<Vec<TrustedFile>> {
        let project_id = project_id.clone();
        self.read(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT project_id, rel_path, kind, content_hash, decision, decided_at
                     FROM trusted_files WHERE project_id = ?1 ORDER BY rel_path",
                )
                .map_err(storage)?;
            let rows = stmt
                .query_map(params![project_id.as_str()], row_to_trusted)
                .map_err(storage)?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(storage)?);
            }
            Ok(out)
        })
        .await
    }

    /// Deletes a trusted file row.
    pub async fn delete_trusted_file(&self, project_id: &ProjectId, rel_path: &str) -> Result<()> {
        let project_id = project_id.clone();
        let rel_path = rel_path.to_owned();
        self.write(Durability::Immediate, move |conn| {
            conn.execute(
                "DELETE FROM trusted_files WHERE project_id = ?1 AND rel_path = ?2",
                params![project_id.as_str(), rel_path],
            )
            .map_err(storage)?;
            Ok(())
        })
        .await
    }

    // ------------------------------------------------------------------
    // kv_state
    // ------------------------------------------------------------------

    /// Reads a kv_state value.
    pub async fn kv_get(&self, ns: &str, key: &str) -> Result<Option<String>> {
        let ns = ns.to_owned();
        let key = key.to_owned();
        self.read(move |conn| {
            conn.query_row(
                "SELECT value_json FROM kv_state WHERE ns = ?1 AND key = ?2",
                params![ns, key],
                |r| r.get(0),
            )
            .optional()
            .map_err(storage)
        })
        .await
    }

    /// Writes a kv_state value.
    pub async fn kv_set(&self, ns: &str, key: &str, value_json: &str) -> Result<()> {
        let ns = ns.to_owned();
        let key = key.to_owned();
        let value_json = value_json.to_owned();
        self.write(Durability::Immediate, move |conn| {
            conn.execute(
                "INSERT INTO kv_state(ns, key, value_json) VALUES(?1, ?2, ?3)
                 ON CONFLICT(ns, key) DO UPDATE SET value_json = excluded.value_json",
                params![ns, key, value_json],
            )
            .map_err(storage)?;
            Ok(())
        })
        .await
    }
}

/// Helper used by tests and core to build a `PermissionRule` from a `RuleRow`.
#[must_use]
pub fn rule_from_row(row: RuleRow) -> PermissionRule {
    PermissionRule {
        id: row.id,
        scope: row.scope,
        scope_id: row.scope_id,
        category: row.category,
        pattern: row.pattern,
        decision: row.decision,
        created_at: row.created_at,
    }
}

/// Helper to read a model's price tuple.
#[must_use]
pub fn model_prices(m: &ModelRow) -> Prices {
    Prices {
        input: m.price_in,
        output: m.price_out,
        cache_read: m.price_cache_read,
        cache_write: m.price_cache_write,
    }
}
