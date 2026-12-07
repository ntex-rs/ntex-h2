use std::{cmp, collections::VecDeque, hash::BuildHasher, mem};

use ntex_http::{Method, header};

use super::{Header, header::HeaderRef};

/// HPACK encoder table
#[derive(Debug)]
pub(super) struct Table {
    mask: usize,
    indices: Vec<Option<Pos>>,
    slots: VecDeque<Slot>,
    values: Option<Box<ValueIndex>>,
    inserted: usize,
    // Size is in bytes
    size: usize,
    max_size: usize,
    // Changed by every insertion and resize
    version: usize,
}

#[derive(Debug, Clone, Copy)]
pub(super) enum Index {
    // The header is already fully indexed
    Indexed(usize),

    // The name is indexed, but not the value
    Name(usize),

    // The full header has been inserted into the table.
    Inserted(usize),

    // Only the value has been inserted (hpack table idx, slots idx)
    InsertedValue(usize, usize),

    // The header is not indexed by this table
    NotIndexed,
}

#[derive(Debug)]
struct Slot {
    hash: HashValue,
    header: Header,
    next: Option<usize>,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
struct Pos {
    index: usize,
    hash: HashValue,
}

#[derive(Debug, Copy, Clone, Eq, PartialEq)]
struct HashValue(usize);

/// Secondary index for regular fields. Positions are relative to the insertion
/// counter, so pushing a new slot does not invalidate older positions.
#[derive(Debug)]
struct ValueIndex {
    hasher: foldhash::fast::RandomState,
    entries: hashbrown::HashTable<usize>,
}

impl ValueIndex {
    #[cold]
    fn new(slots: &VecDeque<Slot>, inserted: usize) -> Self {
        let mut index = Self {
            hasher: foldhash::fast::RandomState::default(),
            entries: hashbrown::HashTable::with_capacity(slots.len()),
        };
        for i in 0..slots.len() {
            index.insert(slots, inserted, i);
        }
        index
    }

    fn find(
        &self,
        slots: &VecDeque<Slot>,
        inserted: usize,
        name_hash: HashValue,
        header: HeaderRef<'_>,
    ) -> Option<usize> {
        let hash = self.hasher.hash_one((name_hash.0, header.value_slice()));
        self.entries
            .find(hash, |pos| {
                let slot = &slots[pos.wrapping_add(inserted)];
                slot.hash == name_hash
                    && slot.header.name() == header.name()
                    && header.value_eq(&slot.header)
            })
            .map(|pos| pos.wrapping_add(inserted))
    }

    fn insert(&mut self, slots: &VecDeque<Slot>, inserted: usize, i: usize) {
        if matches!(slots[i].header, Header::Field { .. }) {
            let hash = |slot: &Slot| self.hasher.hash_one((slot.hash.0, slot.header.value_slice()));
            self.entries
                .insert_unique(hash(&slots[i]), i.wrapping_sub(inserted), |pos| {
                    hash(&slots[pos.wrapping_add(inserted)])
                });
        }
    }

    fn remove(&mut self, slot: &Slot, pos: usize) {
        if matches!(slot.header, Header::Field { .. }) {
            let hash = self.hasher.hash_one((slot.hash.0, slot.header.value_slice()));
            self.entries
                .find_entry(hash, |p| *p == pos)
                .expect("evicted field is in the value index")
                .remove();
        }
    }
}

const MAX_SIZE: usize = 1 << 16;
const DYN_OFFSET: usize = 62;
const VALUE_INDEX_THRESHOLD: usize = 8;

macro_rules! probe_loop {
    ($probe_var: ident < $len: expr, $body: expr) => {
        debug_assert!($len > 0);
        loop {
            if $probe_var < $len {
                $body
                $probe_var += 1;
            } else {
                $probe_var = 0;
            }
        }
    };
}

impl Table {
    pub(super) fn new(max_size: usize, capacity: usize) -> Table {
        if capacity == 0 {
            Table {
                mask: 0,
                indices: vec![],
                slots: VecDeque::new(),
                values: None,
                inserted: 0,
                size: 0,
                max_size,
                version: 0,
            }
        } else {
            let capacity = cmp::max(to_raw_capacity(capacity).next_power_of_two(), 8);

            Table {
                mask: capacity.wrapping_sub(1),
                indices: vec![None; capacity],
                slots: VecDeque::with_capacity(usable_capacity(capacity)),
                values: None,
                inserted: 0,
                size: 0,
                max_size,
                version: 0,
            }
        }
    }

