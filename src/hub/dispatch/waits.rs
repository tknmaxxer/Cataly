//! Observational only. Clocks start at the recorded transition, not at a readback or
//! the status request. A turn, a waiting input and a pending reply can coexist.

use crate::host::dialogs::GoalStatus;
use crate::host::lead::{Phase, View};
use crate::host::{Snapshot, Status};
use crate::proto::Wait;
use crate::store::host::{InboxStatus, RelayWait};

/// One wall clock sample per status response.
#[derive(Clone, Copy)]
pub(crate) struct At(pub(crate) i64);

impl At {
    pub(crate) fn wait(self, phase: &str, reason: &str, since_ms: Option<i64>) -> Wait {
        Wait {
            phase: phase.into(),
            reason: reason.into(),
            count: 1,
            since_ms,
            elapsed_ms: since_ms.map(|t| self.0.saturating_sub(t).max(0)),
            relay: None,
            reference: None,
        }
    }

    pub(crate) fn session(self, snap: Option<&Snapshot>, inbox: Option<&InboxStatus>) -> Vec<Wait> {
        let mut waits = Vec::new();
        if let Some(s) = snap {
            if s.in_turn() {
                // A dialog has an event number, not an opening time. Show the elapsed
                // turn it blocks. Streaming covers both model calls and their tools.
                let reason = if !s.dialogs.is_empty() {
                    "dialog"
                } else if !s.fresh {
                    "readback_pending"
                } else if s.streaming {
                    "model_or_tools"
                } else {
                    "omp_busy"
                };
                waits.push(self.wait("turn", reason, s.turn_started_ms));
            }
            if s.background_pending {
                waits.push(self.wait("background", "work_outstanding", s.turn_ended_ms));
            }
            if s.quota_blocked.is_some() {
                waits.push(self.wait("blocked", "quota", None));
            }
            let blocked = match s.status {
                Status::Error => Some("session_error"),
                Status::Unknown if !s.in_turn() => Some("session_unavailable"),
                Status::Idle | Status::Working | Status::Blocked | Status::Unknown => {
                    match s.goal.as_ref().map(|g| g.status) {
                        Some(GoalStatus::Blocked) => Some("goal_budget"),
                        Some(GoalStatus::Paused) => Some("goal_paused"),
                        _ if s.input_blocked && s.dialogs.is_empty() && s.fresh => {
                            Some("input_held")
                        }
                        _ => None,
                    }
                }
            };
            if let Some(reason) = blocked {
                waits.push(self.wait("blocked", reason, None));
            }
        }
        let Some(inbox) = inbox else {
            waits.push(self.wait("queue", "inbox_unavailable", None));
            return waits;
        };
        if inbox.owners > 0 {
            waits.push(Wait {
                count: inbox.owners,
                ..self.wait("queue", "owner_pending", inbox.pending_ms)
            });
        }
        if inbox.sent > 0 {
            // Only the process and conversation that took this batch can keep its
            // confirmation waiting indefinitely (host::inbox::check).
            let busy = snap.is_some_and(|s| {
                s.in_turn()
                    && inbox.sent_handle.as_ref() == Some(&s.handle)
                    && (s.session_id.is_none() || s.session_id == inbox.sent_session)
            });
            let reason = if busy {
                "busy_no_timeout"
            } else {
                "awaiting_transcript"
            };
            waits.push(Wait {
                count: inbox.sent,
                ..self.wait("confirmation", reason, inbox.sent_ms)
            });
        }
        if inbox.in_doubt > 0 {
            waits.push(Wait {
                count: inbox.in_doubt,
                ..self.wait("confirmation", "in_doubt", inbox.doubt_ms)
            });
        }
        waits
    }

    pub(super) fn execution(
        self,
        links: &crate::host::bridge::Links,
        snap: &Snapshot,
    ) -> Option<Wait> {
        use crate::host::bridge::Execution;
        let (reason, since, count) = match links.execution(snap)? {
            Execution::Model(start) => ("model_turn", start, 1),
            Execution::Tools { oldest, count } => ("tool_running", oldest, count),
        };
        Some(Wait {
            count,
            ..self.wait("execution", reason, Some(since))
        })
    }

    pub(in crate::hub) fn lead(self, view: &View, links: &crate::host::bridge::Links) -> Vec<Wait> {
        let mut waits = self.session(view.session.as_ref(), view.inbox.as_ref());
        if let Some(snap) = &view.session {
            waits.extend(self.execution(links, snap));
        }
        if view.quota_blocked && view.session.is_none() {
            waits.push(self.wait("blocked", "quota", None));
        }
        match view.phase {
            Phase::Starting => {
                waits.push(self.wait("startup", "starting", view.attempt.started_ms));
            }
            Phase::Held => waits.push(self.wait("blocked", "chat_held", None)),
            Phase::Stopped | Phase::NotStarted if view.waiting > 0 => {
                waits.push(self.wait("blocked", "chat_not_running", None));
            }
            Phase::Live | Phase::Asleep | Phase::Stopped | Phase::NotStarted => {}
        }
        waits
    }

    pub(in crate::hub) fn relays(self, rows: Vec<RelayWait>, show_route: bool) -> Vec<Wait> {
        rows.into_iter()
            .map(|r| {
                let mut wait = self.wait(&r.phase, &r.reason, Some(r.since_ms));
                if show_route && let Some(message) = r.message {
                    wait.reference = Some(format!("{}:{}/{message}", r.relay, r.room));
                }
                wait.relay = Some(r.relay);
                wait.count = r.count;
                wait
            })
            .collect()
    }
}
