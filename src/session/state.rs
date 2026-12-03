//! The session's path table and the per-direction switch state machine.
//!
//! Pure: no I/O. The caller drives it with events (path attached, marker acked, path closed) and
//! does the writing itself.

use std::collections::BTreeMap;

use super::{
    auth::SessionId,
    order::BoundedQueue,
    path::{Direction, Path, PathId, PathKind, PathState},
};

pub const DEFAULT_MAX_PATHS: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionError {
    DuplicatePath,
    PathLimit,
    UnknownPath,
    /// The first path must be added before any other.
    NoInitialPath,
    /// The initial path can only be set on an empty session.
    AlreadyStarted,
    /// The switch target is not ready (still pending).
    PathNotReady,
    SwitchInProgress,
    NoSwitch,
    /// The acked epoch is not the one in flight.
    EpochMismatch,
    /// The target already carries this direction.
    SameAsActive,
    NoActivePath,
}

/// A switch of one direction, from the first marker write to the ack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SwitchPlan {
    pub dir: Direction,
    pub epoch: u64,
    pub from: PathId,
    pub to: PathId,
}

/// What removing a path cost.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Removal {
    /// Directions that were active on it and now have no active path.
    pub lost_active: Vec<Direction>,
    /// Switches that cannot finish any more.
    pub aborted: Vec<SwitchPlan>,
}

#[derive(Debug)]
pub struct SessionCore {
    id: SessionId,
    client_id: String,
    max_paths: usize,
    paths: BTreeMap<PathId, Path>,
    next_id: u32,
    active: [Option<PathId>; 2],
    epoch: [u64; 2],
    switching: [Option<SwitchPlan>; 2],
}

impl SessionCore {
    pub fn new(id: SessionId, client_id: String, max_paths: usize) -> Self {
        Self {
            id,
            client_id,
            max_paths: max_paths.max(1),
            paths: BTreeMap::new(),
            next_id: 1,
            active: [None; 2],
            epoch: [0; 2],
            switching: [None; 2],
        }
    }

    pub fn id(&self) -> SessionId {
        self.id
    }

    pub fn client_id(&self) -> &str {
        &self.client_id
    }

    pub fn path_count(&self) -> usize {
        self.paths.len()
    }

    pub fn path(&self, id: PathId) -> Option<&Path> {
        self.paths.get(&id)
    }

    pub fn paths(&self) -> impl Iterator<Item = &Path> {
        self.paths.values()
    }

    pub fn active_path(&self, dir: Direction) -> Option<PathId> {
        self.active[dir.index()]
    }

    pub fn epoch(&self, dir: Direction) -> u64 {
        self.epoch[dir.index()]
    }

    pub fn switch_in_flight(&self, dir: Direction) -> Option<SwitchPlan> {
        self.switching[dir.index()]
    }

    /// The path the login came in on: active in both directions at once.
    pub fn attach_initial(&mut self, id: PathId, kind: PathKind) -> Result<(), SessionError> {
        if !self.paths.is_empty() {
            return Err(SessionError::AlreadyStarted);
        }
        self.paths.insert(
            id,
            Path {
                id,
                kind,
                state: PathState::Active,
            },
        );
        self.active = [Some(id); 2];
        self.next_id = self.next_id.max(id.0.saturating_add(1));
        Ok(())
    }

    /// An attached path, still pending. The caller has verified its proof.
    pub fn attach(&mut self, id: PathId, kind: PathKind) -> Result<(), SessionError> {
        if self.paths.is_empty() {
            return Err(SessionError::NoInitialPath);
        }
        if self.paths.contains_key(&id) {
            return Err(SessionError::DuplicatePath);
        }
        if self.paths.len() >= self.max_paths {
            return Err(SessionError::PathLimit);
        }
        self.paths.insert(
            id,
            Path {
                id,
                kind,
                state: PathState::Pending,
            },
        );
        self.next_id = self.next_id.max(id.0.saturating_add(1));
        Ok(())
    }

