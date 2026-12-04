//! Temporary blocks for public addresses whose connections keep ending before play with nothing
//! done: a bot-join tool cycling fake accounts, or sockets that never speak. A strike is such a
//! connection; [`STRIKES`] within [`WINDOW`] block the address for [`BLOCK_FOR`], and its new
//! connections are then closed as they are accepted. What it already holds is left alone.

use std::{
    cell::Cell,
    collections::{HashMap, VecDeque},
    net::IpAddr,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

/// Strikes within [`WINDOW`] that block an address.
pub(super) const STRIKES: usize = 8;
pub(super) const WINDOW: Duration = Duration::from_secs(60);
pub(super) const BLOCK_FOR: Duration = Duration::from_secs(600);
/// The most addresses the table keeps: past it, the oldest go, a blocked one last.
pub(super) const TRACKED: usize = 4096;

/// How a connection's serving thread says its end was, or wasn't, worth a strike.
#[derive(Clone, Copy, Default, PartialEq, Debug)]
pub(super) enum Ending {
    /// Judged from how the connection ended: a timeout before play is a strike.
    #[default]
    Unknown,
    /// It got what it came for (a status answer): never a strike, even if it then idles.
    Answered,
    /// It failed in a way a real client doesn't (a login whose session doesn't verify).
    Struck,
}

thread_local! {
    /// How the connection this thread serves ended, as far as its code knows.
    static ENDING: Cell<Ending> = const { Cell::new(Ending::Unknown) };
}

/// The connection this thread serves got its answer: its end is no strike.
pub(super) fn answered() {
    ENDING.set(Ending::Answered);
}

/// The connection this thread serves failed in a way only a bot does: a strike.
pub(super) fn struck() {
    ENDING.set(Ending::Struck);
}

/// Whether a connection that ended before play, with `result`, is a strike.
pub(super) fn ends_in_strike(result: &Result<(), String>) -> bool {
    match ENDING.take() {
        Ending::Answered => false,
        Ending::Struck => true,
        Ending::Unknown => result
            .as_ref()
            .is_err_and(|e| *e == horizon_protocol::Error::timed_out().to_string()),
    }
}

/// The time the table reads: the monotonic clock, set ahead by tests.
#[derive(Default)]
pub(super) struct Clock {
    ahead_ms: AtomicU64,
}

impl Clock {
    pub(super) fn now(&self) -> Instant {
        Instant::now() + Duration::from_millis(self.ahead_ms.load(Ordering::Relaxed))
    }
    #[cfg(test)]
    pub(super) fn advance(&self, by: Duration) {
        self.ahead_ms
            .fetch_add(by.as_millis() as u64, Ordering::Relaxed);
    }
}

#[derive(Default)]
struct Entry {
    /// The strikes within [`WINDOW`] of the last, oldest first.
    strikes: VecDeque<Instant>,
    blocked_until: Option<Instant>,
    /// Connections refused while blocked, since the last report.
    refused: usize,
}

impl Entry {
    fn blocked(&self, now: Instant) -> bool {
        self.blocked_until.is_some_and(|until| now < until)
    }
    fn last(&self) -> Option<Instant> {
        self.strikes.back().copied()
    }
    /// Whether it still says anything: a block, a strike that may count, a refusal to report.
    fn live(&self, now: Instant) -> bool {
        self.blocked(now)
            || self.refused > 0
            || self
                .last()
                .is_some_and(|last| now.saturating_duration_since(last) < WINDOW)
    }
}

/// Strikes and blocks by public address.
#[derive(Default)]
pub(super) struct Guard {
    entries: HashMap<IpAddr, Entry>,
}

impl Guard {
    /// Whether `ip` is blocked at `now`; a refusal is tallied for the minute's report.
    pub(super) fn refuse(&mut self, ip: IpAddr, now: Instant) -> bool {
        match self.entries.get_mut(&ip) {
            Some(entry) if entry.blocked(now) => {
                entry.refused += 1;
                true
            }
            _ => false,
        }
    }

    /// A strike against `ip` at `now`; true when it blocks the address. Strikes of an address
    /// already blocked (its connections from before the block ending) don't lengthen the block.
    pub(super) fn strike(&mut self, ip: IpAddr, now: Instant) -> bool {
        if !self.entries.contains_key(&ip) && self.entries.len() >= TRACKED {
            self.make_room(now);
        }
        let entry = self.entries.entry(ip).or_default();
        if entry.blocked(now) {
            return false;
        }
        entry
            .strikes
            .retain(|&at| now.saturating_duration_since(at) < WINDOW);
        entry.strikes.push_back(now);
        if entry.strikes.len() < STRIKES {
            return false;
        }
        entry.strikes.clear();
        entry.blocked_until = Some(now + BLOCK_FOR);
        true
    }

    /// The table is full: drops what has expired, then the address struck longest ago, one
    /// that is blocked only when all are.
    fn make_room(&mut self, now: Instant) {
        self.entries.retain(|_, entry| entry.live(now));
        if self.entries.len() < TRACKED {
            return;
        }
        let oldest = self
            .entries
            .iter()
            .min_by_key(|(_, entry)| (entry.blocked(now), entry.last()))
            .map(|(&ip, _)| ip);
        if let Some(ip) = oldest {
            self.entries.remove(&ip);
        }
    }

    /// The connections refused since the last call, and from how many addresses.
    pub(super) fn take_refused(&mut self) -> (usize, usize) {
        let mut refused = (0, 0);
        for entry in self.entries.values_mut() {
            if entry.refused > 0 {
                refused.0 += std::mem::take(&mut entry.refused);
                refused.1 += 1;
            }
        }
        refused
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    pub(super) fn strikes(&self, ip: IpAddr) -> usize {
        self.entries.get(&ip).map_or(0, |entry| entry.strikes.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(n: u32) -> IpAddr {
        IpAddr::V4(std::net::Ipv4Addr::from(0xCB00_7100 + n))
    }

    #[test]
    fn eight_strikes_in_a_minute_block_for_ten_minutes() {
        let mut guard = Guard::default();
        let start = Instant::now();
        for n in 0..STRIKES - 1 {
            assert!(!guard.strike(ip(1), start + Duration::from_secs(n as u64)));
        }
        assert!(!guard.refuse(ip(1), start + Duration::from_secs(7)));
        assert!(guard.strike(ip(1), start + Duration::from_secs(7)));
        let blocked = start + Duration::from_secs(7);
        assert!(guard.refuse(ip(1), blocked + BLOCK_FOR - Duration::from_secs(1)));
        assert!(
            !guard.refuse(ip(2), blocked),
            "another address isn't blocked"
        );
        // Strikes of connections from before the block don't lengthen it.
        assert!(!guard.strike(ip(1), blocked + Duration::from_secs(30)));
        assert!(!guard.refuse(ip(1), blocked + BLOCK_FOR));
        // After the block, the count starts over.
        assert!(!guard.strike(ip(1), blocked + BLOCK_FOR));
        assert_eq!(guard.strikes(ip(1)), 1);
    }

    #[test]
    fn strikes_further_apart_than_the_window_dont_block() {
        let mut guard = Guard::default();
        let start = Instant::now();
        for n in 0..STRIKES as u64 * 3 {
            assert!(!guard.strike(ip(1), start + Duration::from_secs(n * 10)));
        }
        assert!(!guard.refuse(ip(1), start + Duration::from_secs(240)));
    }

    #[test]
    fn refusals_are_reported_once() {
        let mut guard = Guard::default();
        let now = Instant::now();
        for a in [1, 2] {
            for _ in 0..STRIKES {
                guard.strike(ip(a), now);
            }
        }
        for a in [1, 1, 1, 2, 3] {
            guard.refuse(ip(a), now);
        }
        assert_eq!(guard.take_refused(), (4, 2));
        assert_eq!(guard.take_refused(), (0, 0));
    }

    #[test]
    fn the_table_is_bounded_and_keeps_blocks_longest() {
        let mut guard = Guard::default();
        let start = Instant::now();
        for _ in 0..STRIKES {
            guard.strike(ip(0), start);
        }
        for n in 1..TRACKED as u32 * 2 {
            guard.strike(ip(n), start + Duration::from_millis(u64::from(n)));
            assert!(guard.len() <= TRACKED);
        }
        assert!(
            guard.refuse(ip(0), start + Duration::from_secs(10)),
            "the block stays"
        );
        assert_eq!(guard.strikes(ip(1)), 0, "the oldest strike went");
        // Once expired, entries go as soon as room is needed.
        let later = start + BLOCK_FOR + WINDOW;
        guard.take_refused();
        guard.strike(ip(u32::MAX >> 9), later);
        assert_eq!(guard.len(), 1);
    }

    #[test]
    fn only_a_timeout_or_a_struck_end_is_a_strike() {
        let timed_out = Err(horizon_protocol::Error::timed_out().to_string());
        let closed = Err(horizon_protocol::Error::end_of_stream().to_string());
        assert!(ends_in_strike(&timed_out));
        assert!(!ends_in_strike(&closed));
        assert!(!ends_in_strike(&Ok(())));
        answered();
        assert!(!ends_in_strike(&timed_out), "a status answer, then idle");
        struck();
        assert!(ends_in_strike(&Ok(())), "a session that didn't verify");
        assert!(
            !ends_in_strike(&Ok(())),
            "taken: the next connection starts unknown"
        );
    }
}
