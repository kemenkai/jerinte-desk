//! The controlled side's table of bound sessions: what a new connection's first frame is looked up
//! in when it says `MpAttachInit`.
//!
//! An entry holds the attach verifier (which keeps only the proof key, never the secret) and a
//! `closing` flag. It is added when the bind completes and removed when the `Registration` returned
//! by `register` is dropped, which happens with the owning `Connection`.
//!
//! Closing race: the registration sets `closing` before it removes the entry, and `lookup` and
//! every handle method check the flag. So a lookup after the removal finds nothing, and a handle
//! taken just before it refuses to work: both ends as `UnknownSession`.

use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, OnceLock,
    },
    time::Instant,
};

use hbb_common::{tokio::sync::mpsc, Stream};

use super::{
    auth::{AttachError, AttachHello, AttachLimits, AttachVerifier, Challenge, SessionId},
    bind::ServerBind,
    mux::INITIAL_PATH,
    path::{PathId, PathKind},
    state::SessionCore,
};

/// A path that passed the attach checks, on its way to the `Connection` that owns the session.
pub struct AttachedPath {
    pub id: PathId,
    pub kind: PathKind,
    pub stream: Stream,
    /// Frees the path's place in the session when dropped (with the path).
    pub slot: PathSlot,
}

/// A place a path holds in its session; dropping it gives the place back.
pub struct PathSlot {
    handle: Arc<AttachHandle>,
    id: PathId,
}

impl Drop for PathSlot {
    fn drop(&mut self) {
        self.handle.release(self.id);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegisterError {
    /// A live session has this id already.
    IdInUse,
}

/// What an attach connection gets for a session. Cheap to hold; refuses once the session closed.
#[derive(Debug)]
pub struct AttachHandle {
    session_id: SessionId,
    conn_id: i32,
    max_paths: u32,
    version: u32,
    closing: AtomicBool,
    verifier: Mutex<AttachVerifier>,
    /// The session's path table: ids and the limit are decided here.
    core: Mutex<SessionCore>,
    to_connection: mpsc::UnboundedSender<AttachedPath>,
}

impl AttachHandle {
    pub fn session_id(&self) -> SessionId {
        self.session_id
    }

    /// The id of the `Connection` that owns the session.
    pub fn conn_id(&self) -> i32 {
        self.conn_id
    }

    pub fn max_paths(&self) -> u32 {
        self.max_paths
    }

    /// The version the session was bound at.
    pub fn version(&self) -> u32 {
        self.version
    }

    /// Takes a place for a verified path of `kind`: its id, within the session's path limit.
    pub fn reserve(&self, kind: PathKind) -> Result<PathId, AttachError> {
        self.live()?;
        self.core.lock().unwrap().attach_new(kind).map_err(|_| AttachError::PathLimit)
    }

    /// Gives a reserved path's stream to the connection. Gives it back (as `Err`) when the
    /// connection is gone, with the place released.
    pub fn deliver(self: &Arc<Self>, id: PathId, kind: PathKind, stream: Stream) -> Result<(), Stream> {
        let _ = self.core.lock().unwrap().mark_warm(id);
        let slot = PathSlot { handle: self.clone(), id };
        match self.to_connection.send(AttachedPath { id, kind, stream, slot }) {
            Ok(()) => Ok(()),
            // The slot of the failed send is dropped with it: the place is given back.
            Err(e) => Err(e.0.stream),
        }
    }

    /// Gives a reserved place back (the attach did not complete).
    pub fn release(&self, id: PathId) {
        let _ = self.core.lock().unwrap().remove_path(id);
    }

    pub fn path_count(&self) -> usize {
        self.core.lock().unwrap().path_count()
    }

    pub fn is_closing(&self) -> bool {
        self.closing.load(Ordering::Acquire)
    }

    /// Answer to `MpAttachInit`.
    pub fn issue_challenge(&self, now: Instant) -> Result<Challenge, AttachError> {
        self.live()?;
        self.verifier.lock().unwrap().issue_challenge(now)
    }

    /// Check of `MpAttachHello`.
    pub fn verify(&self, now: Instant, hello: &AttachHello) -> Result<(), AttachError> {
        self.live()?;
        self.verifier.lock().unwrap().verify(now, hello)
    }

    fn live(&self) -> Result<(), AttachError> {
        if self.is_closing() {
            Err(AttachError::SessionMismatch)
        } else {
            Ok(())
        }
    }
}

#[derive(Default)]
pub struct Registry {
    sessions: Mutex<HashMap<SessionId, Arc<AttachHandle>>>,
}

/// The process-wide registry.
pub fn global() -> &'static Arc<Registry> {
    static R: OnceLock<Arc<Registry>> = OnceLock::new();
    R.get_or_init(Default::default)
}

impl Registry {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Registers a bound session whose login path is of `initial_kind`. Dropping the returned
    /// `Registration` unregisters it; the receiver yields the paths attached later.
    pub fn register(
        self: &Arc<Self>,
        bound: ServerBind,
        client_id: String,
        conn_id: i32,
        max_paths: u32,
        initial_kind: PathKind,
        limits: AttachLimits,
    ) -> Result<(Registration, mpsc::UnboundedReceiver<AttachedPath>), RegisterError> {
        let session_id = bound.session_id;
        let mut core = SessionCore::new(session_id, client_id.clone(), max_paths as usize);
        // Cannot fail on a new core.
        let _ = core.attach_initial(INITIAL_PATH, initial_kind);
        let (to_connection, rx) = mpsc::unbounded_channel();
        let handle = Arc::new(AttachHandle {
            session_id,
            conn_id,
            max_paths,
            version: bound.version,
            closing: AtomicBool::new(false),
            verifier: Mutex::new(AttachVerifier::new(
                session_id,
                client_id,
                bound.key,
                bound.version,
                limits,
            )),
            core: Mutex::new(core),
            to_connection,
        });
        let mut map = self.sessions.lock().unwrap();
        if map.contains_key(&session_id) {
            return Err(RegisterError::IdInUse);
        }
        map.insert(session_id, handle.clone());
        Ok((Registration { registry: self.clone(), handle }, rx))
    }

