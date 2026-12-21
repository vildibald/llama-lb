use std::sync::{Mutex, PoisonError};

use serde::Serialize;

use crate::db::now_ms;

/// Whether a backend answers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    /// Not checked yet. Gets requests, so that a restart does not interrupt service.
    #[default]
    Unknown,
    Up,
    Down,
}

/// What is known about a backend's health. Times are Unix milliseconds.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Health {
    pub state: State,
    /// The last successful check.
    pub last_seen: Option<i64>,
    pub down_since: Option<i64>,
    pub last_error: Option<String>,
}

#[derive(Debug, Default)]
pub struct HealthCell(Mutex<Health>);

impl HealthCell {
    pub fn get(&self) -> Health {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn is_down(&self) -> bool {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).state == State::Down
    }

    /// Records the result of a check and tells whether the state changed.
    pub fn set(&self, result: &Result<(), String>) -> bool {
        let now = now_ms();
        let mut health = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let before = health.state;
        match result {
            Ok(()) => {
                *health = Health {
                    state: State::Up,
                    last_seen: Some(now),
                    down_since: None,
                    last_error: None,
                }
            }
            Err(error) => {
                health.state = State::Down;
                health.down_since.get_or_insert(now);
                health.last_error = Some(error.clone());
            }
        }
        health.state != before
    }
}
