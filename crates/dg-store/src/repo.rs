//! Repository methods: projects, sessions, runs, turns, messages, compactions, events.

use dg_types::{
    DgError, Event, EventKind, Mode, ProjectId, Result, RunId, SessionId, SessionState, TurnId,
};
use rusqlite::{OptionalExtension, params};

use crate::rows::*;
use crate::{Durability, Store};

fn storage(e: rusqlite::Error) -> DgError {
    DgError::Storage(e.to_string())
}

fn row_to_project(r: &rusqlite::Row<'_>) -> rusqlite::Result<Project> {
    Ok(Project {
        id: r.get::<_, String>(0)?.into(),
        name: r.get(1)?,
        path: r.get(2)?,
        path_key: r.get(3)?,
        created_at: r.get(4)?,
        last_opened_at: r.get(5)?,
        settings_json: r.get(6)?,
    })
}

fn row_to_session(r: &rusqlite::Row<'_>) -> rusqlite::Result<Session> {
    let mode: String = r.get(5)?;
    Ok(Session {
        id: r.get::<_, String>(0)?.into(),
        project_id: r.get::<_, String>(1)?.into(),
        title: r.get(2)?,
        created_at: r.get(3)?,
        updated_at: r.get(4)?,
        mode: Mode::from_name(&mode).unwrap_or_default(),
        model_id: r.get(6)?,
        effort: r.get(7)?,
        archived: r.get::<_, i64>(8)? != 0,
        meta_json: r.get(9)?,
    })
}

const SESSION_COLS: &str =
    "id, project_id, title, created_at, updated_at, mode, model_id, effort, archived, meta_json";

fn row_to_run(r: &rusqlite::Row<'_>) -> rusqlite::Result<AgentRun> {
    let kind: String = r.get(5)?;
    Ok(AgentRun {
        id: r.get::<_, String>(0)?.into(),
        short_id: r.get(1)?,
        session_id: r.get::<_, String>(2)?.into(),
        parent_run_id: r.get::<_, Option<String>>(3)?.map(Into::into),
        profile: r.get(4)?,
        kind: RunKind::from_name(&kind).unwrap_or(RunKind::Main),
        mode: r.get(6)?,
        status: r.get(7)?,
        tainted: r.get::<_, i64>(8)? != 0,
        tainted_source: r.get(9)?,
        task: r.get(10)?,
        started_at: r.get(11)?,
        ended_at: r.get(12)?,
        last_report_line: r.get(13)?,
        report_path: r.get(14)?,
        summary: r.get(15)?,
        steps: u32::try_from(r.get::<_, i64>(16)?).unwrap_or(0),
    })
}

const RUN_COLS: &str = "id, short_id, session_id, parent_run_id, profile, kind, mode, status, tainted, tainted_source, task, started_at, ended_at, last_report_line, report_path, summary, steps";

fn row_to_turn(r: &rusqlite::Row<'_>) -> rusqlite::Result<Turn> {
    Ok(Turn {
        id: r.get::<_, String>(0)?.into(),
        session_id: r.get::<_, String>(1)?.into(),
        run_id: r.get::<_, String>(2)?.into(),
        idx: u32::try_from(r.get::<_, i64>(3)?).unwrap_or(0),
        status: r.get(4)?,
        started_at: r.get(5)?,
        ended_at: r.get(6)?,
        steps: u32::try_from(r.get::<_, i64>(7)?).unwrap_or(0),
        wait_ms: u64::try_from(r.get::<_, i64>(8)?).unwrap_or(0),
    })
}

fn row_to_message(r: &rusqlite::Row<'_>) -> rusqlite::Result<MessageRow> {
    Ok(MessageRow {
        id: r.get(0)?,
        session_id: r.get::<_, String>(1)?.into(),
        run_id: r.get::<_, String>(2)?.into(),
        turn_id: r.get::<_, String>(3)?.into(),
        seq: r.get(4)?,
        role: r.get(5)?,
        blocks_json: r.get(6)?,
        state: r.get(7)?,
        model_id: r.get(8)?,
        created_at: r.get(9)?,
    })
}

const MESSAGE_COLS: &str =
    "id, session_id, run_id, turn_id, seq, role, blocks_json, state, model_id, created_at";

fn row_to_compaction(r: &rusqlite::Row<'_>) -> rusqlite::Result<CompactionRow> {
    Ok(CompactionRow {
        id: r.get(0)?,
        run_id: r.get::<_, String>(1)?.into(),
        ts: r.get(2)?,
        from_msg_seq: r.get(3)?,
        to_msg_seq: r.get(4)?,
        summary_msg_id: r.get(5)?,
        tokens_before: r.get(6)?,
        tokens_after: r.get(7)?,
        model_id: r.get(8)?,
    })
}

