//! Request-scoped cooperative cancellation for synchronous index readers and analyses.

use std::cell::Cell;

thread_local! {
    static CHECK: Cell<Option<fn() -> bool>> = const { Cell::new(None) };
}

pub struct Scope(Option<fn() -> bool>, std::marker::PhantomData<*const ()>);

impl Drop for Scope {
    fn drop(&mut self) {
        CHECK.set(self.0);
    }
}

pub fn enter(check: fn() -> bool) -> Scope {
    Scope(CHECK.replace(Some(check)), std::marker::PhantomData)
}

pub fn stopped() -> bool {
    CHECK.get().is_some_and(|check| check())
}

pub fn check() -> anyhow::Result<()> {
    anyhow::ensure!(!stopped(), "request cancelled");
    Ok(())
}
