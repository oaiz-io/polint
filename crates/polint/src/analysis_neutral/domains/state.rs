use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::ops::Index;

use super::core::{
    ConstantDomain, ConstantLiteral, InitializednessDomain, NilnessDomain, ReachabilityDomain,
    StringDomain, TruthinessDomain,
};
use super::lattice::{AbstractDomain, Changed, TopReason, WidenFuel, WidenSite};
use crate::analysis_neutral::ids::PlaceId;

/// Compact sorted map keyed by [`PlaceId`].
///
/// Abstract domain states are cloned, joined, and pruned across every CFG edge
/// and transfer step; storing entries in a single sorted `Vec` eliminates
/// `BTreeMap` node allocations and lets joins, order checks, and widenings
/// stream linearly in `O(n + m)` while keeping exact ascending `PlaceId` order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlaceMap<D> {
    entries: Vec<(PlaceId, D)>,
}

impl<D> Default for PlaceMap<D> {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
        }
    }
}

impl<D> PlaceMap<D> {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn contains_key(&self, place: &PlaceId) -> bool {
        self.entries
            .binary_search_by_key(place, |(key, _)| *key)
            .is_ok()
    }

    pub fn get(&self, place: &PlaceId) -> Option<&D> {
        let index = self
            .entries
            .binary_search_by_key(place, |(key, _)| *key)
            .ok()?;
        Some(&self.entries[index].1)
    }

    pub fn get_mut(&mut self, place: &PlaceId) -> Option<&mut D> {
        let index = self
            .entries
            .binary_search_by_key(place, |(key, _)| *key)
            .ok()?;
        Some(&mut self.entries[index].1)
    }

    pub fn insert(&mut self, place: PlaceId, value: D) -> Option<D> {
        if let Some(last) = self.entries.last_mut() {
            match place.cmp(&last.0) {
                Ordering::Greater => {
                    self.entries.push((place, value));
                    return None;
                }
                Ordering::Equal => {
                    return Some(std::mem::replace(&mut last.1, value));
                }
                Ordering::Less => {}
            }
        }
        match self.entries.binary_search_by_key(&place, |(key, _)| *key) {
            Ok(index) => Some(std::mem::replace(&mut self.entries[index].1, value)),
            Err(index) => {
                self.entries.insert(index, (place, value));
                None
            }
        }
    }

    pub fn entry(&mut self, place: PlaceId) -> PlaceEntry<'_, D> {
        match self.entries.binary_search_by_key(&place, |(key, _)| *key) {
            Ok(index) => PlaceEntry::Occupied {
                entries: &mut self.entries,
                index,
            },
            Err(index) => PlaceEntry::Vacant {
                entries: &mut self.entries,
                index,
                place,
            },
        }
    }

    pub fn remove(&mut self, place: &PlaceId) -> Option<D> {
        let index = self
            .entries
            .binary_search_by_key(place, |(key, _)| *key)
            .ok()?;
        Some(self.entries.remove(index).1)
    }

    pub fn retain(&mut self, mut keep: impl FnMut(&PlaceId, &mut D) -> bool) {
        self.entries.retain_mut(|(place, value)| keep(place, value));
    }

    pub fn keys(&self) -> impl Iterator<Item = &PlaceId> {
        self.entries.iter().map(|(place, _)| place)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&PlaceId, &D)> {
        self.entries.iter().map(|(place, value)| (place, value))
    }
}

pub enum PlaceEntry<'a, D> {
    Occupied {
        entries: &'a mut Vec<(PlaceId, D)>,
        index: usize,
    },
    Vacant {
        entries: &'a mut Vec<(PlaceId, D)>,
        index: usize,
        place: PlaceId,
    },
}

impl<'a, D> PlaceEntry<'a, D> {
    pub fn or_insert(self, default: D) -> &'a mut D {
        match self {
            Self::Occupied { entries, index } => &mut entries[index].1,
            Self::Vacant {
                entries,
                index,
                place,
            } => {
                entries.insert(index, (place, default));
                &mut entries[index].1
            }
        }
    }
}

impl<D> Index<&PlaceId> for PlaceMap<D> {
    type Output = D;

