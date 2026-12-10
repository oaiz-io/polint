//! The object sets of the points-to solve.
//!
//! Objects are dense indices assigned in object-id order, so walking a set in
//! index order walks it in object-id order. A small set is a sorted vector; a
//! set above [`DENSE_ABOVE`] members becomes a bitset over the indices, which
//! keeps membership tests constant and a large set at one bit per object.

/// Members above which a set is stored as a bitset. Most variables hold a
/// handful of objects; the few large ones are what bitsets are for.
const DENSE_ABOVE: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Repr {
    Sparse(Vec<u32>),
    Dense(Vec<u64>),
}

#[derive(Debug, Clone, Eq)]
pub(super) struct ObjectSet {
    repr: Repr,
    len: usize,
    /// Order-independent XOR of mixed member indices for O(1) inequality checks.
    fingerprint: u64,
}

impl PartialEq for ObjectSet {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.len == other.len && self.fingerprint == other.fingerprint && self.repr == other.repr
    }
}

impl Default for ObjectSet {
    fn default() -> Self {
        Self {
            repr: Repr::Sparse(Vec::new()),
            len: 0,
            fingerprint: 0,
        }
    }
}

#[inline]
fn mix_object(object: u32) -> u64 {
    let mut x = (object as u64).wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

impl ObjectSet {
    pub(super) fn len(&self) -> usize {
        self.len
    }

    pub(super) fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub(super) fn contains(&self, object: u32) -> bool {
        match &self.repr {
            Repr::Sparse(members) => members.binary_search(&object).is_ok(),
            Repr::Dense(words) => words
                .get(object as usize / 64)
                .is_some_and(|word| word & (1 << (object % 64)) != 0),
        }
    }

    /// The members in ascending order.
    pub(super) fn iter(&self) -> impl Iterator<Item = u32> + '_ {
        let (sparse, dense) = match &self.repr {
            Repr::Sparse(members) => (Some(members.iter().copied()), None),
            Repr::Dense(words) => (None, Some(dense_members(words))),
        };
        sparse
            .into_iter()
            .flatten()
            .chain(dense.into_iter().flatten())
    }

    /// Appends the members of `objects` the set lacks to `missing`.
    pub(super) fn missing(&self, objects: &[u32], missing: &mut Vec<u32>) {
        match &self.repr {
            Repr::Sparse(members) if members.is_empty() => {
                missing.extend_from_slice(objects);
            }
            Repr::Sparse(members) => {
                missing.extend(
                    objects
                        .iter()
                        .copied()
                        .filter(|object| members.binary_search(object).is_err()),
                );
            }
            Repr::Dense(words) => {
                for &object in objects {
                    let word_idx = object as usize / 64;
                    if words
                        .get(word_idx)
                        .is_none_or(|word| word & (1u64 << (object % 64)) == 0)
                    {
                        missing.push(object);
                    }
                }
            }
        }
    }

    /// Appends the members of ascending, deduplicated `objects` the set lacks to `missing`.
    pub(super) fn missing_sorted(&self, objects: &[u32], missing: &mut Vec<u32>) {
        match &self.repr {
            Repr::Sparse(members) if members.is_empty() => {
                missing.extend_from_slice(objects);
            }
            Repr::Sparse(members) => {
                if objects.len() <= 2 {
                    for &object in objects {
                        if members.binary_search(&object).is_err() {
                            missing.push(object);
                        }
                    }
                    return;
                }
                let mut i = 0;
                let mut j = 0;
                while i < objects.len() && j < members.len() {
                    let obj = objects[i];
                    let mem = members[j];
                    if obj < mem {
                        missing.push(obj);
                        i += 1;
                    } else if obj == mem {
                        i += 1;
                        j += 1;
                    } else {
                        j += 1;
                    }
                }
                if i < objects.len() {
                    missing.extend_from_slice(&objects[i..]);
                }
            }
            Repr::Dense(words) => {
                for &object in objects {
                    let word_idx = object as usize / 64;
                    if words
                        .get(word_idx)
                        .is_none_or(|word| word & (1u64 << (object % 64)) == 0)
                    {
                        missing.push(object);
                    }
                }
            }
        }
    }

    /// Adds `new`: ascending, without repeats, and none of them members.
    pub(super) fn add_new(&mut self, new: &[u32]) {
        if new.is_empty() {
            return;
        }
        self.len += new.len();
        let mut fp = self.fingerprint;
        for &object in new {
            fp ^= mix_object(object);
        }
        self.fingerprint = fp;
        if let Repr::Sparse(members) = &mut self.repr {
            if self.len <= DENSE_ABOVE {
                if members.is_empty() || new[0] > *members.last().expect("non-empty") {
                    members.extend_from_slice(new);
                    return;
                }
                if new.len() == 1 {
                    let val = new[0];
                    let pos = members.binary_search(&val).unwrap_or_else(|pos| pos);
                    members.insert(pos, val);
                    return;
                }
                let mut merged = Vec::with_capacity(self.len);
                let mut i = 0;
                let mut j = 0;
                while i < members.len() && j < new.len() {
                    if members[i] < new[j] {
                        merged.push(members[i]);
                        i += 1;
                    } else {
                        merged.push(new[j]);
                        j += 1;
                    }
                }
                merged.extend_from_slice(&members[i..]);
                merged.extend_from_slice(&new[j..]);
                *members = merged;
                return;
            }
            let max_obj = members
                .last()
                .copied()
                .unwrap_or(0)
                .max(*new.last().expect("non-empty"));
            let mut words = vec![0u64; max_obj as usize / 64 + 1];
            for &object in members.iter() {
                words[object as usize / 64] |= 1u64 << (object % 64);
            }
            for &object in new {
                words[object as usize / 64] |= 1u64 << (object % 64);
            }
            self.repr = Repr::Dense(words);
            return;
        }
        if let Repr::Dense(words) = &mut self.repr {
            let max_obj = *new.last().expect("non-empty");
            let needed = max_obj as usize / 64 + 1;
            if words.len() < needed {
                words.resize(needed, 0);
            }
            for &object in new {
                words[object as usize / 64] |= 1u64 << (object % 64);
            }
        }
    }
}

