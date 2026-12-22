use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::hash::{BuildHasher, BuildHasherDefault, Hasher};
use std::sync::{Arc, LazyLock, RwLock, RwLockReadGuard, RwLockWriteGuard};

/// A handle to an interned stable key, valid within one analysis run.
///
/// The number depends on the order keys were interned in, which differs
/// between a fresh run and one restored from the cache. A key's identity is its
/// text, which the fact views' `stable_key` queries return; compare that.
#[derive(
    Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, serde::Serialize, serde::Deserialize,
)]
pub struct StableKeyId(pub u32);

impl StableKeyId {
    pub const fn from_raw(raw: u32) -> Self {
        Self(raw)
    }

    pub const fn raw(self) -> u32 {
        self.0
    }

    /// Test-only substring check against the process test interner.
    #[doc(hidden)]
    pub fn contains(self, needle: &str) -> bool {
        test_stable_key_interner().resolve(self).contains(needle)
    }
}

/// Interned key texts and their ids.
///
/// A [`StableKeyId`] is the index of its text in `keys`, so ids must be handed
/// out in insertion order and `keys` must stay densely packed: that invariant is
/// what makes `resolve` a vector index instead of a map lookup. Splitting this
/// state across shards would break it, because each shard would number its own
/// keys from zero.
#[derive(Debug, Default, Clone)]
struct StableKeyInternerState {
    keys: Vec<Arc<str>>,
    /// The id of each key under the hash of its text ([`key_hash`]). The table
    /// keeps the hash, so growing it moves integers instead of hashing every
    /// key's text again. Ids come from `keys`, so the table's order never
    /// reaches an id.
    ids: HashMap<u64, StableKeyId, BuildHasherDefault<KeyHashHasher>>,
    /// Keys whose hash an earlier key already holds in `ids`.
    collided: Vec<(u64, StableKeyId)>,
}

impl StableKeyInternerState {
    /// Appends `key`, whose hash is `hash`, returning the id that now indexes
    /// it: its position counted from `base`, which is zero except in an
    /// overlay.
    fn push_from(&mut self, base: u32, hash: u64, key: Arc<str>) -> StableKeyId {
        let id = StableKeyId(
            u32::try_from(self.keys.len())
                .ok()
                .and_then(|len| len.checked_add(base))
                .unwrap_or_else(|| panic!("stable-key interner exhausted u32 ids")),
        );
        self.keys.push(key);
        match self.ids.entry(hash) {
            Entry::Vacant(entry) => {
                entry.insert(id);
            }
            Entry::Occupied(_) => self.collided.push((hash, id)),
        }
        id
    }

    /// The id of `key`, whose hash is `hash`, when this state holds it.
    fn find(&self, base: u32, hash: u64, key: &str) -> Option<StableKeyId> {
        let id = *self.ids.get(&hash)?;
        if self.text(base, id).as_ref() == key {
            return Some(id);
        }
        self.collided
            .iter()
            .find(|(other, id)| *other == hash && self.text(base, *id).as_ref() == key)
            .map(|(_, id)| *id)
    }

    /// Inserts `key` if absent under an already-held write lock, doing one
    /// hash-table probe on the common non-colliding path.
    fn intern_str(&mut self, base: u32, hash: u64, key: &str) -> StableKeyId {
        match self.ids.entry(hash) {
            Entry::Vacant(entry) => {
                let id = StableKeyId(
                    u32::try_from(self.keys.len())
                        .ok()
                        .and_then(|len| len.checked_add(base))
                        .unwrap_or_else(|| panic!("stable-key interner exhausted u32 ids")),
                );
                self.keys.push(Arc::from(key));
                entry.insert(id);
                id
            }
            Entry::Occupied(entry) => {
                let existing = *entry.get();
                if self.text(base, existing).as_ref() == key {
                    return existing;
                }
                if let Some(&(_, id)) = self
                    .collided
                    .iter()
                    .find(|(other, id)| *other == hash && self.text(base, *id).as_ref() == key)
                {
                    return id;
                }
                let id = StableKeyId(
                    u32::try_from(self.keys.len())
                        .ok()
                        .and_then(|len| len.checked_add(base))
                        .unwrap_or_else(|| panic!("stable-key interner exhausted u32 ids")),
                );
                self.keys.push(Arc::from(key));
                self.collided.push((hash, id));
                id
            }
        }
    }