    /// Like `attach`, with an id the controlled side picks.
    pub fn attach_new(&mut self, kind: PathKind) -> Result<PathId, SessionError> {
        let id = PathId(self.next_id);
        self.attach(id, kind)?;
        Ok(id)
    }

    /// Pending -> warm. Idempotent for paths that are already warm or active.
    pub fn mark_warm(&mut self, id: PathId) -> Result<(), SessionError> {
        let p = self.paths.get_mut(&id).ok_or(SessionError::UnknownPath)?;
        if p.state == PathState::Pending {
            p.state = PathState::Warm;
        }
        Ok(())
    }

    /// Start switching `dir` to `to`: the caller now holds new writes, writes the marker on the
    /// old path and waits for the ack.
    pub fn begin_switch(&mut self, dir: Direction, to: PathId) -> Result<SwitchPlan, SessionError> {
        let i = dir.index();
        if self.switching[i].is_some() {
            return Err(SessionError::SwitchInProgress);
        }
        let from = self.active[i].ok_or(SessionError::NoActivePath)?;
        let target = self.paths.get(&to).ok_or(SessionError::UnknownPath)?;
        if target.state == PathState::Pending {
            return Err(SessionError::PathNotReady);
        }
        if to == from {
            return Err(SessionError::SameAsActive);
        }
        let plan = SwitchPlan {
            dir,
            epoch: self.epoch[i] + 1,
            from,
            to,
        };
        self.switching[i] = Some(plan);
        Ok(plan)
    }

    /// The receiver acked the marker: the new path carries `dir` from now on.
    pub fn commit_switch(
        &mut self,
        dir: Direction,
        epoch: u64,
    ) -> Result<SwitchPlan, SessionError> {
        let i = dir.index();
        let plan = self.switching[i].ok_or(SessionError::NoSwitch)?;
        if plan.epoch != epoch {
            return Err(SessionError::EpochMismatch);
        }
        self.switching[i] = None;
        self.active[i] = Some(plan.to);
        self.epoch[i] = epoch;
        self.refresh_state(plan.from);
        self.refresh_state(plan.to);
        Ok(plan)
    }

    /// Puts `dir` on `to` without a marker: the path that carried it is gone (see `Removal`).
    /// A switch of `dir` in flight is dropped.
    pub fn fallback(&mut self, dir: Direction, to: PathId) -> Result<(), SessionError> {
        if !self.paths.contains_key(&to) {
            return Err(SessionError::UnknownPath);
        }
        let i = dir.index();
        let was = self.active[i];
        self.active[i] = Some(to);
        self.switching[i] = None;
        if let Some(p) = self.paths.get_mut(&to) {
            if p.state == PathState::Pending {
                p.state = PathState::Warm;
            }
        }
        self.refresh_state(to);
        if let Some(w) = was {
            if self.paths.contains_key(&w) {
                self.refresh_state(w);
            }
        }
        Ok(())
    }

    /// Give up a switch (timeout, bad ack); the old path stays active.
    /// The epoch of the plan is spent: the marker went out, so the next switch is `epoch + 1`
    /// whatever became of this one.
    pub fn abort_switch(&mut self, dir: Direction) -> Option<SwitchPlan> {
        let plan = self.switching[dir.index()].take()?;
        self.epoch[dir.index()] = self.epoch[dir.index()].max(plan.epoch);
        Some(plan)
    }

    /// Marks `epoch` of `dir` spent without a switch (the peer aborted a marker not taken).
    pub fn spend_epoch(&mut self, dir: Direction, epoch: u64) {
        let i = dir.index();
        self.epoch[i] = self.epoch[i].max(epoch);
    }

