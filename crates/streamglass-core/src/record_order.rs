//! Insertion-ordered set of record ids with O(log N) removal.
//!
//! `EngineState::record_order` used to be a `Vec<String>` that every eviction scanned linearly
//! (and shifted). With thousands of retained records and continuous eviction that scan was
//! the dominant cost under the engine lock. This keeps the identical iteration order (oldest
//! insertion first) while making push, remove and contains logarithmic or constant time.

use std::collections::{BTreeMap, HashMap};

/// Ids in insertion order. Iteration yields oldest first, exactly like the `Vec` it replaces.
#[derive(Debug, Clone, Default)]
pub struct RecordOrder {
    next_seq: u64,
    by_seq: BTreeMap<u64, String>,
    seq_of: HashMap<String, u64>,
}

impl RecordOrder {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            next_seq: 0,
            by_seq: BTreeMap::new(),
            seq_of: HashMap::with_capacity(capacity),
        }
    }

    /// Append `id` at the end. An id already present keeps its position.
    pub fn push(&mut self, id: String) {
        if self.seq_of.contains_key(&id) {
            return;
        }
        let seq = self.next_seq;
        self.next_seq += 1;
        self.by_seq.insert(seq, id.clone());
        self.seq_of.insert(id, seq);
    }

    /// Remove `id`, keeping the order of the rest. Returns whether it was present.
    pub fn remove(&mut self, id: &str) -> bool {
        match self.seq_of.remove(id) {
            Some(seq) => {
                self.by_seq.remove(&seq);
                true
            }
            None => false,
        }
    }

    #[must_use]
    pub fn contains(&self, id: &str) -> bool {
        self.seq_of.contains_key(id)
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.by_seq.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.by_seq.is_empty()
    }

    pub fn clear(&mut self) {
        self.by_seq.clear();
        self.seq_of.clear();
        self.next_seq = 0;
    }

    /// Ids oldest first.
    pub fn iter(&self) -> impl DoubleEndedIterator<Item = &String> + ExactSizeIterator {
        self.by_seq.values()
    }

    #[must_use]
    pub fn to_vec(&self) -> Vec<String> {
        self.iter().cloned().collect()
    }
}

impl<'a> IntoIterator for &'a RecordOrder {
    type Item = &'a String;
    type IntoIter = std::collections::btree_map::Values<'a, u64, String>;

    fn into_iter(self) -> Self::IntoIter {
        self.by_seq.values()
    }
}

impl From<Vec<String>> for RecordOrder {
    fn from(ids: Vec<String>) -> Self {
        let mut order = Self::with_capacity(ids.len());
        for id in ids {
            order.push(id);
        }
        order
    }
}

/// Anything that yields record ids oldest first; lets the search cache take either an
/// ordered slice (tests, callers with their own list) or the engine's [`RecordOrder`].
pub trait RecordIds {
    fn id_count(&self) -> usize;
    fn each_id(&self) -> Box<dyn Iterator<Item = &String> + '_>;
}

impl RecordIds for RecordOrder {
    fn id_count(&self) -> usize {
        self.len()
    }
    fn each_id(&self) -> Box<dyn Iterator<Item = &String> + '_> {
        Box::new(self.iter())
    }
}

impl RecordIds for [String] {
    fn id_count(&self) -> usize {
        self.len()
    }
    fn each_id(&self) -> Box<dyn Iterator<Item = &String> + '_> {
        Box::new(self.iter())
    }
}

impl RecordIds for Vec<String> {
    fn id_count(&self) -> usize {
        self.len()
    }
    fn each_id(&self) -> Box<dyn Iterator<Item = &String> + '_> {
        Box::new(self.iter())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_vec_semantics_over_random_ops() {
        // Deterministic xorshift; compare against a Vec<String> reference.
        let mut x = 0x2545_F491_4F6C_DD1Du64;
        let mut next = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        let mut order = RecordOrder::new();
        let mut reference: Vec<String> = Vec::new();
        for step in 0..5000 {
            let id = format!("id-{}", next() % 64);
            if next() % 3 == 0 {
                let pos = reference.iter().position(|e| *e == id);
                if let Some(pos) = pos {
                    reference.remove(pos);
                }
                assert_eq!(order.remove(&id), pos.is_some(), "step {step}");
            } else if !reference.contains(&id) {
                reference.push(id.clone());
                order.push(id);
            } else {
                order.push(id); // duplicate push keeps position
            }
            assert_eq!(order.len(), reference.len());
            if step % 50 == 0 {
                assert_eq!(order.to_vec(), reference, "step {step}");
            }
        }
        assert_eq!(order.to_vec(), reference);
        order.clear();
        assert!(order.is_empty());
        order.push("a".into());
        assert_eq!(order.to_vec(), vec!["a"]);
    }
}
