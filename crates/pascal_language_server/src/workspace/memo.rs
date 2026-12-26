//! Values which are computed once and dropped when what they were computed from changes.

use std::{
    any::{Any, TypeId},
    cell::RefCell,
    sync::Arc,
    time::{Duration, Instant},
};

use parking_lot::{Condvar, Mutex, RwLock};

use super::{Cancellable, UnitKey};

/// How long a thread waits for another one which computes the same value. Without a limit, threads
/// could wait for each other in circles: the other one may need this thread to finish a part of its
/// work.
const MAXIMUM_WAIT: Duration = Duration::from_millis(500);
const CANCELLATION_INTERVAL: Duration = Duration::from_millis(5);

type Value = Arc<dyn Any + Send + Sync>;

/// The state of the dependencies. A value is valid as long as its stamp is the current one.
pub(super) type Stamp = (u64, u64);

#[derive(Default)]
struct Flight {
    is_finished: Mutex<bool>,
    condition: Condvar,
}

enum State {
    Computing(Arc<Flight>),
    Computed(Value),
}

struct Entry {
    query: TypeId,
    stamp: Stamp,
    /// Whether the value goes together with the syntax tree of the whole unit.
    is_detail: bool,
    state: State,
}

/// The values of one unit. There are few kinds of them, so a list is enough.
#[derive(Default)]
pub(super) struct Memos {
    entries: RwLock<Vec<Entry>>,
}

thread_local! {
    static COMPUTING: RefCell<Vec<(UnitKey, TypeId)>> = const { RefCell::new(Vec::new()) };
}

/// Whether this thread is computing the value of the query for the unit further up on its stack.
pub(super) fn is_computing(unit: UnitKey, query: TypeId) -> bool {
    COMPUTING.with(|computing| computing.borrow().contains(&(unit, query)))
}

fn is_computing_anything() -> bool {
    COMPUTING.with(|computing| !computing.borrow().is_empty())
}

struct ComputingGuard;

impl ComputingGuard {
    fn new(unit: UnitKey, query: TypeId) -> Self {
        COMPUTING.with(|computing| computing.borrow_mut().push((unit, query)));
        Self
    }
}

impl Drop for ComputingGuard {
    fn drop(&mut self) {
        COMPUTING.with(|computing| computing.borrow_mut().pop());
    }
}

/// Wakes up those who wait, also after a panic or a cancellation.
struct FlightGuard<'a> {
    memos: &'a Memos,
    query: TypeId,
    flight: Arc<Flight>,
}

impl Drop for FlightGuard<'_> {
    fn drop(&mut self) {
        self.memos.entries.write().retain(|entry| {
            entry.query != self.query
                || !matches!(&entry.state, State::Computing(flight) if Arc::ptr_eq(flight, &self.flight))
        });
        *self.flight.is_finished.lock() = true;
        self.flight.condition.notify_all();
    }
}

enum Lookup {
    Found(Value),
    /// Another thread computes the value.
    Pending(Arc<Flight>),
    Missing,
}

impl Memos {
    fn lookup(&self, query: TypeId, stamp: Stamp) -> Lookup {
        match self
            .entries
            .read()
            .iter()
            .find(|entry| entry.query == query && entry.stamp == stamp)
            .map(|entry| &entry.state)
        {
            Some(State::Computed(value)) => Lookup::Found(value.clone()),
            Some(State::Computing(flight)) => Lookup::Pending(flight.clone()),
            None => Lookup::Missing,
        }
    }