fn dense_members(words: &[u64]) -> impl Iterator<Item = u32> + '_ {
    words.iter().enumerate().flat_map(|(index, word)| {
        let base = index as u32 * 64;
        let mut bits = *word;
        std::iter::from_fn(move || {
            if bits == 0 {
                return None;
            }
            let bit = bits.trailing_zeros();
            bits &= bits - 1;
            Some(base + bit)
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn absorb(set: &mut ObjectSet, objects: &[u32]) -> Vec<u32> {
        let mut new = Vec::new();
        set.missing(objects, &mut new);
        set.add_new(&new);
        new
    }

    #[test]
    fn absorb_returns_only_the_members_the_set_lacked() {
        let mut set = ObjectSet::default();
        assert_eq!(absorb(&mut set, &[3, 7]), vec![3, 7]);
        assert_eq!(absorb(&mut set, &[1, 3, 9]), vec![1, 9]);
        assert_eq!(set.iter().collect::<Vec<_>>(), vec![1, 3, 7, 9]);
        assert_eq!(set.len(), 4);
        assert!(set.contains(7) && !set.contains(8));
    }

    #[test]
    fn a_large_set_becomes_a_bitset_with_the_same_members() {
        let mut set = ObjectSet::default();
        let evens = (0..200).map(|object| object * 2).collect::<Vec<_>>();
        let odds = (0..200).map(|object| object * 2 + 1).collect::<Vec<_>>();
        assert_eq!(absorb(&mut set, &evens[..50]), evens[..50]);
        assert!(matches!(set.repr, Repr::Sparse(_)));
        assert_eq!(absorb(&mut set, &evens), evens[50..]);
        assert!(matches!(set.repr, Repr::Dense(_)));
        assert_eq!(absorb(&mut set, &odds), odds);
        assert_eq!(set.iter().collect::<Vec<_>>(), (0..400).collect::<Vec<_>>());
        assert_eq!(set.len(), 400);
        assert!(set.contains(399) && !set.contains(400) && !set.contains(100_000));
    }
}