    /// Inserts an already-allocated `Arc<str>` if absent under an already-held
    /// write lock, doing one hash-table probe on the common non-colliding path.
    fn intern_arc(&mut self, base: u32, hash: u64, key: Arc<str>) -> StableKeyId {
        match self.ids.entry(hash) {
            Entry::Vacant(entry) => {
                let id = StableKeyId(
                    u32::try_from(self.keys.len())
                        .ok()
                        .and_then(|len| len.checked_add(base))
                        .unwrap_or_else(|| panic!("stable-key interner exhausted u32 ids")),
                );
                self.keys.push(key);
                entry.insert(id);
                id
            }
            Entry::Occupied(entry) => {
                let existing = *entry.get();
                if self.text(base, existing).as_ref() == key.as_ref() {
                    return existing;
                }
                if let Some(&(_, id)) = self.collided.iter().find(|(other, id)| {
                    *other == hash && self.text(base, *id).as_ref() == key.as_ref()
                }) {
                    return id;
                }
                let id = StableKeyId(
                    u32::try_from(self.keys.len())
                        .ok()
                        .and_then(|len| len.checked_add(base))
                        .unwrap_or_else(|| panic!("stable-key interner exhausted u32 ids")),
                );
                self.keys.push(key);
                self.collided.push((hash, id));
                id
            }
        }
    }

    fn text(&self, base: u32, id: StableKeyId) -> &Arc<str> {
        &self.keys[(id.0 - base) as usize]
    }
}

/// One hasher for the process, so an overlay and its parent find a key under
/// the same hash. Seeded at random: no id depends on a hash.
static KEY_HASHER: LazyLock<foldhash::fast::RandomState> = LazyLock::new(Default::default);

fn key_hash(key: &str) -> u64 {
    KEY_HASHER.hash_one(key)
}

/// Passes on the hash an id table is keyed by, which [`key_hash`] made.
#[derive(Debug, Default)]
struct KeyHashHasher(u64);

impl Hasher for KeyHashHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.0 = self.0.rotate_left(8) ^ u64::from(*byte);
        }
    }

    fn write_u64(&mut self, hash: u64) {
        self.0 = hash;
    }
}

#[derive(Debug, Clone, Default)]
pub struct StableKeyInterner {
    state: Arc<RwLock<StableKeyInternerState>>,
    /// Set for an overlay ([`StableKeyInterner::overlay`]): the interner that
    /// owns every id below `base`.
    parent: Option<Arc<OverlayParent>>,
}

#[derive(Debug)]
struct OverlayParent {
    interner: StableKeyInterner,
    base: u32,
}

/// Maps the ids an overlay handed out to the ids its parent gave the same keys.
///
/// Built by [`StableKeyInterner::absorb`]. Ids below the overlay's base were the
/// parent's to begin with and map to themselves.
#[derive(Debug, Clone)]
pub(crate) struct StableKeyRemap {
    base: u32,
    absorbed: Vec<StableKeyId>,
}

impl StableKeyRemap {
    pub(crate) fn apply(&self, id: StableKeyId) -> StableKeyId {
        match id.0.checked_sub(self.base) {
            Some(offset) => *self.absorbed.get(offset as usize).unwrap_or_else(|| {
                panic!("stable-key id {} was not interned by the overlay", id.0)
            }),
            None => id,
        }
    }
}

impl StableKeyInterner {
    /// Returns the id for `key`, assigning a new one the first time it is seen.
    ///
    /// Most fact keys are new. Look up and insert under one lock so
    /// a miss does not repeat the probe. Existing text is never copied.
    pub fn intern(&self, key: impl AsRef<str> + Into<String>) -> StableKeyId {
        let key_str = key.as_ref();
        let hash = key_hash(key_str);
        if let Some(id) = self.parent_id(hash, key_str) {
            return id;
        }
        let base = self.base();
        self.write().intern_str(base, hash, key_str)
    }