    fn index(&self, place: &PlaceId) -> &Self::Output {
        self.get(place).expect("no entry found for place")
    }
}

impl<'a, D> IntoIterator for &'a PlaceMap<D> {
    type Item = (&'a PlaceId, &'a D);
    type IntoIter = std::iter::Map<
        std::slice::Iter<'a, (PlaceId, D)>,
        fn(&'a (PlaceId, D)) -> (&'a PlaceId, &'a D),
    >;

    fn into_iter(self) -> Self::IntoIter {
        fn split<D>(pair: &(PlaceId, D)) -> (&PlaceId, &D) {
            (&pair.0, &pair.1)
        }
        self.entries.iter().map(split)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CoreDomains {
    pub reachability: ReachabilityDomain,
    pub nilness: PlaceMap<NilnessDomain>,
    pub truthiness: PlaceMap<TruthinessDomain>,
    pub constants: PlaceMap<ConstantDomain>,
    pub strings: PlaceMap<StringDomain>,
    pub initializedness: PlaceMap<InitializednessDomain>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProductState {
    pub core: CoreDomains,
    extension_slots: ExtensionDomainSlots,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ExtensionDomainSlots;

impl CoreDomains {
    fn bottom() -> Self {
        Self {
            reachability: ReachabilityDomain::bottom(),
            nilness: PlaceMap::new(),
            truthiness: PlaceMap::new(),
            constants: PlaceMap::new(),
            strings: PlaceMap::new(),
            initializedness: PlaceMap::new(),
        }
    }

    fn entry() -> Self {
        Self {
            reachability: ReachabilityDomain::Reachable,
            ..Self::bottom()
        }
    }
}

impl ProductState {
    pub fn bottom() -> Self {
        Self {
            core: CoreDomains::bottom(),
            extension_slots: ExtensionDomainSlots,
        }
    }

    pub fn entry() -> Self {
        Self {
            core: CoreDomains::entry(),
            extension_slots: ExtensionDomainSlots,
        }
    }

    pub fn join_into(&mut self, incoming: &Self) -> Changed {
        let mut changed = self
            .core
            .reachability
            .join_into(&incoming.core.reachability);
        changed |= join_place_map(&mut self.core.nilness, &incoming.core.nilness);
        changed |= join_place_map(&mut self.core.truthiness, &incoming.core.truthiness);
        changed |= join_place_map(&mut self.core.constants, &incoming.core.constants);
        changed |= join_place_map(&mut self.core.strings, &incoming.core.strings);
        changed |= join_place_map(
            &mut self.core.initializedness,
            &incoming.core.initializedness,
        );
        changed
    }

    pub fn leq(&self, other: &Self) -> bool {
        self.core.reachability.leq(&other.core.reachability)
            && place_map_leq(&self.core.nilness, &other.core.nilness)
            && place_map_leq(&self.core.truthiness, &other.core.truthiness)
            && place_map_leq(&self.core.constants, &other.core.constants)
            && place_map_leq(&self.core.strings, &other.core.strings)
            && place_map_leq(&self.core.initializedness, &other.core.initializedness)
    }

    pub fn mark_reachability_top(&mut self, reason: TopReason) {
        self.core.reachability = ReachabilityDomain::top(reason);
    }

    pub fn mark_place_top(&mut self, place: PlaceId, reason: TopReason) {
        self.core.nilness.insert(place, NilnessDomain::top(reason));
        self.core
            .truthiness
            .insert(place, TruthinessDomain::top(reason));
        self.core
            .constants
            .insert(place, ConstantDomain::top(reason));
        self.core.strings.insert(place, StringDomain::top(reason));
        self.core
            .initializedness
            .insert(place, InitializednessDomain::top(reason));
    }

    /// Place facts this state holds, over every domain.
    pub fn fact_count(&self) -> usize {
        self.core.nilness.len()
            + self.core.truthiness.len()
            + self.core.constants.len()
            + self.core.strings.len()
            + self.core.initializedness.len()
    }

    pub fn observed_places(&self) -> BTreeSet<PlaceId> {
        self.core
            .nilness
            .keys()
            .chain(self.core.truthiness.keys())
            .chain(self.core.constants.keys())
            .chain(self.core.strings.keys())
            .chain(self.core.initializedness.keys())
            .copied()
            .collect()
    }

    pub fn retain_places(&mut self, places: &BTreeSet<PlaceId>) {
        self.retain_places_where(|place| places.contains(place));
    }

    /// Keeps the facts of the places `keep` accepts.
    pub fn retain_places_where(&mut self, keep: impl Fn(&PlaceId) -> bool) {
        self.core.nilness.retain(|place, _| keep(place));
        self.core.truthiness.retain(|place, _| keep(place));
        self.core.constants.retain(|place, _| keep(place));
        self.core.strings.retain(|place, _| keep(place));
        self.core.initializedness.retain(|place, _| keep(place));
    }

    pub fn copy_place_from(&mut self, source_state: &Self, target: PlaceId, source: PlaceId) {
        self.core.nilness.remove(&target);
        self.core.truthiness.remove(&target);
        self.core.constants.remove(&target);
        self.core.strings.remove(&target);
        self.core.initializedness.remove(&target);
        copy_slot(
            &mut self.core.nilness,
            &source_state.core.nilness,
            target,
            source,
        );
        copy_slot(
            &mut self.core.truthiness,
            &source_state.core.truthiness,
            target,
            source,
        );
        copy_slot(
            &mut self.core.constants,
            &source_state.core.constants,
            target,
            source,
        );
        copy_slot(
            &mut self.core.strings,
            &source_state.core.strings,
            target,
            source,
        );
        copy_slot(
            &mut self.core.initializedness,
            &source_state.core.initializedness,
            target,
            source,
        );
    }

    pub fn widen(&self, next: &Self, site: WidenSite, fuel: WidenFuel) -> Self {
        let mut widened = Self {
            core: CoreDomains {
                reachability: self.core.reachability.widen(
                    &next.core.reachability,
                    site.clone(),
                    fuel,
                ),
                nilness: PlaceMap::new(),
                truthiness: PlaceMap::new(),
                constants: PlaceMap::new(),
                strings: PlaceMap::new(),
                initializedness: PlaceMap::new(),
            },
            extension_slots: self.extension_slots.clone(),
        };
        widen_place_map(
            &mut widened.core.nilness,
            &self.core.nilness,
            &next.core.nilness,
            &site,
            fuel,
        );
        widen_place_map(
            &mut widened.core.truthiness,
            &self.core.truthiness,
            &next.core.truthiness,
            &site,
            fuel,
        );
        widen_place_map(
            &mut widened.core.constants,
            &self.core.constants,
            &next.core.constants,
            &site,
            fuel,
        );
        widen_place_map(
            &mut widened.core.strings,
            &self.core.strings,
            &next.core.strings,
            &site,
            fuel,
        );
        widen_place_map(
            &mut widened.core.initializedness,
            &self.core.initializedness,
            &next.core.initializedness,
            &site,
            fuel,
        );
        widened
    }

    pub fn reduce_value_only(&mut self, max_rounds: u32) -> Changed {
        if max_rounds == 0 || self.core.constants.is_empty() {
            return Changed::No;
        }
        // `reduce_constant` reads only `constants` and joins derived facts into
        // `nilness`, `truthiness`, and `strings`, so one pass reaches the fixed
        // point without cloning `constants`.
        let core = &mut self.core;
        let mut total_changed = Changed::No;
        for (place, constant) in &core.constants {
            total_changed |= reduce_constant_into(
                *place,
                constant,
                &mut core.nilness,
                &mut core.truthiness,
                &mut core.strings,
            );
        }
        total_changed
    }

    pub fn stable_digest_parts(&self) -> Vec<String> {
        let mut parts = Vec::new();
        parts.extend(
            self.core
                .reachability
                .stable_digest_parts()
                .into_iter()
                .map(|part| format!("slot=reachability;{part}")),
        );
        push_map_parts("nilness", &self.core.nilness, &mut parts);
        push_map_parts("truthiness", &self.core.truthiness, &mut parts);
        push_map_parts("constants", &self.core.constants, &mut parts);
        push_map_parts("strings", &self.core.strings, &mut parts);
        push_map_parts("initializedness", &self.core.initializedness, &mut parts);
        parts.extend(self.extension_slots.stable_digest_parts());
        parts
    }
}

fn reduce_constant_into(
    place: PlaceId,
    constant: &ConstantDomain,
    nilness_map: &mut PlaceMap<NilnessDomain>,
    truthiness_map: &mut PlaceMap<TruthinessDomain>,
    strings_map: &mut PlaceMap<StringDomain>,
) -> Changed {
    let mut changed = Changed::No;
    let ConstantDomain::Values(values) = constant else {
        return changed;
    };

    let mut nilness = NilnessDomain::bottom();
    let mut truthiness = TruthinessDomain::bottom();
    let mut strings = StringDomain::bottom();

    for literal in values {
        if let Some(value) = nilness_from_literal(literal) {
            nilness.join_into(&value);
        }
        if let Some(value) = truthiness_from_literal(literal) {
            truthiness.join_into(&value);
        }
        if let ConstantLiteral::String(value) = literal {
            strings.join_into(&StringDomain::from_literal(value));
        }
    }

    changed |= join_single(nilness_map, place, &nilness);
    changed |= join_single(truthiness_map, place, &truthiness);
    changed |= join_single(strings_map, place, &strings);
    changed
}

impl ExtensionDomainSlots {
    fn stable_digest_parts(&self) -> Vec<String> {
        vec!["slot=extensions;kind=empty".to_string()]
    }
}

fn join_place_map<D>(target: &mut PlaceMap<D>, incoming: &PlaceMap<D>) -> Changed
where
    D: AbstractDomain,
{
    if incoming.entries.is_empty() {
        return Changed::No;
    }
    if target.entries.is_empty() {
        target.entries.reserve(incoming.entries.len());
        for (place, value) in &incoming.entries {
            if !value.is_bottom() {
                target.entries.push((*place, value.clone()));
            }
        }
        return if target.entries.is_empty() {
            Changed::No
        } else {
            Changed::Yes
        };
    }

    let mut changed = Changed::No;
    let mut ti = 0usize;
    let mut ii = 0usize;
    let mut needs_insert = false;
    while ti < target.entries.len() && ii < incoming.entries.len() {
        let (inc_place, inc_val) = &incoming.entries[ii];
        if inc_val.is_bottom() {
            ii += 1;
            continue;
        }
        match target.entries[ti].0.cmp(inc_place) {
            Ordering::Less => ti += 1,
            Ordering::Equal => {
                changed |= target.entries[ti].1.join_into(inc_val);
                ti += 1;
                ii += 1;
            }
            Ordering::Greater => {
                needs_insert = true;
                break;
            }
        }
    }
    if !needs_insert {
        while ii < incoming.entries.len() {
            if !incoming.entries[ii].1.is_bottom() {
                needs_insert = true;
                break;
            }
            ii += 1;
        }
    }
    if !needs_insert {
        return changed;
    }

    // Merge remaining keys in linear `O(n + m)` time without per-element shifts.
    let old = std::mem::take(&mut target.entries);
    let mut merged = Vec::with_capacity(old.len() + (incoming.entries.len() - ii));
    let mut old_iter = old.into_iter();
    for _ in 0..ti {
        if let Some(entry) = old_iter.next() {
            merged.push(entry);
        }
    }
    let mut next_old = old_iter.next();
    while ii < incoming.entries.len() {
        let (inc_place, inc_val) = &incoming.entries[ii];
        if inc_val.is_bottom() {
            ii += 1;
            continue;
        }
        match next_old.as_ref() {
            Some((old_place, _)) if *old_place < *inc_place => {
                if let Some(entry) = next_old.take() {
                    merged.push(entry);
                }
                next_old = old_iter.next();
            }
            Some((old_place, _)) if *old_place == *inc_place => {
                if let Some(mut entry) = next_old.take() {
                    changed |= entry.1.join_into(inc_val);
                    merged.push(entry);
                }
                next_old = old_iter.next();
                ii += 1;
            }
            _ => {
                merged.push((*inc_place, inc_val.clone()));
                changed = Changed::Yes;
                ii += 1;
            }
        }
    }
    if let Some(entry) = next_old {
        merged.push(entry);
    }
    merged.extend(old_iter);
    target.entries = merged;
    changed
}

fn copy_slot<D: Clone>(
    target_map: &mut PlaceMap<D>,
    source_map: &PlaceMap<D>,
    target: PlaceId,
    source: PlaceId,
) {
    if let Some(value) = source_map.get(&source) {
        target_map.insert(target, value.clone());
    }
}

fn place_map_leq<D>(left: &PlaceMap<D>, right: &PlaceMap<D>) -> bool
where
    D: AbstractDomain,
{
    let mut ri = 0usize;
    let right_entries = &right.entries;
    for (left_place, left_value) in &left.entries {
        while ri < right_entries.len() && right_entries[ri].0 < *left_place {
            ri += 1;
        }
        if ri < right_entries.len() && right_entries[ri].0 == *left_place {
            if !left_value.leq(&right_entries[ri].1) {
                return false;
            }
            ri += 1;
        } else if !left_value.leq(&D::bottom()) {
            return false;
        }
    }
    true
}

fn join_single<D>(target: &mut PlaceMap<D>, place: PlaceId, incoming: &D) -> Changed
where
    D: AbstractDomain,
{
    if incoming.is_bottom() {
        return Changed::No;
    }
    match target.entries.binary_search_by_key(&place, |(key, _)| *key) {
        Ok(index) => target.entries[index].1.join_into(incoming),
        Err(index) => {
            target.entries.insert(index, (place, incoming.clone()));
            Changed::Yes
        }
    }
}

fn widen_place_map<D>(
    output: &mut PlaceMap<D>,
    current: &PlaceMap<D>,
    next: &PlaceMap<D>,
    site: &WidenSite,
    fuel: WidenFuel,
) where
    D: AbstractDomain,
{
    let mut merged = Vec::with_capacity(current.entries.len().max(next.entries.len()));
    let mut ci = 0usize;
    let mut ni = 0usize;
    while ci < current.entries.len() && ni < next.entries.len() {
        let (cur_place, cur_val) = &current.entries[ci];
        let (next_place, next_val) = &next.entries[ni];
        match cur_place.cmp(next_place) {
            Ordering::Less => {
                merged.push((*cur_place, cur_val.clone()));
                ci += 1;
            }
            Ordering::Equal => {
                let widened = cur_val.widen(next_val, site.clone(), fuel);
                if !widened.is_bottom() {
                    merged.push((*cur_place, widened));
                }
                ci += 1;
                ni += 1;
            }
            Ordering::Greater => {
                let widened = D::bottom().widen(next_val, site.clone(), fuel);
                if !widened.is_bottom() {
                    merged.push((*next_place, widened));
                }
                ni += 1;
            }
        }
    }
    while ci < current.entries.len() {
        merged.push(current.entries[ci].clone());
        ci += 1;
    }
    while ni < next.entries.len() {
        let (next_place, next_val) = &next.entries[ni];
        let widened = D::bottom().widen(next_val, site.clone(), fuel);
        if !widened.is_bottom() {
            merged.push((*next_place, widened));
        }
        ni += 1;
    }
    output.entries = merged;
}

fn push_map_parts<D>(slot: &str, values: &PlaceMap<D>, parts: &mut Vec<String>)
where
    D: AbstractDomain,
{
    for (place, domain) in values {
        for part in domain.stable_digest_parts() {
            parts.push(format!("slot={slot};place={};{part}", place.0));
        }
    }
}

fn nilness_from_literal(literal: &ConstantLiteral) -> Option<NilnessDomain> {
    match literal {
        ConstantLiteral::Null | ConstantLiteral::Undefined | ConstantLiteral::Nil => {
            Some(NilnessDomain::Nil)
        }
        ConstantLiteral::Bool(_) | ConstantLiteral::String(_) | ConstantLiteral::Number(_) => {
            Some(NilnessDomain::NonNil)
        }
        ConstantLiteral::Unknown(_) => None,
    }
}

fn truthiness_from_literal(literal: &ConstantLiteral) -> Option<TruthinessDomain> {
    match literal {
        ConstantLiteral::Null | ConstantLiteral::Undefined | ConstantLiteral::Nil => {
            Some(TruthinessDomain::Falsy)
        }
        ConstantLiteral::Bool(value) => Some(if *value {
            TruthinessDomain::Truthy
        } else {
            TruthinessDomain::Falsy
        }),
        ConstantLiteral::String(value) => Some(if value.is_empty() {
            TruthinessDomain::Falsy
        } else {
            TruthinessDomain::Truthy
        }),
        ConstantLiteral::Number(value) => Some(if is_zero_number_label(value) {
            TruthinessDomain::Falsy
        } else {
            TruthinessDomain::Truthy
        }),
        ConstantLiteral::Unknown(_) => Some(TruthinessDomain::top(TopReason::UnknownValue)),
    }
}

fn is_zero_number_label(value: &str) -> bool {
    matches!(value, "0" | "0.0" | "-0" | "-0.0")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis_neutral::domains::core::{
        ConstantDomain, ConstantLiteral, InitializednessDomain, NilnessDomain, StringDomain,
        TruthinessDomain,
    };
    use crate::analysis_neutral::domains::lattice::Changed;
    use crate::analysis_neutral::ids::PlaceId;

    fn string_constant(value: &str) -> ConstantDomain {
        ConstantDomain::from_literal(ConstantLiteral::String(value.to_string()))
    }

    #[test]
    fn product_join_into_joins_every_place_slot() {
        let place = PlaceId(1);
        let mut left = ProductState::entry();
        left.core.nilness.insert(place, NilnessDomain::Nil);
        left.core.truthiness.insert(place, TruthinessDomain::Truthy);
        left.core
            .initializedness
            .insert(place, InitializednessDomain::Initialized);

        let mut right = ProductState::entry();
        right.core.nilness.insert(place, NilnessDomain::NonNil);
        right.core.truthiness.insert(place, TruthinessDomain::Falsy);
        right
            .core
            .initializedness
            .insert(place, InitializednessDomain::Uninitialized);

        assert_eq!(left.join_into(&right), Changed::Yes);
        assert_eq!(left.core.nilness[&place], NilnessDomain::MaybeNil);
        assert_eq!(left.core.truthiness[&place], TruthinessDomain::Maybe);
        assert_eq!(
            left.core.initializedness[&place],
            InitializednessDomain::MaybeUninitialized
        );
    }

    #[test]
    fn stable_digest_parts_are_independent_of_insertion_order() {
        let mut first = ProductState::entry();
        first
            .core
            .constants
            .insert(PlaceId(2), string_constant("second"));
        first
            .core
            .constants
            .insert(PlaceId(1), string_constant("first"));

        let mut second = ProductState::entry();
        second
            .core
            .constants
            .insert(PlaceId(1), string_constant("first"));
        second
            .core
            .constants
            .insert(PlaceId(2), string_constant("second"));

        assert_eq!(first.stable_digest_parts(), second.stable_digest_parts());
    }

    #[test]
    fn reduce_value_only_derives_value_facts_from_constants() {
        let nullish = PlaceId(1);
        let route = PlaceId(2);
        let mut state = ProductState::entry();
        state
            .core
            .constants
            .insert(nullish, ConstantDomain::from_literal(ConstantLiteral::Null));
        state
            .core
            .constants
            .insert(route, string_constant("/users/:id"));

        assert_eq!(state.reduce_value_only(4), Changed::Yes);
        assert_eq!(state.core.nilness[&nullish], NilnessDomain::Nil);
        assert_eq!(state.core.truthiness[&nullish], TruthinessDomain::Falsy);
        assert_eq!(state.core.nilness[&route], NilnessDomain::NonNil);
        assert_eq!(state.core.truthiness[&route], TruthinessDomain::Truthy);
        assert_eq!(
            state.core.strings[&route],
            StringDomain::from_literal("/users/:id")
        );
    }
}
