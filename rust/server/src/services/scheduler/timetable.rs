//! When each schedule and the retention are due next. Pure: every function gets the time it works at, so the rules of
//! APScheduler's interval triggers that the earlier Python implementation relied on can be tested without a clock.
//!
//! A slot is due at `next` and then every `every` after that. A slot that is late runs once, not once per interval it
//! missed (APScheduler's `coalesce`), and its next time is the first one on its grid after now. A slot that was moved
//! (a retry) continues from where it was moved to, as APScheduler's interval trigger counts from the last run.

use crate::moment::Stamp;
use std::collections::HashMap;
use time::Duration;

/// A repeating time must advance: a zero or negative interval would make every time "late".
const SHORTEST: Duration = Duration::milliseconds(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Slot {
    every: Duration,
    next: Stamp,
}

impl Slot {
    fn new(every: Duration, next: Stamp) -> Self {
        Self { every: every.max(SHORTEST), next }
    }

    /// If the slot is due at `now`: moves it to its next time and says so.
    fn take(&mut self, now: Stamp) -> bool {
        if self.next > now {
            return false;
        }
        // The latest time of the grid that is not after now is the run; the next one is after now.
        let every = self.every.whole_nanoseconds();
        let missed = (now - self.next).whole_nanoseconds() / every;
        let latest = self.next.checked_add(Duration::nanoseconds_i128(missed * every)).unwrap_or(now);
        self.next = latest.checked_add(self.every).unwrap_or(now);
        true
    }
}

/// When a schedule is due next: one interval after its last success, and right away if it never succeeded or is
/// overdue (an overdue schedule runs once, not once per interval it missed).
pub fn next_run(last_run: Option<Stamp>, every: Duration, now: Stamp) -> Stamp {
    last_run.and_then(|last| last.checked_add(every)).map_or(now, |due| due.max(now))
}

/// An enabled schedule as the timetable needs to know it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wanted {
    pub id: String,
    pub every: Duration,
    pub last_run: Option<Stamp>,
}

#[derive(Debug, Default)]
pub struct Timetable {
    schedules: HashMap<String, Slot>,
    retention: Option<Slot>,
    /// Retention found a fetch running and tries again at this time.
    retention_retry: Option<Stamp>,
}

impl Timetable {
    /// Makes the timetable follow the enabled schedules. One whose interval did not change keeps its timing, so
    /// changing its name or tenants does not make it run again.
    pub fn reload(&mut self, wanted: &[Wanted], now: Stamp) {
        self.schedules.retain(|id, _| wanted.iter().any(|w| w.id == *id));
        for schedule in wanted {
            let every = schedule.every.max(SHORTEST);
            if self.schedules.get(&schedule.id).is_some_and(|slot| slot.every == every) {
                continue;
            }
            let next = next_run(schedule.last_run, every, now);
            self.schedules.insert(schedule.id.clone(), Slot::new(every, next));
        }
    }

    /// When each enabled schedule runs next, by schedule id.
    pub fn next_runs(&self) -> HashMap<String, Stamp> {
        self.schedules.iter().map(|(id, slot)| (id.clone(), slot.next)).collect()
    }

    /// The schedules that are due at `now`, earliest first; each moves on to its next time.
    pub fn take_due_schedules(&mut self, now: Stamp) -> Vec<String> {
        let mut due: Vec<(Stamp, String)> = Vec::new();
        for (id, slot) in &mut self.schedules {
            let was = slot.next;
            if slot.take(now) {
                due.push((was, id.clone()));
            }
        }
        due.sort();
        due.into_iter().map(|(_, id)| id).collect()
    }

    /// Makes a schedule due at `at`, unless it is due earlier anyway (a due schedule that found a fetch running).
    pub fn retry_schedule(&mut self, id: &str, at: Stamp) {
        if let Some(slot) = self.schedules.get_mut(id) {
            slot.next = slot.next.min(at);
        }
    }

    /// Turns retention on (first due now, then every `every`) or off.
    pub fn set_retention(&mut self, every: Option<Duration>, now: Stamp) {
        self.retention = every.map(|every| Slot::new(every, now));
        self.retention_retry = None;
    }

    /// Whether retention is due at `now`, by its interval or because it was asked to try again.
    pub fn take_retention_due(&mut self, now: Stamp) -> bool {
        let by_interval = self.retention.as_mut().is_some_and(|slot| slot.take(now));
        let retry_due = self.retention_retry.is_some_and(|at| at <= now);
        if retry_due {
            self.retention_retry = None;
        }
        by_interval || retry_due
    }

    /// Retention tries again at `at` (in addition to its interval).
    pub fn retry_retention(&mut self, at: Stamp) {
        self.retention_retry = Some(at);
    }