    /// Interns a slice of keys in order under a single write lock, pre-reserving
    /// backing storage so bulk callers avoid repeated lock traffic and table
    /// rehashes. Large batches pre-hash and box strings in parallel while
    /// preserving exact deterministic insertion order.
    #[cfg(feature = "engine")]
    pub(crate) fn intern_batch<S: AsRef<str> + Sync>(&self, keys: &[S]) -> Vec<StableKeyId> {
        if keys.is_empty() {
            return Vec::new();
        }
        if self.parent.is_some() {
            return keys.iter().map(|key| self.intern(key.as_ref())).collect();
        }
        let prepared: Vec<(u64, Arc<str>)> = if keys.len() >= 4096 {
            use rayon::prelude::*;
            keys.par_iter()
                .map(|key| {
                    let text = key.as_ref();
                    (key_hash(text), Arc::from(text))
                })
                .collect()
        } else {
            keys.iter()
                .map(|key| {
                    let text = key.as_ref();
                    (key_hash(text), Arc::from(text))
                })
                .collect()
        };
        let mut state = self.write();
        state.keys.reserve(prepared.len());
        state.ids.reserve(prepared.len());
        let mut out = Vec::with_capacity(prepared.len());
        for (hash, arc) in prepared {
            out.push(state.intern_arc(0, hash, arc));
        }
        out
    }

    /// A private interner for one task of a parallel stage.
    ///
    /// The overlay answers every key this interner already holds with this
    /// interner's id, and numbers the keys it is the first to see from this
    /// interner's current length upwards, in the order the task interns them.
    /// Interning from several threads into one shared interner would number the
    /// keys in whatever order the threads reach it; giving each task an overlay
    /// and folding the overlays back with [`absorb`](Self::absorb) in task order
    /// numbers them the same way on every run and at every job count.
    ///
    /// The overlay only ever answers with this interner's ids below `base`,
    /// the ones that existed when it was taken. A key this interner gains
    /// later, from another thread, is numbered by the overlay like any new key
    /// and mapped to this interner's id when the overlay is absorbed, so ids the
    /// overlay hands out never collide with ids handed out here meanwhile.
    pub(crate) fn overlay(&self) -> Self {
        assert!(
            self.parent.is_none(),
            "an overlay of an overlay would number keys from two bases"
        );
        let base = u32::try_from(self.read().keys.len())
            .unwrap_or_else(|_| panic!("stable-key interner exhausted u32 ids"));
        Self {
            state: Arc::default(),
            parent: Some(Arc::new(OverlayParent {
                interner: self.clone(),
                base,
            })),
        }
    }

    /// Interns the keys `overlay` was the first to see, in the order it saw
    /// them, and returns the map from its ids to this interner's.
    pub(crate) fn absorb(&self, overlay: &StableKeyInterner) -> StableKeyRemap {
        let parent = overlay
            .parent
            .as_ref()
            .expect("only an overlay can be absorbed");
        assert!(
            Arc::ptr_eq(&parent.interner.state, &self.state),
            "an overlay is absorbed into the interner it was taken from"
        );
        let keys = overlay.read().keys.clone();
        let mut state = self.write();
        state.keys.reserve(keys.len());
        state.ids.reserve(keys.len());
        let mut absorbed = Vec::with_capacity(keys.len());
        for key in keys {
            let hash = key_hash(key.as_ref());
            absorbed.push(state.intern_arc(0, hash, key));
        }
        StableKeyRemap {
            base: parent.base,
            absorbed,
        }
    }

    /// Interns every key collected in a standalone task-local interner under
    /// one write lock, returning a dense id-to-id remap table.
    ///
    /// Unlike [`overlay`](Self::overlay), a standalone `StableKeyInterner::default()`
    /// never reads the shared interner during parallel work, avoiding cross-thread
    /// read-lock traffic altogether.
    #[cfg(feature = "lang-typescript")]
    pub(crate) fn absorb_local(&self, local: StableKeyInterner) -> Vec<StableKeyId> {
        assert!(
            self.parent.is_none(),
            "a standalone interner must be absorbed into a root interner"
        );
        assert!(
            local.parent.is_none(),
            "use `absorb` for an overlay interner"
        );
        let keys = std::mem::take(&mut local.write().keys);
        if keys.is_empty() {
            return Vec::new();
        }
        let mut state = self.write();
        state.keys.reserve(keys.len());
        state.ids.reserve(keys.len());
        let mut remap = Vec::with_capacity(keys.len());
        for key in keys {
            let hash = key_hash(key.as_ref());
            remap.push(state.intern_arc(0, hash, key));
        }
        remap
    }

