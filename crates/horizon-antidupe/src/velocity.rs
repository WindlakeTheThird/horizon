use crate::{VelocityConfig, VelocityRule, VelocityScope};
use horizon_core::provenance::{Actor, Location, Minted};
use std::{
    collections::{BTreeSet, HashMap, VecDeque},
    time::Instant,
};

const BUCKET_S: u64 = 10;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Subject {
    Player(u128),
    Chunk(u32, i32, i32),
}

impl Subject {
    fn of(scope: VelocityScope, m: &Minted) -> Option<Self> {
        match (scope, m.actor, m.at) {
            (
                VelocityScope::Player,
                Actor::Player { uuid, .. } | Actor::Command { by: Some(uuid) },
                _,
            ) => Some(Self::Player(uuid)),
            (
                VelocityScope::Chunk,
                _,
                Location::Block {
                    dim,
                    pos: [x, _, z],
                    ..
                },
            ) => Some(Self::Chunk(dim, x.div_euclid(16), z.div_euclid(16))),
            _ => None,
        }
    }
}

type Key = (Subject, usize);

#[derive(Default)]
struct Window {
    // Only nonempty buckets are stored. The front is replaced as buckets expire.
    buckets: VecDeque<(u64, u64)>,
    total: u64,
    touched: u64,
    alerted: Option<u64>,
}

impl Window {
    fn expire(&mut self, oldest: u64) {
        while self
            .buckets
            .front()
            .is_some_and(|&(bucket, _)| bucket < oldest)
        {
            self.total -= self.buckets.pop_front().unwrap().1;
        }
    }
}

pub(crate) struct VelocityTracker {
    start: Instant,
    window_s: u64,
    rules: Vec<VelocityRule>,
    by_item: HashMap<String, Vec<usize>>,
    windows: HashMap<Key, Window>,
    expiry: BTreeSet<(u64, Key)>,
}

impl VelocityTracker {
    pub(crate) fn new(config: &VelocityConfig) -> Self {
        let rules = if config.enabled {
            config.rule.clone()
        } else {
            Vec::new()
        };
        let mut by_item = HashMap::<_, Vec<_>>::new();
        for (index, rule) in rules.iter().enumerate() {
            for item in rule.items.iter().collect::<std::collections::HashSet<_>>() {
                by_item.entry(item.clone()).or_default().push(index);
            }
        }
        Self {
            start: Instant::now(),
            window_s: config.window_s,
            rules,
            by_item,
            windows: HashMap::new(),
            expiry: BTreeSet::new(),
        }
    }

    fn oldest_bucket(&self, now: u64) -> u64 {
        (now / BUCKET_S + 1).saturating_sub(self.window_s.div_ceil(BUCKET_S))
    }

    fn evict(&mut self, now: u64) {
        while self
            .expiry
            .first()
            .is_some_and(|&(touched, _)| touched.saturating_add(self.window_s) <= now)
        {
            let (_, key) = self.expiry.pop_first().unwrap();
            self.windows.remove(&key);
        }
    }

    pub(crate) fn record(&mut self, m: &Minted) -> Vec<String> {
        self.record_at(m, self.start.elapsed().as_secs())
    }

    fn record_at(&mut self, m: &Minted, now: u64) -> Vec<String> {
        self.evict(now);
        let oldest = self.oldest_bucket(now);
        let bucket = now / BUCKET_S;
        let mut alerts = Vec::new();
        for &index in self.by_item.get(m.item.as_ref()).into_iter().flatten() {
            let rule = &self.rules[index];
            if !rule.sources.is_empty()
                && !rule.sources.iter().any(|source| source.matches(m.source))
            {
                continue;
            }
            let Some(subject) = Subject::of(rule.per, m) else {
                continue;
            };
            let key = (subject, index);
            let window = self.windows.entry(key).or_default();
            self.expiry.remove(&(window.touched, key));
            self.expiry.insert((now, key));
            window.touched = now;
            window.expire(oldest);
            if let Some((last, count)) = window.buckets.back_mut()
                && *last == bucket
            {
                *count += u64::from(m.count);
            } else {
                window.buckets.push_back((bucket, u64::from(m.count)));
            }
            window.total += u64::from(m.count);
            if window.total > u64::from(rule.max)
                && window.alerted.is_none_or(|at| now - at >= self.window_s)
            {
                window.alerted = Some(now);
                alerts.push(format!(
                    "{subject:?} rule {} minted {} in {}s (limit {})",
                    index + 1,
                    window.total,
                    self.window_s,
                    rule.max
                ));
            }
        }
        alerts
    }

    pub(crate) fn top(&mut self) -> Vec<String> {
        let now = self.start.elapsed().as_secs();
        self.evict(now);
        let oldest = self.oldest_bucket(now);
        let mut top: Vec<_> = self
            .windows
            .iter_mut()
            .map(|(&key, window)| {
                window.expire(oldest);
                (window.total, key)
            })
            .collect();
        top.sort_unstable_by(|a, b| b.cmp(a));
        top.into_iter()
            .filter(|(count, _)| *count > 0)
            .take(5)
            .map(|(count, (subject, index))| {
                format!(
                    "velocity {subject:?} rule {}: {count}/{}",
                    index + 1,
                    self.rules[index].max
                )
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use horizon_core::provenance::{MintSource, StackId};

    #[test]
    fn provenance_velocity_respects_source_window_and_expiry() {
        let config = VelocityConfig {
            window_s: 20,
            ..VelocityConfig::default()
        };
        let mut tracker = VelocityTracker::new(&config);
        let mut mint = Minted {
            tick: 1,
            id: StackId::NONE,
            item: "minecraft:diamond".into(),
            count: 256,
            source: MintSource::Fishing,
            actor: Actor::Player {
                uuid: 7,
                creative: false,
                op: 0,
            },
            at: Location::Block {
                dim: 0,
                pos: [0, 0, 0],
                slot: 0,
            },
        };
        assert!(tracker.record_at(&mint, 0).is_empty());
        assert!(tracker.windows.is_empty());
        mint.source = MintSource::BlockBreak;
        assert!(tracker.record_at(&mint, 0).is_empty());
        mint.count = 1;
        assert_eq!(tracker.record_at(&mint, 1).len(), 1);
        assert!(tracker.record_at(&mint, 11).is_empty());
        assert!(tracker.record_at(&mint, 20).is_empty());
        mint.count = 257;
        assert_eq!(tracker.record_at(&mint, 21).len(), 1);
        tracker.evict(41);
        assert!(tracker.windows.is_empty());
        assert!(tracker.expiry.is_empty());
    }
}
