//! Background work whose result arrives with a later frame.
//!
//! Type-erased internally so every call site shares one thread wrapper and one completion slot instead of
//! monomorphizing a full `std::sync::mpmc` channel and `std::thread::spawn` trampoline per return type. Threads that hand nothing over
//! are started by [`spawn`] for the same reason, and those that go on telling something use the channels of `chan.rs`.

use std::any::Any;
use std::io;
use std::marker::PhantomData;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::JoinHandle;

use crate::window::Waker;

type Boxed = Box<dyn Any + Send>;

enum State {
    Running,
    Ready(Option<Boxed>),
    Taken,
}

type Slot = Arc<(Mutex<State>, Condvar)>;

pub struct Task<T>(Slot, PhantomData<fn() -> T>);

/// The work panicked. Details are in the crash log.
#[derive(Debug, PartialEq, Eq)]
pub struct Crashed;

/// The same as `std::thread::spawn`, with one copy of it for everybody.
pub fn spawn(work: impl FnOnce() + Send + 'static) -> JoinHandle<()> {
    try_spawn(work).expect("failed to spawn thread")
}

/// An error if Windows does not give this program another thread.
pub fn try_spawn(work: impl FnOnce() + Send + 'static) -> io::Result<JoinHandle<()>> {
    spawn_erased(Box::new(work))
}

#[inline(never)]
fn spawn_erased(work: Box<dyn FnOnce() + Send>) -> io::Result<JoinHandle<()>> {
    std::thread::Builder::new().spawn(work)
}

fn start_erased(waker: Waker, work: Box<dyn FnOnce() -> Boxed + Send>) -> Slot {
    let slot: Slot = Arc::new((Mutex::new(State::Running), Condvar::new()));
    let own = slot.clone();
    spawn(move || {
        let result = catch_unwind(AssertUnwindSafe(work)).ok();
        *own.0.lock().unwrap_or_else(PoisonError::into_inner) = State::Ready(result);
        own.1.notify_all();
        waker.wake();
    });
    slot
}

fn poll_erased(slot: &Slot) -> Option<Result<Boxed, Crashed>> {
    let mut guard = slot.0.lock().unwrap_or_else(PoisonError::into_inner);
    match std::mem::replace(&mut *guard, State::Taken) {
        State::Running => {
            *guard = State::Running;
            None
        }
        State::Ready(Some(value)) => Some(Ok(value)),
        State::Ready(None) | State::Taken => Some(Err(Crashed)),
    }
}

fn wait_erased(slot: &Slot) -> Result<Boxed, Crashed> {
    let mut guard = slot.0.lock().unwrap_or_else(PoisonError::into_inner);
    while matches!(*guard, State::Running) {
        guard = slot.1.wait(guard).unwrap_or_else(PoisonError::into_inner);
    }
    match std::mem::replace(&mut *guard, State::Taken) {
        State::Ready(Some(value)) => Ok(value),
        State::Ready(None) | State::Taken | State::Running => Err(Crashed),
    }
}

impl<T: Send + 'static> Task<T> {
    pub fn start(waker: Waker, work: impl FnOnce() -> T + Send + 'static) -> Task<T> {
        Task(start_erased(waker, Box::new(move || Box::new(work()))), PhantomData)
    }

    /// `None` while the work is still going on.
    pub fn poll(&self) -> Option<Result<T, Crashed>> {
        poll_erased(&self.0).map(|r| r.and_then(|v| v.downcast::<T>().map(|b| *b).map_err(|_| Crashed)))
    }

    pub fn wait(self) -> Result<T, Crashed> {
        wait_erased(&self.0).and_then(|v| v.downcast::<T>().map(|b| *b).map_err(|_| Crashed))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_returns_value_and_handles_panic_and_second_poll() {
        let task = Task::start(Waker::none(), || 42u32);
        let value = loop {
            if let Some(res) = task.poll() {
                break res.unwrap();
            }
            std::thread::yield_now();
        };
        assert_eq!(value, 42);
        assert_eq!(task.poll(), Some(Err(Crashed)));

        let waited = Task::start(Waker::none(), || "hello".to_string()).wait();
        assert_eq!(waited, Ok("hello".to_string()));

        let panicked: Task<u32> = Task::start(Waker::none(), || panic!("boom"));
        assert_eq!(panicked.wait(), Err(Crashed));
    }
}