    pub(super) fn capacity(&self) -> usize {
        usable_capacity(self.indices.len())
    }

    pub(super) fn max_size(&self) -> usize {
        self.max_size
    }

    /// Returns the table version, encoded indices stay valid while it is unchanged.
    pub(super) fn version(&self) -> usize {
        self.version
    }

    /// Returns the table index of an indexed header, `None` for `NotIndexed`.
    pub(super) fn resolve_idx(index: Index) -> Option<usize> {
        match index {
            Index::Indexed(idx) | Index::Name(idx) => Some(idx),
            Index::Inserted(idx) => Some(idx + DYN_OFFSET),
            Index::InsertedValue(_name_idx, slot_idx) => Some(slot_idx + DYN_OFFSET),
            Index::NotIndexed => None,
        }
    }

    /// Index the header in the HPACK table.
    pub(super) fn index(&mut self, header: HeaderRef<'_>) -> Index {
        // Check the static table
        let statik = index_static(header);

        // Don't index certain headers. This logic is borrowed from nghttp2.
        if header.skip_value_index() {
            // Right now, if this is true, the header name is always in the
            // static table. At some point in the future, this might not be true
            // and this logic will need to be updated.
            debug_assert!(statik.is_some(), "skip_value_index requires a static name");
            return Index::new(statik);
        }

        // If the header is already indexed by the static table, return that
        if let Some((n, true)) = statik {
            return Index::Indexed(n);
        }

        // The size is only needed when the header is inserted, large headers are
        // rejected there
        self.index_dynamic(header, statik)
    }

    /// Returns whether the header is too large to be inserted into the table.
    #[inline]
    fn is_large(&self, len: usize) -> bool {
        len * 4 > self.max_size * 3
    }

    fn index_dynamic(&mut self, header: HeaderRef<'_>, statik: Option<(usize, bool)>) -> Index {
        debug_assert!(Self::assert_valid_state("one"));

        if !header.is_sensitive() || header.len() + self.size < self.max_size {
            // Only grow internal storage if needed
            self.reserve_one();
        }

        if self.indices.is_empty() {
            // If `indices` is not empty, then it is impossible for all
            // `indices` entries to be `Some`. So, we only need to check for the
            // empty case.
            return Index::new(statik);
        }

        let hash = hash_header(header);

        let desired_pos = desired_pos(self.mask, hash);
        let mut probe = desired_pos;
        let mut dist = 0;

        // Start at the ideal position, checking all slots
        probe_loop!(probe < self.indices.len(), {
            if let Some(pos) = self.indices[probe] {
                // The slot is already occupied, but check if it has a lower
                // displacement.
                let their_dist = probe_distance(self.mask, pos.hash, probe);

                let slot_idx = pos.index.wrapping_add(self.inserted);

                if their_dist < dist {
                    // Index robinhood
                    return self.index_vacant(header, hash, dist, probe, statik);
                } else if pos.hash == hash && self.slots[slot_idx].header.name() == header.name() {
                    // Matching name, check values
                    return self.index_occupied(header, hash, probe, statik.map(|(n, _)| n));
                }
            } else {
                return self.index_vacant(header, hash, dist, probe, statik);
            }

            dist += 1;
        });
    }