    fn base(&self) -> u32 {
        self.parent.as_ref().map_or(0, |parent| parent.base)
    }

    /// The parent's id for `key`, whose hash is `hash`, when this is an
    /// overlay and the parent had the key when the overlay was taken.
    fn parent_id(&self, hash: u64, key: &str) -> Option<StableKeyId> {
        let parent = self.parent.as_ref()?;
        let id = parent.interner.read().find(0, hash, key)?;
        (id.0 < parent.base).then_some(id)
    }

    /// Interns `key` and returns its text in the same lock acquisition.
    ///
    /// Callers that need both — every fact-metadata construction does, because
    /// the stable-key text is hashed into the payload digest — would otherwise
    /// take the lock twice for one key.
    pub(crate) fn intern_and_resolve(&self, key: &str) -> (StableKeyId, Arc<str>) {
        let hash = key_hash(key);
        if let Some(parent) = &self.parent {
            let state = parent.interner.read();
            if let Some(id) = state.find(0, hash, key).filter(|id| id.0 < parent.base) {
                return (id, Arc::clone(state.text(0, id)));
            }
        }
        let base = self.base();
        let mut state = self.write();
        let id = state.intern_str(base, hash, key);
        (id, Arc::clone(state.text(base, id)))
    }

    /// Number of distinct keys interned so far.
    ///
    /// The resource gauge reports this at every stage boundary: interned key
    /// text is retained for the whole run, so its count is the single best
    /// proxy for how much of peak RSS is identity strings rather than facts.
    pub(crate) fn len(&self) -> usize {
        self.base() as usize + self.read().keys.len()
    }

    /// Total bytes of interned key text (excludes per-`Arc` and map overhead).
    pub(crate) fn text_bytes(&self) -> usize {
        self.read().keys.iter().map(|key| key.len()).sum()
    }

    pub fn resolve(&self, id: StableKeyId) -> Arc<str> {
        if let Some(parent) = &self.parent
            && id.0 < parent.base
        {
            return parent.interner.resolve(id);
        }
        let state = self.read();
        Arc::clone(
            state
                .keys
                .get((id.0 - self.base()) as usize)
                .unwrap_or_else(|| panic!("unknown stable-key id {}", id.0)),
        )
    }

