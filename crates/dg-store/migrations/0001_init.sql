-- DigitalGhost initial schema (reference DDL §4.4)

CREATE TABLE projects(
  id TEXT PRIMARY KEY, name TEXT NOT NULL,
  path TEXT NOT NULL,
  path_key TEXT NOT NULL UNIQUE,
  created_at INTEGER NOT NULL, last_opened_at INTEGER, settings_json TEXT NOT NULL DEFAULT '{}');

CREATE TABLE sessions(
  id TEXT PRIMARY KEY,
  project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
  title TEXT, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL,
  mode TEXT NOT NULL DEFAULT 'safe' CHECK(mode IN('safe','unrestricted')),
  model_id TEXT, effort TEXT,
  archived INTEGER NOT NULL DEFAULT 0, meta_json TEXT NOT NULL DEFAULT '{}');

CREATE TABLE agent_runs(
  id TEXT PRIMARY KEY,
  short_id TEXT UNIQUE,
  session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  parent_run_id TEXT REFERENCES agent_runs(id) ON DELETE CASCADE,
  profile TEXT NOT NULL, kind TEXT NOT NULL CHECK(kind IN('main','sub')),
  mode TEXT CHECK(mode IN('foreground','background')),
  status TEXT NOT NULL,
  tainted INTEGER NOT NULL DEFAULT 0,
  tainted_source TEXT,
  task TEXT, started_at INTEGER, ended_at INTEGER,
  last_report_line TEXT, report_path TEXT, summary TEXT, steps INTEGER NOT NULL DEFAULT 0);

CREATE TABLE turns(
  id TEXT PRIMARY KEY, session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  run_id TEXT NOT NULL REFERENCES agent_runs(id) ON DELETE CASCADE,
  idx INTEGER NOT NULL,
  status TEXT NOT NULL,
  started_at INTEGER NOT NULL, ended_at INTEGER, steps INTEGER NOT NULL DEFAULT 0,
  wait_ms INTEGER NOT NULL DEFAULT 0,
  UNIQUE(run_id, idx));

CREATE TABLE messages(
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  session_id TEXT NOT NULL, run_id TEXT NOT NULL REFERENCES agent_runs(id) ON DELETE CASCADE,
  turn_id TEXT NOT NULL, seq INTEGER NOT NULL,
  role TEXT NOT NULL CHECK(role IN('user','assistant')),
  blocks_json TEXT NOT NULL,
  state TEXT NOT NULL DEFAULT 'complete',
  model_id TEXT, created_at INTEGER NOT NULL, UNIQUE(run_id, seq));

CREATE TABLE events(
  seq INTEGER PRIMARY KEY, session_id TEXT NOT NULL, run_id TEXT, turn_id TEXT,
  ts INTEGER NOT NULL, kind TEXT NOT NULL, payload_json TEXT NOT NULL,
  FOREIGN KEY(session_id) REFERENCES sessions(id) ON DELETE CASCADE);
CREATE INDEX events_session ON events(session_id, seq);

CREATE TABLE compactions(
  id TEXT PRIMARY KEY,
  run_id TEXT NOT NULL REFERENCES agent_runs(id) ON DELETE CASCADE,
  ts INTEGER NOT NULL,
  from_msg_seq INTEGER, to_msg_seq INTEGER,
  summary_msg_id INTEGER REFERENCES messages(id) ON DELETE SET NULL,
  tokens_before INTEGER, tokens_after INTEGER, model_id TEXT);

CREATE TABLE endpoints(
  id TEXT PRIMARY KEY, name TEXT NOT NULL UNIQUE,
  protocol TEXT NOT NULL CHECK(protocol IN('openai_chat','openai_responses','anthropic','gemini')),
  base_url TEXT NOT NULL, headers_json TEXT NOT NULL DEFAULT '{}',
  quirks_json TEXT NOT NULL DEFAULT '{}', enabled INTEGER NOT NULL DEFAULT 1, created_at INTEGER NOT NULL);

CREATE TABLE secrets(id TEXT PRIMARY KEY, ciphertext BLOB NOT NULL, created_at INTEGER NOT NULL);

CREATE TABLE endpoint_keys(
  id TEXT PRIMARY KEY, endpoint_id TEXT NOT NULL REFERENCES endpoints(id) ON DELETE CASCADE,
  label TEXT NOT NULL, secret_id TEXT NOT NULL REFERENCES secrets(id),
  enabled INTEGER NOT NULL DEFAULT 1, status TEXT NOT NULL DEFAULT 'ok',
  cooldown_until INTEGER, last_error TEXT);

