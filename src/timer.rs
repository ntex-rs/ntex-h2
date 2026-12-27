#![allow(clippy::mutable_key_type)]
use std::collections::{BTreeMap, VecDeque};
use std::{cell::Cell, cell::RefCell, mem, rc::Weak, time::Duration, time::Instant};

use ntex_util::time::{Seconds, now, sleep};
use ntex_util::{HashMap, HashSet, spawn};

use crate::connection::{Connection, ConnectionState};
use crate::stream::StreamRef;

/// Number of drained buckets kept for reuse.
const CAP: usize = 4;
/// Larger drained buckets are released instead of being kept for reuse.
const MAX_CACHED_CAPACITY: usize = 128;
const SEC: Duration = Duration::from_secs(1);
/// Timer maps and batches are checked for excess capacity every `SHRINK_TICKS` ticks.
const SHRINK_TICKS: u32 = 30;
/// Capacity below this bound is kept.
const SHRINK_MIN_CAPACITY: usize = 1024;

thread_local! {
    static TIMER: Inner = Inner {
        running: Cell::new(false),
        base: Cell::new(Instant::now()),
        current: Cell::new(0),
        next_id: Cell::new(0),
        storage: RefCell::new(InnerMut {
            cache: VecDeque::with_capacity(CAP),
            streams: HashMap::default(),
            notifications: BTreeMap::default(),
            connections: HashMap::default(),
            deadlines: BTreeMap::default(),
        })
    }
}

struct Inner {
    running: Cell<bool>,
    // instant of tick `0`
    base: Cell<Instant>,
    // current tick, in seconds since `base`
    current: Cell<u32>,
    next_id: Cell<u64>,
    storage: RefCell<InnerMut>,
}

struct InnerMut {
    cache: VecDeque<HashSet<StreamRef>>,
    // stream capacity deadlines
    streams: HashMap<StreamRef, u32>,
    // streams by deadline, stale entries are skipped on expiry
    notifications: BTreeMap<u32, HashSet<StreamRef>>,
    // connection keep-alive and settings deadlines, keyed by connection id
    connections: HashMap<u64, ConnectionTimer>,
    // connection ids by deadline, stale ids are skipped on expiry
    deadlines: BTreeMap<u32, Vec<u64>>,
}

struct ConnectionTimer {
    con: Weak<ConnectionState>,
    settings_timeout: u32,
    ping_timeout: u32,
    settings: Option<u32>,
    ping: Option<u32>,
}

impl ConnectionTimer {
    fn is_empty(&self) -> bool {
        self.settings.is_none() && self.ping.is_none()
    }
}

/// Returns the capacity to shrink to, if less than a quarter of a large capacity is used.
fn shrink_target(len: usize, capacity: usize) -> Option<usize> {
    (capacity > SHRINK_MIN_CAPACITY && len < capacity / 4).then_some(len * 2)
}

fn shrink_vec<T>(items: &mut Vec<T>) {
    if let Some(target) = shrink_target(items.len(), items.capacity()) {
        items.shrink_to(target);
    }
}

impl InnerMut {
    /// Releases the excess capacity left by a burst of connections or streams.
    fn shrink(&mut self) {
        if let Some(target) = shrink_target(self.connections.len(), self.connections.capacity()) {
            self.connections.shrink_to(target);
        }
        if let Some(target) = shrink_target(self.streams.len(), self.streams.capacity()) {
            self.streams.shrink_to(target);
        }
    }

    fn unregister(&mut self, io: &StreamRef) {
        if let Some(id) = self.streams.remove(io)
            && let Some(streams) = self.notifications.get_mut(&id)
        {
            streams.remove(io);
        }
    }

    fn add_deadline(&mut self, id: u64, hnd: u32) {
        self.deadlines.entry(hnd).or_default().push(id);
    }

    fn is_empty(&self) -> bool {
        self.notifications.is_empty() && self.deadlines.is_empty()
    }

    /// Keeps a drained bucket for reuse; burst-sized buckets are released.
    fn recycle(&mut self, items: HashSet<StreamRef>) {
        debug_assert!(items.is_empty());
        if self.cache.len() < CAP && items.capacity() <= MAX_CACHED_CAPACITY {
            self.cache.push_back(items);
        }
    }
}

