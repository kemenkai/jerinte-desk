//! Ordering across a path switch.
//!
//! The sender of one direction writes a marker as the last thing on the old path and everything
//! after it on the new path. The receiver reads both paths on its own, so messages from the new
//! path can arrive before the marker. `RecvOrder` holds those until the marker has been seen,
//! then releases them, so delivery stays in send order.

use std::collections::VecDeque;

use super::path::PathId;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueueFull;

/// A FIFO queue with a hard cap; a full queue refuses instead of growing.
#[derive(Debug)]
pub struct BoundedQueue<T> {
    q: VecDeque<T>,
    cap: usize,
}

impl<T> BoundedQueue<T> {
    pub fn new(cap: usize) -> Self {
        Self {
            q: VecDeque::new(),
            cap,
        }
    }

    pub fn push(&mut self, v: T) -> Result<(), QueueFull> {
        if self.q.len() >= self.cap {
            return Err(QueueFull);
        }
        self.q.push_back(v);
        Ok(())
    }

    pub fn pop(&mut self) -> Option<T> {
        self.q.pop_front()
    }

    pub fn len(&self) -> usize {
        self.q.len()
    }

    pub fn is_empty(&self) -> bool {
        self.q.is_empty()
    }

    pub fn drain_all(&mut self) -> Vec<T> {
        self.q.drain(..).collect()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrderError {
    /// The hold buffer is full; the candidate path must be given up (the held messages stay).
    BufferFull,
    /// The marker did not come on the path that currently delivers.
    MarkerOnWrongPath,
    /// Marker for an epoch already switched to (or older).
    DuplicateMarker,
    /// Marker skips an epoch.
    EpochGap,
    /// The marker names the path that already delivers.
    SameTarget,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Delivery<T> {
    /// Hand to the application now.
    Deliver(T),
    /// Kept until the marker arrives.
    Held,
    /// From a path that was switched away from; ignored.
    Dropped,
}

/// What an abort of a switch did here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Aborted {
    /// The marker had been taken; the direction is on the old path again.
    Reverted,
    /// The marker was not taken; its epoch is spent.
    Spent,
    /// Nothing to do (old news).
    Ignored,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Released<T> {
    /// Messages to hand over now, in order: the new path's held messages.
    pub msgs: Vec<T>,
    /// Held messages from paths other than the target; thrown away.
    pub dropped: usize,
}

/// Receive-side order keeper for one direction.
#[derive(Debug)]
pub struct RecvOrder<T> {
    current: PathId,
    epoch: u64,
    held: BoundedQueue<(PathId, T)>,
    /// Paths switched away from; their late messages are dropped.
    retired: Vec<PathId>,
    /// (from, to, epoch) of the last marker taken, until it is aborted or superseded.
    last_switch: Option<(PathId, PathId, u64)>,
}

impl<T> RecvOrder<T> {
    pub fn new(current: PathId, hold_cap: usize) -> Self {
        Self {
            current,
            epoch: 0,
            held: BoundedQueue::new(hold_cap),
            retired: Vec::new(),
            last_switch: None,
        }
    }

    pub fn current(&self) -> PathId {
        self.current
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    pub fn held_len(&self) -> usize {
        self.held.len()
    }

    /// A message read from `path`.
    pub fn on_message(&mut self, path: PathId, msg: T) -> Result<Delivery<T>, OrderError> {
        if path == self.current {
            return Ok(Delivery::Deliver(msg));
        }
        if self.retired.contains(&path) {
            return Ok(Delivery::Dropped);
        }
        self.held
            .push((path, msg))
            .map_err(|_| OrderError::BufferFull)?;
        Ok(Delivery::Held)
    }

    /// A switch marker read from `on_path`, naming `to` as the next path.
    pub fn on_marker(
        &mut self,
        on_path: PathId,
        epoch: u64,
        to: PathId,
    ) -> Result<Released<T>, OrderError> {
        if on_path != self.current {
            return Err(OrderError::MarkerOnWrongPath);
        }
        if epoch <= self.epoch {
            return Err(OrderError::DuplicateMarker);
        }
        if epoch != self.epoch + 1 {
            return Err(OrderError::EpochGap);
        }
        if to == self.current {
            return Err(OrderError::SameTarget);
        }
        let old = self.current;
        self.current = to;
        self.epoch = epoch;
        self.last_switch = Some((old, to, epoch));
        self.retired.retain(|p| *p != to);
        self.retired.push(old);
        let mut msgs = Vec::new();
        let mut dropped = 0;
        for (p, m) in self.held.drain_all() {
            if p == to {
                msgs.push(m);
            } else {
                dropped += 1;
            }
        }
        Ok(Released { msgs, dropped })
    }

    /// The current path is gone: take `to` as current, with no marker. What `to` had delivered
    /// while it was held is released, in order, for it is the path the peer goes on with; what
    /// other paths held is dropped. The epoch stays.
    pub fn fall_back(&mut self, to: PathId) -> Vec<T> {
        self.current = to;
        self.retired.retain(|p| *p != to);
        self.last_switch = None;
        self.held
            .drain_all()
            .into_iter()
            .filter_map(|(p, m)| (p == to).then_some(m))
            .collect()
    }

    /// The sender gave up the switch of `epoch` (its marker was written on `on_path`): when this
    /// side took that marker, it goes back to `on_path`; when it did not (deferred, refused), the
    /// epoch is spent all the same, so the next switch is `epoch + 1` on both ends.
    pub fn on_abort(&mut self, on_path: PathId, epoch: u64) -> Aborted {
        if let Some((from, to, e)) = self.last_switch {
            if e == epoch && from == on_path && self.current == to {
                self.current = from;
                self.retired.retain(|p| *p != from);
                self.last_switch = None;
                return Aborted::Reverted;
            }
        }
        if epoch == self.epoch + 1 {
            self.epoch = epoch;
            return Aborted::Spent;
        }
        Aborted::Ignored
    }

    /// Marks `epoch` spent without a switch.
    pub fn spend_epoch(&mut self, epoch: u64) {
        self.epoch = self.epoch.max(epoch);
    }

    /// A path is gone: forget what it held and stop tracking it as retired.
    pub fn forget_path(&mut self, path: PathId) {
        self.retired.retain(|p| *p != path);
        let kept: Vec<_> = self
            .held
            .drain_all()
            .into_iter()
            .filter(|(p, _)| *p != path)
            .collect();
        for item in kept {
            // Cannot overflow: the queue held at least this many a moment ago.
            let _ = self.held.push(item);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: PathId = PathId(1);
    const B: PathId = PathId(2);
    const C: PathId = PathId(3);

    fn deliver(o: &mut RecvOrder<u32>, p: PathId, m: u32, out: &mut Vec<u32>) {
        if let Delivery::Deliver(m) = o.on_message(p, m).unwrap() {
            out.push(m);
        }
    }

    #[test]
    fn in_order_across_a_switch() {
        // Send order: 1 2 3 on A, marker, 4 5 on B. B's messages reach us first.
        let mut o = RecvOrder::new(A, 8);
        let mut out = Vec::new();
        deliver(&mut o, A, 1, &mut out);
        assert_eq!(o.on_message(B, 4).unwrap(), Delivery::Held);
        deliver(&mut o, A, 2, &mut out);
        assert_eq!(o.on_message(B, 5).unwrap(), Delivery::Held);
        deliver(&mut o, A, 3, &mut out);
        let r = o.on_marker(A, 1, B).unwrap();
        out.extend(r.msgs);
        assert_eq!(r.dropped, 0);
        deliver(&mut o, B, 6, &mut out);
        assert_eq!(out, vec![1, 2, 3, 4, 5, 6]);
        assert_eq!((o.current(), o.epoch(), o.held_len()), (B, 1, 0));
    }

    #[test]
    fn marker_with_nothing_held() {
        let mut o = RecvOrder::<u32>::new(A, 4);
        let r = o.on_marker(A, 1, B).unwrap();
        assert!(r.msgs.is_empty());
        assert_eq!(o.on_message(B, 1).unwrap(), Delivery::Deliver(1));
    }

    #[test]
    fn late_message_on_old_path_dropped() {
        let mut o = RecvOrder::<u32>::new(A, 4);
        o.on_marker(A, 1, B).unwrap();
        assert_eq!(o.on_message(A, 9).unwrap(), Delivery::Dropped);
        // Switching back makes A current again and delivers.
        o.on_marker(B, 2, A).unwrap();
        assert_eq!(o.on_message(A, 9).unwrap(), Delivery::Deliver(9));
        assert_eq!(o.on_message(B, 9).unwrap(), Delivery::Dropped);
    }

    #[test]
    fn hold_cap_enforced() {
        let mut o = RecvOrder::<u32>::new(A, 2);
        assert_eq!(o.on_message(B, 1).unwrap(), Delivery::Held);
        assert_eq!(o.on_message(B, 2).unwrap(), Delivery::Held);
        assert_eq!(o.on_message(B, 3), Err(OrderError::BufferFull));
        // What fit is still released in order.
        let r = o.on_marker(A, 1, B).unwrap();
        assert_eq!(r.msgs, vec![1, 2]);
    }

    #[test]
    fn marker_validation() {
        let mut o = RecvOrder::<u32>::new(A, 4);
        assert_eq!(o.on_marker(B, 1, C), Err(OrderError::MarkerOnWrongPath));
        assert_eq!(o.on_marker(A, 0, B), Err(OrderError::DuplicateMarker));
        assert_eq!(o.on_marker(A, 2, B), Err(OrderError::EpochGap));
        assert_eq!(o.on_marker(A, 1, A), Err(OrderError::SameTarget));
        o.on_marker(A, 1, B).unwrap();
        // The same marker again (now from the old path) is refused, and so is its replay on B.
        assert_eq!(o.on_marker(A, 1, B), Err(OrderError::MarkerOnWrongPath));
        assert_eq!(o.on_marker(B, 1, C), Err(OrderError::DuplicateMarker));
        assert_eq!((o.current(), o.epoch()), (B, 1));
    }

    #[test]
    fn messages_of_other_paths_dropped_at_marker() {
        let mut o = RecvOrder::<u32>::new(A, 8);
        o.on_message(B, 1).unwrap();
        o.on_message(C, 2).unwrap();
        o.on_message(B, 3).unwrap();
        let r = o.on_marker(A, 1, B).unwrap();
        assert_eq!((r.msgs, r.dropped), (vec![1, 3], 1));
    }

    #[test]
    fn forget_path_discards_its_held_messages() {
        let mut o = RecvOrder::<u32>::new(A, 8);
        o.on_message(B, 1).unwrap();
        o.on_message(C, 2).unwrap();
        o.forget_path(B);
        assert_eq!(o.held_len(), 1);
    }

    #[test]
    fn bounded_queue() {
        let mut q = BoundedQueue::new(2);
        q.push(1).unwrap();
        q.push(2).unwrap();
        assert_eq!(q.push(3), Err(QueueFull));
        assert_eq!(q.pop(), Some(1));
        q.push(3).unwrap();
        assert_eq!(q.drain_all(), vec![2, 3]);
        assert!(q.is_empty());
    }

    #[test]
    fn fall_back_releases_what_the_target_held_in_order() {
        let mut o = RecvOrder::<u32>::new(A, 8);
        assert_eq!(o.on_message(B, 1).unwrap(), Delivery::Held);
        assert_eq!(o.on_message(C, 7).unwrap(), Delivery::Held);
        assert_eq!(o.on_message(B, 2).unwrap(), Delivery::Held);
        // A is gone; the peer went on with B: B's messages are released, C's are dropped.
        assert_eq!(o.fall_back(B), vec![1, 2]);
        assert_eq!(o.on_message(B, 3).unwrap(), Delivery::Deliver(3));
        assert_eq!(o.held_len(), 0);
    }

    #[test]
    fn an_abort_after_the_marker_reverts_and_spends_the_epoch() {
        let mut o = RecvOrder::<u32>::new(A, 8);
        o.on_marker(A, 1, B).unwrap();
        assert_eq!(o.on_message(A, 5).unwrap(), Delivery::Dropped);
        assert_eq!(o.on_abort(A, 1), Aborted::Reverted);
        // Back on A, in order; B's messages wait; the next marker is epoch 2.
        assert_eq!(o.on_message(A, 6).unwrap(), Delivery::Deliver(6));
        assert_eq!(o.on_message(B, 9).unwrap(), Delivery::Held);
        assert_eq!(o.on_marker(A, 1, B), Err(OrderError::DuplicateMarker));
        assert!(o.on_marker(A, 2, B).is_ok());
        assert_eq!(o.epoch(), 2);
    }

    #[test]
    fn an_abort_without_a_taken_marker_spends_the_epoch() {
        let mut o = RecvOrder::<u32>::new(A, 8);
        assert_eq!(o.on_abort(A, 1), Aborted::Spent);
        assert_eq!(o.epoch(), 1);
        assert_eq!(o.on_abort(A, 1), Aborted::Ignored);
        assert_eq!(o.on_abort(A, 5), Aborted::Ignored);
        assert!(o.on_marker(A, 2, B).is_ok());
    }
}
