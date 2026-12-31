//! Channels between threads that behave like those of `std::sync::mpsc`.
//!
//! What is sent lies in a box, so there is only one copy of the code in the program, however many kinds of things are sent. That costs one
//! allocation for each of them, which nobody notices next to what the threads do with it. The engine keeps those of the standard library
//! for the bytes of files.

use std::any::Any;
use std::collections::VecDeque;
use std::fmt;
use std::marker::PhantomData;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

type Boxed = Box<dyn Any + Send>;

struct State {
    queue: VecDeque<Boxed>,
    senders: usize,
    has_receiver: bool,
}

/// What both ends have in common.
struct Shared {
    state: Mutex<State>,
    /// Something was sent or taken out, or one of the two sides is gone.
    changed: Condvar,
    /// Whoever sends more than this has to wait.
    bound: Option<usize>,
}

/// Why nothing was received.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Nothing {
    Yet,
    Ever,
}

/// How long somebody waits for the next one.
#[derive(Clone, Copy)]
enum Patience {
    None,
    Until(Instant),
    Forever,
}

impl Shared {
    /// Nothing that belongs to somebody else runs while this is held, neither its code nor its `drop`. So nobody can panic in the middle.
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn send(&self, value: Boxed) -> Result<(), Boxed> {
        let mut state = self.lock();
        while state.has_receiver && self.bound.is_some_and(|bound| state.queue.len() >= bound) {
            state = self.changed.wait(state).unwrap_or_else(PoisonError::into_inner);
        }
        if !state.has_receiver {
            return Err(value);
        }
        state.queue.push_back(value);
        drop(state);
        self.changed.notify_all();
        Ok(())
    }

    fn receive(&self, patience: Patience) -> Result<Boxed, Nothing> {
        let mut state = self.lock();
        loop {
            if let Some(value) = state.queue.pop_front() {
                drop(state);
                // Nobody waits for room where there is always some.
                if self.bound.is_some() {
                    self.changed.notify_all();
                }
                return Ok(value);
            }
            if state.senders == 0 {
                return Err(Nothing::Ever);
            }
            state = match patience {
                Patience::None => return Err(Nothing::Yet),
                Patience::Forever => self.changed.wait(state).unwrap_or_else(PoisonError::into_inner),
                Patience::Until(end) => {
                    let left = end.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return Err(Nothing::Yet);
                    }
                    self.changed.wait_timeout(state, left).unwrap_or_else(PoisonError::into_inner).0
                }
            };
        }
    }

    fn add_sender(&self) {
        self.lock().senders += 1;
    }

    fn remove_sender(&self) {
        let mut state = self.lock();
        state.senders -= 1;
        let is_last = state.senders == 0;
        drop(state);
        if is_last {
            self.changed.notify_all();
        }
    }

    fn remove_receiver(&self) {
        let mut state = self.lock();
        state.has_receiver = false;
        let in_vain = std::mem::take(&mut state.queue);
        drop(state);
        self.changed.notify_all();
        // Comes last: what was sent may be an end of a channel itself, even of this one.
        drop(in_vain);
    }
}

fn open<T>(bound: Option<usize>) -> (Sender<T>, Receiver<T>) {
    let state = Mutex::new(State { queue: VecDeque::new(), senders: 1, has_receiver: true });
    let shared = Arc::new(Shared { state, changed: Condvar::new(), bound });
    (Sender(shared.clone(), PhantomData), Receiver(shared, PhantomData))
}

/// Nobody ever waits for room in this one.
pub fn channel<T: Send + 'static>() -> (Sender<T>, Receiver<T>) {
    open(None)
}

/// Whoever sends waits as long as there are `bound` of them that nobody has taken out yet. Unlike in the standard library, there has to be
/// room for one at least.
pub fn sync_channel<T: Send + 'static>(bound: usize) -> (Sender<T>, Receiver<T>) {
    assert!(bound > 0, "nothing could ever be sent");
    open(Some(bound))
}

/// Only [`Shared::send`] puts something in, and that gets it from a [`Sender`] of the same kind.
fn unboxed<T: 'static>(value: Boxed) -> T {
    *value.downcast().expect("a channel holds what was sent")
}

pub struct Sender<T>(Arc<Shared>, PhantomData<fn(T)>);

impl<T: Send + 'static> Sender<T> {
    /// Gives the value back if nobody can receive it any more. That it was sent does not mean that somebody will.
    pub fn send(&self, value: T) -> Result<(), SendError<T>> {
        self.0.send(Box::new(value)).map_err(|value| SendError(unboxed(value)))
    }
}

impl<T> Clone for Sender<T> {
    fn clone(&self) -> Sender<T> {
        self.0.add_sender();
        Sender(self.0.clone(), PhantomData)
    }
}

impl<T> Drop for Sender<T> {
    fn drop(&mut self) {
        self.0.remove_sender();
    }
}

