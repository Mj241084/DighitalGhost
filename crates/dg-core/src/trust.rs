//! Workspace Trust over every project input that reaches the model (§27.7).
//!
//! A cloned project may carry `AGENTS.md`, `.agents/skills/**`, `.DigitalGhost/skills/**`
//! and `.DigitalGhost/agents/**`; without Trust none of them is injected into the system
//! prompt or registered as a skill/agent.

use std::path::Path;

use dg_store::{Project, Store, TrustedFile};
use dg_types::Result;

/// Trust state of one discovered project input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrustState {
    /// Never decided.
    New,
    /// Decided and trusted.
    Trusted,
    /// Trusted before, but the content changed.
    Changed,
    /// Explicitly ignored.
    Ignored,
}

/// One path that needs a decision.
#[derive(Debug, Clone)]
pub struct Candidate {
    /// Path relative to the project root.
    pub rel_path: String,
    /// `agents_md`, `project_toml`, `skill` or `agent_def`.
    pub kind: &'static str,
    /// blake3 hash of the current content.
    pub hash: String,
    /// Current trust state.
    pub state: TrustState,
}

/// The user's decision for one candidate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrustDecision {
    /// Inject it from now on.
    Trust,
    /// Never inject it (until re-trusted).
    Ignore,
}

fn hash_file(p: &Path) -> Option<String> {
    std::fs::read(p)
        .ok()
        .map(|b| blake3::hash(&b).to_hex().to_string())
}

/// Directory hash: sorted (relative-path, content-hash) pairs folded into one digest.
fn hash_dir(p: &Path) -> Option<String> {
    let mut entries: Vec<(String, String)> = vec![];
    fn walk(base: &Path, dir: &Path, out: &mut Vec<(String, String)>) {
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(base, &p, out);
            } else if let Ok(b) = std::fs::read(&p) {
                out.push((
                    p.strip_prefix(base)
                        .unwrap_or(&p)
                        .to_string_lossy()
                        .replace('\\', "/"),
                    blake3::hash(&b).to_hex().to_string(),
                ));
            }
        }
    }
    walk(p, p, &mut entries);
    entries.sort();
    let mut h = blake3::Hasher::new();
    for (n, x) in entries {
        h.update(n.as_bytes());
        h.update(x.as_bytes());
    }
    Some(h.finalize().to_hex().to_string())
}

/// Everything in a project that reaches the system prompt, the skill list, the agent
/// list or the settings (§27.7).
#[must_use]
pub fn discover(root: &Path, agents_md_names: &[String]) -> Vec<(String, &'static str, String)> {
    let mut out = vec![];
    for n in agents_md_names {
        if let Some(h) = hash_file(&root.join(n)) {
            out.push((n.clone(), "agents_md", h));
        }
    }
    if let Some(h) = hash_file(&root.join(".DigitalGhost/project.toml")) {
        out.push((".DigitalGhost/project.toml".to_owned(), "project_toml", h));
    }
    for (base, kind) in [
        (".agents/skills", "skill"),
        (".DigitalGhost/skills", "skill"),
    ] {
        if let Ok(rd) = std::fs::read_dir(root.join(base)) {
            for e in rd.flatten().filter(|e| e.path().is_dir()) {
                let rel = format!("{base}/{}", e.file_name().to_string_lossy());
                if let Some(h) = hash_dir(&e.path()) {
                    out.push((rel, kind, h));
                }
            }
        }
    }
    if let Ok(rd) = std::fs::read_dir(root.join(".DigitalGhost/agents")) {
        for e in rd
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "md"))
        {
            let rel = format!(".DigitalGhost/agents/{}", e.file_name().to_string_lossy());
            if let Some(h) = hash_file(&e.path()) {
                out.push((rel, "agent_def", h));
            }
        }
    }
    out
}

/// Current trust state of every discovered input.
pub async fn candidates(
    store: &Store,
    project: &Project,
    names: &[String],
) -> Result<Vec<Candidate>> {
    let mut out = vec![];
    for (rel, kind, hash) in discover(Path::new(&project.path), names) {
        let state = match store.get_trusted_file(&project.id, &rel).await? {
            None => TrustState::New,
            Some(r) if r.decision == "ignored" => TrustState::Ignored,
            Some(r) if r.content_hash == hash => TrustState::Trusted,
            Some(_) => TrustState::Changed,
        };
        out.push(Candidate {
            rel_path: rel,
            kind,
            hash,
            state,
        });
    }
    Ok(out)
}