    /// Looks up a header whose name is already in the table.
    ///
    /// `indices[probe]` references the newest entry with this name. Entries
    /// with the same name are linked from newest to oldest, so recently
    /// inserted values (for example a changing `date`) are found first.
    /// Eviction removes the oldest entries, so a link to an evicted slot ends
    /// the chain.
    ///
    /// `statik` is the static name index, a static full match never gets here.
    fn index_occupied(
        &mut self,
        header: HeaderRef<'_>,
        hash: HashValue,
        probe: usize,
        statik: Option<usize>,
    ) -> Index {
        debug_assert!(Self::assert_valid_state("top"));

        let head = self.indices[probe].unwrap().index;
        let head_real = head.wrapping_add(self.inserted);
        let mut real_idx = head_real;

        for depth in 1.. {
            if header.value_eq(&self.slots[real_idx].header) {
                // We have a full match!
                return Index::Indexed(real_idx + DYN_OFFSET);
            }

            let Some(next) = self.slots[real_idx].next else { break };
            real_idx = next.wrapping_add(self.inserted);
            if real_idx >= self.slots.len() {
                break;
            }

            // Keep the head hit cheap. Build the secondary index only when an
            // actual same-name search would otherwise examine a ninth value.
            // A changing Date alone would allocate an index on every active
            // connection. Search older dates normally until another field builds it.
            if (depth == VALUE_INDEX_THRESHOLD || (depth == 1 && self.values.is_some()))
                && let HeaderRef::Field { name, value } = header
                && (self.values.is_some() || *name != header::DATE)
            {
                if value.as_bytes().len() <= self.max_size {
                    let values = self
                        .values
                        .get_or_insert_with(|| Box::new(ValueIndex::new(&self.slots, self.inserted)));
                    if let Some(i) = values.find(&self.slots, self.inserted, hash, header) {
                        return Index::Indexed(i + DYN_OFFSET);
                    }
                }
                break;
            }
        }

        // Don't index large headers
        let len = header.len();
        if self.is_large(len) {
            return statik.map_or(Index::NotIndexed, Index::Name);
        }

        if header.is_sensitive() {
            return Index::Name(head_real + DYN_OFFSET);
        }

        // The name reference is resolved against the table before eviction,
        // so it stays valid even if the head is evicted below.
        let name_idx = statik.unwrap_or(head_real + DYN_OFFSET);

        // Point the name at the slot inserted below before evicting, so the
        // name keeps its position in `indices` even if all older entries with
        // this name are evicted.
        self.indices[probe] = Some(Pos {
            index: 0usize.wrapping_sub(self.inserted.wrapping_add(1)),
            hash,
        });
        self.update_size(len);
        self.insert(header.to_owned(), hash, Some(head));

        debug_assert!(Self::assert_valid_state("bottom"));

        Index::InsertedValue(name_idx, 0)
    }

    fn index_vacant(
        &mut self,
        header: HeaderRef<'_>,
        hash: HashValue,
        mut dist: usize,
        mut probe: usize,
        statik: Option<(usize, bool)>,
    ) -> Index {
        if header.is_sensitive() {
            return Index::new(statik);
        }

        // Don't index large headers
        let len = header.len();
        if self.is_large(len) {
            return Index::new(statik);
        }

        debug_assert!(Self::assert_valid_state("top"));
        debug_assert!(dist == 0 || self.indices[probe.wrapping_sub(1) & self.mask].is_some());

        if self.update_size(len) {
            while dist != 0 {
                let back = probe.wrapping_sub(1) & self.mask;

                if let Some(pos) = self.indices[back] {
                    let their_dist = probe_distance(self.mask, pos.hash, back);

                    if their_dist < (dist - 1) {
                        probe = back;
                        dist -= 1;
                    } else {
                        break;
                    }
                } else {
                    probe = back;
                    dist -= 1;
                }
            }
        }

        debug_assert!(Self::assert_valid_state("after update"));

        self.insert(header.to_owned(), hash, None);

        let pos_idx = 0usize.wrapping_sub(self.inserted);

        let prev = self.indices[probe].replace(Pos { index: pos_idx, hash });

        if let Some(mut prev) = prev {
            // Shift forward
            let mut probe = probe + 1;

            probe_loop!(probe < self.indices.len(), {
                let pos = &mut self.indices[probe];

                prev = match pos.replace(prev) {
                    Some(p) => p,
                    None => break,
                };
            });
        }

        debug_assert!(Self::assert_valid_state("bottom"));

        if let Some((n, _)) = statik {
            Index::InsertedValue(n, 0)
        } else {
            Index::Inserted(0)
        }
    }