/// Parameters for creating an agent run.
#[derive(Debug, Clone)]
pub struct NewRun {
    pub id: RunId,
    pub short_id: Option<String>,
    pub session_id: SessionId,
    pub parent_run_id: Option<RunId>,
    pub profile: String,
    pub kind: RunKind,
    pub mode: Option<String>,
    pub task: Option<String>,
    pub status: String,
}

/// Parameters for appending a message.
#[derive(Debug, Clone)]
pub struct NewMessage {
    pub session_id: SessionId,
    pub run_id: RunId,
    pub turn_id: TurnId,
    pub seq: i64,
    pub role: String,
    pub blocks_json: String,
    pub state: String,
    pub model_id: Option<String>,
}

/// Single-transaction compaction commit (§6.5).
#[derive(Debug, Clone)]
pub struct CompactionCommit {
    pub id: String,
    pub session_id: SessionId,
    pub run_id: RunId,
    pub turn_id: TurnId,
    pub ts: i64,
    pub from_msg_seq: i64,
    pub to_msg_seq: i64,
    pub summary_seq: i64,
    pub summary_blocks_json: String,
    pub tokens_before: i64,
    pub tokens_after: i64,
    pub model_id: Option<String>,
    /// Paths whose reads were in the compacted part and not re-read in the kept tail.
    pub mark_incomplete_paths: Vec<String>,
}

impl Store {
    // ------------------------------------------------------------------
    // Projects
    // ------------------------------------------------------------------

    /// Inserts a project or updates its display name and last_opened_at.
    pub async fn upsert_project(
        &self,
        name: String,
        path: String,
        path_key: String,
    ) -> Result<Project> {
        self.write(Durability::Immediate, move |conn| {
            let now = dg_types::now_ms();
            let existing: Option<Project> = conn
                .query_row(
                    "SELECT id, name, path, path_key, created_at, last_opened_at, settings_json
                     FROM projects WHERE path_key = ?1",
                    params![path_key],
                    row_to_project,
                )
                .optional()
                .map_err(storage)?;
            if let Some(mut p) = existing {
                conn.execute(
                    "UPDATE projects SET name = ?1, path = ?2, last_opened_at = ?3 WHERE id = ?4",
                    params![name, path, now, p.id.as_str()],
                )
                .map_err(storage)?;
                p.name = name;
                p.path = path;
                p.last_opened_at = Some(now);
                return Ok(p);
            }
            let id = ProjectId::new(dg_types::new_ulid());
            conn.execute(
                "INSERT INTO projects(id, name, path, path_key, created_at, last_opened_at, settings_json)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?5, '{}')",
                params![id.as_str(), name, path, path_key, now],
            )
            .map_err(storage)?;
            Ok(Project {
                id,
                name,
                path,
                path_key,
                created_at: now,
                last_opened_at: Some(now),
                settings_json: "{}".to_owned(),
            })
        })
        .await
    }

    /// Fetches a project by id.
    pub async fn get_project(&self, id: &ProjectId) -> Result<Option<Project>> {
        let id = id.clone();
        self.read(move |conn| {
            conn.query_row(
                "SELECT id, name, path, path_key, created_at, last_opened_at, settings_json
                 FROM projects WHERE id = ?1",
                params![id.as_str()],
                row_to_project,
            )
            .optional()
            .map_err(storage)
        })
        .await
    }

    /// Fetches a project by canonical lowercase path key.
    pub async fn get_project_by_path_key(&self, path_key: &str) -> Result<Option<Project>> {
        let key = path_key.to_owned();
        self.read(move |conn| {
            conn.query_row(
                "SELECT id, name, path, path_key, created_at, last_opened_at, settings_json
                 FROM projects WHERE path_key = ?1",
                params![key],
                row_to_project,
            )
            .optional()
            .map_err(storage)
        })
        .await
    }

