//! In-process replacement for Tauri `emit`/`listen`.
//!
//! * `EventBus`: topic events (`exec:{id}:output`, `global-log`, ...). Subscribers get an unbounded channel, so
//!   nothing is ever dropped (batch execution results must not be lossy). Dead subscribers are pruned lazily.
//! * `TerminalStreams`: one lossless channel per terminal session; the receiver is created together with the
//!   session and claimed by the view later, so output emitted before the view exists is not lost.

use std::sync::Arc;

use dashmap::DashMap;
use parking_lot::Mutex;
use serde::Serialize;
use serde_json::Value;

/// Same shape as a Tauri event: a topic string and a JSON payload.
#[derive(Debug, Clone)]
pub struct AppEvent {
    pub topic: String,
    pub payload: Value,
}

impl AppEvent {
    pub fn new(topic: impl Into<String>, payload: impl Serialize) -> Self {
        let topic = topic.into();
        let payload = match serde_json::to_value(payload) {
            Ok(v) => v,
            Err(e) => {
                log::warn!("AppEvent serialization failed for topic '{topic}': {e}");
                Value::Null
            }
        };
        Self { topic, payload }
    }

    /// Deserialize the payload without cloning the underlying JSON tree.
    pub fn parse<T: serde::de::DeserializeOwned>(&self) -> Option<T> {
        T::deserialize(&self.payload).ok()
    }
}

struct Subscriber {
    /// Exact topic, or prefix when it ends with `*` (e.g. `exec:*`).
    pattern: String,
    tx: flume::Sender<Arc<AppEvent>>,
}

impl Subscriber {
    fn matches(&self, topic: &str) -> bool {
        match self.pattern.strip_suffix('*') {
            Some(prefix) => topic.starts_with(prefix),
            None => self.pattern == topic,
        }
    }
}

#[derive(Clone, Default)]
pub struct EventBus {
    subs: Arc<Mutex<Vec<Subscriber>>>,
}

impl EventBus {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn publish(&self, topic: impl Into<String>, payload: impl Serialize) {
        let topic = topic.into();
        // Prune dead subscribers and short-circuit serialization when nobody listens.
        {
            let mut subs = self.subs.lock();
            subs.retain(|s| !s.tx.is_disconnected());
            if !subs.iter().any(|s| s.matches(&topic)) {
                return;
            }
        }
        let event = Arc::new(AppEvent::new(topic, payload));
        let mut subs = self.subs.lock();
        subs.retain(|s| {
            if !s.matches(&event.topic) {
                return true;
            }
            s.tx.send(event.clone()).is_ok()
        });
    }

    /// Subscribe to an exact topic, or a prefix with a trailing `*`.
    pub fn subscribe(&self, pattern: impl Into<String>) -> flume::Receiver<Arc<AppEvent>> {
        let (tx, rx) = flume::unbounded();
        self.subs.lock().push(Subscriber {
            pattern: pattern.into(),
            tx,
        });
        rx
    }
}

const TERMINAL_STREAM_CAPACITY: usize = 4096;
const MAX_CLOSED_UNCLAIMED_AGE_SECS: u64 = 120;

struct StreamEntry {
    tx: Option<flume::Sender<String>>,
    rx: Option<flume::Receiver<String>>,
    closed_at: Option<std::time::Instant>,
}

/// Terminal session output. `""` (empty string) means the session is closed, like the Tauri event did.
#[derive(Clone, Default)]
pub struct TerminalStreams {
    streams: Arc<DashMap<String, StreamEntry>>,
}

impl TerminalStreams {
    pub fn new() -> Self {
        Self::default()
    }

    fn prune_stale_unclaimed(&self) {
        let now = std::time::Instant::now();
        self.streams.retain(|_, entry| {
            !entry.closed_at.is_some_and(|t| {
                entry.rx.is_some()
                    && now.saturating_duration_since(t).as_secs() >= MAX_CLOSED_UNCLAIMED_AGE_SECS
            })
        });
    }

