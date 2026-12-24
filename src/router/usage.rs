//! Which API key holds how many slots, now and over time.

use std::{
    collections::{BTreeMap, HashMap},
    sync::{
        Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
};

use crate::db::{MINUTE_MS, SlotMinute, minute_of};

/// Who holds a slot, and where.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Holder {
    pub api_key_id: String,
    pub backend_id: String,
    /// The model that serves the request, which is another than the requested one after a fallback.
    pub model: String,
}

#[derive(Debug, Default)]
pub struct Usage {
    held: Mutex<HashMap<Holder, Held>>,
    /// One entry per slot in use, with the prompt tokens known so far.
    slots: Mutex<HashMap<u64, (Holder, Option<u32>)>>,
    next_slot: AtomicU64,
}

/// The slots of one holder.
#[derive(Debug, Default)]
struct Held {
    in_flight: u32,
    /// Up to when the time of the held slots has been counted.
    counted_to: i64,
    minutes: BTreeMap<i64, Minute>,
}

#[derive(Debug, Default)]
struct Minute {
    slot_ms: i64,
    peak: u32,
    requests: u32,
}

impl Usage {
    /// Times are Unix milliseconds. Returns the id of the new slot.
    pub fn acquire(&self, holder: &Holder, now: i64) -> u64 {
        let id = self.next_slot.fetch_add(1, Ordering::Relaxed);
        self.slots
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id, (holder.clone(), None));
        let mut all = self.lock();
        let held = all.entry(holder.clone()).or_default();
        held.count_to(now);
        held.in_flight += 1;
        let in_flight = held.in_flight;
        let minute = held.minutes.entry(minute_of(now)).or_default();
        minute.requests += 1;
        minute.peak = minute.peak.max(in_flight);
        drop(all);
        id
    }

    pub fn release(&self, holder: &Holder, id: u64, now: i64) {
        self.slots
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&id);
        if let Some(held) = self.lock().get_mut(holder) {
            held.count_to(now);
            held.in_flight = held.in_flight.saturating_sub(1);
        }
    }

    /// Notes the prompt tokens of a slot as soon as they are known.
    pub fn note_prompt_tokens(&self, id: u64, prompt_tokens: u32) {
        if let Some(slot) = self
            .slots
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_mut(&id)
        {
            slot.1 = Some(prompt_tokens);
        }
    }

    /// The slots in use right now, with the prompt tokens known for each.
    pub fn live_slots(&self) -> Vec<(Holder, Option<u32>)> {
        let mut live: Vec<_> = self
            .slots
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .cloned()
            .collect();
        live.sort_unstable();
        live
    }

    /// Slots in use right now, by holder.
    pub fn live(&self) -> Vec<(Holder, u32)> {
        let mut live: Vec<_> = self
            .lock()
            .iter()
            .filter(|(_, held)| held.in_flight > 0)
            .map(|(holder, held)| (holder.clone(), held.in_flight))
            .collect();
        live.sort_unstable();
        live
    }

    /// Takes out the minutes that ended before `now`, or all of them with `current`.
    pub fn take(&self, now: i64, current: bool) -> Vec<SlotMinute> {
        let mut rows = Vec::new();
        let mut all = self.lock();
        all.retain(|holder, held| {
            held.count_to(now);
            let rest = if current {
                BTreeMap::new()
            } else {
                held.minutes.split_off(&minute_of(now))
            };
            let done = std::mem::replace(&mut held.minutes, rest);
            rows.extend(done.into_iter().map(|(minute, used)| SlotMinute {
                api_key_id: holder.api_key_id.clone(),
                backend_id: holder.backend_id.clone(),
                model: holder.model.clone(),
                minute,
                slot_ms: used.slot_ms,
                peak: used.peak.into(),
                requests: used.requests.into(),
            }));
            held.in_flight > 0 || !held.minutes.is_empty()
        });
        drop(all);
        rows
    }

    /// Puts back minutes that could not be saved.
    pub fn restore(&self, rows: Vec<SlotMinute>) {
        let mut all = self.lock();
        for row in rows {
            let holder = Holder {
                api_key_id: row.api_key_id,
                backend_id: row.backend_id,
                model: row.model,
            };
            let held = all.entry(holder).or_default();
            let minute = held.minutes.entry(row.minute).or_default();
            minute.slot_ms += row.slot_ms;
            minute.peak = minute.peak.max(u32::try_from(row.peak).unwrap_or(0));
            minute.requests += u32::try_from(row.requests).unwrap_or(0);
        }
        drop(all);
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<Holder, Held>> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Held {
    /// Counts the time since the last call, each minute separately.
    fn count_to(&mut self, now: i64) {
        // The clock may have been set back.
        let mut from = self.counted_to.min(now);
        self.counted_to = now;
        if self.in_flight == 0 {
            return;
        }
        while from < now {
            let minute = minute_of(from);
            let to = now.min(minute + MINUTE_MS);
            let used = self.minutes.entry(minute).or_default();
            used.slot_ms += (to - from) * i64::from(self.in_flight);
            used.peak = used.peak.max(self.in_flight);
            from = to;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const M: i64 = MINUTE_MS;

    fn holder(key: &str) -> Holder {
        Holder {
            api_key_id: key.into(),
            backend_id: "a1".into(),
            model: "model-a".into(),
        }
    }

    /// Minute, slot time, peak and requests.
    fn numbers(rows: &[SlotMinute]) -> Vec<(i64, i64, i64, i64)> {
        rows.iter()
            .map(|r| (r.minute, r.slot_ms, r.peak, r.requests))
            .collect()
    }

    #[test]
    fn a_long_request_is_split_over_its_minutes() {
        let usage = Usage::default();
        // From half past minute 1 to the end of minute 3: 150 seconds.
        let id = usage.acquire(&holder("a"), M + M / 2);
        usage.release(&holder("a"), id, 4 * M);
        let rows = usage.take(4 * M + 5, false);
        assert_eq!(
            numbers(&rows),
            [(M, M / 2, 1, 1), (2 * M, M, 1, 0), (3 * M, M, 1, 0)]
        );
        assert_eq!(rows.iter().map(|r| r.slot_ms).sum::<i64>(), 150_000);
        assert_eq!(usage.take(5 * M, true), []);
    }

    #[test]
    fn a_running_request_is_reported_minute_by_minute() {
        let usage = Usage::default();
        let first = usage.acquire(&holder("a"), 0);
        let _second = usage.acquire(&holder("a"), 1000);
        // The flush comes a little late, which must not move time between minutes.
        assert_eq!(
            numbers(&usage.take(M + 700, false)),
            [(0, 2 * M - 1000, 2, 2)]
        );
        usage.release(&holder("a"), first, M + 1000);
        assert_eq!(numbers(&usage.take(2 * M, false)), [(M, M + 1000, 2, 0)]);
        assert_eq!(numbers(&usage.take(2 * M + 10, true)), [(2 * M, 10, 1, 0)]);
        assert_eq!(usage.live(), [(holder("a"), 1)]);
    }

    #[test]
    fn keys_are_counted_separately() {
        let usage = Usage::default();
        let mut ids = Vec::new();
        for key in ["a", "b", "a"] {
            ids.push(usage.acquire(&holder(key), 0));
        }
        assert_eq!(usage.live(), [(holder("a"), 2), (holder("b"), 1)]);
        usage.release(&holder("a"), ids[0], 10);
        usage.release(&holder("a"), ids[2], 10);
        assert_eq!(usage.live(), [(holder("b"), 1)]);
        let rows = usage.take(M, false);
        assert_eq!(rows.iter().map(|r| r.slot_ms).sum::<i64>(), 20 + M);
    }

    #[test]
    fn live_slots_track_prompt_tokens_until_release() {
        let usage = Usage::default();
        let first = usage.acquire(&holder("a"), 0);
        let _second = usage.acquire(&holder("b"), 0);
        assert_eq!(
            usage.live_slots(),
            [(holder("a"), None), (holder("b"), None)]
        );
        usage.note_prompt_tokens(first, 1234);
        assert_eq!(
            usage.live_slots(),
            [(holder("a"), Some(1234)), (holder("b"), None)]
        );
        usage.release(&holder("a"), first, 10);
        assert_eq!(usage.live_slots(), [(holder("b"), None)]);
    }

    #[test]
    fn minutes_that_were_not_saved_are_not_lost() {
        let usage = Usage::default();
        let id = usage.acquire(&holder("a"), 0);
        usage.release(&holder("a"), id, 500);
        let rows = usage.take(M, false);
        usage.restore(rows.clone());
        assert_eq!(usage.take(2 * M, false), rows);
    }

    #[test]
    fn a_clock_set_back_does_not_count_negative_time() {
        let usage = Usage::default();
        let id = usage.acquire(&holder("a"), 5000);
        usage.release(&holder("a"), id, 1000);
        assert_eq!(numbers(&usage.take(M, false)), [(0, 0, 1, 1)]);
    }
}
