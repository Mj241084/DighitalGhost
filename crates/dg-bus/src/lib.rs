//! Event bus: atomic seq allocation + writer enqueue + broadcast (§5.2).
//!
//! Persistent events are numbered, enqueued to the store writer, and broadcast
//! inside one short critical section so concurrent producers can never deliver
//! seq 11 before seq 10. Ephemeral events (`seq = 0`) bypass the sequencer.

use std::sync::{Arc, Mutex};

use dg_store::Store;
use dg_types::{DgError, Event, EventKind, EventSink, Result, RunId, SessionId, TurnId};
use tokio::sync::broadcast;

/// Default broadcast capacity (`events.bus_capacity`).
pub const DEFAULT_CAPACITY: usize = 8192;
/// Default max persistent payload size (`events.max_payload_kb` = 256KB).
pub const DEFAULT_MAX_PAYLOAD_BYTES: usize = 256 * 1024;

struct SeqState {
    last: u64,
}

struct BusInner {
    seq: Mutex<SeqState>,
    tx: broadcast::Sender<Event>,
    store: Store,
    max_payload_bytes: usize,
}

/// Event bus handle. Cheap to clone.
#[derive(Clone)]
pub struct EventBus {
    inner: Arc<BusInner>,
}

impl std::fmt::Debug for EventBus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EventBus")
            .field("last_seq", &self.last_seq())
            .field("subscribers", &self.inner.tx.receiver_count())
            .finish()
    }
}

impl EventBus {
    /// Creates a bus whose sequencer continues from `MAX(events.seq)`.
    pub async fn new(store: Store, capacity: usize, max_payload_bytes: usize) -> Result<Self> {
        let last = store.max_event_seq().await?;
        let (tx, _rx) = broadcast::channel(capacity.max(1));
        Ok(Self {
            inner: Arc::new(BusInner {
                seq: Mutex::new(SeqState { last }),
                tx,
                store,
                max_payload_bytes,
            }),
        })
    }

    /// Last allocated persistent sequence number.
    #[must_use]
    pub fn last_seq(&self) -> u64 {
        self.inner
            .seq
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .last
    }

    /// Subscribes to the live event stream.
    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.inner.tx.subscribe()
    }

    /// Publishes an event. Persistent kinds get the next `seq` atomically with
    /// writer enqueue and broadcast; ephemeral kinds broadcast with `seq = 0`.
    ///
    /// Returns the allocated `seq` for persistent events, `None` for ephemeral.
    pub fn publish(
        &self,
        session_id: &SessionId,
        run_id: Option<&RunId>,
        turn_id: Option<&TurnId>,
        kind: EventKind,
    ) -> Result<Option<u64>> {
        if kind.is_ephemeral() {
            let event =
                Event::ephemeral(session_id.clone(), run_id.cloned(), turn_id.cloned(), kind);
            // Slow or absent observers never block producers (P7).
            let _ = self.inner.tx.send(event);
            return Ok(None);
        }

        let payload_len = serde_json::to_string(&kind)
            .map_err(|e| DgError::Storage(format!("serialize event: {e}")))?
            .len();
        if payload_len > self.inner.max_payload_bytes {
            return Err(DgError::InvalidArgument(format!(
                "event payload too large: {payload_len} bytes > {} bytes",
                self.inner.max_payload_bytes
            )));
        }

        // One critical section: allocate seq, enqueue to writer, broadcast.
        let mut guard = self
            .inner
            .seq
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let seq = guard.last + 1;
        let event = Event {
            seq,
            ts: dg_types::now_ms(),
            session_id: session_id.clone(),
            run_id: run_id.cloned(),
            turn_id: turn_id.cloned(),
            kind,
        };
        // Unbounded writer queue: enqueue never blocks.
        self.inner.store.enqueue_event(&event)?;
        guard.last = seq;
        let _ = self.inner.tx.send(event);
        drop(guard);
        Ok(Some(seq))
    }

    /// Publishes an ephemeral event (`seq = 0`).
    pub fn publish_ephemeral(
        &self,
        session_id: &SessionId,
        run_id: Option<&RunId>,
        turn_id: Option<&TurnId>,
        kind: EventKind,
    ) {
        let event = Event::ephemeral(session_id.clone(), run_id.cloned(), turn_id.cloned(), kind);
        let _ = self.inner.tx.send(event);
    }

    /// Backfills persisted events after `seq` for a session, placing a barrier on
    /// the writer first so already-published events are visible (§4.7).
    pub async fn events_since(
        &self,
        session_id: &SessionId,
        seq: u64,
        limit: u32,
    ) -> Result<Vec<Event>> {
        self.inner.store.barrier().await?;
        self.inner.store.events_since(session_id, seq, limit).await
    }

    /// Underlying store handle.
    #[must_use]
    pub fn store(&self) -> &Store {
        &self.inner.store
    }
}

