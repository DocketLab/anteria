//! A fair waiting line for a per-minute request budget.
//!
//! Callers join with a class, the id of the user they call for. When a slot frees up, the line
//! serves the classes in turn (round robin) and each class's callers in the order they joined.
//! So a user who sends twenty requests at once does not hold another user's single request
//! behind all twenty: the other user's request goes second.
//!
//! The line only decides whose turn it is. The caller at the head checks the budget itself
//! (see [`Place::try_serve`]), and everyone else waits for [`FairQueue::changed`]. A caller
//! that gives up (its future dropped, for example when the MCP client disconnects) leaves the
//! line when its [`Place`] is dropped.

use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, MutexGuard};
use tokio::sync::futures::Notified;
use tokio::sync::Notify;

/// The waiting line itself; shared by every caller of one budget (see the module docs).
#[derive(Default)]
pub struct FairQueue {
    /// Who is waiting, behind a lock held only for short bookkeeping, never across an `.await`.
    state: Mutex<State>,
    /// Woken whenever someone is served or leaves, so that the new head of the line can try its turn.
    changed: Notify,
}

/// The line's bookkeeping, kept under [`FairQueue::state`].
#[derive(Default)]
struct State {
    /// Id given to the next caller who joins; ids only grow, so they also record the joining order.
    next: u64,
    /// Classes with callers waiting, the one to serve next first.
    order: VecDeque<i64>,
    /// Each class's callers, in the order they joined.
    waiting: HashMap<i64, VecDeque<u64>>,
}

impl State {
    /// Whether caller `id` of `class` is the one to be served next: its class is first in the rotation
    /// and it is first in its class.
    fn is_head(&self, class: i64, id: u64) -> bool {
        self.order.front() == Some(&class)
            && self.waiting.get(&class).and_then(|q| q.front()) == Some(&id)
    }

    /// Take caller `id` out of the line, and its class out of the rotation once it has nobody waiting.
    fn remove(&mut self, class: i64, id: u64) {
        let Some(q) = self.waiting.get_mut(&class) else { return };
        q.retain(|t| *t != id);
        if q.is_empty() {
            self.waiting.remove(&class);
            self.order.retain(|c| *c != class);
        }
    }
}

impl FairQueue {
    /// The line's state. A poisoned lock is taken over: every change to the state is a few plain
    /// collection operations that leave it consistent even if a panic interrupted the holder.
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Take a place at the end of `class`'s line.
    pub fn join(&self, class: i64) -> Place<'_> {
        let mut s = self.lock();
        let id = s.next;
        s.next += 1;
        if !s.waiting.contains_key(&class) {
            s.order.push_back(class);
        }
        s.waiting.entry(class).or_default().push_back(id);
        Place { queue: self, class, id, served: false }
    }

    /// Resolves after someone is served or leaves the line. Call `enable` on it (pinned) before
    /// checking the line, so a change between the check and the wait is not missed.
    pub fn changed(&self) -> Notified<'_> {
        self.changed.notified()
    }

    /// Wake every caller waiting in the line, so the head checks the budget again (after a slot was given back).
    pub fn wake(&self) {
        self.changed.notify_waiters();
    }

    /// How many callers are waiting.
    pub fn len(&self) -> usize {
        self.lock().waiting.values().map(VecDeque::len).sum()
    }
}

/// A caller's place in a [`FairQueue`]; leaving the line when dropped.
pub struct Place<'a> {
    /// The line this place is in.
    queue: &'a FairQueue,
    /// The class (user id) the caller waits for.
    class: i64,
    /// The caller's id within the line.
    id: u64,
    /// Set once the caller was served, so that dropping the place does not remove it a second time.
    served: bool,
}

impl Place<'_> {
    /// How many callers will be served before this one if nobody else joins: in each round, every
    /// class ahead of this one in the rotation serves one more caller than the classes after it.
    pub fn ahead(&self) -> usize {
        let s = self.queue.lock();
        let Some(i) = s.waiting.get(&self.class).and_then(|q| q.iter().position(|t| *t == self.id))
        else {
            return 0;
        };
        let Some(u) = s.order.iter().position(|c| *c == self.class) else { return 0 };
        s.order
            .iter()
            .enumerate()
            .map(|(j, c)| {
                let len = s.waiting.get(c).map_or(0, VecDeque::len);
                match j.cmp(&u) {
                    std::cmp::Ordering::Less => len.min(i + 1),
                    std::cmp::Ordering::Equal => i,
                    std::cmp::Ordering::Greater => len.min(i),
                }
            })
            .sum()
    }

    /// When this caller is at the head of the line and `take` succeeds (`take` checks and takes
    /// the budget, under the line's lock), leave the line served and pass the turn to the next
    /// class. Otherwise nothing changes.
    pub fn try_serve(&mut self, take: impl FnOnce() -> bool) -> bool {
        let mut s = self.queue.lock();
        if !s.is_head(self.class, self.id) || !take() {
            return false;
        }
        s.remove(self.class, self.id);
        // The class goes to the back of the rotation if it still has callers waiting.
        if s.order.front() == Some(&self.class) {
            s.order.pop_front();
            s.order.push_back(self.class);
        }
        drop(s);
        self.served = true;
        self.queue.changed.notify_waiters();
        true
    }
}

impl Drop for Place<'_> {
    fn drop(&mut self) {
        if !self.served {
            self.queue.lock().remove(self.class, self.id);
            self.queue.changed.notify_waiters();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classes_take_turns_and_callers_keep_their_order() {
        let q = FairQueue::default();
        let mut a1 = q.join(1);
        let mut a2 = q.join(1);
        let mut a3 = q.join(1);
        let mut b1 = q.join(2);
        assert_eq!((a1.ahead(), a2.ahead(), a3.ahead(), b1.ahead()), (0, 2, 3, 1));

        // Only the head may be served, and only when the budget allows.
        assert!(!b1.try_serve(|| true));
        assert!(!a1.try_serve(|| false));
        assert!(a1.try_serve(|| true));
        // User 2 goes next, though user 1 asked first.
        assert!(!a2.try_serve(|| true));
        assert!(b1.try_serve(|| true));
        assert!(a2.try_serve(|| true));
        assert!(a3.try_serve(|| true));
        assert_eq!(q.len(), 0);
    }

    #[test]
    fn a_caller_that_gives_up_leaves_the_line() {
        let q = FairQueue::default();
        let a1 = q.join(1);
        let mut b1 = q.join(2);
        assert_eq!(b1.ahead(), 1);
        drop(a1);
        assert_eq!((b1.ahead(), q.len()), (0, 1));
        assert!(b1.try_serve(|| true));
        // A new class joining an empty line is at its head.
        let mut c1 = q.join(3);
        assert!(c1.try_serve(|| true));
    }
}
