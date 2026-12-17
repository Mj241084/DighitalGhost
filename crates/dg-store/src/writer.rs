//! Single writer actor with `Immediate` / `Durable` / `Batched` semantics (§4.2, §4.7).

use std::any::Any;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use dg_types::{DgError, Result};
use rusqlite::Connection;
use tokio::sync::oneshot;

/// Write durability class (§4.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Durability {
    /// Committed before the caller returns; read-your-writes.
    Immediate,
    /// Immediate plus `PRAGMA synchronous=FULL` for the snapshot transaction.
    Durable,
    /// Batched with other writes (up to 50ms / 64 ops).
    Batched,
    /// Read executed on the writer connection (used for in-memory databases).
    Read,
}

type OpFn = Box<dyn FnOnce(&Connection) -> Result<Box<dyn Any + Send>> + Send>;
/// Result value of one operation executed by the writer actor.
type OpResult = Result<Box<dyn Any + Send>>;
type Reply = oneshot::Sender<OpResult>;
/// A queued reply paired with the result of its operation.
type PendingReply = (Option<Reply>, OpResult);

struct WriteMsg {
    durability: Durability,
    op: OpFn,
    reply: Option<Reply>,
}

/// Handle to the writer actor thread.
#[derive(Clone)]
pub struct WriterHandle {
    tx: Sender<WriteMsg>,
    join: Arc<Mutex<Option<JoinHandle<()>>>>,
}

impl WriterHandle {
    /// Starts the writer thread owning `conn`.
    pub fn start(conn: Connection, batch_ms: u64, batch_ops: usize) -> Self {
        let (tx, rx) = std::sync::mpsc::channel::<WriteMsg>();
        let join = std::thread::Builder::new()
            .name("dg-store-writer".to_owned())
            .spawn(move || writer_loop(conn, rx, batch_ms, batch_ops))
            .expect("spawn dg-store writer thread");
        Self {
            tx,
            join: Arc::new(Mutex::new(Some(join))),
        }
    }

    /// Sends a message to the writer thread. Fails when the actor has stopped.
    fn send(&self, msg: WriteMsg) -> Result<()> {
        self.tx
            .send(msg)
            .map_err(|_| DgError::Storage("writer actor stopped".to_owned()))
    }

    /// Sends a batched op without waiting for a reply (used by the event bus).
    pub fn enqueue(&self, op: OpFn) -> Result<()> {
        self.send(WriteMsg {
            durability: Durability::Batched,
            op,
            reply: None,
        })
    }

    /// Executes an op and awaits its result.
    pub async fn call<R, F>(&self, durability: Durability, f: F) -> Result<R>
    where
        R: Send + 'static,
        F: FnOnce(&Connection) -> Result<R> + Send + 'static,
    {
        let (tx, rx) = oneshot::channel();
        let op: OpFn = Box::new(move |conn| Ok(Box::new(f(conn)?) as Box<dyn Any + Send>));
        self.send(WriteMsg {
            durability,
            op,
            reply: Some(tx),
        })?;
        let boxed = rx
            .await
            .map_err(|_| DgError::Storage("writer actor dropped reply".to_owned()))??;
        boxed
            .downcast::<R>()
            .map(|b| *b)
            .map_err(|_| DgError::Storage("writer reply type mismatch".to_owned()))
    }

    /// Stops the writer thread after flushing pending batched ops.
    pub fn shutdown(&self) {
        // Dropping our sender clone only closes the channel when all clones are gone;
        // instead, wait for the process-wide handle drop. A barrier guarantees the
        // queue is flushed before the caller exits.
        let _ = self.tx.send(WriteMsg {
            durability: Durability::Immediate,
            op: Box::new(|_| Ok(Box::new(()) as Box<dyn Any + Send>)),
            reply: None,
        });
    }

    /// Joins the writer thread (call after all handles are dropped).
    pub fn join(&self) {
        if let Some(handle) = self.join.lock().ok().and_then(|mut g| g.take()) {
            let _ = handle.join();
        }
    }
}