    /// The live session with this id; `None` (UnknownSession) when there is none or it is closing.
    pub fn lookup(&self, id: &SessionId) -> Option<Arc<AttachHandle>> {
        let h = self.sessions.lock().unwrap().get(id).cloned()?;
        (!h.is_closing()).then_some(h)
    }

    pub fn len(&self) -> usize {
        self.sessions.lock().unwrap().len()
    }
}

/// Keeps a session registered; dropping it closes the session's handle and removes the entry.
pub struct Registration {
    registry: Arc<Registry>,
    handle: Arc<AttachHandle>,
}

impl Registration {
    pub fn session_id(&self) -> SessionId {
        self.handle.session_id
    }

    pub fn handle(&self) -> &Arc<AttachHandle> {
        &self.handle
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        // Flag first, so a handle taken before the removal is refused from here on.
        self.handle.closing.store(true, Ordering::Release);
        let mut map = self.registry.sessions.lock().unwrap();
        // Only our own entry: the id could have been reused by a later session.
        if map.get(&self.handle.session_id).is_some_and(|h| Arc::ptr_eq(h, &self.handle)) {
            map.remove(&self.handle.session_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{
        auth::{make_hello, SessionSecret},
        bind::{server_accept, ClientBind},
        path::PathKind,
    };

    fn bound() -> (ClientBind, ServerBind) {
        let c = ClientBind::start(1, 1).unwrap();
        let b = crate::session::wire::multipath(&c.message()).unwrap().bind().clone();
        let s = server_accept(1, 1, false, &b).unwrap();
        (c, s)
    }

    fn reg(
        r: &Arc<Registry>,
        s: ServerBind,
    ) -> Result<(Registration, mpsc::UnboundedReceiver<AttachedPath>), RegisterError> {
        r.register(s, "peer".into(), 7, 4, PathKind::Tcp, AttachLimits::default())
    }

    #[test]
    fn lifecycle_register_lookup_unregister() {
        let r = Registry::new();
        let (_c, s) = bound();
        let id = s.session_id;
        assert!(r.lookup(&id).is_none(), "unknown before registering");
        let (g, _rx) = reg(&r, s).unwrap();
        assert_eq!(r.len(), 1);
        let h = r.lookup(&id).expect("registered");
        assert_eq!(h.conn_id(), 7);
        assert_eq!(h.max_paths(), 4);
        assert_eq!(g.session_id(), id);
        drop(g);
        assert_eq!(r.len(), 0);
        assert!(r.lookup(&id).is_none(), "UnknownSession after unregister");
    }

    #[test]
    fn handle_taken_before_close_refuses_to_work() {
        let r = Registry::new();
        let (c, s) = bound();
        let (g, _rx) = reg(&r, s).unwrap();
        let h = r.lookup(&c.session_id).unwrap();
        let now = Instant::now();
        assert!(h.issue_challenge(now).is_ok());
        drop(g); // the connection ends while the attach is in flight
        assert!(h.is_closing());
        assert_eq!(h.issue_challenge(now).unwrap_err(), AttachError::SessionMismatch);
        let hello = make_hello(&c.secret.proof_key(), [0; 32], c.session_id, "peer", PathKind::Tcp, 1);
        assert_eq!(h.verify(now, &hello).unwrap_err(), AttachError::SessionMismatch);
    }

    #[test]
    fn attach_proof_round_trips_through_the_handle() {
        let r = Registry::new();
        let (c, s) = bound();
        let (_g, _rx) = reg(&r, s).unwrap();
        let h = r.lookup(&c.session_id).unwrap();
        let now = Instant::now();
        let ch = h.issue_challenge(now).unwrap();
        let hello = make_hello(&c.secret.proof_key(), ch.bytes, c.session_id, "peer", PathKind::Tcp, 1);
        assert_eq!(h.verify(now, &hello), Ok(()));
        // The same hello again is a replay: the challenge is spent.
        assert!(h.verify(now, &hello).is_err());
    }

    #[test]
    fn id_in_use_and_reuse_after_drop() {
        let r = Registry::new();
        let (_c, s) = bound();
        let s2 = s.clone();
        let s3 = s.clone();
        let (g, _rx) = reg(&r, s).unwrap();
        assert_eq!(reg(&r, s2).err(), Some(RegisterError::IdInUse));
        assert_eq!(r.len(), 1, "the refused one did not disturb the live entry");
        drop(g);
        let (g2, _rx2) = reg(&r, s3).unwrap();
        assert_eq!(r.len(), 1);
        drop(g2);
        assert_eq!(r.len(), 0);
    }

    #[test]
    fn wrong_secret_does_not_verify() {
        let r = Registry::new();
        let (c, s) = bound();
        let (_g, _rx) = reg(&r, s).unwrap();
        let h = r.lookup(&c.session_id).unwrap();
        let now = Instant::now();
        let ch = h.issue_challenge(now).unwrap();
        let other = SessionSecret::random();
        let hello = make_hello(&other.proof_key(), ch.bytes, c.session_id, "peer", PathKind::Tcp, 1);
        assert_eq!(h.verify(now, &hello).unwrap_err(), AttachError::BadProof);
    }
}