pub struct Receiver<T>(Arc<Shared>, PhantomData<fn() -> T>);

impl<T: Send + 'static> Receiver<T> {
    /// Waits for the next one. An error if there is none left and nobody can send any more.
    pub fn recv(&self) -> Result<T, RecvError> {
        self.0.receive(Patience::Forever).map(unboxed).map_err(|_| RecvError)
    }

    pub fn try_recv(&self) -> Result<T, TryRecvError> {
        self.0.receive(Patience::None).map(unboxed).map_err(|nothing| match nothing {
            Nothing::Yet => TryRecvError::Empty,
            Nothing::Ever => TryRecvError::Disconnected,
        })
    }

    pub fn recv_timeout(&self, timeout: Duration) -> Result<T, RecvTimeoutError> {
        // Nobody lives to see an end that the clock does not know.
        let patience = Instant::now().checked_add(timeout).map_or(Patience::Forever, Patience::Until);
        self.0.receive(patience).map(unboxed).map_err(|nothing| match nothing {
            Nothing::Yet => RecvTimeoutError::Timeout,
            Nothing::Ever => RecvTimeoutError::Disconnected,
        })
    }
}

impl<T> Drop for Receiver<T> {
    fn drop(&mut self) {
        self.0.remove_receiver();
    }
}

/// Everything until nobody can send any more.
pub struct IntoIter<T>(Receiver<T>);

impl<T: Send + 'static> Iterator for IntoIter<T> {
    type Item = T;

    fn next(&mut self) -> Option<T> {
        self.0.recv().ok()
    }
}

impl<T: Send + 'static> IntoIterator for Receiver<T> {
    type Item = T;
    type IntoIter = IntoIter<T>;

    fn into_iter(self) -> IntoIter<T> {
        IntoIter(self)
    }
}

/// The receiver is gone. Here is what it did not get.
#[derive(PartialEq, Eq)]
pub struct SendError<T>(pub T);

impl<T> fmt::Debug for SendError<T> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("SendError(..)")
    }
}