    fn insert(&mut self, header: Header, hash: HashValue, next: Option<usize>) {
        self.inserted = self.inserted.wrapping_add(1);
        self.version = self.version.wrapping_add(1);

        // compact the entry, it does not retain a larger source buffer
        self.slots.push_front(Slot {
            hash,
            header: header.detach(),
            next,
        });
        if let Some(values) = &mut self.values {
            values.insert(&self.slots, self.inserted, 0);
        }
    }

    pub(super) fn resize(&mut self, size: usize) {
        if size < self.max_size {
            self.values = None;
        }
        self.max_size = size;
        self.version = self.version.wrapping_add(1);

        if size == 0 {
            self.size = 0;
            self.indices.fill(None);
            self.slots.clear();
            self.inserted = 0;
        } else {
            self.converge();
        }
    }

    fn update_size(&mut self, len: usize) -> bool {
        self.size += len;
        self.converge()
    }

    fn converge(&mut self) -> bool {
        let mut ret = false;

        while self.size > self.max_size {
            ret = true;
            self.evict();
        }

        ret
    }

    fn evict(&mut self) {
        let pos_idx = (self.slots.len() - 1).wrapping_sub(self.inserted);

        debug_assert!(!self.slots.is_empty());
        debug_assert!(Self::assert_valid_state("one"));

        // Remove the header
        let slot = self.slots.pop_back().unwrap();
        if let Some(values) = &mut self.values {
            values.remove(&slot, pos_idx);
        }
        let mut probe = desired_pos(self.mask, slot.hash);
        let mut dist = 0;

        // Update the size
        self.size -= slot.header.len();

        // `indices` references only the newest entry of each name. The evicted
        // slot is the oldest one, so it is referenced only if no newer entry
        // with its name exists; otherwise it is just the stale tail of that
        // name's chain.
        probe_loop!(probe < self.indices.len(), {
            let Some(pos) = self.indices[probe] else { break };

            if pos.index == pos_idx {
                self.indices[probe] = None;
                self.remove_phase_two(probe);
                break;
            }

            if probe_distance(self.mask, pos.hash, probe) < dist {
                break;
            }

            if pos.hash == slot.hash
                && self
                    .slots
                    .get(pos.index.wrapping_add(self.inserted))
                    .is_some_and(|s| s.header.name() == slot.header.name())
            {
                break;
            }

            dist += 1;
        });

        debug_assert!(Self::assert_valid_state("two"));
    }

    // Shifts all indices that were displaced by the header that has just been
    // removed.
    fn remove_phase_two(&mut self, probe: usize) {
        let mut last_probe = probe;
        let mut probe = probe + 1;

        probe_loop!(probe < self.indices.len(), {
            if let Some(pos) = self.indices[probe] {
                if probe_distance(self.mask, pos.hash, probe) > 0 {
                    self.indices[last_probe] = self.indices[probe].take();
                } else {
                    break;
                }
            } else {
                break;
            }

            last_probe = probe;
        });

        debug_assert!(Self::assert_valid_state("two"));
    }

    fn reserve_one(&mut self) {
        let len = self.slots.len();

        if len == self.capacity() {
            if len == 0 {
                let new_raw_cap = 8;
                self.mask = 8 - 1;
                self.indices = vec![None; new_raw_cap];
            } else {
                let raw_cap = self.indices.len();
                self.grow(raw_cap << 1);
            }
        }
    }