    pub fn remove_path(&mut self, id: PathId) -> Result<Removal, SessionError> {
        if self.paths.remove(&id).is_none() {
            return Err(SessionError::UnknownPath);
        }
        let mut out = Removal::default();
        for dir in Direction::ALL {
            let i = dir.index();
            if self.active[i] == Some(id) {
                self.active[i] = None;
                out.lost_active.push(dir);
            }
            if let Some(plan) = self.switching[i] {
                if plan.from == id || plan.to == id {
                    self.switching[i] = None;
                    self.epoch[i] = self.epoch[i].max(plan.epoch);
                    out.aborted.push(plan);
                }
            }
        }
        Ok(out)
    }

    /// Active while it carries a direction, warm otherwise.
    fn refresh_state(&mut self, id: PathId) {
        let carries = self.active.contains(&Some(id));
        if let Some(p) = self.paths.get_mut(&id) {
            if p.state != PathState::Pending {
                p.state = if carries {
                    PathState::Active
                } else {
                    PathState::Warm
                };
            }
        }
    }
}

/// Messages the writer holds while a switch of its direction is in flight (marker written, ack
/// not yet in). Capped; the caller applies back-pressure when it is full.
pub type SwitchSendQueue<T> = BoundedQueue<T>;

#[cfg(test)]
mod tests {
    use super::*;
    use Direction::{ClientToServer as C2S, ServerToClient as S2C};

    const A: PathId = PathId(1);
    const B: PathId = PathId(2);
    const C: PathId = PathId(3);

    fn core(max: usize) -> SessionCore {
        let mut c = SessionCore::new(SessionId::random(), "client-1".into(), max);
        c.attach_initial(A, PathKind::Relay).unwrap();
        c
    }

    #[test]
    fn initial_path_is_active_both_ways() {
        let c = core(4);
        assert_eq!(c.active_path(C2S), Some(A));
        assert_eq!(c.active_path(S2C), Some(A));
        assert_eq!(c.path(A).unwrap().state, PathState::Active);
        assert_eq!(c.client_id(), "client-1");
    }

    #[test]
    fn initial_rules() {
        let mut c = SessionCore::new(SessionId::random(), "x".into(), 4);
        assert_eq!(c.attach(B, PathKind::Tcp), Err(SessionError::NoInitialPath));
        c.attach_initial(A, PathKind::Tcp).unwrap();
        assert_eq!(
            c.attach_initial(B, PathKind::Tcp),
            Err(SessionError::AlreadyStarted)
        );
    }

    #[test]
    fn attach_lifecycle_and_limits() {
        let mut c = core(3);
        c.attach(B, PathKind::Tcp).unwrap();
        assert_eq!(c.path(B).unwrap().state, PathState::Pending);
        assert_eq!(c.attach(B, PathKind::Udp), Err(SessionError::DuplicatePath));
        assert_eq!(c.attach(A, PathKind::Udp), Err(SessionError::DuplicatePath));
        c.mark_warm(B).unwrap();
        c.mark_warm(B).unwrap();
        assert_eq!(c.path(B).unwrap().state, PathState::Warm);
        c.attach(C, PathKind::Udp).unwrap();
        assert_eq!(
            c.attach(PathId(9), PathKind::Tcp),
            Err(SessionError::PathLimit)
        );
        assert_eq!(c.mark_warm(PathId(9)), Err(SessionError::UnknownPath));
        assert_eq!(c.path_count(), 3);
    }

    #[test]
    fn attach_new_allocates_fresh_ids() {
        let mut c = core(4);
        let b = c.attach_new(PathKind::Tcp).unwrap();
        let d = c.attach_new(PathKind::Udp).unwrap();
        assert_ne!(b, d);
        assert_ne!(b, A);
        // Ids picked by the peer are never handed out again.
        c.remove_path(d).unwrap();
        let e = c.attach_new(PathKind::Udp).unwrap();
        assert_ne!(e, b);
    }

