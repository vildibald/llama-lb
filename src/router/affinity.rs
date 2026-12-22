//! Which backend each session belongs to, so that its prompt cache is used again.

use std::{
    collections::HashMap,
    sync::{Mutex, PoisonError},
    time::Duration,
};

use tokio::time::Instant;

/// How long an unused session is remembered.
const MEMORY: Duration = Duration::from_hours(24);

/// A conversation of a client. Clients choose the ids, so they only count within one API key, and
/// every model has a prompt cache of its own.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Session {
    pub api_key_id: String,
    pub model: String,
    pub id: String,
}

#[derive(Debug)]
struct Home {
    backend_id: String,
    last_used: Instant,
}

impl Home {
    fn is_remembered(&self, now: Instant) -> bool {
        now.duration_since(self.last_used) < MEMORY
    }
}

/// The backends of the sessions, in memory only.
#[derive(Debug, Default)]
pub struct Affinity(Mutex<HashMap<Session, Home>>);

impl Affinity {
    /// The backend a session belongs to. This counts as a use of the session.
    pub fn home(&self, session: &Session, now: Instant) -> Option<String> {
        let mut homes = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let id = homes
            .get_mut(session)
            .filter(|home| home.is_remembered(now))
            .map(|home| {
                home.last_used = now;
                home.backend_id.clone()
            });
        drop(homes);
        id
    }

    /// Makes a backend the home of a session, unless it already has a usable one.
    pub fn settle(
        &self,
        session: &Session,
        backend_id: &str,
        is_usable: impl Fn(&str) -> bool,
        now: Instant,
    ) {
        let mut homes = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if homes
            .get(session)
            .is_some_and(|home| home.is_remembered(now) && is_usable(&home.backend_id))
        {
            return;
        }
        homes.retain(|_, home| home.is_remembered(now));
        let home = Home {
            backend_id: backend_id.to_owned(),
            last_used: now,
        };
        homes.insert(session.clone(), home);
    }

    /// The number of sessions per backend.
    pub fn sessions(&self, now: Instant) -> HashMap<String, u32> {
        let homes = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let mut sessions = HashMap::new();
        for home in homes.values().filter(|home| home.is_remembered(now)) {
            *sessions.entry(home.backend_id.clone()).or_default() += 1;
        }
        drop(homes);
        sessions
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(api_key_id: &str, model: &str, id: &str) -> Session {
        Session {
            api_key_id: api_key_id.into(),
            model: model.into(),
            id: id.into(),
        }
    }

    #[test]
    fn a_session_moves_only_when_its_home_is_not_usable() {
        let (affinity, now) = (Affinity::default(), Instant::now());
        let s = session("laptop", "model-a", "s");
        assert_eq!(affinity.home(&s, now), None);
        affinity.settle(&s, "a1", |_| true, now);
        affinity.settle(&s, "a2", |_| true, now);
        assert_eq!(affinity.home(&s, now).unwrap(), "a1");
        affinity.settle(&s, "a2", |id| id != "a1", now);
        assert_eq!(affinity.home(&s, now).unwrap(), "a2");
    }

    #[test]
    fn the_same_id_of_another_key_or_model_is_another_session() {
        let (affinity, now) = (Affinity::default(), Instant::now());
        affinity.settle(&session("laptop", "model-a", "s"), "a1", |_| true, now);
        for other in [
            session("phone", "model-a", "s"),
            session("laptop", "model-b", "s"),
            session("laptop", "model-a", "t"),
        ] {
            assert_eq!(affinity.home(&other, now), None, "{other:?}");
        }
    }

    #[test]
    fn unused_sessions_are_forgotten() {
        let (affinity, start) = (Affinity::default(), Instant::now());
        let (used, unused) = (session("k", "m", "used"), session("k", "m", "unused"));
        affinity.settle(&used, "a1", |_| true, start);
        affinity.settle(&unused, "a1", |_| true, start);
        assert_eq!(affinity.sessions(start)["a1"], 2);

        assert!(affinity.home(&used, start + MEMORY / 2).is_some());
        let later = start + MEMORY;
        assert_eq!(affinity.sessions(later)["a1"], 1);
        assert_eq!(affinity.home(&unused, later), None);
        assert!(affinity.home(&used, later).is_some());

        // A new session clears the old ones out.
        affinity.settle(&session("k", "m", "new"), "a2", |_| true, later);
        assert_eq!(affinity.0.lock().unwrap().len(), 2);
    }
}