CREATE TABLE models(
  id TEXT PRIMARY KEY, endpoint_id TEXT NOT NULL REFERENCES endpoints(id) ON DELETE CASCADE,
  remote_id TEXT NOT NULL, display_name TEXT, context_window INTEGER, max_output INTEGER,
  supports_tools INTEGER NOT NULL DEFAULT 1, supports_vision INTEGER NOT NULL DEFAULT 0,
  supports_reasoning INTEGER NOT NULL DEFAULT 0,
  effort_levels_json TEXT, effort_map_json TEXT,
  price_in REAL, price_out REAL, price_cache_read REAL, price_cache_write REAL,
  hidden INTEGER NOT NULL DEFAULT 0,
  overrides_json TEXT NOT NULL DEFAULT '{}',
  fetched_at INTEGER, UNIQUE(endpoint_id, remote_id));

CREATE TABLE chains(
  profile TEXT NOT NULL, position INTEGER NOT NULL,
  model_id TEXT NOT NULL REFERENCES models(id) ON DELETE CASCADE, effort TEXT,
  key_ids_json TEXT,
  max_failures INTEGER NOT NULL DEFAULT 3, timeout_s INTEGER, params_json TEXT NOT NULL DEFAULT '{}',
  PRIMARY KEY(profile, position));

CREATE TABLE web_keys(
  id TEXT PRIMARY KEY, service TEXT NOT NULL CHECK(service IN('tavily','firecrawl')),
  label TEXT NOT NULL, base_url TEXT NOT NULL, secret_id TEXT NOT NULL REFERENCES secrets(id),
  priority INTEGER NOT NULL DEFAULT 0, enabled INTEGER NOT NULL DEFAULT 1,
  status TEXT NOT NULL DEFAULT 'ok', cooldown_until INTEGER);

CREATE TABLE usage(
  id INTEGER PRIMARY KEY AUTOINCREMENT, session_id TEXT NOT NULL, run_id TEXT NOT NULL,
  profile TEXT NOT NULL, ts INTEGER NOT NULL, endpoint_id TEXT, model_id TEXT, key_id TEXT,
  input_uncached INTEGER NOT NULL DEFAULT 0, cache_read INTEGER NOT NULL DEFAULT 0,
  cache_write INTEGER NOT NULL DEFAULT 0, output INTEGER NOT NULL DEFAULT 0,
  reasoning INTEGER NOT NULL DEFAULT 0,
  cost_usd REAL,
  latency_ms INTEGER, ok INTEGER NOT NULL, error_class TEXT, attempt INTEGER NOT NULL DEFAULT 1,
  estimated INTEGER NOT NULL DEFAULT 0);
CREATE INDEX usage_session ON usage(session_id, ts);

CREATE TABLE file_states(
  run_id TEXT NOT NULL, path TEXT NOT NULL,
  hash TEXT NOT NULL, mtime_ns INTEGER NOT NULL, size INTEGER NOT NULL,
  ranges_json TEXT NOT NULL,
  total_lines INTEGER NOT NULL, complete INTEGER NOT NULL,
  origin TEXT NOT NULL,
  updated_at INTEGER NOT NULL, PRIMARY KEY(run_id, path),
  FOREIGN KEY(run_id) REFERENCES agent_runs(id) ON DELETE CASCADE);

CREATE TABLE snapshots(
  id TEXT PRIMARY KEY, session_id TEXT NOT NULL, turn_id TEXT NOT NULL,
  path TEXT NOT NULL,
  path_display TEXT NOT NULL,
  existed INTEGER NOT NULL, blob_sha256 TEXT, created_at INTEGER NOT NULL, UNIQUE(turn_id, path),
  FOREIGN KEY(session_id) REFERENCES sessions(id) ON DELETE CASCADE);

CREATE TABLE images(
  id TEXT PRIMARY KEY,
  session_id TEXT, source TEXT NOT NULL,
  origin TEXT, path TEXT, mime TEXT, width INTEGER, height INTEGER, bytes INTEGER, sha256 TEXT,
  description TEXT, desc_model TEXT, created_at INTEGER NOT NULL, expires_at INTEGER,
  saved_to TEXT, file_deleted INTEGER NOT NULL DEFAULT 0,
  FOREIGN KEY(session_id) REFERENCES sessions(id) ON DELETE CASCADE);