    /// A read-only view that resolves many keys under one lock acquisition.
    ///
    /// [`resolve`](Self::resolve) takes the lock and clones an `Arc` per call,
    /// which dominates loops that read millions of keys and contends when
    /// several threads run such loops at once. The view holds the read lock for
    /// its lifetime instead, which constrains where it may live:
    ///
    /// - the thread holding it must not intern a key until it is dropped;
    /// - it must not be held across a parallel section. The lock queues new
    ///   readers behind a waiting writer, and a rayon worker blocked on such a
    ///   read can be the one the section is waiting for, so the view, the
    ///   writer and the section would wait on each other. Take one view per
    ///   parallel task instead (see `Digest::of_rows`).
    pub(crate) fn read_view(&self) -> StableKeyReadView<'_> {
        StableKeyReadView {
            state: self.read(),
            parent: self
                .parent
                .as_ref()
                .map(|parent| (parent.interner.read(), parent.base)),
        }
    }

    /// Stable-sorts `rows` by the text of `key`, then by `rest`.
    ///
    /// Equivalent to comparing `(resolve(key(row)), rest(row))` tuples, but
    /// reads every key under one read view instead of one lock and `Arc`
    /// clone per comparison. For large slices of wide rows, sorts compact
    /// `(&str, usize)` pairs and applies the resulting permutation in place so
    /// key text is resolved once per row and wide rows are moved at most once.
    /// Runs on the calling thread, so the view rules of [`read_view`](Self::read_view)
    /// hold as long as `key` and `rest` do not touch this interner.
    #[cfg(any(feature = "engine", test))]
    pub(crate) fn sort_by_key_text<T, R: Ord>(
        &self,
        rows: &mut [T],
        key: impl Fn(&T) -> StableKeyId,
        rest: impl Fn(&T) -> R,
    ) {
        if rows.len() <= 1 {
            return;
        }
        let keys = self.read_view();
        if rows.len() > 64 && std::mem::size_of::<T>() > 24 {
            let mut order: Vec<(&str, usize)> = rows
                .iter()
                .enumerate()
                .map(|(index, row)| (keys.text(key(row)), index))
                .collect();
            order.sort_unstable_by(|&(left_text, left_index), &(right_text, right_index)| {
                left_text
                    .cmp(right_text)
                    .then_with(|| rest(&rows[left_index]).cmp(&rest(&rows[right_index])))
                    .then_with(|| left_index.cmp(&right_index))
            });
            for start in 0..rows.len() {
                let mut dst = start;
                let mut src = order[dst].1;
                order[dst].1 = dst;
                while src != start {
                    rows.swap(dst, src);
                    dst = src;
                    src = order[dst].1;
                    order[dst].1 = dst;
                }
            }
            return;
        }
        rows.sort_by(|left, right| {
            keys.text(key(left))
                .cmp(keys.text(key(right)))
                .then_with(|| rest(left).cmp(&rest(right)))
        });
    }

    fn read(&self) -> RwLockReadGuard<'_, StableKeyInternerState> {
        self.state.read().unwrap_or_else(|error| error.into_inner())
    }

    fn write(&self) -> RwLockWriteGuard<'_, StableKeyInternerState> {
        self.state
            .write()
            .unwrap_or_else(|error| error.into_inner())
    }

    pub fn detached_clone(&self) -> Self {
        assert!(
            self.parent.is_none(),
            "an overlay is folded back with `absorb`, not detached"
        );
        Self {
            state: Arc::new(RwLock::new(self.read().clone())),
            parent: None,
        }
    }

    /// Exports all interned key strings in dense [`StableKeyId`] order.
    #[cfg(feature = "engine")]
    pub(crate) fn export_keys(&self) -> Vec<String> {
        assert!(
            self.parent.is_none(),
            "only root stable-key interners can be exported"
        );
        self.read()
            .keys
            .iter()
            .map(|key| key.as_ref().to_string())
            .collect()
    }

    /// Reconstructs an interner whose ids match the dense index order of `keys`.
    #[cfg(not(feature = "engine"))]
    pub(crate) fn from_keys(keys: Vec<String>) -> Self {
        let mut state = StableKeyInternerState {
            keys: Vec::with_capacity(keys.len()),
            ids: HashMap::with_capacity_and_hasher(keys.len(), BuildHasherDefault::default()),
            collided: Vec::new(),
        };
        for key in keys {
            let hash = key_hash(&key);
            state.push_from(0, hash, Arc::from(key));
        }
        Self {
            state: Arc::new(RwLock::new(state)),
            parent: None,
        }
    }
}

/// Interned key texts readable without a lock round trip per key.
pub(crate) struct StableKeyReadView<'a> {
    state: RwLockReadGuard<'a, StableKeyInternerState>,
    parent: Option<(RwLockReadGuard<'a, StableKeyInternerState>, u32)>,
}

impl StableKeyReadView<'_> {
    /// The text of `id`, which must have been interned before the view was taken.
    pub(crate) fn text(&self, id: StableKeyId) -> &str {
        self.slot(id)
    }

    /// Cheaply clones the shared `Arc<str>` backing `id` without allocating.
    pub(crate) fn arc(&self, id: StableKeyId) -> Arc<str> {
        Arc::clone(self.slot(id))
    }

    fn slot(&self, id: StableKeyId) -> &Arc<str> {
        let (keys, index) = match &self.parent {
            Some((parent, base)) if id.0 < *base => (&parent.keys, id.0),
            Some((_, base)) => (&self.state.keys, id.0 - base),
            None => (&self.state.keys, id.0),
        };
        keys.get(index as usize)
            .unwrap_or_else(|| panic!("unknown stable-key id {}", id.0))
    }
}

