//! Values compiled from definition text — CSS selectors, regular expressions —
//! reused for the length of one engine step.
//!
//! One step reads one tracker response, and its row loop compiles the same
//! few selectors and patterns once per row. Inside [`scoped`] each distinct
//! text is compiled once; the cache is emptied when the outermost scope ends,
//! so nothing compiled for one response is held while the component waits on
//! the next. Outside a scope every lookup compiles afresh and keeps nothing.
//!
//! Each cache holds at most [`MAX_ENTRIES`] values and is emptied when a new
//! text would pass that, which bounds a step whose templated selectors or
//! patterns render differently on every row. A failed compile is not kept.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::thread::LocalKey;

/// The most values one cache holds.
pub(crate) const MAX_ENTRIES: usize = 256;

/// One cache: compiled values keyed by the exact text they were compiled from.
pub(crate) type Cache<V> = RefCell<HashMap<String, Rc<V>>>;

thread_local! {
    static DEPTH: Cell<usize> = const { Cell::new(0) };
    static CLEARERS: RefCell<Vec<fn()>> = const { RefCell::new(Vec::new()) };
}

/// Keeps the step caches live, emptying them when the outermost one is dropped.
pub(crate) struct Scope(());

impl Drop for Scope {
    fn drop(&mut self) {
        let depth = DEPTH.with(|depth| {
            let remaining = depth.get().saturating_sub(1);
            depth.set(remaining);
            remaining
        });
        if depth == 0 {
            let clearers = CLEARERS.with(|clearers| std::mem::take(&mut *clearers.borrow_mut()));
            for clear in clearers {
                clear();
            }
        }
    }
}

/// Keep the step caches live for as long as the result is held.
pub(crate) fn enter() -> Scope {
    DEPTH.with(|depth| depth.set(depth.get() + 1));
    Scope(())
}

/// Run `work` with the step caches live.
pub(crate) fn scoped<T>(work: impl FnOnce() -> T) -> T {
    let _scope = enter();
    work()
}

/// The value compiled from `text`, compiled by `compile` the first time the
/// current scope asks for it.
pub(crate) fn get_or_compile<V: 'static, E>(
    cache: &'static LocalKey<Cache<V>>,
    clear: fn(),
    text: &str,
    compile: impl FnOnce() -> Result<V, E>,
) -> Result<Rc<V>, E> {
    if DEPTH.with(Cell::get) == 0 {
        return compile().map(Rc::new);
    }
    if let Some(value) = cache.with(|cache| cache.borrow().get(text).cloned()) {
        return Ok(value);
    }
    let value = Rc::new(compile()?);
    cache.with(|cache| {
        let mut cache = cache.borrow_mut();
        if cache.is_empty() {
            CLEARERS.with(|clearers| clearers.borrow_mut().push(clear));
        }
        if cache.len() >= MAX_ENTRIES {
            cache.clear();
        }
        cache.insert(text.to_string(), Rc::clone(&value));
    });
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    thread_local! {
        static NUMBERS: Cache<usize> = RefCell::new(HashMap::new());
    }

    fn clear_numbers() {
        NUMBERS.with(|cache| cache.borrow_mut().clear());
    }

    fn lookup(text: &str, compiled: &Cell<usize>) -> Rc<usize> {
        get_or_compile(&NUMBERS, clear_numbers, text, || {
            compiled.set(compiled.get() + 1);
            Ok::<_, ()>(text.len())
        })
        .unwrap()
    }

    fn cached() -> usize {
        NUMBERS.with(|cache| cache.borrow().len())
    }

    #[test]
    fn compiles_each_text_once_inside_a_scope_and_keeps_nothing_after() {
        let compiled = Cell::new(0);
        scoped(|| {
            assert_eq!(*lookup("abc", &compiled), 3);
            assert_eq!(*lookup("abc", &compiled), 3);
            assert_eq!(*lookup("de", &compiled), 2);
            assert_eq!(compiled.get(), 2);
            scoped(|| assert_eq!(*lookup("abc", &compiled), 3));
            // An inner scope ending does not empty the outer one's cache.
            assert_eq!(cached(), 2);
        });
        assert_eq!(cached(), 0);
        assert_eq!(compiled.get(), 2);
    }

    #[test]
    fn outside_a_scope_every_lookup_compiles_and_nothing_is_kept() {
        let compiled = Cell::new(0);
        assert_eq!(*lookup("abc", &compiled), 3);
        assert_eq!(*lookup("abc", &compiled), 3);
        assert_eq!(compiled.get(), 2);
        assert_eq!(cached(), 0);
    }

    #[test]
    fn a_full_cache_is_emptied_before_it_grows_past_its_bound() {
        let compiled = Cell::new(0);
        scoped(|| {
            for index in 0..MAX_ENTRIES {
                lookup(&format!("text-{index}"), &compiled);
            }
            assert_eq!(cached(), MAX_ENTRIES);
            lookup("one more", &compiled);
            assert_eq!(cached(), 1);
            // Values handed out before the clear stay valid.
            assert_eq!(*lookup("text-0", &compiled), "text-0".len());
        });
        assert_eq!(compiled.get(), MAX_ENTRIES + 2);
    }

    #[test]
    fn a_failed_compile_is_not_kept() {
        scoped(|| {
            let attempts = Cell::new(0);
            for _ in 0..2 {
                let failed = get_or_compile(&NUMBERS, clear_numbers, "bad", || {
                    attempts.set(attempts.get() + 1);
                    Err::<usize, _>("invalid")
                });
                assert_eq!(failed, Err("invalid"));
            }
            assert_eq!(attempts.get(), 2);
            assert_eq!(cached(), 0);
        });
    }
}