    /// Lists all projects, most recently opened first.
    pub async fn list_projects(&self) -> Result<Vec<Project>> {
        self.read(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT id, name, path, path_key, created_at, last_opened_at, settings_json
                     FROM projects ORDER BY COALESCE(last_opened_at, created_at) DESC",
                )
                .map_err(storage)?;
            let rows = stmt.query_map([], row_to_project).map_err(storage)?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(storage)?);
            }
            Ok(out)
        })
        .await
    }

    // ------------------------------------------------------------------
    // Sessions
    // ------------------------------------------------------------------

    /// Creates a session plus its single main run (§4.5).
    pub async fn create_session(
        &self,
        project_id: &ProjectId,
        title: Option<String>,
        mode: Mode,
        model_id: Option<String>,
        effort: Option<String>,
    ) -> Result<Session> {
        let project_id = project_id.clone();
        self.write(Durability::Immediate, move |conn| {
            let now = dg_types::now_ms();
            let id = SessionId::new(dg_types::new_ulid());
            conn.execute(
                "INSERT INTO sessions(id, project_id, title, created_at, updated_at, mode, model_id, effort, archived, meta_json)
                 VALUES(?1, ?2, ?3, ?4, ?4, ?5, ?6, ?7, 0, '{}')",
                params![
                    id.as_str(),
                    project_id.as_str(),
                    title,
                    now,
                    mode.as_str(),
                    model_id,
                    effort
                ],
            )
            .map_err(storage)?;
            let run_id = RunId::new(dg_types::new_ulid());
            conn.execute(
                "INSERT INTO agent_runs(id, short_id, session_id, parent_run_id, profile, kind, mode, status, tainted, started_at, steps)
                 VALUES(?1, NULL, ?2, NULL, 'main', 'main', NULL, 'idle', 0, ?3, 0)",
                params![run_id.as_str(), id.as_str(), now],
            )
            .map_err(storage)?;
            Ok(Session {
                id,
                project_id,
                title,
                created_at: now,
                updated_at: now,
                mode,
                model_id,
                effort,
                archived: false,
                meta_json: "{}".to_owned(),
            })
        })
        .await
    }

    /// Fetches a session by id.
    pub async fn get_session(&self, id: &SessionId) -> Result<Option<Session>> {
        let id = id.clone();
        self.read(move |conn| {
            conn.query_row(
                &format!("SELECT {SESSION_COLS} FROM sessions WHERE id = ?1"),
                params![id.as_str()],
                row_to_session,
            )
            .optional()
            .map_err(storage)
        })
        .await
    }

    /// Lists sessions of a project (most recently updated first).
    pub async fn list_sessions(&self, project_id: &ProjectId) -> Result<Vec<Session>> {
        let project_id = project_id.clone();
        self.read(move |conn| {
            let mut stmt = conn
                .prepare(&format!(
                    "SELECT {SESSION_COLS} FROM sessions WHERE project_id = ?1 AND archived = 0 ORDER BY updated_at DESC"
                ))
                .map_err(storage)?;
            let rows = stmt
                .query_map(params![project_id.as_str()], row_to_session)
                .map_err(storage)?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(storage)?);
            }
            Ok(out)
        })
        .await
    }

    /// Updates the session's selected model and effort.
    pub async fn update_session_model(
        &self,
        id: &SessionId,
        model_id: Option<String>,
        effort: Option<String>,
    ) -> Result<()> {
        let id = id.clone();
        self.write(Durability::Immediate, move |conn| {
            conn.execute(
                "UPDATE sessions SET model_id = ?1, effort = ?2, updated_at = ?3 WHERE id = ?4",
                params![model_id, effort, dg_types::now_ms(), id.as_str()],
            )
            .map_err(storage)?;
            Ok(())
        })
        .await
    }

    /// Updates the session mode.
    pub async fn update_session_mode(&self, id: &SessionId, mode: Mode) -> Result<()> {
        let id = id.clone();
        self.write(Durability::Immediate, move |conn| {
            conn.execute(
                "UPDATE sessions SET mode = ?1, updated_at = ?2 WHERE id = ?3",
                params![mode.as_str(), dg_types::now_ms(), id.as_str()],
            )
            .map_err(storage)?;
            Ok(())
        })
        .await
    }

    /// Updates the session title.
    pub async fn update_session_title(&self, id: &SessionId, title: &str) -> Result<()> {
        let id = id.clone();
        let title = title.to_owned();
        self.write(Durability::Immediate, move |conn| {
            conn.execute(
                "UPDATE sessions SET title = ?1, updated_at = ?2 WHERE id = ?3",
                params![title, dg_types::now_ms(), id.as_str()],
            )
            .map_err(storage)?;
            Ok(())
        })
        .await
    }

    /// Touches `updated_at`.
    pub async fn touch_session(&self, id: &SessionId) -> Result<()> {
        let id = id.clone();
        self.write(Durability::Immediate, move |conn| {
            conn.execute(
                "UPDATE sessions SET updated_at = ?1 WHERE id = ?2",
                params![dg_types::now_ms(), id.as_str()],
            )
            .map_err(storage)?;
            Ok(())
        })
        .await
    }

    /// Derives session state from the main run (§4.5).
    pub async fn session_state(&self, id: &SessionId) -> Result<Option<SessionState>> {
        let id = id.clone();
        self.read(move |conn| {
            let status: Option<String> = conn
                .query_row(
                    "SELECT status FROM agent_runs WHERE session_id = ?1 AND kind = 'main' LIMIT 1",
                    params![id.as_str()],
                    |r| r.get(0),
                )
                .optional()
                .map_err(storage)?;
            Ok(status.map(|s| SessionState::from_run_status(&s)))
        })
        .await
    }

    // ------------------------------------------------------------------
    // Runs
    // ------------------------------------------------------------------

    /// Inserts an agent run.
    pub async fn create_run(&self, run: NewRun) -> Result<AgentRun> {
        self.write(Durability::Immediate, move |conn| {
            let now = dg_types::now_ms();
            conn.execute(
                "INSERT INTO agent_runs(id, short_id, session_id, parent_run_id, profile, kind, mode, status, tainted, task, started_at, steps)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, ?9, ?10, 0)",
                params![
                    run.id.as_str(),
                    run.short_id,
                    run.session_id.as_str(),
                    run.parent_run_id.as_ref().map(|r| r.as_str()),
                    run.profile,
                    run.kind.as_str(),
                    run.mode,
                    run.status,
                    run.task,
                    now
                ],
            )
            .map_err(storage)?;
            Ok(AgentRun {
                id: run.id,
                short_id: run.short_id,
                session_id: run.session_id,
                parent_run_id: run.parent_run_id,
                profile: run.profile,
                kind: run.kind,
                mode: run.mode,
                status: run.status,
                tainted: false,
                tainted_source: None,
                task: run.task,
                started_at: Some(now),
                ended_at: None,
                last_report_line: None,
                report_path: None,
                summary: None,
                steps: 0,
            })
        })
        .await
    }

    /// Fetches a run by id.
    pub async fn get_run(&self, id: &RunId) -> Result<Option<AgentRun>> {
        let id = id.clone();
        self.read(move |conn| {
            conn.query_row(
                &format!("SELECT {RUN_COLS} FROM agent_runs WHERE id = ?1"),
                params![id.as_str()],
                row_to_run,
            )
            .optional()
            .map_err(storage)
        })
        .await
    }

    /// Fetches the session's main run.
    pub async fn get_main_run(&self, session_id: &SessionId) -> Result<Option<AgentRun>> {
        let session_id = session_id.clone();
        self.read(move |conn| {
            conn.query_row(
                &format!("SELECT {RUN_COLS} FROM agent_runs WHERE session_id = ?1 AND kind = 'main' LIMIT 1"),
                params![session_id.as_str()],
                row_to_run,
            )
            .optional()
            .map_err(storage)
        })
        .await
    }

    /// Lists runs of a session.
    pub async fn list_runs(&self, session_id: &SessionId) -> Result<Vec<AgentRun>> {
        let session_id = session_id.clone();
        self.read(move |conn| {
            let mut stmt = conn
                .prepare(&format!(
                    "SELECT {RUN_COLS} FROM agent_runs WHERE session_id = ?1 ORDER BY COALESCE(started_at, 0)"
                ))
                .map_err(storage)?;
            let rows = stmt
                .query_map(params![session_id.as_str()], row_to_run)
                .map_err(storage)?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(storage)?);
            }
            Ok(out)
        })
        .await
    }

    /// Updates run status (Immediate, §4.7).
    pub async fn update_run_status(&self, id: &RunId, status: &str) -> Result<()> {
        let id = id.clone();
        let status = status.to_owned();
        self.write(Durability::Immediate, move |conn| {
            conn.execute(
                "UPDATE agent_runs SET status = ?1 WHERE id = ?2",
                params![status, id.as_str()],
            )
            .map_err(storage)?;
            Ok(())
        })
        .await
    }

    /// Updates run status and sets `ended_at` for terminal states.
    pub async fn finish_run(&self, id: &RunId, status: &str) -> Result<()> {
        let id = id.clone();
        let status = status.to_owned();
        self.write(Durability::Immediate, move |conn| {
            conn.execute(
                "UPDATE agent_runs SET status = ?1, ended_at = ?2 WHERE id = ?3",
                params![status, dg_types::now_ms(), id.as_str()],
            )
            .map_err(storage)?;
            Ok(())
        })
        .await
    }

    /// Sets the run's cumulative step count.
    pub async fn update_run_steps(&self, id: &RunId, steps: u32) -> Result<()> {
        let id = id.clone();
        self.write(Durability::Immediate, move |conn| {
            conn.execute(
                "UPDATE agent_runs SET steps = ?1 WHERE id = ?2",
                params![i64::from(steps), id.as_str()],
            )
            .map_err(storage)?;
            Ok(())
        })
        .await
    }

    /// Sets the sticky taint flag; returns true when it transitioned from clean to tainted.
    pub async fn set_run_tainted(&self, id: &RunId, source: &str) -> Result<bool> {
        let id = id.clone();
        let source = source.to_owned();
        self.write(Durability::Immediate, move |conn| {
            let changed = conn
                .execute(
                    "UPDATE agent_runs SET tainted = 1, tainted_source = ?1 WHERE id = ?2 AND tainted = 0",
                    params![source, id.as_str()],
                )
                .map_err(storage)?;
            Ok(changed > 0)
        })
        .await
    }

    /// Records the latest one-line progress report of a sub-agent.
    pub async fn set_run_report_line(&self, id: &RunId, line: &str) -> Result<()> {
        let id = id.clone();
        let line = line.to_owned();
        self.write(Durability::Batched, move |conn| {
            conn.execute(
                "UPDATE agent_runs SET last_report_line = ?1 WHERE id = ?2",
                params![line, id.as_str()],
            )
            .map_err(storage)?;
            Ok(())
        })
        .await
    }

    /// Records the report file path.
    pub async fn set_run_report_path(&self, id: &RunId, path: &str) -> Result<()> {
        let id = id.clone();
        let path = path.to_owned();
        self.write(Durability::Batched, move |conn| {
            conn.execute(
                "UPDATE agent_runs SET report_path = ?1 WHERE id = ?2",
                params![path, id.as_str()],
            )
            .map_err(storage)?;
            Ok(())
        })
        .await
    }

    /// Records the final run summary.
    pub async fn set_run_summary(&self, id: &RunId, summary: &str) -> Result<()> {
        let id = id.clone();
        let summary = summary.to_owned();
        self.write(Durability::Batched, move |conn| {
            conn.execute(
                "UPDATE agent_runs SET summary = ?1 WHERE id = ?2",
                params![summary, id.as_str()],
            )
            .map_err(storage)?;
            Ok(())
        })
        .await
    }

    // ------------------------------------------------------------------
    // Turns
    // ------------------------------------------------------------------

    /// Inserts a turn row.
    pub async fn create_turn(
        &self,
        id: &TurnId,
        session_id: &SessionId,
        run_id: &RunId,
        idx: u32,
    ) -> Result<Turn> {
        let id = id.clone();
        let session_id = session_id.clone();
        let run_id = run_id.clone();
        self.write(Durability::Immediate, move |conn| {
            let now = dg_types::now_ms();
            conn.execute(
                "INSERT INTO turns(id, session_id, run_id, idx, status, started_at, steps, wait_ms)
                 VALUES(?1, ?2, ?3, ?4, 'running', ?5, 0, 0)",
                params![
                    id.as_str(),
                    session_id.as_str(),
                    run_id.as_str(),
                    i64::from(idx),
                    now
                ],
            )
            .map_err(storage)?;
            Ok(Turn {
                id,
                session_id,
                run_id,
                idx,
                status: "running".to_owned(),
                started_at: now,
                ended_at: None,
                steps: 0,
                wait_ms: 0,
            })
        })
        .await
    }

    /// Finishes a turn with its final status, steps, and wait time.
    pub async fn finish_turn(
        &self,
        id: &TurnId,
        status: &str,
        steps: u32,
        wait_ms: u64,
    ) -> Result<()> {
        let id = id.clone();
        let status = status.to_owned();
        self.write(Durability::Immediate, move |conn| {
            conn.execute(
                "UPDATE turns SET status = ?1, ended_at = ?2, steps = ?3, wait_ms = ?4 WHERE id = ?5",
                params![
                    status,
                    dg_types::now_ms(),
                    i64::from(steps),
                    i64::try_from(wait_ms).unwrap_or(i64::MAX),
                    id.as_str()
                ],
            )
            .map_err(storage)?;
            Ok(())
        })
        .await
    }

    /// Increments the turn's step counter.
    pub async fn increment_turn_steps(&self, id: &TurnId) -> Result<u32> {
        let id = id.clone();
        self.write(Durability::Immediate, move |conn| {
            conn.execute(
                "UPDATE turns SET steps = steps + 1 WHERE id = ?1",
                params![id.as_str()],
            )
            .map_err(storage)?;
            let steps: i64 = conn
                .query_row(
                    "SELECT steps FROM turns WHERE id = ?1",
                    params![id.as_str()],
                    |r| r.get(0),
                )
                .map_err(storage)?;
            Ok(u32::try_from(steps).unwrap_or(0))
        })
        .await
    }

    /// Adds waited time (permission/question waits) to the turn.
    pub async fn add_turn_wait_ms(&self, id: &TurnId, ms: u64) -> Result<()> {
        let id = id.clone();
        self.write(Durability::Immediate, move |conn| {
            conn.execute(
                "UPDATE turns SET wait_ms = wait_ms + ?1 WHERE id = ?2",
                params![i64::try_from(ms).unwrap_or(i64::MAX), id.as_str()],
            )
            .map_err(storage)?;
            Ok(())
        })
        .await
    }

    /// Next turn index inside a run.
    pub async fn next_turn_idx(&self, run_id: &RunId) -> Result<u32> {
        let run_id = run_id.clone();
        self.read(move |conn| {
            let max: i64 = conn
                .query_row(
                    "SELECT COALESCE(MAX(idx), -1) FROM turns WHERE run_id = ?1",
                    params![run_id.as_str()],
                    |r| r.get(0),
                )
                .map_err(storage)?;
            Ok(u32::try_from(max + 1).unwrap_or(0))
        })
        .await
    }

    /// Lists turns of a run.
    pub async fn list_turns(&self, run_id: &RunId) -> Result<Vec<Turn>> {
        let run_id = run_id.clone();
        self.read(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT id, session_id, run_id, idx, status, started_at, ended_at, steps, wait_ms
                     FROM turns WHERE run_id = ?1 ORDER BY idx",
                )
                .map_err(storage)?;
            let rows = stmt
                .query_map(params![run_id.as_str()], row_to_turn)
                .map_err(storage)?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(storage)?);
            }
            Ok(out)
        })
        .await
    }

    /// Fetches a single turn.
    pub async fn get_turn(&self, id: &TurnId) -> Result<Option<Turn>> {
        let id = id.clone();
        self.read(move |conn| {
            conn.query_row(
                "SELECT id, session_id, run_id, idx, status, started_at, ended_at, steps, wait_ms
                 FROM turns WHERE id = ?1",
                params![id.as_str()],
                row_to_turn,
            )
            .optional()
            .map_err(storage)
        })
        .await
    }

    // ------------------------------------------------------------------
    // Messages
    // ------------------------------------------------------------------

    /// Appends a message row (Batched) and returns its id.
    pub async fn append_message(&self, msg: NewMessage) -> Result<i64> {
        self.write(Durability::Batched, move |conn| {
            conn.execute(
                "INSERT INTO messages(session_id, run_id, turn_id, seq, role, blocks_json, state, model_id, created_at)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    msg.session_id.as_str(),
                    msg.run_id.as_str(),
                    msg.turn_id.as_str(),
                    msg.seq,
                    msg.role,
                    msg.blocks_json,
                    msg.state,
                    msg.model_id,
                    dg_types::now_ms()
                ],
            )
            .map_err(storage)?;
            Ok(conn.last_insert_rowid())
        })
        .await
    }

    /// Next message `seq` inside a run.
    pub async fn next_message_seq(&self, run_id: &RunId) -> Result<i64> {
        let run_id = run_id.clone();
        self.read(move |conn| {
            let max: i64 = conn
                .query_row(
                    "SELECT COALESCE(MAX(seq), 0) FROM messages WHERE run_id = ?1",
                    params![run_id.as_str()],
                    |r| r.get(0),
                )
                .map_err(storage)?;
            Ok(max + 1)
        })
        .await
    }

    /// Lists all messages of a run ordered by seq.
    pub async fn list_messages(&self, run_id: &RunId) -> Result<Vec<MessageRow>> {
        let run_id = run_id.clone();
        self.read(move |conn| {
            let mut stmt = conn
                .prepare(&format!(
                    "SELECT {MESSAGE_COLS} FROM messages WHERE run_id = ?1 ORDER BY seq"
                ))
                .map_err(storage)?;
            let rows = stmt
                .query_map(params![run_id.as_str()], row_to_message)
                .map_err(storage)?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(storage)?);
            }
            Ok(out)
        })
        .await
    }

    /// Active history per the §6.5 rule: `[latest Summary] + messages with seq > to_msg_seq and state != compacted`.
    pub async fn load_active_history(&self, run_id: &RunId) -> Result<Vec<MessageRow>> {
        let run_id = run_id.clone();
        self.read(move |conn| {
            let latest: Option<CompactionRow> = conn
                .query_row(
                    "SELECT id, run_id, ts, from_msg_seq, to_msg_seq, summary_msg_id, tokens_before, tokens_after, model_id
                     FROM compactions WHERE run_id = ?1 ORDER BY ts DESC, rowid DESC LIMIT 1",
                    params![run_id.as_str()],
                    row_to_compaction,
                )
                .optional()
                .map_err(storage)?;

            let mut out = Vec::new();
            let mut after_seq = 0i64;
            if let Some(comp) = latest {
                after_seq = comp.to_msg_seq.unwrap_or(0);
                if let Some(summary_id) = comp.summary_msg_id {
                    let summary: Option<MessageRow> = conn
                        .query_row(
                            &format!("SELECT {MESSAGE_COLS} FROM messages WHERE id = ?1"),
                            params![summary_id],
                            row_to_message,
                        )
                        .optional()
                        .map_err(storage)?;
                    if let Some(s) = summary {
                        out.push(s);
                    }
                }
            }
            let mut stmt = conn
                .prepare(&format!(
                    "SELECT {MESSAGE_COLS} FROM messages
                     WHERE run_id = ?1 AND seq > ?2 AND state != 'compacted' ORDER BY seq"
                ))
                .map_err(storage)?;
            let rows = stmt
                .query_map(params![run_id.as_str(), after_seq], row_to_message)
                .map_err(storage)?;
            for r in rows {
                let row = r.map_err(storage)?;
                // The summary message itself has the highest seq; never include it twice.
                if out.first().is_some_and(|s| s.id == row.id) {
                    continue;
                }
                out.push(row);
            }
            Ok(out)
        })
        .await
    }

    /// Commits a compaction atomically (Immediate): mark old messages compacted,
    /// insert the Summary message, insert the `compactions` row, update `file_states`.
    pub async fn commit_compaction(&self, commit: CompactionCommit) -> Result<i64> {
        self.write(Durability::Immediate, move |conn| {
            // Previous Summary messages become compacted so exactly one Summary stays active (§6.5 rule 2).
            conn.execute(
                "UPDATE messages SET state = 'compacted'
                 WHERE id IN (SELECT summary_msg_id FROM compactions
                              WHERE run_id = ?1 AND summary_msg_id IS NOT NULL)",
                params![commit.run_id.as_str()],
            )
            .map_err(storage)?;

            conn.execute(
                "UPDATE messages SET state = 'compacted'
                 WHERE run_id = ?1 AND seq <= ?2 AND state != 'compacted'",
                params![commit.run_id.as_str(), commit.to_msg_seq],
            )
            .map_err(storage)?;

            conn.execute(
                "INSERT INTO messages(session_id, run_id, turn_id, seq, role, blocks_json, state, model_id, created_at)
                 VALUES(?1, ?2, ?3, ?4, 'user', ?5, 'complete', ?6, ?7)",
                params![
                    commit.session_id.as_str(),
                    commit.run_id.as_str(),
                    commit.turn_id.as_str(),
                    commit.summary_seq,
                    commit.summary_blocks_json,
                    commit.model_id,
                    commit.ts
                ],
            )
            .map_err(storage)?;
            let summary_id = conn.last_insert_rowid();

            conn.execute(
                "INSERT INTO compactions(id, run_id, ts, from_msg_seq, to_msg_seq, summary_msg_id, tokens_before, tokens_after, model_id)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    commit.id,
                    commit.run_id.as_str(),
                    commit.ts,
                    commit.from_msg_seq,
                    commit.to_msg_seq,
                    summary_id,
                    commit.tokens_before,
                    commit.tokens_after,
                    commit.model_id
                ],
            )
            .map_err(storage)?;

            for path in &commit.mark_incomplete_paths {
                conn.execute(
                    "UPDATE file_states SET complete = 0, updated_at = ?1 WHERE run_id = ?2 AND path = ?3",
                    params![commit.ts, commit.run_id.as_str(), path],
                )
                .map_err(storage)?;
            }
            Ok(summary_id)
        })
        .await
    }

    /// Latest compaction row for a run.
    pub async fn latest_compaction(&self, run_id: &RunId) -> Result<Option<CompactionRow>> {
        let run_id = run_id.clone();
        self.read(move |conn| {
            conn.query_row(
                "SELECT id, run_id, ts, from_msg_seq, to_msg_seq, summary_msg_id, tokens_before, tokens_after, model_id
                 FROM compactions WHERE run_id = ?1 ORDER BY ts DESC, rowid DESC LIMIT 1",
                params![run_id.as_str()],
                row_to_compaction,
            )
            .optional()
            .map_err(storage)
        })
        .await
    }

    /// Lists compactions of a run.
    pub async fn list_compactions(&self, run_id: &RunId) -> Result<Vec<CompactionRow>> {
        let run_id = run_id.clone();
        self.read(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT id, run_id, ts, from_msg_seq, to_msg_seq, summary_msg_id, tokens_before, tokens_after, model_id
                     FROM compactions WHERE run_id = ?1 ORDER BY ts, rowid",
                )
                .map_err(storage)?;
            let rows = stmt
                .query_map(params![run_id.as_str()], row_to_compaction)
                .map_err(storage)?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(storage)?);
            }
            Ok(out)
        })
        .await
    }

    /// Updates a message's state.
    pub async fn update_message_state(&self, id: i64, state: &str) -> Result<()> {
        let state = state.to_owned();
        self.write(Durability::Batched, move |conn| {
            conn.execute(
                "UPDATE messages SET state = ?1 WHERE id = ?2",
                params![state, id],
            )
            .map_err(storage)?;
            Ok(())
        })
        .await
    }

    /// Updates a message's blocks (used to append queued user text to a tool-result message).
    pub async fn update_message_blocks(&self, id: i64, blocks_json: &str) -> Result<()> {
        let blocks_json = blocks_json.to_owned();
        self.write(Durability::Batched, move |conn| {
            conn.execute(
                "UPDATE messages SET blocks_json = ?1 WHERE id = ?2",
                params![blocks_json, id],
            )
            .map_err(storage)?;
            Ok(())
        })
        .await
    }

    // ------------------------------------------------------------------
    // Events
    // ------------------------------------------------------------------

    /// Reads persisted events for a session after `seq` (caller should barrier first).
    pub async fn events_since(
        &self,
        session_id: &SessionId,
        seq: u64,
        limit: u32,
    ) -> Result<Vec<Event>> {
        let session_id = session_id.clone();
        self.read(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT seq, ts, session_id, run_id, turn_id, payload_json
                     FROM events WHERE session_id = ?1 AND seq > ?2 ORDER BY seq LIMIT ?3",
                )
                .map_err(storage)?;
            let rows = stmt
                .query_map(
                    params![
                        session_id.as_str(),
                        i64::try_from(seq).unwrap_or(i64::MAX),
                        i64::from(limit)
                    ],
                    |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, i64>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, Option<String>>(3)?,
                            r.get::<_, Option<String>>(4)?,
                            r.get::<_, String>(5)?,
                        ))
                    },
                )
                .map_err(storage)?;
            let mut out = Vec::new();
            for r in rows {
                let (seq, ts, session_id, run_id, turn_id, payload) = r.map_err(storage)?;
                let kind: EventKind = serde_json::from_str(&payload)
                    .map_err(|e| DgError::Storage(format!("parse event payload: {e}")))?;
                out.push(Event {
                    seq: u64::try_from(seq).unwrap_or(0),
                    ts,
                    session_id: session_id.into(),
                    run_id: run_id.map(Into::into),
                    turn_id: turn_id.map(Into::into),
                    kind,
                });
            }
            Ok(out)
        })
        .await
    }

    /// Fetches one persisted event by session and seq.
    pub async fn get_event(&self, session_id: &SessionId, seq: u64) -> Result<Option<Event>> {
        let session_id = session_id.clone();
        self.read(move |conn| {
            let row = conn
                .query_row(
                    "SELECT seq, ts, session_id, run_id, turn_id, payload_json
                     FROM events WHERE session_id = ?1 AND seq = ?2",
                    params![session_id.as_str(), i64::try_from(seq).unwrap_or(i64::MAX)],
                    |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, i64>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, Option<String>>(3)?,
                            r.get::<_, Option<String>>(4)?,
                            r.get::<_, String>(5)?,
                        ))
                    },
                )
                .optional()
                .map_err(storage)?;
            let Some((seq, ts, session_id, run_id, turn_id, payload)) = row else {
                return Ok(None);
            };
            let kind: EventKind = serde_json::from_str(&payload)
                .map_err(|e| DgError::Storage(format!("parse event payload: {e}")))?;
            Ok(Some(Event {
                seq: u64::try_from(seq).unwrap_or(0),
                ts,
                session_id: session_id.into(),
                run_id: run_id.map(Into::into),
                turn_id: turn_id.map(Into::into),
                kind,
            }))
        })
        .await
    }
}