/// Test-only helper: intern into the process-wide test interner.
#[doc(hidden)]
pub fn stable_key_for_test(key: &str) -> StableKeyId {
    test_stable_key_interner().intern(key)
}

/// Test-only process-wide interner for unit tests that lack an `AnalysisDb`.
#[doc(hidden)]
pub fn test_stable_key_interner() -> StableKeyInterner {
    use std::sync::OnceLock;

    static INTERNER: OnceLock<StableKeyInterner> = OnceLock::new();
    INTERNER.get_or_init(StableKeyInterner::default).clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_text_reuses_an_id_and_resolves_exactly() {
        let interner = StableKeyInterner::default();

        let first = interner.intern("stable-key".to_string());
        let second = interner.intern("stable-key".to_string());

        assert_eq!(first, second);
        assert_eq!(interner.resolve(first).as_ref(), "stable-key");
    }

    #[test]
    fn ids_are_assigned_in_insertion_order_and_index_their_text() {
        let interner = StableKeyInterner::default();

        let ids = ["first", "second", "third", "second", "first"]
            .map(|key| interner.intern(key))
            .to_vec();

        assert_eq!(
            ids,
            [
                StableKeyId(0),
                StableKeyId(1),
                StableKeyId(2),
                StableKeyId(1),
                StableKeyId(0)
            ]
        );
        for (index, key) in ["first", "second", "third"].iter().enumerate() {
            let id = StableKeyId(u32::try_from(index).expect("small index"));
            assert_eq!(interner.resolve(id).as_ref(), *key);
        }
    }

    #[test]
    fn interning_with_the_text_agrees_with_interning_alone() {
        let interner = StableKeyInterner::default();
        let existing = interner.intern("existing");

        let (reused, reused_text) = interner.intern_and_resolve("existing");
        let (fresh, fresh_text) = interner.intern_and_resolve("fresh");

        assert_eq!(reused, existing);
        assert_eq!(reused_text.as_ref(), "existing");
        assert_eq!(fresh, StableKeyId(1));
        assert_eq!(fresh_text.as_ref(), "fresh");
        assert_eq!(interner.intern("fresh"), fresh);
    }

    #[test]
    fn an_overlay_reads_through_and_numbers_its_own_keys_from_the_base() {
        let shared = StableKeyInterner::default();
        let existing = shared.intern("existing");
        let overlay = shared.overlay();

        assert_eq!(overlay.intern("existing"), existing);
        let first = overlay.intern("first");
        let second = overlay.intern("second");
        assert_eq!((first, second), (StableKeyId(1), StableKeyId(2)));
        assert_eq!(overlay.intern("first"), first);
        assert_eq!(overlay.resolve(existing).as_ref(), "existing");
        assert_eq!(overlay.resolve(second).as_ref(), "second");
        let view = overlay.read_view();
        assert_eq!(view.text(existing), "existing");
        assert_eq!(view.text(first), "first");
        drop(view);
        assert_eq!(shared.len(), 1, "an overlay leaves its parent untouched");
    }

    #[test]
    fn a_key_the_parent_gains_after_the_overlay_was_taken_is_numbered_by_the_overlay() {
        let shared = StableKeyInterner::default();
        shared.intern("existing");
        let overlay = shared.overlay();
        let late = shared.intern("late");

        // The overlay numbers "late" itself, from the same base the parent's
        // late id came from, and only the remap relates the two.
        let seen = overlay.intern("late");
        let own = overlay.intern("own");
        assert_eq!(overlay.resolve(seen).as_ref(), "late");
        assert_eq!(overlay.resolve(own).as_ref(), "own");
        let remap = shared.absorb(&overlay);
        assert_eq!(remap.apply(seen), late);
        assert_eq!(shared.resolve(remap.apply(own)).as_ref(), "own");
    }

    #[test]
    fn absorbing_overlays_in_task_order_numbers_keys_independently_of_timing() {
        // Two tasks that see overlapping keys. Whichever finished first, folding
        // them back in task order must give every key the same id.
        let run = |absorb_second_first_interned: bool| {
            let shared = StableKeyInterner::default();
            shared.intern("existing");
            let first_task = shared.overlay();
            let second_task = shared.overlay();
            let (first_shared, second_shared) = if absorb_second_first_interned {
                second_task.intern("b");
                let second_shared = second_task.intern("shared");
                first_task.intern("a");
                (first_task.intern("shared"), second_shared)
            } else {
                first_task.intern("a");
                let first_shared = first_task.intern("shared");
                second_task.intern("b");
                (first_shared, second_task.intern("shared"))
            };
            let first_remap = shared.absorb(&first_task);
            let second_remap = shared.absorb(&second_task);
            assert_eq!(
                first_remap.apply(first_shared),
                second_remap.apply(second_shared)
            );
            assert_eq!(first_remap.apply(StableKeyId(0)), StableKeyId(0));
            ["a", "shared", "b"].map(|key| shared.intern(key))
        };

        assert_eq!(run(false), run(true));
        assert_eq!(run(false), [StableKeyId(1), StableKeyId(2), StableKeyId(3)]);
    }

    #[test]
    fn detached_clone_does_not_share_future_allocations() {
        let interner = StableKeyInterner::default();
        let original = interner.intern("first".to_string());
        let detached = interner.detached_clone();

        let second = interner.intern("second".to_string());

        assert_eq!(detached.resolve(original).as_ref(), "first");
        assert_eq!(second, StableKeyId(1));
        assert_eq!(detached.intern("detached".to_string()), StableKeyId(1));
    }

    #[test]
    fn keys_whose_hashes_collide_keep_their_own_ids() {
        let mut state = StableKeyInternerState::default();
        let first = state.push_from(0, 7, Arc::from("first"));
        let second = state.push_from(0, 7, Arc::from("second"));

        assert_ne!(first, second);
        assert_eq!(state.find(0, 7, "first"), Some(first));
        assert_eq!(state.find(0, 7, "second"), Some(second));
        assert_eq!(state.find(0, 7, "third"), None);
        assert_eq!(state.find(0, 8, "first"), None);
    }

    #[cfg(feature = "lang-typescript")]
    #[test]
    fn absorb_local_remaps_keys_and_preserves_existing_ids() {
        let shared = StableKeyInterner::default();
        let existing = shared.intern("existing");

        let local = StableKeyInterner::default();
        let local_a = local.intern("a");
        let local_existing = local.intern("existing");
        let local_b = local.intern("b");

        let remap = shared.absorb_local(local);
        assert_eq!(remap[local_existing.0 as usize], existing);
        assert_eq!(shared.resolve(remap[local_a.0 as usize]).as_ref(), "a");
        assert_eq!(shared.resolve(remap[local_b.0 as usize]).as_ref(), "b");
        assert_eq!(shared.intern("a"), remap[local_a.0 as usize]);
        assert_eq!(shared.intern("b"), remap[local_b.0 as usize]);
    }

    #[test]
    fn sort_by_key_text_preserves_stability_on_wide_rows() {
        #[derive(Debug, Clone, PartialEq, Eq)]
        struct WideRow {
            key: StableKeyId,
            tie: u32,
            seq: usize,
            padding: [u64; 4],
        }

        assert!(std::mem::size_of::<WideRow>() > 24);
        let interner = StableKeyInterner::default();
        let keys: Vec<StableKeyId> = (0..17)
            .map(|i| interner.intern(format!("k{:02}", (i * 7 + 3) % 17)))
            .collect();
        let mut actual: Vec<WideRow> = (0..140)
            .map(|seq| WideRow {
                key: keys[(seq * 5 + 1) % keys.len()],
                tie: (seq % 3) as u32,
                seq,
                padding: [seq as u64; 4],
            })
            .collect();
        let mut expected = actual.clone();

        interner.sort_by_key_text(&mut actual, |row| row.key, |row| row.tie);
        expected.sort_by(|left, right| {
            (interner.resolve(left.key), left.tie).cmp(&(interner.resolve(right.key), right.tie))
        });

        assert_eq!(actual, expected);
    }
}
