//! Unknown owner rooms (DISC-IN req. 10). Keep only IDs on disk until Discord proves
//! the parent. A later live pass or history read must not overtake that proof.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Instant;

use serde_json::Value;

use super::{
    CATCH_UP_BACKOFF, Intake, LOOKUPS_MAX, NAME, RelayWrite, Runtime, Snowflake, Stop, id, log,
};
use crate::sys::backoff::Backoff;

mod resolve;

type Key = (Snowflake, Snowflake);

// Keep at most one Gateway frame's worth of original text across *all* lookups.
// Beyond this, use the same ID-only recovery as after a restart.
const LIVE_BYTES: usize = 1024 * 1024;

struct Candidate {
    parents: Vec<String>,
    // Prefer the original Gateway message even when history lags or the owner edits it.
    live: Option<Arc<str>>,
    retry_at: Instant,
    backoff: Backoff,
    refusals: u8,
}

impl Candidate {
    fn new(parents: Vec<String>, live: Option<Arc<str>>) -> Self {
        Self {
            parents,
            live,
            retry_at: Instant::now(),
            backoff: CATCH_UP_BACKOFF,
            refusals: 0,
        }
    }
}

#[derive(Default)]
pub(super) struct Pending(BTreeMap<Key, Candidate>);

impl Pending {
    pub(super) fn contains(&self, room: Snowflake) -> bool {
        self.0.keys().any(|(r, _)| *r == room)
    }

    pub(super) fn discovered(&mut self, room: Snowflake) -> bool {
        if let Some((_, entry)) = self.0.iter_mut().find(|((r, _), _)| *r == room) {
            entry.retry_at = Instant::now();
            return true;
        }
        false
    }

    /// Only the oldest message in each room is eligible. A failing room yields to others.
    fn next(&self) -> Option<(Key, Instant)> {
        let mut prev = None;
        self.0
            .iter()
            .filter(|((room, _), _)| prev.replace(*room) != Some(*room))
            .min_by_key(|(_, entry)| entry.retry_at)
            .map(|(&key, entry)| (key, entry.retry_at))
    }
}

impl<T: Runtime> Intake<T> {
    pub(super) async fn restore_lookups(&self) -> Result<(), Stop> {
        let Some(doc) = self
            .store
            .read(|r| r.relay_state(NAME))
            .await
            .map_err(|e| Stop::Retry(e.to_string()))?
        else {
            return Ok(());
        };
        let rows: Vec<(String, String, Vec<String>)> = serde_json::from_str(&doc)
            .map_err(|_| Stop::Fatal("invalid pending Discord thread lookups".into()))?;
        if rows.len() > LOOKUPS_MAX
            || rows
                .iter()
                .any(|(_, _, p)| p.len() > crate::config::DISCORD_CHANNELS_MAX)
        {
            return Err(Stop::Fatal(
                "too many pending Discord thread lookups".into(),
            ));
        }
        let mut scope = self.scope();
        for (room, message, parents) in rows {
            let key = (
                id(&room).map_err(Stop::Fatal)?,
                id(&message).map_err(Stop::Fatal)?,
            );
            scope.pending.0.insert(key, Candidate::new(parents, None));
        }
        Ok(())
    }

    /// Both writers hold `admission` through the commit. A crash after queueing but
    /// before removing the lookup repeats the same (room, message) admission, not delivery.
    async fn save_lookups(&self) -> Result<(), String> {
        let doc = {
            let scope = self.scope();
            let rows: Vec<_> = scope
                .pending
                .0
                .iter()
                .map(|((r, m), entry)| (r.to_string(), m.to_string(), &entry.parents))
                .collect();
            serde_json::to_string(&rows).map_err(|e| e.to_string())?
        };
        self.write(RelayWrite::State {
            relay: NAME.into(),
            doc,
        })
        .await
        .map(drop)
    }

    pub(super) async fn defer_lookup(&self, room: Snowflake, message: Snowflake, raw: &Value) {
        let config = Arc::clone(&self.jobs.ctx().config.borrow());
        let watch = &config.discord;
        // An explicitly watched but unavailable channel has its own recovery boundary.
        if !watch.follow_threads || watch.channels.contains(&room) {
            return;
        }
        let key = (room, message);
        let _admission = self.admission.lock().await;
        {
            let mut scope = self.scope();
            let pending = &mut scope.pending.0;
            if pending.contains_key(&key) {
                return;
            }
            if pending.len() >= LOOKUPS_MAX {
                drop(scope);
                self.lookup_error(key, "too many pending thread lookups; not queued");
                return;
            }
            let used: usize = pending
                .values()
                .filter_map(|e| e.live.as_ref())
                .map(|s| s.len())
                .sum();
            let raw = raw.to_string();
            let live = (used.saturating_add(raw.len()) <= LIVE_BYTES).then(|| raw.into());
            let parents = watch.channels.iter().map(ToString::to_string).collect();
            pending.insert(key, Candidate::new(parents, live));
        }
        if self.save_lookups().await.is_err() {
            self.lookup_error(key, "thread lookup not saved; retrying in memory");
        }
        self.lookup_changed.notify_one();
    }

    fn lookup_error(&self, (room, message): Key, reason: &str) {
        log::warn(
            "Discord thread lookup",
            &[("room", &room), ("message", &message), ("reason", &reason)],
        );
        self.shared
            .set(|h| h.last_error = Some(format!("thread {room}, message {message}: {reason}")));
    }

    /// One lookup at a time, cancelled with this intake. Never run REST in Gateway dispatch
    /// or hold the admission lock while waiting for Discord.
    pub(super) async fn resolve_threads(&self) -> Stop {
        loop {
            let next = {
                let _admission = self.admission.lock().await;
                self.scope().pending.next()
            };
            let Some((key, due)) = next else {
                self.lookup_changed.notified().await;
                continue;
            };
            if due > Instant::now() {
                tokio::select! {
                    () = self.lookup_changed.notified() => continue,
                    () = tokio::time::sleep_until(due.into()) => {}
                }
            }
            if let Err(reason) = self.resolve(key).await {
                self.lookup_error(key, reason);
                if let Some(entry) = self.scope().pending.0.get_mut(&key) {
                    entry.retry_at = Instant::now() + entry.backoff.next_delay();
                }
                continue;
            }
            let _admission = self.admission.lock().await;
            self.scope().pending.0.remove(&key);
            if let Err(why) = self.save_lookups().await {
                return Stop::Retry(why);
            }
            self.wake.notify_one();
        }
    }
}