    #[test]
    fn switch_one_direction_and_commit() {
        let mut c = core(4);
        c.attach(B, PathKind::Tcp).unwrap();
        assert_eq!(c.begin_switch(C2S, B), Err(SessionError::PathNotReady));
        c.mark_warm(B).unwrap();
        let plan = c.begin_switch(C2S, B).unwrap();
        assert_eq!(
            plan,
            SwitchPlan {
                dir: C2S,
                epoch: 1,
                from: A,
                to: B
            }
        );
        assert_eq!(c.begin_switch(C2S, B), Err(SessionError::SwitchInProgress));
        // Not yet switched.
        assert_eq!(c.active_path(C2S), Some(A));
        assert_eq!(c.commit_switch(C2S, 7), Err(SessionError::EpochMismatch));
        c.commit_switch(C2S, 1).unwrap();
        assert_eq!(c.active_path(C2S), Some(B));
        // The other direction is independent.
        assert_eq!(c.active_path(S2C), Some(A));
        assert_eq!(c.epoch(C2S), 1);
        assert_eq!(c.epoch(S2C), 0);
        // Both paths carry something, so both are active.
        assert_eq!(c.path(A).unwrap().state, PathState::Active);
        assert_eq!(c.path(B).unwrap().state, PathState::Active);
        c.begin_switch(S2C, B).unwrap();
        c.commit_switch(S2C, 1).unwrap();
        assert_eq!(c.path(A).unwrap().state, PathState::Warm);
        assert_eq!(c.commit_switch(S2C, 2), Err(SessionError::NoSwitch));
    }

    #[test]
    fn one_active_path_per_direction() {
        let mut c = core(4);
        c.attach(B, PathKind::Tcp).unwrap();
        c.mark_warm(B).unwrap();
        assert_eq!(c.begin_switch(C2S, A), Err(SessionError::SameAsActive));
        assert_eq!(
            c.begin_switch(C2S, PathId(9)),
            Err(SessionError::UnknownPath)
        );
        c.begin_switch(C2S, B).unwrap();
        c.commit_switch(C2S, 1).unwrap();
        for dir in Direction::ALL {
            let n = c
                .paths()
                .filter(|p| c.active_path(dir) == Some(p.id))
                .count();
            assert_eq!(n, 1);
        }
    }

    #[test]
    fn abort_keeps_old_path() {
        let mut c = core(4);
        c.attach(B, PathKind::Tcp).unwrap();
        c.mark_warm(B).unwrap();
        c.begin_switch(S2C, B).unwrap();
        assert!(c.abort_switch(S2C).is_some());
        assert!(c.abort_switch(S2C).is_none());
        assert_eq!(c.active_path(S2C), Some(A));
        // The epoch is spent (the marker went out): the next switch is 2 on both ends.
        assert_eq!(c.begin_switch(S2C, B).unwrap().epoch, 2);
    }

    #[test]
    fn remove_candidate_aborts_switch() {
        let mut c = core(4);
        c.attach(B, PathKind::Tcp).unwrap();
        c.mark_warm(B).unwrap();
        let plan = c.begin_switch(C2S, B).unwrap();
        let r = c.remove_path(B).unwrap();
        assert_eq!(
            r,
            Removal {
                lost_active: vec![],
                aborted: vec![plan]
            }
        );
        assert_eq!(c.active_path(C2S), Some(A));
        assert_eq!(c.remove_path(B), Err(SessionError::UnknownPath));
        // B can be attached again.
        c.attach(B, PathKind::Tcp).unwrap();
    }

    #[test]
    fn remove_active_path_leaves_none() {
        let mut c = core(4);
        c.attach(B, PathKind::Tcp).unwrap();
        c.mark_warm(B).unwrap();
        c.begin_switch(S2C, B).unwrap();
        let r = c.remove_path(A).unwrap();
        assert_eq!(r.lost_active, vec![C2S, S2C]);
        assert_eq!(r.aborted.len(), 1);
        assert_eq!(c.active_path(C2S), None);
        assert_eq!(c.begin_switch(C2S, B), Err(SessionError::NoActivePath));
    }
}