    /// The earliest time anything is due.
    pub fn next_due(&self) -> Option<Stamp> {
        let schedules = self.schedules.values().map(|slot| slot.next);
        schedules.chain(self.retention.map(|slot| slot.next)).chain(self.retention_retry).min()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::moment::to_datetime;

    fn at(text: &str) -> Stamp {
        to_datetime(text, false).unwrap()
    }

    fn minutes(count: i64) -> Duration {
        Duration::minutes(count)
    }

    const NOON: &str = "2026-01-15 12:00:00";

    fn wanted(id: &str, every: i64, last_run: Option<&str>) -> Wanted {
        Wanted { id: id.into(), every: minutes(every), last_run: last_run.map(at) }
    }

    fn next_of(table: &Timetable, id: &str) -> Option<Stamp> {
        table.next_runs().get(id).copied()
    }

    // ── when a schedule is due ──

    #[test]
    fn a_schedule_is_due_one_interval_after_its_last_success() {
        let now = at(NOON);
        assert_eq!(next_run(None, minutes(15), now), now, "never ran: right away");
        assert_eq!(next_run(Some(at("2026-01-15 11:50:00")), minutes(15), now), at("2026-01-15 12:05:00"));
        assert_eq!(next_run(Some(at("2026-01-15 11:45:00")), minutes(15), now), now, "exactly due");
        assert_eq!(next_run(Some(at("2026-01-15 09:00:00")), minutes(15), now), now, "overdue: right away, once");
        assert_eq!(next_run(Some(at("2026-01-15 13:00:00")), minutes(15), now), at("2026-01-15 13:15:00"));
    }

    #[test]
    fn the_timetable_follows_the_enabled_schedules() {
        let mut table = Timetable::default();
        let now = at(NOON);
        table.reload(&[wanted("new", 15, None), wanted("ran", 15, Some("2026-01-15 11:50:00"))], now);
        assert_eq!(next_of(&table, "new"), Some(now));
        assert_eq!(next_of(&table, "ran"), Some(at("2026-01-15 12:05:00")));
        assert_eq!(table.next_runs().len(), 2);
        table.reload(&[wanted("ran", 15, Some("2026-01-15 11:50:00"))], now);
        assert_eq!(next_of(&table, "new"), None, "a schedule that is no longer wanted is dropped");
        assert_eq!(table.next_runs().len(), 1);
    }

    #[test]
    fn a_schedule_whose_interval_did_not_change_keeps_its_timing() {
        let mut table = Timetable::default();
        table.reload(&[wanted("s", 15, Some("2026-01-15 11:50:00"))], at(NOON));
        // Later, with a newer last run and another name: the same time.
        table.reload(&[wanted("s", 15, Some("2026-01-15 12:02:00"))], at("2026-01-15 12:03:00"));
        assert_eq!(next_of(&table, "s"), Some(at("2026-01-15 12:05:00")));
        // A new interval is counted from the last run again.
        table.reload(&[wanted("s", 60, Some("2026-01-15 12:02:00"))], at("2026-01-15 12:03:00"));
        assert_eq!(next_of(&table, "s"), Some(at("2026-01-15 13:02:00")));
    }

    #[test]
    fn a_schedule_enabled_again_is_counted_from_its_last_run() {
        let mut table = Timetable::default();
        table.reload(&[wanted("s", 15, None)], at(NOON));
        table.reload(&[], at(NOON));
        table.reload(&[wanted("s", 15, Some("2026-01-15 12:01:00"))], at("2026-01-15 12:10:00"));
        assert_eq!(next_of(&table, "s"), Some(at("2026-01-15 12:16:00")));
    }

    // ── taking what is due ──

    #[test]
    fn what_is_due_is_taken_once_and_moves_one_interval_on() {
        let mut table = Timetable::default();
        table.reload(&[wanted("s", 15, Some("2026-01-15 11:50:00"))], at(NOON));
        assert!(table.take_due_schedules(at("2026-01-15 12:04:59")).is_empty());
        assert_eq!(table.take_due_schedules(at("2026-01-15 12:05:00")), ["s"]);
        assert_eq!(next_of(&table, "s"), Some(at("2026-01-15 12:20:00")));
        assert!(table.take_due_schedules(at("2026-01-15 12:05:00")).is_empty(), "not twice");
    }

    #[test]
    fn a_late_schedule_runs_once_and_continues_on_its_grid() {
        let mut table = Timetable::default();
        table.reload(&[wanted("s", 15, None)], at(NOON)); // due 12:00, grid 12:15, 12:30, ...
        // The app slept for two hours.
        assert_eq!(table.take_due_schedules(at("2026-01-15 14:07:00")), ["s"]);
        assert_eq!(next_of(&table, "s"), Some(at("2026-01-15 14:15:00")));
        // A jump far into the future does not loop through every missed interval.
        assert_eq!(table.take_due_schedules(at("2026-03-15 14:07:00")), ["s"]);
        assert_eq!(next_of(&table, "s"), Some(at("2026-03-15 14:15:00")));
    }

    #[test]
    fn what_is_due_comes_earliest_first() {
        let mut table = Timetable::default();
        let wants = [
            wanted("c", 15, Some("2026-01-15 11:50:00")),
            wanted("b", 15, Some("2026-01-15 11:40:00")),
            wanted("a", 15, Some("2026-01-15 11:50:00")),
        ];
        table.reload(&wants, at("2026-01-15 11:55:00"));
        assert_eq!(table.take_due_schedules(at("2026-01-15 13:00:00")), ["b", "a", "c"]);
    }

    #[test]
    fn a_retry_makes_a_schedule_due_sooner_but_never_later() {
        let mut table = Timetable::default();
        table.reload(&[wanted("s", 15, None)], at(NOON));
        assert_eq!(table.take_due_schedules(at(NOON)), ["s"]); // next: 12:15
        table.retry_schedule("s", at("2026-01-15 12:01:00"));
        assert_eq!(next_of(&table, "s"), Some(at("2026-01-15 12:01:00")));
        table.retry_schedule("s", at("2026-01-15 12:10:00"));
        assert_eq!(next_of(&table, "s"), Some(at("2026-01-15 12:01:00")), "not later");
        table.retry_schedule("gone", at("2026-01-15 12:01:00")); // a schedule that left meanwhile
        assert_eq!(table.next_runs().len(), 1);
        // The retry counts as the run: the schedule continues one interval after it.
        assert_eq!(table.take_due_schedules(at("2026-01-15 12:01:00")), ["s"]);
        assert_eq!(next_of(&table, "s"), Some(at("2026-01-15 12:16:00")));
    }

    #[test]
    fn an_interval_cannot_be_zero() {
        let mut table = Timetable::default();
        table.reload(&[Wanted { id: "s".into(), every: Duration::ZERO, last_run: None }], at(NOON));
        assert_eq!(table.take_due_schedules(at(NOON)), ["s"]);
        assert!(next_of(&table, "s").unwrap() > at(NOON));
        table.set_retention(Some(Duration::seconds(-5)), at(NOON));
        assert!(table.take_retention_due(at(NOON)));
        assert!(!table.take_retention_due(at(NOON)));
    }

    // ── retention ──

    #[test]
    fn retention_is_due_at_the_start_and_then_every_interval() {
        let mut table = Timetable::default();
        assert!(!table.take_retention_due(at(NOON)), "off");
        table.set_retention(Some(Duration::hours(24)), at(NOON));
        assert!(table.take_retention_due(at(NOON)));
        assert!(!table.take_retention_due(at("2026-01-16 11:59:59")));
        assert!(table.take_retention_due(at("2026-01-16 12:00:00")));
        assert_eq!(table.next_due(), Some(at("2026-01-17 12:00:00")));
        table.set_retention(None, at(NOON));
        assert!(!table.take_retention_due(at("2026-02-01 12:00:00")), "off again");
        assert_eq!(table.next_due(), None);
    }

    #[test]
    fn retention_that_is_asked_to_try_again_does_so_once_in_addition_to_its_interval() {
        let mut table = Timetable::default();
        table.set_retention(Some(Duration::hours(24)), at(NOON));
        assert!(table.take_retention_due(at(NOON)));
        table.retry_retention(at("2026-01-15 12:05:00"));
        assert_eq!(table.next_due(), Some(at("2026-01-15 12:05:00")));
        assert!(!table.take_retention_due(at("2026-01-15 12:04:59")));
        assert!(table.take_retention_due(at("2026-01-15 12:05:00")));
        assert!(!table.take_retention_due(at("2026-01-15 12:05:00")), "once");
        assert_eq!(table.next_due(), Some(at("2026-01-16 12:00:00")));
        // Asked twice, the later request replaces the earlier one.
        table.retry_retention(at("2026-01-15 13:00:00"));
        table.retry_retention(at("2026-01-15 13:10:00"));
        assert!(!table.take_retention_due(at("2026-01-15 13:05:00")));
        assert!(table.take_retention_due(at("2026-01-15 13:10:00")));
        // Both reasons at once are one run.
        table.retry_retention(at("2026-01-16 12:00:00"));
        assert!(table.take_retention_due(at("2026-01-16 12:00:00")));
        assert!(!table.take_retention_due(at("2026-01-16 12:00:00")));
    }

    #[test]
    fn the_next_time_anything_is_due() {
        let mut table = Timetable::default();
        assert_eq!(table.next_due(), None);
        table.reload(&[wanted("s", 15, Some("2026-01-15 11:50:00"))], at(NOON));
        assert_eq!(table.next_due(), Some(at("2026-01-15 12:05:00")));
        table.set_retention(Some(Duration::hours(24)), at(NOON));
        assert_eq!(table.next_due(), Some(at(NOON)));
    }
}