    #[inline]
    fn grow(&mut self, new_raw_cap: usize) {
        // This path can never be reached when handling the first allocation in
        // the map.

        debug_assert!(Self::assert_valid_state("top"));

        // find first ideally placed element -- start of cluster
        let mut first_ideal = 0;

        for (i, pos) in self.indices.iter().enumerate() {
            if let Some(pos) = *pos
                && 0 == probe_distance(self.mask, pos.hash, i)
            {
                first_ideal = i;
                break;
            }
        }

        // visit the entries in an order where we can simply reinsert them
        // into self.indices without any bucket stealing.
        let old_indices = mem::replace(&mut self.indices, vec![None; new_raw_cap]);
        self.mask = new_raw_cap.wrapping_sub(1);

        for &pos in &old_indices[first_ideal..] {
            self.reinsert_entry_in_order(pos);
        }

        for &pos in &old_indices[..first_ideal] {
            self.reinsert_entry_in_order(pos);
        }

        debug_assert!(Self::assert_valid_state("bottom"));
    }

    fn reinsert_entry_in_order(&mut self, pos: Option<Pos>) {
        if let Some(pos) = pos {
            // Find first empty bucket and insert there
            let mut probe = desired_pos(self.mask, pos.hash);

            probe_loop!(probe < self.indices.len(), {
                if self.indices[probe].is_none() {
                    // empty bucket, insert here
                    self.indices[probe] = Some(pos);
                    return;
                }

                debug_assert!({
                    let them = self.indices[probe].unwrap();
                    let their_distance = probe_distance(self.mask, them.hash, probe);
                    let our_distance = probe_distance(self.mask, pos.hash, probe);

                    their_distance >= our_distance
                });
            });
        }
    }

    #[cfg(not(test))]
    fn assert_valid_state(_: &'static str) -> bool {
        true
    }

    #[cfg(test)]
    fn assert_valid_state(_msg: &'static str) -> bool {
        /*
            // Checks that the internal map structure is valid
            //
            // Ensure all hash codes in indices match the associated slot
            for pos in &self.indices {
                if let Some(pos) = *pos {
                    let real_idx = pos.index.wrapping_add(self.inserted);

                    if real_idx.wrapping_add(1) != 0 {
                        assert!(real_idx < self.slots.len(),
                                "out of index; real={}; len={}, msg={}",
                                real_idx, self.slots.len(), msg);

                        assert_eq!(pos.hash, self.slots[real_idx].hash,
                                   "index hash does not match slot; msg={}", msg);
                    }
                }
            }

            // Every index is only available once
            for i in 0..self.indices.len() {
                if self.indices[i].is_none() {
                    continue;
                }

                for j in i+1..self.indices.len() {
                    assert_ne!(self.indices[i], self.indices[j],
                                "duplicate indices; msg={}", msg);
                }
            }

            for (index, slot) in self.slots.iter().enumerate() {
                let mut indexed = None;

                // First, see if the slot is indexed
                for (i, pos) in self.indices.iter().enumerate() {
                    if let Some(pos) = *pos {
                        let real_idx = pos.index.wrapping_add(self.inserted);
                        if real_idx == index {
                            indexed = Some(i);
                            // Already know that there is no dup, so break
                            break;
                        }
                    }
                }

                if let Some(actual) = indexed {
                    // Ensure that it is accessible..
                    let desired = desired_pos(self.mask, slot.hash);
                    let mut probe = desired;
                    let mut dist = 0;

                    probe_loop!(probe < self.indices.len(), {
                        assert!(self.indices[probe].is_some(),
                                "unexpected empty slot; probe={}; hash={:?}; msg={}",
                                probe, slot.hash, msg);

                        let pos = self.indices[probe].unwrap();

                        let their_dist = probe_distance(self.mask, pos.hash, probe);
                        let real_idx = pos.index.wrapping_add(self.inserted);

                        if real_idx == index {
                            break;
                        }

                        assert!(dist <= their_dist,
                                "could not find entry; actual={}; desired={}" +
                                "probe={}, dist={}; their_dist={}; index={}; msg={}",
                                actual, desired, probe, dist, their_dist,
                                index.wrapping_sub(self.inserted), msg);

                        dist += 1;
                    });
                } else {
                    // There is exactly one next link
                    let cnt = self.slots.iter().map(|s| s.next)
                        .filter(|n| *n == Some(index.wrapping_sub(self.inserted)))
                        .count();

                    assert_eq!(1, cnt, "more than one node pointing here; msg={}", msg);
                }
            }
        */

        // TODO: Ensure linked lists are correct: no cycles, etc...

        true
    }
}

#[cfg(test)]
impl Table {
    /// Returns the number of headers in the table
    pub(super) fn len(&self) -> usize {
        self.slots.len()
    }

