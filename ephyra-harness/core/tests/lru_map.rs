//! `omnigraph_core::handle_cache::LruMap` against a reference LRU.
//! Sources: the doc comments in `crates/omnigraph-core/src/handle_cache.rs` (`retain` keeps
//! recency order, `pop_oldest` removes the least recently used, `demote` moves a held entry
//! to the eviction front and changes nothing for an absent key).

use ephyra::{gens, Arbitrary};
use omnigraph_core::handle_cache::LruMap;

#[derive(Clone, Debug, Arbitrary)]
enum Op {
    Get(#[ephyra(gen = gens::int(0u8..=7))] u8),
    GetMut(#[ephyra(gen = gens::int(0u8..=7))] u8, #[ephyra(gen = gens::int(0u32..=99))] u32),
    Insert(#[ephyra(gen = gens::int(0u8..=7))] u8, #[ephyra(gen = gens::int(0u32..=99))] u32),
    Touch(#[ephyra(gen = gens::int(0u8..=7))] u8),
    Demote(#[ephyra(gen = gens::int(0u8..=7))] u8),
    PopOldest,
    /// Keep keys whose bit is set in the mask.
    Retain(#[ephyra(gen = gens::int(0u8..=255))] u8),
    InvalidateAll,
}

#[derive(Clone, Debug, Arbitrary)]
struct Case {
    #[ephyra(gen = gens::int(0usize..=5))]
    cap: usize,
    #[ephyra(gen = gens::vec(ephyra::any::<Op>()).len(0..=40))]
    ops: Vec<Op>,
}

/// Reference: a vector ordered oldest first.
#[derive(Default, Debug)]
struct Model {
    order: Vec<(u8, u32)>,
}
impl Model {
    fn pos(&self, k: u8) -> Option<usize> {
        self.order.iter().position(|(key, _)| *key == k)
    }
    fn promote(&mut self, k: u8) {
        if let Some(i) = self.pos(k) {
            let e = self.order.remove(i);
            self.order.push(e);
        }
    }
}

#[ephyra::test(tests = 20000)]
fn lru_map_matches_a_reference_lru(case: Case) {
    let mut lru: LruMap<u8, u32> = LruMap::new(case.cap);
    let mut m = Model::default();
    for (step, op) in case.ops.iter().enumerate() {
        match *op {
            Op::Get(k) => {
                let want = m.pos(k).map(|i| m.order[i].1);
                assert_eq!(lru.get(&k).copied(), want, "step {step} {op:?}");
                m.promote(k);
            }
            Op::GetMut(k, v) => {
                let got = lru.get_mut(&k).map(|slot| {
                    *slot = v;
                });
                assert_eq!(got.is_some(), m.pos(k).is_some(), "step {step} {op:?}");
                if let Some(i) = m.pos(k) {
                    m.order[i].1 = v;
                }
                m.promote(k);
            }
            Op::Insert(k, v) => {
                lru.insert(k, v);
                if let Some(i) = m.pos(k) {
                    m.order.remove(i);
                }
                m.order.push((k, v));
                while m.order.len() > case.cap {
                    m.order.remove(0);
                }
            }
            Op::Touch(k) => {
                // Callers touch only held keys; touching an absent key leaves a recency
                // entry with no value (only `#[cfg(test)]` code does that).
                if m.pos(k).is_none() {
                    continue;
                }
                lru.touch(k);
                m.promote(k);
            }
            Op::Demote(k) => {
                lru.demote(&k);
                if let Some(i) = m.pos(k) {
                    let e = m.order.remove(i);
                    m.order.insert(0, e);
                }
            }
            Op::PopOldest => {
                let want = if m.order.is_empty() { None } else { Some(m.order.remove(0)) };
                assert_eq!(lru.pop_oldest(), want, "step {step} {op:?}");
            }
            Op::Retain(mask) => {
                lru.retain(|k| mask & (1 << k) != 0);
                m.order.retain(|(k, _)| mask & (1 << k) != 0);
            }
            Op::InvalidateAll => {
                lru.invalidate_all();
                m.order.clear();
            }
        }
        assert_eq!(lru.len(), m.order.len(), "step {step} {op:?}: len");
        let keys: Vec<u8> = m.order.iter().map(|(k, _)| *k).collect();
        assert_eq!(lru.keys_by_recency(), keys, "step {step} {op:?}: recency order");
    }
}
