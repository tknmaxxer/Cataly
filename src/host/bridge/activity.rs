//! Timing evidence for status, never a completion signal. Keep call IDs only while running.

use std::collections::HashMap;

use serde_json::Value;

use crate::sys::now_ms;

#[derive(Default)]
pub(super) struct Activity {
    model: Option<i64>,
    tools: HashMap<String, i64>,
}

#[derive(Clone, Copy)]
pub(crate) enum Execution {
    Model(i64),
    Tools { oldest: i64, count: usize },
}

impl Activity {
    pub(super) fn observe(&mut self, event: &Value) {
        let call = || {
            event
                .get("call")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty() && s.len() <= 256)
        };
        match event.get("kind").and_then(Value::as_str) {
            Some("turn_start") => {
                self.tools.clear();
                self.model = Some(now_ms());
            }
            Some("message_end") if event["role"] == "assistant" => self.model = None,
            Some("tool_execution_start") => {
                self.model = None;
                if let Some(id) = call()
                    && self.tools.len() < 128
                {
                    self.tools.entry(id.to_owned()).or_insert_with(now_ms);
                }
            }
            Some("tool_execution_end") => {
                if let Some(id) = call() {
                    self.tools.remove(id);
                }
            }
            Some(
                "dropped" | "snapshot" | "turn_end" | "agent_start" | "agent_end"
                | "session_shutdown",
            ) => *self = Self::default(),
            _ => {}
        }
    }

    pub(super) fn current(&self) -> Option<Execution> {
        if let Some(&oldest) = self.tools.values().min() {
            Some(Execution::Tools {
                oldest,
                count: self.tools.len(),
            })
        } else {
            self.model.map(Execution::Model)
        }
    }
}