/// All senders are gone, and there is nothing left of what they have sent. The same goes for `Disconnected` in the others.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecvError;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TryRecvError {
    Empty,
    Disconnected,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecvTimeoutError {
    Timeout,
    Disconnected,
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;

    /// Longer than any test takes, but not forever if something is wrong.
    const LONG: Duration = Duration::from_secs(30);
    /// Enough for a thread to get to where it waits.
    const MOMENT: Duration = Duration::from_millis(50);

    #[test]
    fn everything_arrives_in_order() {
        let (sender, receiver) = channel();
        (0..1000).for_each(|n| sender.send(n).unwrap());
        assert_eq!((receiver.recv(), receiver.try_recv(), receiver.recv_timeout(LONG)), (Ok(0), Ok(1), Ok(2)));
        let thread = thread::spawn(move || (1000..2000).for_each(|n| sender.send(n).unwrap()));
        assert!(receiver.into_iter().eq(3..2000));
        thread.join().unwrap();
    }

    #[test]
    fn many_can_send() {
        let (sender, receiver) = channel();
        let threads: Vec<_> = (0..8)
            .map(|thread| {
                let sender = sender.clone();
                thread::spawn(move || (0..500).for_each(|n| sender.send((thread, n)).unwrap()))
            })
            .collect();
        drop(sender);
        let mut next = [0; 8];
        for (thread, n) in receiver {
            // Those of each one keep their order.
            assert_eq!(n, std::mem::replace(&mut next[thread], n + 1));
        }
        assert_eq!(next, [500; 8]);
        threads.into_iter().for_each(|thread| thread.join().unwrap());
    }

    #[test]
    fn the_last_sender_ends_it() {
        let (first, receiver) = channel();
        let second = first.clone();
        first.send("a".to_string()).unwrap();
        drop(first);
        second.send("b".to_string()).unwrap();
        assert_eq!(receiver.recv().unwrap(), "a");
        assert_eq!(receiver.try_recv().unwrap(), "b");
        assert_eq!((receiver.try_recv(), receiver.recv_timeout(Duration::ZERO)), (Err(TryRecvError::Empty), Err(RecvTimeoutError::Timeout)));
        second.send("c".to_string()).unwrap();
        drop(second);
        // What was sent before counts.
        assert_eq!(receiver.recv().unwrap(), "c");
        assert_eq!((receiver.recv(), receiver.try_recv(), receiver.recv_timeout(LONG)), (Err(RecvError), Err(TryRecvError::Disconnected), Err(RecvTimeoutError::Disconnected)));

        // Whoever is waiting already hears of it at once, also if the other thread did not end well.
        for panics in [false, true] {
            let (sender, receiver) = channel::<()>();
            let thread = thread::spawn(move || {
                let _sender = sender;
                thread::sleep(MOMENT);
                assert!(!panics, "on purpose");
            });
            let begun = Instant::now();
            assert_eq!(receiver.recv_timeout(LONG), Err(RecvTimeoutError::Disconnected));
            assert!(begun.elapsed() < LONG);
            assert_eq!(thread.join().is_err(), panics);
        }
        let (sender, receiver) = channel::<()>();
        let thread = thread::spawn(move || receiver.recv());
        thread::sleep(MOMENT);
        drop(sender);
        assert_eq!(thread.join().unwrap(), Err(RecvError));
    }

    /// Counts how many of them are gone.
    struct Counted(Arc<AtomicUsize>);

    impl Drop for Counted {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn nothing_is_sent_to_nobody() {
        let (sender, receiver) = channel();
        let gone = Arc::<AtomicUsize>::default();
        (0..3).for_each(|_| sender.send(Counted(gone.clone())).unwrap());
        drop(receiver);
        // They do not stay until the sender goes as well.
        assert_eq!(gone.load(Ordering::SeqCst), 3);
        let SendError(back) = sender.clone().send(Counted(gone.clone())).unwrap_err();
        assert_eq!(gone.load(Ordering::SeqCst), 3);
        drop(back);
        assert_eq!(gone.load(Ordering::SeqCst), 4);

        // A channel that holds its own sender.
        struct Knot(#[allow(dead_code)] Sender<Knot>);
        let (sender, receiver) = channel();
        let own = Arc::downgrade(&sender.0);
        sender.send(Knot(sender.clone())).unwrap();
        drop(receiver);
        drop(sender);
        assert!(own.upgrade().is_none());
    }

    #[test]
    fn waiting_ends_in_time_or_with_something() {
        let (sender, receiver) = channel();
        let begun = Instant::now();
        assert_eq!(receiver.recv_timeout(MOMENT), Err(RecvTimeoutError::Timeout));
        assert!(begun.elapsed() >= MOMENT);
        let thread = thread::spawn(move || {
            thread::sleep(MOMENT);
            sender.send(7).unwrap();
            sender
        });
        let begun = Instant::now();
        assert_eq!(receiver.recv_timeout(LONG), Ok(7));
        assert!(begun.elapsed() < LONG);
        thread.join().unwrap().send(8).unwrap();
        // The clock does not go that far.
        assert_eq!((receiver.recv_timeout(Duration::MAX), receiver.recv_timeout(Duration::MAX)), (Ok(8), Err(RecvTimeoutError::Disconnected)));
    }

    #[test]
    fn whoever_sends_too_much_waits() {
        let (sender, receiver) = sync_channel(2);
        let sent = Arc::<AtomicUsize>::default();
        let own = sent.clone();
        let thread = thread::spawn(move || {
            for n in 0..100 {
                if sender.send(n).is_err() {
                    return n;
                }
                own.fetch_add(1, Ordering::SeqCst);
            }
            100
        });
        let begun = Instant::now();
        for taken in 0..10 {
            // One more for each that was taken out, and never more than that.
            while sent.load(Ordering::SeqCst) < taken + 2 {
                assert!(begun.elapsed() < LONG);
                thread::yield_now();
            }
            thread::sleep(Duration::from_millis(5));
            assert_eq!(sent.load(Ordering::SeqCst), taken + 2);
            assert_eq!(receiver.recv(), Ok(taken));
        }
        while sent.load(Ordering::SeqCst) < 12 {
            assert!(begun.elapsed() < LONG);
            thread::yield_now();
        }
        // It waits for room for the next one, and nobody is going to make any.
        thread::sleep(MOMENT);
        drop(receiver);
        assert_eq!(thread.join().unwrap(), 12);
    }

    #[test]
    fn nobody_stays_behind_when_many_wait_for_room() {
        let (sender, receiver) = sync_channel(1);
        let threads: Vec<_> = (0..6)
            .map(|thread| {
                let sender = sender.clone();
                thread::spawn(move || (0..200).filter(|n| sender.send(thread * 200 + n).is_ok()).count())
            })
            .collect();
        drop(sender);
        let mut all: Vec<usize> = receiver.into_iter().collect();
        all.sort_unstable();
        assert!(all.into_iter().eq(0..1200));
        assert!(threads.into_iter().all(|thread| thread.join().unwrap() == 200));

        let (sender, receiver) = sync_channel(1);
        sender.send(0).unwrap();
        let threads: Vec<_> = (0..6)
            .map(|n| {
                let sender = sender.clone();
                thread::spawn(move || sender.send(n))
            })
            .collect();
        thread::sleep(MOMENT);
        drop(receiver);
        for (n, thread) in threads.into_iter().enumerate() {
            assert!(thread.join().unwrap().is_err_and(|SendError(back)| back == n));
        }
    }
}
