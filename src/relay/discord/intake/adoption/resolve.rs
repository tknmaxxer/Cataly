//! Prove the current thread scope before reading a message or making a queue entry.

use super::super::{
    Gate, Intake, LOOKUP_TIMEOUT, LOOKUPS_MAX, NAME, RelayWrite, Runtime, Snowflake, now_ms,
    str_field, types,
};
use super::Key;

impl<T: Runtime> Intake<T> {
    /// A new thread can briefly return 403 or 404. Don't make that a negative cache
    /// entry, and don't fill the pending set forever with deleted or private rooms.
    fn refused(&self, key: Key) -> Result<(), &'static str> {
        if let Some(entry) = self.scope().pending.0.get_mut(&key) {
            entry.refusals = entry.refusals.saturating_add(1);
            if entry.refusals < 3 {
                return Err("thread or message not readable; retrying");
            }
        }
        self.lookup_error(
            key,
            "not queued; check View Channel and Read Message History, then resend",
        );
        Ok(())
    }

    async fn parent(&self, key: Key) -> Result<Option<Snowflake>, &'static str> {
        let (room, _) = key;
        {
            let mut scope = self.scope();
            if let Some(&parent) = scope.threads.get(&room) {
                return Ok(Some(parent));
            }
            if let Some(index) = scope.lookups.iter().position(|(r, _)| *r == room)
                && let Some(hit) = scope.lookups.remove(index)
            {
                scope.lookups.push_back(hit);
                return Ok(hit.1);
            }
        }
        let parent = match tokio::time::timeout(LOOKUP_TIMEOUT, self.rest.channel(room)).await {
            Ok(Ok(info)) if str_field(&info, "id").and_then(Snowflake::parse) == Some(room) => {
                match info.get("type").and_then(serde_json::Value::as_u64) {
                    Some(10..=12) => Some(
                        str_field(&info, "parent_id")
                            .and_then(Snowflake::parse)
                            .ok_or("thread has no parent; retrying")?,
                    ),
                    Some(_) => None,
                    None => return Err("channel has no type; retrying"),
                }
            }
            Ok(Err(e)) if e.closed() || e.status == Some(404) => {
                self.refused(key)?;
                return Ok(None);
            }
            _ => return Err("thread lookup failed or timed out; retrying"),
        };
        let mut scope = self.scope();
        if scope.lookups.len() >= LOOKUPS_MAX {
            scope.lookups.pop_front();
        }
        scope.lookups.push_back((room, parent));
        Ok(parent)
    }

    fn authorized(&self, key: Key, parent: Snowflake) -> Result<bool, &'static str> {
        let (_, message) = key;
        let config = self.jobs.ctx().config.borrow();
        let scope = self.scope();
        if !config.discord.follow_threads
            || !config.discord.channels.contains(&parent)
            || !scope
                .pending
                .0
                .get(&key)
                .is_some_and(|e| e.parents.contains(&parent.to_string()))
        {
            return Ok(false);
        }
        if scope.missing.contains_key(&parent) {
            return Err("watched parent unavailable; retrying");
        }
        Ok(scope.listed.get(&parent).is_some_and(|p| {
            matches!(p.kind, 0 | 5 | 15 | 16) && p.added_after.is_none_or(|at| message.seq() > at)
        }))
    }

    pub(super) async fn resolve(&self, key: Key) -> Result<(), &'static str> {
        let (room, message) = key;
        if !self.settings().follow_threads {
            return Ok(());
        }
        let Some(parent) = self.parent(key).await? else {
            return Ok(());
        };
        if !self.authorized(key, parent)? {
            return Ok(());
        }
        let live = self
            .scope()
            .pending
            .0
            .get(&key)
            .and_then(|entry| entry.live.clone());
        let raw = if let Some(raw) = live {
            serde_json::from_str(&raw).map_err(|_| "invalid live message; retrying")?
        } else {
            match tokio::time::timeout(LOOKUP_TIMEOUT, self.rest.message(room, message)).await {
                Ok(Ok(raw))
                    if raw
                        .get("edited_timestamp")
                        .is_none_or(serde_json::Value::is_null) =>
                {
                    raw
                }
                Ok(Ok(_)) => {
                    self.lookup_error(key, "message edited before recovery; not queued");
                    return Ok(());
                }
                Ok(Err(e)) if e.closed() || e.unknown_message() => return self.refused(key),
                _ => return Err("message recovery failed or timed out; retrying"),
            }
        };
        if types::ids(&raw) != Some((message, room))
            || types::gate(&raw, &self.owners) != Gate::Owner
        {
            self.lookup_error(key, "owner message could not be verified; not queued");
            return Ok(());
        }
        let mark = room.seq().max(Snowflake::at_ms(self.started_ms));
        self.write(RelayWrite::Baseline {
            relay: NAME.into(),
            room: room.to_string(),
            position: mark.min(message.seq() - 1),
            parent: Some(parent.to_string()),
        })
        .await
        .map_err(|_| "thread baseline failed; retrying")?;
        // A reload may have removed the parent while the message or baseline was in flight.
        if !self.authorized(key, parent)? {
            return Ok(());
        }
        self.scope().threads.insert(room, parent);
        if !self.take(&raw, room, Some(parent), None).await {
            return Err("thread message not queued; retrying");
        }
        self.shared.set(|h| h.last_event_ms = Some(now_ms()));
        Ok(())
    }
}
