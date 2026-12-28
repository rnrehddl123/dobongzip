use std::sync::{Mutex, MutexGuard, PoisonError};

/// Locks without caring about poisoning: callbacks run inside 7-Zip and must not panic.
pub fn lock<T: ?Sized>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}