impl EventSink for EventBus {
    fn emit(
        &self,
        session_id: &SessionId,
        run_id: Option<&RunId>,
        turn_id: Option<&TurnId>,
        kind: EventKind,
    ) {
        let _ = self.publish(session_id, run_id, turn_id, kind);
    }
}

/// Returns true when `event` is a persistent event that skips a sequence number
/// relative to `last_seen` (a gap that must be filled via `events_since`).
#[must_use]
pub fn is_gap(last_seen: u64, event: &Event) -> bool {
    event.seq != 0 && event.seq != last_seen + 1
}

#[cfg(test)]
mod tests {
    use super::*;
    use dg_types::{Mode, Origin, TurnId};
    use std::collections::HashSet;

    async fn test_bus(capacity: usize) -> (EventBus, SessionId) {
        let dir = std::env::temp_dir().join(format!("dg-bus-test-{}", dg_types::new_short_id()));
        let store = Store::open_in_memory(&dir, 10, 64).unwrap();
        let project = store
            .upsert_project(
                "p".into(),
                dir.to_string_lossy().into_owned(),
                dg_types::new_ulid(),
            )
            .await
            .unwrap();
        let session = store
            .create_session(&project.id, None, Mode::Safe, None, None)
            .await
            .unwrap();
        let bus = EventBus::new(store, capacity, DEFAULT_MAX_PAYLOAD_BYTES)
            .await
            .unwrap();
        (bus, session.id)
    }

    fn notice(text: &str) -> EventKind {
        EventKind::Notice {
            level: "info".into(),
            text: text.into(),
        }
    }

    #[tokio::test]
    async fn concurrent_producers_get_contiguous_seq_and_same_order_for_writer_and_subscriber() {
        let (bus, session) = test_bus(4096).await;
        let mut rx = bus.subscribe();

        let mut tasks = Vec::new();
        for t in 0..8 {
            let bus = bus.clone();
            let session = session.clone();
            tasks.push(tokio::spawn(async move {
                for i in 0..25 {
                    bus.publish(&session, None, None, notice(&format!("t{t}-{i}")))
                        .unwrap();
                }
            }));
        }
        for t in tasks {
            t.await.unwrap();
        }

        let mut received = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            received.push(ev);
        }
        assert_eq!(received.len(), 200);
        let seqs: Vec<u64> = received.iter().map(|e| e.seq).collect();
        assert_eq!(seqs, (1..=200).collect::<Vec<_>>());

