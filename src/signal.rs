//! Passing WebRTC signals between browsers for peer-to-peer files.
//!
//! Signals (session descriptions) are short-lived and contain network
//! addresses, so they never enter the event log or the database: they go
//! only to the target's open streams at that moment, and are dropped if the
//! target is not connected or not reading.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::mpsc;

/// Signals waiting per open stream before more are dropped.
const QUEUE: usize = 32;

/// Open streams of one user: (registration id, queue).
type Streams = Vec<(u64, mpsc::Sender<String>)>;

#[derive(Default)]
pub struct Hub {
    streams: Mutex<HashMap<i64, Streams>>,
    next: AtomicU64,
}

/// Registered while a stream is open; unregisters when dropped.
pub struct Registration<'a> {
    hub: &'a Hub,
    user: i64,
    id: u64,
    pub rx: mpsc::Receiver<String>,
}

impl Drop for Registration<'_> {
    fn drop(&mut self) {
        let mut m = self.hub.streams.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(v) = m.get_mut(&self.user) {
            v.retain(|(id, _)| *id != self.id);
            if v.is_empty() {
                m.remove(&self.user);
            }
        }
    }
}

impl Hub {
    /// Whether the user has an event stream open (the chat is open somewhere).
    pub fn online(&self, user: i64) -> bool {
        self.streams
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains_key(&user)
    }

    pub fn register(&self, user: i64) -> Registration<'_> {
        let (tx, rx) = mpsc::channel(QUEUE);
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        self.streams
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .entry(user)
            .or_default()
            .push((id, tx));
        Registration {
            hub: self,
            user,
            id,
            rx,
        }
    }

    /// Hands `msg` to every open stream of `user`; returns how many took it.
    pub fn send(&self, user: i64, msg: &str) -> usize {
        let m = self.streams.lock().unwrap_or_else(|p| p.into_inner());
        m.get(&user).map_or(0, |v| {
            v.iter()
                .filter(|(_, tx)| tx.try_send(msg.to_string()).is_ok())
                .count()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delivers_to_open_streams_only() {
        let hub = Hub::default();
        assert_eq!(hub.send(1, "x"), 0);
        let mut a = hub.register(1);
        let mut b = hub.register(1);
        assert_eq!(hub.send(1, "hi"), 2);
        assert_eq!(a.rx.try_recv().unwrap(), "hi");
        assert_eq!(b.rx.try_recv().unwrap(), "hi");
        drop(a);
        assert_eq!(hub.send(1, "again"), 1);
        drop(b);
        assert_eq!(hub.send(1, "gone"), 0);
        assert!(hub.streams.lock().unwrap().is_empty());
        // A stream that does not read loses signals instead of growing.
        let _c = hub.register(2);
        for _ in 0..QUEUE {
            assert_eq!(hub.send(2, "s"), 1);
        }
        assert_eq!(hub.send(2, "s"), 0);
    }
}