CREATE TABLE shells(
  id TEXT PRIMARY KEY,
  session_id TEXT NOT NULL, run_id TEXT,
  kind TEXT NOT NULL CHECK(kind IN('oneshot','background','persistent','remote')),
  command TEXT, cwd TEXT, flavor TEXT, status TEXT NOT NULL, exit_code INTEGER, pid INTEGER,
  log_path TEXT, started_at INTEGER, ended_at INTEGER,
  FOREIGN KEY(session_id) REFERENCES sessions(id) ON DELETE CASCADE);

CREATE TABLE permission_rules(
  id TEXT PRIMARY KEY, scope TEXT NOT NULL CHECK(scope IN('global','project','session')),
  scope_id TEXT, category TEXT NOT NULL, pattern TEXT NOT NULL,
  decision TEXT NOT NULL CHECK(decision IN('allow','deny')), created_at INTEGER NOT NULL);

CREATE TABLE permission_log(
  id TEXT PRIMARY KEY, session_id TEXT NOT NULL, run_id TEXT, tool TEXT NOT NULL, category TEXT NOT NULL,
  summary TEXT NOT NULL, decision TEXT NOT NULL, decided_by TEXT NOT NULL,
  requested_at INTEGER NOT NULL, decided_at INTEGER,
  FOREIGN KEY(session_id) REFERENCES sessions(id) ON DELETE CASCADE);

CREATE TABLE trusted_files(
  project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
  rel_path TEXT NOT NULL,
  kind TEXT NOT NULL CHECK(kind IN('project_toml','agents_md','skill','agent_def')),
  content_hash TEXT NOT NULL,
  decision TEXT NOT NULL CHECK(decision IN('trusted','ignored')),
  decided_at INTEGER NOT NULL, PRIMARY KEY(project_id, rel_path));

CREATE TABLE tg_commands(
  update_id INTEGER NOT NULL, bot TEXT NOT NULL, kind TEXT NOT NULL,
  state TEXT NOT NULL CHECK(state IN('received','started','completed','unknown')),
  received_at INTEGER NOT NULL, finished_at INTEGER, PRIMARY KEY(bot, update_id));

CREATE TABLE skills(
  id TEXT PRIMARY KEY, name TEXT NOT NULL, scope TEXT NOT NULL CHECK(scope IN('global','project')),
  project_id TEXT, dir TEXT NOT NULL, source TEXT, source_ref TEXT, content_hash TEXT,
  has_scripts INTEGER NOT NULL DEFAULT 0, installed_at INTEGER, updated_at INTEGER);
CREATE UNIQUE INDEX skills_global_name ON skills(name) WHERE project_id IS NULL;
CREATE UNIQUE INDEX skills_project_name ON skills(project_id, name) WHERE project_id IS NOT NULL;

CREATE TABLE skill_assignments(
  skill_id TEXT NOT NULL REFERENCES skills(id) ON DELETE CASCADE,
  profile TEXT NOT NULL, enabled INTEGER NOT NULL DEFAULT 1, PRIMARY KEY(skill_id, profile));

CREATE TABLE mcp_servers(
  id TEXT PRIMARY KEY, name TEXT NOT NULL UNIQUE,
  scope TEXT NOT NULL,
  transport TEXT NOT NULL CHECK(transport IN('stdio','http')), config_json TEXT NOT NULL,
  enabled INTEGER NOT NULL DEFAULT 1, default_permission TEXT NOT NULL DEFAULT 'ask');

CREATE TABLE memories(
  id TEXT PRIMARY KEY,
  scope TEXT NOT NULL CHECK(scope IN('global','project')), project_id TEXT,
  text TEXT NOT NULL, source TEXT NOT NULL,
  created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL);

CREATE TABLE review_items(
  id TEXT PRIMARY KEY, kind TEXT NOT NULL CHECK(kind IN('memory','skill')),
  op TEXT NOT NULL,
  scope TEXT NOT NULL, project_id TEXT, target_id TEXT,
  payload_json TEXT NOT NULL,
  reason TEXT, session_id TEXT, run_id TEXT,
  tainted INTEGER NOT NULL DEFAULT 0,
  status TEXT NOT NULL DEFAULT 'pending',
  created_at INTEGER NOT NULL, decided_at INTEGER, decided_by TEXT);

CREATE TABLE kv_state(ns TEXT NOT NULL, key TEXT NOT NULL, value_json TEXT NOT NULL, PRIMARY KEY(ns, key));