pub(crate) fn unregister(io: &StreamRef) {
    // thread-local storage can be destroyed already on thread shutdown. A busy
    // storage keeps the stale entry until its deadline.
    let _ = TIMER.try_with(|timer| {
        if let Ok(mut inner) = timer.storage.try_borrow_mut() {
            inner.unregister(io);
        }
    });
}

pub(crate) fn register(timeout: Seconds, io: &StreamRef) {
    TIMER.with(|timer| {
        timer.update_current();

        let hnd = timer.current.get() + u32::from(timeout.0);
        let mut inner = timer.storage.borrow_mut();

        if let Some(item) = inner.notifications.range_mut(hnd..=hnd).next() {
            item.1.insert(io.clone());
        } else {
            let mut items = inner.cache.pop_front().unwrap_or_default();
            items.insert(io.clone());
            inner.notifications.insert(hnd, items);
        }

        // a re-registered stream leaves its previous bucket
        if let Some(key) = inner.streams.get(io).copied()
            && key != hnd
            && let Some(items) = inner.notifications.get_mut(&key)
        {
            items.remove(io);
        }
        inner.streams.insert(io.clone(), hnd);
        drop(inner);

        timer.start();
    });
}

/// Registers connection settings and keep-alive deadlines.
///
/// A zero timeout disables the corresponding deadline.
///
/// Returns the connection timer id, or `0` if both deadlines are disabled.
pub(crate) fn register_connection(con: Weak<ConnectionState>, settings: Seconds, ping: Seconds) -> u64 {
    if !settings.non_zero() && !ping.non_zero() {
        return 0;
    }

    TIMER.with(|timer| {
        timer.update_current();

        let id = timer.next_id.get() + 1;
        timer.next_id.set(id);

        let current = timer.current.get();
        let deadline = |timeout: Seconds| timeout.non_zero().then(|| current + u32::from(timeout.0));
        let entry = ConnectionTimer {
            con,
            settings_timeout: u32::from(settings.0),
            ping_timeout: u32::from(ping.0),
            settings: deadline(settings),
            ping: deadline(ping),
        };

        let mut inner = timer.storage.borrow_mut();
        for hnd in [entry.settings, entry.ping].into_iter().flatten() {
            inner.add_deadline(id, hnd);
        }
        inner.connections.insert(id, entry);
        drop(inner);

        timer.start();
        id
    })
}

/// Removes connection deadlines and releases the connection reference.
pub(crate) fn unregister_connection(id: u64) {
    if id != 0 {
        // thread-local storage can be destroyed already on thread shutdown. A
        // busy storage drops the stale entry once its deadlines expire.
        let _ = TIMER.try_with(|timer| {
            if let Ok(mut inner) = timer.storage.try_borrow_mut() {
                inner.connections.remove(&id)
            } else {
                None
            }
        });
    }
}

/// Removes the settings deadline after the local settings are acknowledged.
pub(crate) fn settings_acked(id: u64) {
    if id != 0 {
        TIMER.with(|timer| {
            let mut inner = timer.storage.borrow_mut();
            if let Some(entry) = inner.connections.get_mut(&id) {
                entry.settings = None;
                if entry.is_empty() {
                    inner.connections.remove(&id);
                }
            }
        });
    }
}

impl Inner {
    /// Sets up the current tick if the timer driver does not run.
    fn update_current(&self) {
        if !self.running.get() {
            let current = (now() - self.base.get()).as_secs() as u32;
            self.current.set(current);
            log::debug!("Timer driver does not run, current: {current}");
        }
    }

    fn start(&self) {
        if !self.running.get() {
            self.running.set(true);
            spawn(driver());
        }
    }

