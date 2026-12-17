# DigitalGhost — Project Architecture & Rules

## 1. Source of Truth & Skill Precedence (ALWAYS APPLIES)
1. **`DigitalGhost — سند معماری.md`** is the single source of truth for all schemas, protocols, security boundaries, settings, and phase plans.
2. **`CLAUDE.md` and `.claude/rules/`** define project-wide enforcement rules.
3. **Any enabled Skills** (Rust, Tokio, SQLite, GPUI/`gpui-kit`, Web/LLM APIs, MCP, etc.) are **advisory only** for idiomatic language/library patterns.

**Golden Rule:** Whenever any skill suggestion conflicts with `DigitalGhost — سند معماری.md`, **the architecture document ALWAYS wins**. Skills may guide *how* to write clean Rust or use an external library API, but NEVER override project contracts, architecture boundaries, or data models.
- **No silent divergence (§0, §23.5):** If implementation reality requires changing a spec contract or closing a `[TBV]` item, stop and update the architecture document alongside (or before) the code.

## 2. Working Protocol Across All Phases
- **Check phase & `[TBV]` first:** Before implementing any feature, read the relevant `§` sections, verify its target phase in **§21**, and check open `[TBV]` items in **§23.2 / §23.6**. Do not build future-phase features ahead of schedule unless a contract explicitly mandates earlier implementation (e.g., v1.1 core invariants in Phase 1).
- **No magic settings (§27.3, §28.14):** Every configurable behavior MUST be registered in the typed Settings Registry AND documented in **§28** in the same PR. Do not invent ad-hoc `settings` tables or hardcode tunable thresholds.
- **Keep the binary self-contained (§1.1, §4.1, §20.3):** Embed static assets inside the binary; never store persistent config, logs, or state next to the `.exe` (use `DG_HOME` and `<project>/.DigitalGhost/`). Maintain a single workspace SemVer and keep `panic = unwind` in release builds.

## 3. Non-Negotiable Architecture Invariants
Skills frequently suggest generic patterns that violate these project contracts — **never violate them**:

- **Strict Crate Boundaries (§3.2):**
  - `dg-types`: zero I/O, depends on nothing inside the workspace.
  - `dg-ui` and `dg-telegram`: ONLY depend on `dg-core` and `dg-types` (`dg-ui` may also depend on `dg-syntax`). NEVER call `dg-tools`, `dg-providers`, or `dg-store` directly — all commands/state flow via `CoreHandle` and `EventBus` (P1, P2).
  - `dg-tools`: does NOT depend on `dg-providers` (use injected `ModelCaller`).
  - `dg-agents`: invokes tools only via `ToolRegistry`.
  - **Only `dg-store` accesses SQLite.**
  - `dg-syntax`: zero I/O, depends only on `dg-types`.
- **Database & Durability (`dg-store`, §4.2, §4.7):** Always use the single writer actor (`mpsc`) + small read-only pool with `Immediate` / `Durable` (`synchronous=FULL`) / `Batched` semantics — never replace with a generic read/write connection pool.
- **Event Bus (`dg-bus`, §5.2):** Persistent `seq` allocation, writer enqueue, and `broadcast.send` MUST execute in one critical section; persistent writer queue is unbounded; slow observers never block producers (P7).
- **Files, Guard & Processes (`dg-tools`, §5.5, §8.3, §9.3):** Follow the 7-step unified write protocol (sorted per-key path locks + `Durable` snapshot before atomic replace). Derive artifact paths from internal `call_uid`, never provider `call_id`. Run child processes (shells, stdio MCPs) inside Windows Job Objects with `KILL_ON_JOB_CLOSE`.
- **LLM Context & Cache (§6.2, §6.4, §6.5):** Messages are canonical and append-only; dynamic reminders append to the last user message; active history after compaction follows `[latest Summary] + messages after to_msg_seq`.
- **Security & Trust (§4.3, §8.4, §19.2–§19.4, §27.7):** Never leak secrets in prompts, events, logs, or UI (`DPAPI` + `zeroize` + redactor). Classify permissions on resolved canonical paths across all read/search tools, enforce `trusted_files`, and preserve sticky run-level `tainted` state.
- **UI Language & RTL (§17.1, §17.7):** All app UI copy, labels, errors, and Telegram messages are English/LTR; RTL/Bidi applies only inside chat message bodies and the message composer.

## 4. Verification Before Finishing Any Task
- `cargo fmt --check`
- `cargo clippy --all-targets -- -D warnings`
- `cargo test`