    pub fn get<T: Send + Sync + 'static>(&self, stamp: Stamp) -> Option<Arc<T>> {
        match self.lookup(TypeId::of::<T>(), stamp) {
            Lookup::Found(value) => value.downcast().ok(),
            Lookup::Pending(_) | Lookup::Missing => None,
        }
    }

    pub fn get_or_compute<T: Send + Sync + 'static>(
        &self,
        unit: UnitKey,
        stamp: Stamp,
        is_detail: bool,
        check_cancelled: impl Fn() -> Cancellable<()>,
        compute: impl FnOnce() -> Cancellable<T>,
    ) -> Cancellable<Arc<T>> {
        let query = TypeId::of::<T>();
        let cast = |value: Value| value.downcast::<T>().ok();
        let flight = Arc::new(Flight::default());
        let mut deadline = None;
        loop {
            match self.lookup(query, stamp) {
                Lookup::Found(value) => {
                    if let Some(value) = cast(value) {
                        return Ok(value);
                    }
                    break;
                }
                // Someone could wait for what this thread is computing already.
                Lookup::Pending(flight) if !is_computing_anything() => {
                    let deadline = *deadline.get_or_insert_with(|| Instant::now() + MAXIMUM_WAIT);
                    if Instant::now() >= deadline {
                        break;
                    }
                    let mut is_finished = flight.is_finished.lock();
                    if !*is_finished {
                        flight
                            .condition
                            .wait_for(&mut is_finished, CANCELLATION_INTERVAL);
                    }
                    drop(is_finished);
                    check_cancelled()?;
                }
                Lookup::Pending(_) => break,
                Lookup::Missing => {
                    if self.announce(query, stamp, is_detail, &flight) {
                        break;
                    }
                }
            }
        }
        let _flight = FlightGuard {
            memos: self,
            query,
            flight,
        };
        check_cancelled()?;
        let value = {
            let _computing = ComputingGuard::new(unit, query);
            Arc::new(compute()?)
        };
        let mut entries = self.entries.write();
        let known = entries
            .iter()
            .find(|entry| entry.query == query && entry.stamp == stamp)
            .and_then(|entry| match &entry.state {
                State::Computed(value) => cast(value.clone()),
                State::Computing(_) => None,
            });
        if let Some(known) = known {
            return Ok(known);
        }
        entries.retain(|entry| entry.query != query);
        entries.push(Entry {
            query,
            stamp,
            is_detail,
            state: State::Computed(value.clone()),
        });
        Ok(value)
    }

    /// Lets others wait for a value. Returns false when another thread was faster.
    fn announce(&self, query: TypeId, stamp: Stamp, is_detail: bool, flight: &Arc<Flight>) -> bool {
        let mut entries = self.entries.write();
        let is_taken = entries
            .iter()
            .any(|entry| entry.query == query && entry.stamp == stamp);
        if !is_taken {
            entries.retain(|entry| entry.query != query);
            entries.push(Entry {
                query,
                stamp,
                is_detail,
                state: State::Computing(flight.clone()),
            });
        }
        !is_taken
    }

    /// Drops what belongs to the syntax tree of the whole unit.
    pub fn drop_details(&self) {
        self.retain(|entry| !entry.is_detail);
    }

    pub fn clear(&self) {
        self.retain(|_| false);
    }

    fn retain(&self, keep: impl Fn(&Entry) -> bool) {
        let mut dropped = Vec::new();
        {
            let mut entries = self.entries.write();
            let mut index = 0;
            while let Some(entry) = entries.get(index) {
                if keep(entry) || matches!(entry.state, State::Computing(_)) {
                    index += 1;
                } else {
                    dropped.push(entries.swap_remove(index));
                }
            }
        }
        // Outside of the lock: values can be large.
        drop(dropped);
    }
}

/// One value which does not belong to a unit.
pub(super) struct Cached<T> {
    value: RwLock<Option<(Stamp, Arc<T>)>>,
}

impl<T> Default for Cached<T> {
    fn default() -> Self {
        Self {
            value: RwLock::new(None),
        }
    }
}

impl<T> Cached<T> {
    pub fn get_or_compute(
        &self,
        stamp: Stamp,
        compute: impl FnOnce() -> Cancellable<T>,
    ) -> Cancellable<Arc<T>> {
        let known = |value: &Option<(Stamp, Arc<T>)>| {
            value
                .as_ref()
                .filter(|(known, _)| *known == stamp)
                .map(|(_, value)| value.clone())
        };
        if let Some(value) = known(&self.value.read()) {
            return Ok(value);
        }
        let computed = Arc::new(compute()?);
        let mut value = self.value.write();
        if let Some(value) = known(&value) {
            return Ok(value);
        }
        *value = Some((stamp, computed.clone()));
        Ok(computed)
    }
}
