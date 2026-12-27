//! Background work whose result arrives with a later frame.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::mpsc::{channel, Receiver, TryRecvError};

use crate::window::Waker;

pub struct Task<T>(Receiver<Option<T>>);

/// The work panicked. Details are in the crash log.
#[derive(Debug)]
pub struct Crashed;

impl<T: Send + 'static> Task<T> {
    pub fn start(waker: Waker, work: impl FnOnce() -> T + Send + 'static) -> Task<T> {
        let (sender, receiver) = channel();
        std::thread::spawn(move || {
            let result = catch_unwind(AssertUnwindSafe(work)).ok();
            let _ = sender.send(result);
            waker.wake();
        });
        Task(receiver)
    }

    /// `None` while the work is still going on.
    pub fn poll(&self) -> Option<Result<T, Crashed>> {
        match self.0.try_recv() {
            Ok(result) => Some(result.ok_or(Crashed)),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(Err(Crashed)),
        }
    }

    pub fn wait(self) -> Result<T, Crashed> {
        self.0.recv().ok().flatten().ok_or(Crashed)
    }
}