    /// Collects expired stream and connection deadlines up to `current`.
    fn expire(
        &self,
        current: u32,
        streams: &mut Vec<StreamRef>,
        connections: &mut Vec<(u64, Weak<ConnectionState>, bool, bool)>,
    ) {
        let mut inner = self.storage.borrow_mut();
        while let Some(key) = inner.notifications.keys().next() {
            let key = *key;
            if key <= current {
                let mut items = inner.notifications.remove(&key).unwrap();
                for io in items.drain() {
                    if let Some(hnd) = inner.streams.remove(&io) {
                        if hnd == key {
                            streams.push(io);
                        } else {
                            inner.streams.insert(io, hnd);
                        }
                    }
                }
                inner.recycle(items);
            } else {
                break;
            }
        }

        while let Some(entry) = inner.deadlines.first_entry() {
            if *entry.key() > current {
                break;
            }
            let (key, ids) = entry.remove_entry();
            for id in ids {
                if let Some(entry) = inner.connections.get_mut(&id) {
                    let settings = entry.settings == Some(key);
                    let ping = entry.ping == Some(key);
                    if settings {
                        entry.settings = None;
                    }
                    if ping {
                        entry.ping = None;
                    }
                    if settings || ping {
                        connections.push((id, entry.con.clone(), settings, ping));
                    }
                }
            }
        }
    }

    /// Schedules expired deadlines again or drops the finished connection entry.
    fn reschedule(&self, id: u64, current: u32, settings: bool, ping: bool) {
        let mut inner = self.storage.borrow_mut();
        if let Some(entry) = inner.connections.get_mut(&id) {
            let settings = settings.then_some(current + entry.settings_timeout);
            let ping = ping.then_some(current + entry.ping_timeout);
            entry.settings = settings.or(entry.settings);
            entry.ping = ping.or(entry.ping);
            if entry.is_empty() {
                inner.connections.remove(&id);
                return;
            }
            for hnd in [settings, ping].into_iter().flatten() {
                inner.add_deadline(id, hnd);
            }
        }
    }
}

async fn driver() {
    let guard = TimerGuard;
    let mut streams = Vec::new();
    let mut connections = Vec::new();
    loop {
        sleep(SEC).await;
        let current = TIMER.with(|timer| {
            let current = timer.current.get();
            timer.current.set(current + 1);
            timer.expire(current, &mut streams, &mut connections);
            current
        });

        // notify streams and connections outside of the storage borrow; a timeout
        // can fail other streams and unregister their timers
        for io in streams.drain(..) {
            io.capacity_timeout();
        }
        for (id, con, settings, ping) in connections.drain(..) {
            let (settings, ping) = Connection::timer_expired(&con, settings, ping);
            drop(con);
            TIMER.with(|timer| timer.reschedule(id, current, settings, ping));
        }

        if current.is_multiple_of(SHRINK_TICKS) {
            TIMER.with(|timer| timer.storage.borrow_mut().shrink());
            shrink_vec(&mut streams);
            shrink_vec(&mut connections);
        }

        // new registrations during notification keep the driver running
        let stop = TIMER.with(|timer| {
            if timer.storage.borrow().is_empty() {
                timer.running.set(false);
                true
            } else {
                false
            }
        });
        if stop {
            break;
        }
    }
    drop(guard);
}

struct TimerGuard;

impl Drop for TimerGuard {
    fn drop(&mut self) {
        // thread local storage can be destroyed already on thread shutdown
        let (streams, _notifications, _connections) = TIMER
            .try_with(|timer| {
                timer.running.set(false);
                let mut inner = timer.storage.borrow_mut();
                inner.deadlines.clear();
                (
                    mem::take(&mut inner.streams),
                    mem::take(&mut inner.notifications),
                    mem::take(&mut inner.connections),
                )
            })
            .unwrap_or_default();

        // release stream references outside of the storage borrow
        for io in streams.into_keys() {
            io.stop_capacity_timer();
        }
    }
}

#[cfg(test)]
pub(crate) fn cancel() {
    drop(TimerGuard);
}

#[cfg(test)]
pub(crate) fn is_registered(io: &StreamRef) -> bool {
    TIMER.with(|timer| timer.storage.borrow().streams.contains_key(io))
}

#[cfg(test)]
pub(crate) fn is_running() -> bool {
    TIMER.with(|timer| timer.running.get())
}

/// Returns `(settings, ping)` deadline presence of a registered connection.
#[cfg(test)]
pub(crate) fn connection_deadlines(id: u64) -> Option<(bool, bool)> {
    TIMER.with(|timer| {
        let inner = timer.storage.borrow();
        inner
            .connections
            .get(&id)
            .map(|e| (e.settings.is_some(), e.ping.is_some()))
    })
}