    /// Returns the table size
    pub(super) fn size(&self) -> usize {
        self.size
    }
}

impl Index {
    fn new(v: Option<(usize, bool)>) -> Index {
        match v {
            None => Index::NotIndexed,
            Some((n, true)) => Index::Indexed(n),
            Some((n, false)) => Index::Name(n),
        }
    }
}

#[inline]
fn usable_capacity(cap: usize) -> usize {
    cap - cap / 4
}

#[inline]
fn to_raw_capacity(n: usize) -> usize {
    n + n / 3
}

#[inline]
fn desired_pos(mask: usize, hash: HashValue) -> usize {
    hash.0 & mask
}

#[inline]
fn probe_distance(mask: usize, hash: HashValue, current: usize) -> usize {
    current.wrapping_sub(desired_pos(mask, hash)) & mask
}

fn hash_header(header: HeaderRef<'_>) -> HashValue {
    const MASK: u64 = (MAX_SIZE as u64) - 1;

    HashValue((foldhash::fast::FixedState::default().hash_one(header.name()) & MASK) as usize)
}

/// Checks the static table for the header. If found, returns the index and a
/// boolean representing if the value matched as well.
fn index_static(header: HeaderRef<'_>) -> Option<(usize, bool)> {
    match header {
        HeaderRef::Field { name, value } => match *name {
            header::ACCEPT_CHARSET => Some((15, false)),
            header::ACCEPT_ENCODING => {
                if value == "gzip, deflate" {
                    Some((16, true))
                } else {
                    Some((16, false))
                }
            }
            header::ACCEPT_LANGUAGE => Some((17, false)),
            header::ACCEPT_RANGES => Some((18, false)),
            header::ACCEPT => Some((19, false)),
            header::ACCESS_CONTROL_ALLOW_ORIGIN => Some((20, false)),
            header::AGE => Some((21, false)),
            header::ALLOW => Some((22, false)),
            header::AUTHORIZATION => Some((23, false)),
            header::CACHE_CONTROL => Some((24, false)),
            header::CONTENT_DISPOSITION => Some((25, false)),
            header::CONTENT_ENCODING => Some((26, false)),
            header::CONTENT_LANGUAGE => Some((27, false)),
            header::CONTENT_LENGTH => Some((28, false)),
            header::CONTENT_LOCATION => Some((29, false)),
            header::CONTENT_RANGE => Some((30, false)),
            header::CONTENT_TYPE => Some((31, false)),
            header::COOKIE => Some((32, false)),
            header::DATE => Some((33, false)),
            header::ETAG => Some((34, false)),
            header::EXPECT => Some((35, false)),
            header::EXPIRES => Some((36, false)),
            header::FROM => Some((37, false)),
            header::HOST => Some((38, false)),
            header::IF_MATCH => Some((39, false)),
            header::IF_MODIFIED_SINCE => Some((40, false)),
            header::IF_NONE_MATCH => Some((41, false)),
            header::IF_RANGE => Some((42, false)),
            header::IF_UNMODIFIED_SINCE => Some((43, false)),
            header::LAST_MODIFIED => Some((44, false)),
            header::LINK => Some((45, false)),
            header::LOCATION => Some((46, false)),
            header::MAX_FORWARDS => Some((47, false)),
            header::PROXY_AUTHENTICATE => Some((48, false)),
            header::PROXY_AUTHORIZATION => Some((49, false)),
            header::RANGE => Some((50, false)),
            header::REFERER => Some((51, false)),
            header::REFRESH => Some((52, false)),
            header::RETRY_AFTER => Some((53, false)),
            header::SERVER => Some((54, false)),
            header::SET_COOKIE => Some((55, false)),
            header::STRICT_TRANSPORT_SECURITY => Some((56, false)),
            header::TRANSFER_ENCODING => Some((57, false)),
            header::USER_AGENT => Some((58, false)),
            header::VARY => Some((59, false)),
            header::VIA => Some((60, false)),
            header::WWW_AUTHENTICATE => Some((61, false)),
            _ => None,
        },
        HeaderRef::Authority(_) => Some((1, false)),
        HeaderRef::Method(v) => match *v {
            Method::GET => Some((2, true)),
            Method::POST => Some((3, true)),
            _ => Some((2, false)),
        },
        HeaderRef::Scheme(v) => match &**v {
            "http" => Some((6, true)),
            "https" => Some((7, true)),
            _ => Some((6, false)),
        },
        HeaderRef::Path(v) => match &**v {
            "/" => Some((4, true)),
            "/index.html" => Some((5, true)),
            _ => Some((4, false)),
        },
        HeaderRef::Protocol(..) => None,
        HeaderRef::Status(v) => match u16::from(*v) {
            200 => Some((8, true)),
            204 => Some((9, true)),
            206 => Some((10, true)),
            304 => Some((11, true)),
            400 => Some((12, true)),
            404 => Some((13, true)),
            500 => Some((14, true)),
            _ => Some((8, false)),
        },
    }
}

#[cfg(test)]
mod tests {
    use ntex_bytes::{ByteString, Bytes};
    use ntex_http::{HeaderName, HeaderValue};