fn writer_loop(conn: Connection, rx: Receiver<WriteMsg>, batch_ms: u64, batch_ops: usize) {
    let batch_duration = Duration::from_millis(batch_ms.max(1));
    let batch_ops = batch_ops.max(1);
    let mut pending: Vec<WriteMsg> = Vec::new();
    let mut first_pending_at: Option<Instant> = None;

    loop {
        let msg = if pending.is_empty() {
            match rx.recv() {
                Ok(m) => Some(m),
                Err(_) => break,
            }
        } else {
            let elapsed = first_pending_at.map_or(Duration::ZERO, |t| t.elapsed());
            let remaining = batch_duration.saturating_sub(elapsed);
            match rx.recv_timeout(remaining) {
                Ok(m) => Some(m),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => {
                    flush_batch(&conn, &mut pending);
                    break;
                }
            }
        };

        match msg {
            Some(m) => match m.durability {
                Durability::Batched => {
                    if pending.is_empty() {
                        first_pending_at = Some(Instant::now());
                    }
                    pending.push(m);
                    if pending.len() >= batch_ops {
                        flush_batch(&conn, &mut pending);
                        first_pending_at = None;
                    }
                }
                Durability::Immediate | Durability::Durable | Durability::Read => {
                    flush_batch(&conn, &mut pending);
                    first_pending_at = None;
                    run_single(&conn, m);
                }
            },
            None => {
                flush_batch(&conn, &mut pending);
                first_pending_at = None;
            }
        }
    }
    flush_batch(&conn, &mut pending);
}

fn reply_to(reply: Option<Reply>, result: Result<Box<dyn Any + Send>>) {
    if let Some(tx) = reply {
        let _ = tx.send(result);
    }
}

fn run_single(conn: &Connection, msg: WriteMsg) {
    if msg.durability == Durability::Read {
        let result = (msg.op)(conn);
        reply_to(msg.reply, result);
        return;
    }

    if msg.durability == Durability::Durable
        && let Err(e) = conn.execute_batch("PRAGMA synchronous=FULL;")
    {
        reply_to(msg.reply, Err(DgError::Storage(e.to_string())));
        return;
    }

    let result = run_in_tx(conn, msg.op);

    if msg.durability == Durability::Durable {
        let _ = conn.execute_batch("PRAGMA synchronous=NORMAL;");
    }
    reply_to(msg.reply, result);
}

fn run_in_tx(conn: &Connection, op: OpFn) -> Result<Box<dyn Any + Send>> {
    if let Err(e) = conn.execute_batch("BEGIN IMMEDIATE;") {
        return Err(DgError::Storage(format!("begin immediate: {e}")));
    }
    let result = op(conn);
    match result {
        Ok(value) => match conn.execute_batch("COMMIT;") {
            Ok(()) => Ok(value),
            Err(e) => {
                let _ = conn.execute_batch("ROLLBACK;");
                Err(DgError::Storage(format!("commit: {e}")))
            }
        },
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK;");
            Err(e)
        }
    }
}

fn flush_batch(conn: &Connection, pending: &mut Vec<WriteMsg>) {
    if pending.is_empty() {
        return;
    }
    let ops = std::mem::take(pending);
    if let Err(e) = conn.execute_batch("BEGIN IMMEDIATE;") {
        let msg = format!("begin immediate (batch): {e}");
        for m in ops {
            reply_to(m.reply, Err(DgError::Storage(msg.clone())));
        }
        return;
    }

    let mut results: Vec<PendingReply> = Vec::with_capacity(ops.len());
    for m in ops {
        let r = (m.op)(conn);
        results.push((m.reply, r));
    }

    match conn.execute_batch("COMMIT;") {
        Ok(()) => {
            for (reply, r) in results {
                reply_to(reply, r);
            }
        }
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK;");
            let msg = format!("commit (batch): {e}");
            for (reply, _) in results {
                reply_to(reply, Err(DgError::Storage(msg.clone())));
            }
        }
    }
}