#[cfg(test)]
mod tests {
    use ntex_io::{Io, testing::IoTest};
    use ntex_service::cfg::SharedCfg;
    use ntex_util::{channel::pool, time::Millis};

    use super::*;
    use crate::{ServiceConfig, codec::Codec, connection::Connection, frame::StreamId};

    fn cached() -> Vec<usize> {
        TIMER.with(|timer| {
            let inner = timer.storage.borrow();
            inner.cache.iter().map(HashSet::capacity).collect()
        })
    }

    /// STATEMENT: The bucket cache holds at most `CAP` drained buckets, none larger than
    /// `MAX_CACHED_CAPACITY`.
    ///
    /// HOW:
    /// - Recycle `CAP + 2` small buckets and verify only `CAP` are cached.
    /// - Recycle an oversized bucket into an empty cache and verify it is released, while a
    ///   bucket at the capacity bound is kept.
    #[test]
    fn recycle_bounds_cache() {
        let mut inner = InnerMut {
            cache: VecDeque::new(),
            streams: HashMap::default(),
            notifications: BTreeMap::default(),
            connections: HashMap::default(),
            deadlines: BTreeMap::default(),
        };
        for _ in 0..CAP + 2 {
            inner.recycle(HashSet::default());
        }
        assert_eq!(inner.cache.len(), CAP);

        inner.cache.clear();
        let mut items = HashSet::default();
        items.reserve(MAX_CACHED_CAPACITY * 8);
        inner.recycle(items);
        assert_eq!(inner.cache.len(), 0);

        let mut items = HashSet::default();
        items.reserve(MAX_CACHED_CAPACITY / 2);
        assert!(items.capacity() <= MAX_CACHED_CAPACITY);
        inner.recycle(items);
        assert_eq!(inner.cache.len(), 1);
    }

    /// STATEMENT: The driver's notification buffers release burst capacity once less than a
    /// quarter of it is used, and keep it otherwise.
    ///
    /// HOW:
    /// - Call `shrink_vec` on a buffer with capacity above `SHRINK_MIN_CAPACITY` and ten items,
    ///   and verify its capacity drops below `SHRINK_MIN_CAPACITY` and the items are kept.
    /// - Call it on a buffer of the same capacity filled to half and verify the capacity is
    ///   unchanged.
    #[test]
    fn shrink_vec_releases_unused_burst_capacity() {
        let mut items: Vec<usize> = Vec::with_capacity(SHRINK_MIN_CAPACITY * 4);
        items.extend(0..10);
        shrink_vec(&mut items);
        assert!(items.capacity() < SHRINK_MIN_CAPACITY);
        assert_eq!(items, (0..10).collect::<Vec<_>>());

        let mut items: Vec<usize> = Vec::with_capacity(SHRINK_MIN_CAPACITY * 4);
        let capacity = items.capacity();
        items.extend(0..capacity / 2);
        shrink_vec(&mut items);
        assert_eq!(items.capacity(), capacity);
    }

    /// STATEMENT: The timer driver releases the connection map capacity left by a burst once
    /// most connections are unregistered.
    ///
    /// HOW:
    /// - Register 2000 connection keep-alive timers, then unregister all but one, which keeps
    ///   the driver running.
    /// - Move the current tick to a multiple of `SHRINK_TICKS` so the next tick shrinks.
    /// - Wait for one tick and verify the map capacity dropped below `SHRINK_MIN_CAPACITY`.
    #[ntex::test]
    async fn burst_connection_map_is_shrunk() {
        let ids: Vec<_> = (0..2000)
            .map(|_| register_connection(Weak::new(), Seconds::ZERO, Seconds(600)))
            .collect();
        for id in &ids[1..] {
            unregister_connection(*id);
        }
        let capacity = || TIMER.with(|timer| timer.storage.borrow().connections.capacity());
        assert!(capacity() > SHRINK_MIN_CAPACITY);

        TIMER.with(|timer| {
            let current = timer.current.get();
            timer.current.set(current.next_multiple_of(SHRINK_TICKS));
        });
        sleep(Millis(1500)).await;
        assert!(capacity() < SHRINK_MIN_CAPACITY);
        assert_eq!(connection_deadlines(ids[0]), Some((false, true)));
        unregister_connection(ids[0]);
    }