    use super::*;

    /// STATEMENT: A long field chain reuses older values by name, including
    /// after the insertion counter wraps and the oldest entries are evicted.
    ///
    /// HOW:
    /// - Fill a 16-entry table near counter wrap, then insert four of the same
    ///   values under another name to evict the four oldest entries.
    /// - Check both names' surviving indices and reinsert an evicted value.
    #[test]
    fn value_index_tracks_live_fields() {
        let a = HeaderName::from_static("x-a");
        let b = HeaderName::from_static("x-b");
        let values: Vec<_> = (0..16)
            .map(|i| HeaderValue::from_bytes(format!("{i:02}").as_bytes()).unwrap())
            .collect();
        let field = |name, i: usize| HeaderRef::Field {
            name,
            value: &values[i],
        };
        let mut table = Table::new(16 * field(&a, 0).len(), 0);
        table.inserted = usize::MAX - 7;

        for i in 0..16 {
            table.index(field(&a, i));
        }
        assert!(table.values.is_some());
        for i in 4..8 {
            table.index(field(&b, i));
        }
        for i in 4..16 {
            assert!(matches!(table.index(field(&a, i)), Index::Indexed(n) if n == DYN_OFFSET + 19 - i));
        }
        for i in 4..8 {
            assert!(matches!(table.index(field(&b, i)), Index::Indexed(n) if n == DYN_OFFSET + 7 - i));
        }
        assert!(matches!(table.index(field(&a, 3)), Index::InsertedValue(..)));
    }

