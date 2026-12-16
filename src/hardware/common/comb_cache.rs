//! Host-side, bounded combinational memoization. These are NOT simulated
//! registers: a miss is evaluated immediately, without advancing the clock.
use std::cell::{Cell, RefCell};

/// One-entry value cache. Match the complete dependency key, not just a cycle
/// number. The key is constructed only on a miss (large Apps are common).
pub struct Memo<K, V> {
    entry: RefCell<Option<(K, V)>>,
}

impl<K, V> Default for Memo<K, V> {
    fn default() -> Self { Self { entry: RefCell::new(None) } }
}

impl<K, V> Memo<K, V> {
    pub fn clear(&mut self) { *self.entry.get_mut() = None; }
}

impl<K, V: Clone> Memo<K, V> {
    #[inline]
    pub fn get_or_compute(
        &self,
        matches: impl FnOnce(&K) -> bool,
        compute: impl FnOnce() -> (K, V),
    ) -> V {
        if enabled() {
            if let Some((key, value)) = self.entry.borrow().as_ref() {
                if matches(key) { return value.clone(); }
            }
            let (key, value) = compute();
            *self.entry.borrow_mut() = Some((key, value.clone()));
            value
        } else {
            compute().1
        }
    }
}

/// Small decode cache scoped to stable *clocked* state. Input-dependent
/// decodes must still supply a key for ALL live input dependencies.
/// The owner clears the cache at its state-change boundary.
pub struct EdgeMemo<K, V> {
    entry: Cell<Option<(K, V)>>,
}
impl<K, V> Default for EdgeMemo<K, V> {
    fn default() -> Self { Self { entry: Cell::new(None) } }
}
impl<K, V> EdgeMemo<K, V> {
    pub fn clear(&mut self) { *self.entry.get_mut() = None; }
}
impl<K: Copy + PartialEq, V: Copy> EdgeMemo<K, V> {
    #[inline]
    pub fn get(&self, active: bool, key: K, compute: impl FnOnce() -> V) -> V {
        if active && enabled() {
            if let Some((old, value)) = self.entry.get() {
                if old == key { return value; }
            }
            let value = compute();
            self.entry.set(Some((key, value)));
            value
        } else {
            compute()
        }
    }
}

#[cfg(not(test))]
#[inline(always)]
pub fn enabled() -> bool { true }

#[cfg(test)]
thread_local! { static CACHE_ENABLED: Cell<bool> = const { Cell::new(true) }; }
#[cfg(test)]
#[inline]
pub fn enabled() -> bool { CACHE_ENABLED.with(Cell::get) }

/// Test-only reference mode. Thread local so concurrent unit tests do not
/// affect one another. Restore the flag even if the reference run panics.
#[cfg(test)]
pub fn without_cache<R>(f: impl FnOnce() -> R) -> R {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) { CACHE_ENABLED.with(|c| c.set(self.0)); }
    }
    let _restore = Restore(CACHE_ENABLED.with(|c| c.replace(false)));
    f()
}

#[test]
fn memo_reuses_only_matching_dependencies() {
    let memo = Memo::<u32, u32>::default();
    let calls = Cell::new(0);
    let eval = |key| memo.get_or_compute(|old| *old == key, || {
        calls.set(calls.get() + 1);
        (key, key + 1)
    });
    assert_eq!(eval(3), 4);
    assert_eq!(eval(3), 4);
    assert_eq!(calls.get(), 1);
    assert_eq!(eval(4), 5);
    assert_eq!(without_cache(|| eval(4)), 5);
    assert_eq!(calls.get(), 3);
}