    /// STATEMENT: A burst of capacity timers does not leave its bucket allocation cached after
    /// the deadline passes, while a small bucket is kept for reuse.
    ///
    /// HOW:
    /// - Register 1000 streams for a one-second deadline and two streams for a two-second
    ///   deadline, then unregister them all, as when capacity recovers.
    /// - Wait until both deadlines expire and the timer task stops.
    /// - Verify the cache holds only the small bucket, within `MAX_CACHED_CAPACITY`.
    #[ntex::test]
    async fn burst_bucket_is_released() {
        // connection deadlines would keep the shared driver running
        let cfg = SharedCfg::new("SRV")
            .add(
                ServiceConfig::new()
                    .set_ping_timeout(Seconds::ZERO)
                    .set_settings_timeout(Seconds::ZERO),
            )
            .build();
        let (wire, _peer) = IoTest::create();
        let io = Io::new(wire, cfg.clone());
        let con = Connection::new(
            true,
            io.get_ref(),
            Codec::default(),
            cfg.get(),
            false,
            false,
            pool::new(),
        );
        let stream = |id: u32| StreamRef::new(StreamId::from(id * 2 + 1), true, con.clone());

        let burst: Vec<_> = (0..1000).map(stream).collect();
        let small: Vec<_> = (1000..1002).map(stream).collect();
        for io in &burst {
            register(Seconds(1), io);
        }
        for io in &small {
            register(Seconds(2), io);
        }
        for io in burst.iter().chain(&small) {
            unregister(io);
        }

        sleep(Millis(3500)).await;
        assert!(!TIMER.with(|timer| timer.running.get()));
        let cache = cached();
        assert_eq!(cache.len(), 1);
        assert!(cache[0] <= MAX_CACHED_CAPACITY);
    }

    /// STATEMENT: Unregistering a stream during thread-local destruction, after the timer
    /// storage is destroyed, does not panic.
    ///
    /// HOW:
    /// - On a new thread, initialize a thread-local stream holder before the timer storage, so
    ///   the timer storage is destroyed first on thread exit.
    /// - Run a runtime that registers a stream capacity timer and moves the stream into the
    ///   holder.
    /// - The holder's destructor unregisters the stream; verify it runs after the timer storage
    ///   is destroyed and does not panic.
    #[test]
    fn unregister_during_thread_local_destruction() {
        use std::panic::{AssertUnwindSafe, catch_unwind};
        use std::sync::atomic::{AtomicU8, Ordering};

        const DONE: u8 = 1;
        const PANICKED: u8 = 2;
        const TIMER_ALIVE: u8 = 3;
        static RESULT: AtomicU8 = AtomicU8::new(0);

        struct Holder(RefCell<Option<StreamRef>>);

        impl Drop for Holder {
            fn drop(&mut self) {
                if let Some(io) = self.0.take() {
                    let res = if TIMER.try_with(|_| ()).is_ok() {
                        TIMER_ALIVE
                    } else if catch_unwind(AssertUnwindSafe(|| unregister(&io))).is_err() {
                        PANICKED
                    } else {
                        DONE
                    };
                    RESULT.store(res, Ordering::SeqCst);
                }
            }
        }

        thread_local! {
            static HOLDER: Holder = const { Holder(RefCell::new(None)) };
        }

        std::thread::spawn(|| {
            HOLDER.with(|_| ());
            ntex::rt::System::build()
                .name("tls")
                .testing()
                .build(ntex::rt::DefaultRuntime)
                .block_on(async {
                    let cfg = SharedCfg::new("SRV").add(ServiceConfig::new()).build();
                    let (wire, _peer) = IoTest::create();
                    let io = Io::new(wire, cfg.clone());
                    let con = Connection::new(
                        true,
                        io.get_ref(),
                        Codec::default(),
                        cfg.get(),
                        false,
                        false,
                        pool::new(),
                    );
                    let stream = StreamRef::new(StreamId::from(1), true, con);
                    register(Seconds(5), &stream);
                    HOLDER.with(|holder| *holder.0.borrow_mut() = Some(stream));
                });
        })
        .join()
        .unwrap();
        assert_eq!(RESULT.load(Ordering::SeqCst), DONE);
    }
}