    /// STATEMENT: Short searches do not allocate a value index, and a table
    /// size reduction releases an existing index without losing surviving hits.
    ///
    /// HOW:
    /// - Revisit eight distinct values before inserting enough to require the index.
    /// - Shrink to two entries and check both indices, then clear the table and
    ///   check that a previously indexed field is inserted anew after regrowth.
    #[test]
    fn value_index_is_lazy_and_released_on_shrink() {
        let name = HeaderName::from_static("x-id");
        let values: Vec<_> = (0..12).map(HeaderValue::from).collect();
        let field = |i: usize| HeaderRef::Field {
            name: &name,
            value: &values[i],
        };
        let mut table = Table::new(4096, 0);
        for i in (0..8).chain(0..8) {
            table.index(field(i));
        }
        assert!(table.values.is_none());
        for i in 8..12 {
            table.index(field(i));
        }
        assert!(table.values.is_some());
        table.resize(field(10).len() + field(11).len());
        assert!(table.values.is_none());
        assert!(matches!(table.index(field(10)), Index::Indexed(63)));
        assert!(matches!(table.index(field(11)), Index::Indexed(62)));
        table.resize(0);
        table.resize(4096);
        assert!(matches!(table.index(field(10)), Index::Inserted(_)));
    }

    /// STATEMENT: Changing `Date` values do not create a secondary index, and
    /// older dates remain addressable before and after another field creates one.
    ///
    /// HOW:
    /// - Insert sixteen dates and look up the oldest without building the index.
    /// - Insert a long chain for a different field and check the same date's new index.
    #[test]
    fn dates_do_not_create_the_value_index() {
        let id = HeaderName::from_static("x-id");
        let date = header::DATE;
        let values: Vec<_> = (0..16)
            .map(|s| {
                HeaderValue::from_bytes(format!("Sun, 06 Nov 1994 08:49:{s:02} GMT").as_bytes()).unwrap()
            })
            .collect();
        let field = |name, i: usize| HeaderRef::Field {
            name,
            value: &values[i],
        };
        let mut table = Table::new(4096, 0);

        for i in 0..16 {
            table.index(field(&date, i));
        }
        assert!(matches!(table.index(field(&date, 0)), Index::Indexed(n) if n == DYN_OFFSET + 15));
        assert!(table.values.is_none());

        for i in 0..16 {
            table.index(field(&id, i));
        }
        assert!(table.values.is_some());
        assert!(matches!(table.index(field(&date, 0)), Index::Indexed(n) if n == DYN_OFFSET + 31));
    }

    /// STATEMENT: Inserted dynamic-table values do not retain a larger shared source
    /// allocation.
    ///
    /// HOW:
    /// - Create a custom field value and an authority from slices after a 16 KiB source prefix.
    /// - Assert `Table::index` inserts both entries, then drop the source buffer.
    /// - Check two slots exist and each stored value pointer lies outside the original
    ///   allocation range.
    #[test]
    fn test_entries_do_not_reference_source() {
        let mut data = vec![0; 16 * 1024];
        data.extend(&[b'v'; 40]);
        data.extend(&[b'a'; 40]);
        let src = Bytes::from(data);
        let range = src.as_ref().as_ptr_range();

        let mut table = Table::new(4096, 0);
        let value = HeaderValue::from_shared(src.slice(16 * 1024..16 * 1024 + 40)).unwrap();
        let name = HeaderName::from_static("x-custom");
        assert!(matches!(
            table.index(HeaderRef::Field {
                name: &name,
                value: &value
            }),
            Index::Inserted(_)
        ));
        let authority = ByteString::try_from(src.slice(16 * 1024 + 40..)).unwrap();
        assert!(matches!(
            table.index(HeaderRef::Authority(&authority)),
            Index::InsertedValue(..)
        ));
        drop(src);

        assert_eq!(table.slots.len(), 2);
        for slot in &table.slots {
            let ptr = match &slot.header {
                Header::Field { value, .. } => value.as_bytes().as_ptr(),
                Header::Authority(v) => v.as_bytes().as_ptr(),
                h => panic!("unexpected entry {h:?}"),
            };
            assert!(!range.contains(&ptr), "{:?}", slot.header);
        }
    }
}