/// Records one decision per path and stores the project-level Trust flag used by git
/// hardening (§8.4).
pub async fn decide(
    store: &Store,
    project: &Project,
    dg_home: &Path,
    names: &[String],
    decisions: &[(String, TrustDecision)],
    project_trusted: bool,
) -> Result<()> {
    let discovered = discover(Path::new(&project.path), names);
    for (rel, d) in decisions {
        let Some((_, kind, hash)) = discovered.iter().find(|(r, ..)| r == rel) else {
            continue;
        };
        if *d == TrustDecision::Trust && *kind == "agents_md" {
            cache_blob(dg_home, hash, &project.path, rel);
        }
        store
            .upsert_trusted_file(TrustedFile {
                project_id: project.id.clone(),
                rel_path: rel.clone(),
                kind: (*kind).to_owned(),
                content_hash: hash.clone(),
                decision: if *d == TrustDecision::Trust {
                    "trusted".to_owned()
                } else {
                    "ignored".to_owned()
                },
                decided_at: dg_types::now_ms(),
            })
            .await?;
    }
    store
        .kv_set(
            "project_trust",
            project.id.as_str(),
            if project_trusted { "true" } else { "false" },
        )
        .await
}

/// Keeps a copy of the previously trusted content so a later change can be diffed.
pub fn cache_blob(dg_home: &Path, hash: &str, root: &str, rel: &str) {
    let dir = dg_home.join("trust");
    let _ = std::fs::create_dir_all(&dir);
    if let Ok(b) = std::fs::read(Path::new(root).join(rel)) {
        let _ = std::fs::write(dir.join(hash), b);
    }
}

/// Reads back a cached blob (the previously trusted content).
#[must_use]
pub fn cached_blob(dg_home: &Path, hash: &str) -> Option<String> {
    std::fs::read_to_string(dg_home.join("trust").join(hash)).ok()
}

/// Project inputs that passed the Trust gate plus the notices about the rest.
#[derive(Debug, Default, Clone)]
pub struct ProjectInputs {
    /// `(file name, trusted content)` of the project instruction file.
    pub agents_md: Option<(String, String)>,
    /// Trusted and unchanged `project.toml`.
    pub project_toml: Option<serde_json::Map<String, serde_json::Value>>,
    /// Warnings about untrusted / changed inputs.
    pub notices: Vec<String>,
}

/// Applies the per-kind change rules of §27.7.
///
/// `AGENTS.md`: always injected once trusted; a hash change produces a diff Notice and
/// updates the hash (no re-prompt). Everything else: injected only while trusted **and**
/// unchanged.
pub async fn gather(
    store: &Store,
    project: &Project,
    dg_home: &Path,
    names: &[String],
) -> Result<ProjectInputs> {
    let mut inputs = ProjectInputs::default();
    for (rel, kind, hash) in discover(Path::new(&project.path), names) {
        let row = store.get_trusted_file(&project.id, &rel).await?;
        let trusted = row.as_ref().is_some_and(|r| r.decision == "trusted");
        match (kind, &row) {
            ("agents_md", Some(r)) if trusted => {
                let text = std::fs::read_to_string(Path::new(&project.path).join(&rel))
                    .unwrap_or_default();
                if r.content_hash != hash {
                    let old = cached_blob(dg_home, &r.content_hash).unwrap_or_default();
                    let diff = similar::TextDiff::from_lines(&old, &text)
                        .unified_diff()
                        .context_radius(2)
                        .to_string();
                    inputs.notices.push(format!(
                        "{rel} changed since it was trusted; the new version is used.\n{diff}"
                    ));
                    cache_blob(dg_home, &hash, &project.path, &rel);
                    store
                        .upsert_trusted_file(TrustedFile {
                            content_hash: hash.clone(),
                            decided_at: dg_types::now_ms(),
                            ..r.clone()
                        })
                        .await?;
                }
                if inputs.agents_md.is_none() {
                    inputs.agents_md = Some((rel.clone(), text));
                }
            }
            ("project_toml", Some(r)) if trusted && r.content_hash == hash => {
                if let Ok(text) = std::fs::read_to_string(Path::new(&project.path).join(&rel))
                    && let Ok(table) = text.parse::<toml::Table>()
                    && let Ok(serde_json::Value::Object(map)) = serde_json::to_value(table)
                {
                    inputs.project_toml = Some(map);
                }
            }
            (_, Some(r)) if trusted && r.content_hash != hash => inputs.notices.push(format!(
                "{rel} changed after it was trusted and is ignored until you trust it again."
            )),
            (_, None) => inputs.notices.push(format!(
                "{rel} is not trusted yet and is ignored. Review it and run the trust action."
            )),
            _ => {}
        }
    }
    Ok(inputs)
}