        // Writer order equals subscriber order equals seq.
        let stored = bus.events_since(&session, 0, 1000).await.unwrap();
        assert_eq!(stored.len(), 200);
        for (s, r) in stored.iter().zip(received.iter()) {
            assert_eq!(s.seq, r.seq);
            assert_eq!(s.kind, r.kind);
        }
    }

    #[tokio::test]
    async fn lagged_subscriber_recovers_all_persistent_events() {
        let (bus, session) = test_bus(4).await;
        let mut rx = bus.subscribe();
        for i in 0..20 {
            bus.publish(&session, None, None, notice(&format!("n{i}")))
                .unwrap();
        }
        let mut last_seq = 0u64;
        let mut lagged = false;
        loop {
            match rx.try_recv() {
                Ok(ev) => last_seq = ev.seq,
                Err(broadcast::error::TryRecvError::Lagged(_)) => {
                    lagged = true;
                    break;
                }
                Err(broadcast::error::TryRecvError::Empty) => break,
                Err(broadcast::error::TryRecvError::Closed) => break,
            }
        }
        assert!(
            lagged,
            "expected Lagged error with capacity 4 and 20 events"
        );
        let recovered = bus.events_since(&session, last_seq, 100).await.unwrap();
        let all: Vec<u64> = recovered.iter().map(|e| e.seq).collect();
        let expected: Vec<u64> = (last_seq + 1..=20).collect();
        assert_eq!(all, expected);
    }

    #[tokio::test]
    async fn gap_detection_triggers_backfill() {
        let (bus, session) = test_bus(64).await;
        let mut rx = bus.subscribe();
        for i in 0..5 {
            bus.publish(&session, None, None, notice(&format!("n{i}")))
                .unwrap();
        }
        // Simulate a subscriber that missed seq 2 by skipping it.
        let mut seen: Vec<u64> = Vec::new();
        let mut last = 0u64;
        while let Ok(ev) = rx.try_recv() {
            if ev.seq == 2 {
                continue;
            }
            if is_gap(last, &ev) {
                let fill = bus.events_since(&session, last, 100).await.unwrap();
                for f in fill {
                    if f.seq < ev.seq && !seen.contains(&f.seq) {
                        seen.push(f.seq);
                    }
                }
            }
            seen.push(ev.seq);
            last = ev.seq;
        }
        let unique: HashSet<u64> = seen.iter().copied().collect();
        assert_eq!(unique, (1..=5).collect::<HashSet<_>>());
    }

    #[tokio::test]
    async fn ephemeral_events_are_not_persisted_and_do_not_consume_seq() {
        let (bus, session) = test_bus(64).await;
        let mut rx = bus.subscribe();
        bus.publish(
            &session,
            None,
            None,
            EventKind::AssistantTextDelta { delta: "hi".into() },
        )
        .unwrap();
        let seq = bus
            .publish(&session, None, None, notice("persist"))
            .unwrap();
        assert_eq!(seq, Some(1));
        let first = rx.try_recv().unwrap();
        assert_eq!(first.seq, 0);
        let second = rx.try_recv().unwrap();
        assert_eq!(second.seq, 1);
        let stored = bus.events_since(&session, 0, 10).await.unwrap();
        assert_eq!(stored.len(), 1);
    }

    #[tokio::test]
    async fn oversized_payload_is_rejected() {
        let dir = std::env::temp_dir().join(format!("dg-bus-test-{}", dg_types::new_short_id()));
        let store = Store::open_in_memory(&dir, 10, 64).unwrap();
        let project = store
            .upsert_project("p".into(), "x".into(), dg_types::new_ulid())
            .await
            .unwrap();
        let session = store
            .create_session(&project.id, None, Mode::Safe, None, None)
            .await
            .unwrap();
        let bus = EventBus::new(store, 16, 64).await.unwrap();
        let err = bus
            .publish(&session.id, None, None, notice(&"x".repeat(200)))
            .unwrap_err();
        assert!(err.to_string().contains("too large"));
    }

    #[tokio::test]
    async fn turn_events_roundtrip_through_store() {
        let (bus, session) = test_bus(16).await;
        let turn = TurnId::new(dg_types::new_ulid());
        bus.publish(
            &session,
            None,
            Some(&turn),
            EventKind::TurnStarted {
                turn_id: turn.clone(),
                idx: 0,
                origin: Origin::Ui,
                text_preview: "hi".into(),
            },
        )
        .unwrap();
        let stored = bus.events_since(&session, 0, 10).await.unwrap();
        assert_eq!(stored.len(), 1);
        assert!(matches!(stored[0].kind, EventKind::TurnStarted { .. }));
        assert_eq!(stored[0].turn_id.as_ref(), Some(&turn));
    }
}