    /// Called by the backend when a session is created.
    pub fn open(&self, session_id: &str) {
        self.prune_stale_unclaimed();
        self.streams
            .entry(session_id.to_string())
            .or_insert_with(|| {
                let (tx, rx) = flume::bounded(TERMINAL_STREAM_CAPACITY);
                StreamEntry {
                    tx: Some(tx),
                    rx: Some(rx),
                    closed_at: None,
                }
            });
    }

    pub fn emit(&self, session_id: &str, data: String) {
        if data.is_empty() {
            self.close(session_id);
            return;
        }
        let tx = self.streams.get(session_id).and_then(|e| e.tx.clone());
        if let Some(tx) = tx {
            if let Err(flume::TrySendError::Full(_)) = tx.try_send(data) {
                // Drop newest chunk on extreme backpressure rather than OOMing the process.
            }
        }
    }

    /// Called by the view; each session can be claimed once.
    pub fn take(&self, session_id: &str) -> Option<flume::Receiver<String>> {
        match self.streams.entry(session_id.to_string()) {
            dashmap::mapref::entry::Entry::Occupied(mut occ) => {
                let rx = occ.get_mut().rx.take();
                if occ.get().tx.is_none() {
                    occ.remove();
                }
                rx
            }
            dashmap::mapref::entry::Entry::Vacant(_) => None,
        }
    }

    /// Forget a stream nobody will read (failed connects).
    pub fn discard(&self, session_id: &str) {
        self.streams.remove(session_id);
    }

    pub fn close(&self, session_id: &str) {
        if let dashmap::mapref::entry::Entry::Occupied(mut occ) =
            self.streams.entry(session_id.to_string())
        {
            if let Some(tx) = occ.get_mut().tx.take() {
                let _ = tx.try_send(String::new());
            }
            if occ.get().rx.is_none() {
                occ.remove();
            } else {
                occ.get_mut().closed_at = Some(std::time::Instant::now());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn exact_and_prefix_subscriptions() {
        let bus = EventBus::new();
        let exact = bus.subscribe("exec:t1:done");
        let prefix = bus.subscribe("exec:*");
        let other = bus.subscribe("global-log");
        bus.publish("exec:t1:output", json!({"a": 1}));
        bus.publish("exec:t1:done", json!({"ok": true}));
        assert_eq!(exact.try_iter().count(), 1);
        assert_eq!(prefix.try_iter().count(), 2);
        assert_eq!(other.try_iter().count(), 0);
    }

    #[test]
    fn dead_subscribers_are_pruned_and_nothing_is_lost() {
        let bus = EventBus::new();
        let rx = bus.subscribe("t");
        drop(bus.subscribe("t"));
        for i in 0..10_000 {
            bus.publish("t", i);
        }
        assert_eq!(rx.try_iter().count(), 10_000);
        assert_eq!(bus.subs.lock().len(), 1);
    }

    #[test]
    fn terminal_open_is_idempotent() {
        let ts = TerminalStreams::new();
        ts.open("s");
        ts.emit("s", "a".into());
        ts.open("s");
        ts.emit("s", "b".into());
        let got: Vec<String> = ts.take("s").unwrap().try_iter().collect();
        assert_eq!(got, vec!["a", "b"]);
    }

    #[test]
    fn terminal_output_before_view_is_buffered() {
        let ts = TerminalStreams::new();
        ts.open("s1");
        ts.emit("s1", "hello".into());
        ts.emit("s1", "world".into());
        ts.close("s1");
        let rx = ts.take("s1").expect("claim once");
        let got: Vec<String> = rx.try_iter().collect();
        assert_eq!(got, vec!["hello", "world", ""]);
        assert!(ts.take("s1").is_none());
    }

    #[test]
    fn terminal_emit_empty_string_delegates_to_close() {
        let ts = TerminalStreams::new();
        ts.open("s-empty");
        ts.emit("s-empty", "hello".into());
        ts.emit("s-empty", String::new());
        // 关闭后继续写入不应再进入已关闭的通道。
        ts.emit("s-empty", "after-close".into());
        let rx = ts.take("s-empty").expect("claim once");
        let got: Vec<String> = rx.try_iter().collect();
        assert_eq!(got, vec!["hello", ""]);
        assert!(ts.take("s-empty").is_none());
    }
}
