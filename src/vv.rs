//! Version vectors: one counter per device that changed a file.
//!
//! A device that changes a file sets its own counter to `max(counter + 1, now in seconds)`, as
//! Syncthing does, so a device whose index was rebuilt still produces versions newer than its old ones.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::ids::ShortId;

/// How two versions relate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Order {
    Equal,
    /// The left side has seen everything the right side has, and more.
    Newer,
    /// The right side has seen everything the left side has, and more.
    Older,
    /// Each side has changes the other has not seen: a conflict, unless the contents are equal.
    Concurrent,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionVector(BTreeMap<ShortId, u64>);

impl VersionVector {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, id: ShortId) -> u64 {
        self.0.get(&id).copied().unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn iter(&self) -> impl Iterator<Item = (ShortId, u64)> + '_ {
        self.0.iter().map(|(k, v)| (*k, *v))
    }

    /// Records a change made by `id` at wall-clock time `now_secs`.
    pub fn increment(&mut self, id: ShortId, now_secs: u64) {
        let c = self.0.entry(id).or_insert(0);
        // Saturating: a peer can send any counter, and `u64::MAX + 1` must neither panic (debug builds)
        // nor wrap to a small number that every other device sees as older (release builds).
        *c = c.saturating_add(1).max(now_secs);
    }

    /// The smallest vector that has seen both.
    pub fn merge(&self, other: &VersionVector) -> VersionVector {
        let mut out = self.0.clone();
        for (k, v) in &other.0 {
            let e = out.entry(*k).or_insert(0);
            *e = (*e).max(*v);
        }
        VersionVector(out)
    }

    pub fn compare(&self, other: &VersionVector) -> Order {
        let mut greater = false;
        let mut less = false;
        for k in self.0.keys().chain(other.0.keys()) {
            let (a, b) = (self.get(*k), other.get(*k));
            if a > b {
                greater = true;
            } else if a < b {
                less = true;
            }
        }
        match (greater, less) {
            (false, false) => Order::Equal,
            (true, false) => Order::Newer,
            (false, true) => Order::Older,
            (true, true) => Order::Concurrent,
        }
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        postcard::to_stdvec(self).expect("version vectors always serialise")
    }

    pub fn from_bytes(bytes: &[u8]) -> Option<VersionVector> {
        postcard::from_bytes(bytes).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vv(pairs: &[(u64, u64)]) -> VersionVector {
        VersionVector(pairs.iter().copied().collect())
    }

    #[test]
    fn compare_covers_all_orders() {
        assert_eq!(vv(&[]).compare(&vv(&[])), Order::Equal);
        assert_eq!(vv(&[(1, 2)]).compare(&vv(&[(1, 2)])), Order::Equal);
        assert_eq!(vv(&[(1, 3)]).compare(&vv(&[(1, 2)])), Order::Newer);
        assert_eq!(vv(&[(1, 2)]).compare(&vv(&[(1, 2), (2, 1)])), Order::Older);
        assert_eq!(vv(&[(1, 3)]).compare(&vv(&[(1, 2), (2, 1)])), Order::Concurrent);
        assert_eq!(vv(&[(1, 1)]).compare(&vv(&[])), Order::Newer);
        // A zero counter is the same as a missing one.
        assert_eq!(vv(&[(1, 1), (2, 0)]).compare(&vv(&[(1, 1)])), Order::Equal);
    }

    #[test]
    fn merge_dominates_both_sides() {
        let a = vv(&[(1, 3), (2, 1)]);
        let b = vv(&[(1, 2), (3, 5)]);
        let m = a.merge(&b);
        assert_eq!(m, vv(&[(1, 3), (2, 1), (3, 5)]));
        assert!(matches!(m.compare(&a), Order::Newer));
        assert!(matches!(m.compare(&b), Order::Newer));
        assert_eq!(a.merge(&a), a);
    }

    #[test]
    fn increment_uses_wall_clock_floor() {
        let mut v = VersionVector::new();
        v.increment(9, 0);
        assert_eq!(v.get(9), 1);
        v.increment(9, 0);
        assert_eq!(v.get(9), 2);
        v.increment(9, 1_000);
        assert_eq!(v.get(9), 1_000);
        v.increment(9, 10);
        assert_eq!(v.get(9), 1_001, "never goes backwards");
        // A counter a peer pushed to the top stays there instead of overflowing.
        let mut top = vv(&[(9, u64::MAX)]);
        top.increment(9, 5);
        assert_eq!(top.get(9), u64::MAX);
    }

    #[test]
    fn concurrent_edits_then_merge_and_increment_is_newer_than_both() {
        let base = vv(&[(1, 1)]);
        let mut a = base.clone();
        a.increment(1, 0);
        let mut b = base.clone();
        b.increment(2, 0);
        assert_eq!(a.compare(&b), Order::Concurrent);
        let mut resolved = a.merge(&b);
        resolved.increment(1, 0);
        assert_eq!(resolved.compare(&a), Order::Newer);
        assert_eq!(resolved.compare(&b), Order::Newer);
    }

    #[test]
    fn bytes_round_trip_and_garbage_is_refused() {
        let a = vv(&[(u64::MAX, 7), (0, 1)]);
        assert_eq!(VersionVector::from_bytes(&a.to_bytes()), Some(a));
        assert_eq!(VersionVector::from_bytes(&[0xff, 0xff, 0xff]), None);
    }
}
