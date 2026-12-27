//! Ctrl-C, and whatever else Python raises to end more than what raised it.
//!
//! Python tells of a signal on its main thread, and only while that thread runs
//! Python. A session spends its time waiting in Rust, so it has to ask. And what
//! Python then raises comes up in whichever callback happens to run next, where
//! it is no failure of that callback, and nothing to report to a model.
//!
//! So it is kept here instead. Whatever is waited for is given up, and where
//! Python called in it is raised.

use std::cell::{Cell, RefCell};
use std::sync::Arc;

use kerness::stream::with_stop;
use pyo3::exceptions::PyException;
use pyo3::prelude::*;

thread_local! {
    /// How many calls from Python are under way on this thread.
    static INSIDE: Cell<usize> = const { Cell::new(0) };
    /// What is to be raised where Python called in last.
    static RAISED: RefCell<Option<PyErr>> = const { RefCell::new(None) };
    /// What the handler of a signal raised, until the first of the calls is
    /// left. The last one raises it into the middle of the others, and its class
    /// need not tell it from a failure there.
    static SIGNALLED: RefCell<Option<Py<PyAny>>> = const { RefCell::new(None) };
}

/// Do *work* for as long as Python lets it, without the interpreter lock.
///
/// An error is what Python raised to end it, and comes before anything *work*
/// had to say.
pub fn through<T: Send>(py: Python<'_>, work: impl FnOnce() -> T + Send) -> PyResult<T> {
    within(|| py.allow_threads(work))
}

/// The same for work that needs the lock.
pub fn within<T>(work: impl FnOnce() -> T) -> PyResult<T> {
    struct Inside;
    impl Drop for Inside {
        fn drop(&mut self) {
            INSIDE.set(INSIDE.get() - 1);
            if INSIDE.get() == 0 {
                SIGNALLED.take();
            }
        }
    }
    INSIDE.set(INSIDE.get() + 1);
    let inside = Inside;
    let done = with_stop(Arc::new(interrupted), work);
    drop(inside);
    match RAISED.take() {
        Some(error) => Err(error),
        None => Ok(done),
    }
}

/// Whether Python wants to be back.
fn interrupted() -> bool {
    // Other threads hear of it from the one that waits for them.
    if INSIDE.get() == 0 {
        return false;
    }
    if RAISED.with_borrow(Option::is_some) {
        return true;
    }
    // Whatever a handler raises counts here, an ordinary exception as well: it is
    // how a program puts a limit on something by itself.
    Python::with_gil(|py| match py.check_signals() {
        Ok(()) => false,
        Err(error) => {
            SIGNALLED.set(Some(error.value(py).clone().into_any().unbind()));
            RAISED.set(Some(error));
            true
        }
    })
}

/// For every result that a callback leaves behind, before it is made something
/// else or dropped.
pub trait Noticed {
    fn noticed(self) -> Self;
}

impl<T> Noticed for PyResult<T> {
    fn noticed(self) -> Self {
        if let Err(error) = &self {
            Python::with_gil(|py| {
                let signalled = SIGNALLED.with_borrow(|known| {
                    let known = known.as_ref();
                    known.is_some_and(|known| known.is(error.value(py)))
                });
                let ends = signalled || !error.is_instance_of::<PyException>(py);
                if ends && INSIDE.get() > 0 {
                    RAISED.with_borrow_mut(|raised| {
                        raised.get_or_insert_with(|| error.clone_ref(py));
                    });
                }
            });
        }
        self
    }
}
