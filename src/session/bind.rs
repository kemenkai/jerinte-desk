//! Binding a session to multipath over its first (authenticated, encrypted) path: the decisions
//! of both sides, free of sockets so they can be tested alone.
//!
//! Flow: the client advertises its version in `LoginRequest`, the server its own in
//! `Features`. After login, when `negotiate` yields a version, the client sends `MpBind` (session
//! id + secret) and the server answers `MpBindAck`. Either side at 0 means no bind and the
//! session stays on its single stream for good.

use base::message_proto::{MpBind, MpBindAck};

use super::{
    auth::{ProofKey, SessionId, SessionSecret},
    negotiate::negotiate,
};

/// How many paths the controlled side allows in all (the first included), told in `MpBindAck`.
pub const MAX_PATHS: u32 = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindError {
    /// Multipath is not agreed (a side is at 0, or no common version).
    NotNegotiated,
    /// The session is bound already; a second bind is never honoured.
    AlreadyBound,
    /// A live session already has this id.
    SessionIdInUse,
    /// The controlled side holds as many bound sessions as it allows.
    RegistryFull,
    BadSessionId,
    BadSecret,
    /// The bind names a version other than the negotiated one.
    VersionMismatch,
    /// An ack that answers no bind we sent, or names another session.
    UnexpectedAck,
}

/// The controlled side's view of a bound session: the proof key, never the secret.
#[derive(Debug, Clone)]
pub struct ServerBind {
    pub session_id: SessionId,
    pub version: u32,
    pub key: ProofKey,
}

/// Checks an `MpBind` on the controlled side. `local` is what it advertised in `Features`,
/// `peer` what the client put in its `LoginRequest`.
pub fn server_accept(
    local: u32,
    peer: u32,
    already_bound: bool,
    bind: &MpBind,
) -> Result<ServerBind, BindError> {
    let version = negotiate(local, peer).ok_or(BindError::NotNegotiated)?;
    if already_bound {
        return Err(BindError::AlreadyBound);
    }
    if bind.version != version {
        return Err(BindError::VersionMismatch);
    }
    let session_id = SessionId::from_slice(&bind.session_id).ok_or(BindError::BadSessionId)?;
    let secret = SessionSecret::from_slice(&bind.secret).ok_or(BindError::BadSecret)?;
    Ok(ServerBind { session_id, version, key: secret.proof_key() })
}

/// The ack to send once the bind was accepted (or not).
pub fn server_ack(bind: &MpBind, accepted: bool) -> base::message_proto::Message {
    let id = SessionId::from_slice(&bind.session_id).unwrap_or(SessionId([0; 16]));
    super::wire::bind_ack(&id, accepted, if accepted { MAX_PATHS } else { 0 })
}

/// The controlling side's means of proving itself on a further path.
#[derive(Debug, Clone)]
pub struct AttachParams {
    pub session_id: SessionId,
    pub key: ProofKey,
    pub version: u32,
    pub client_id: String,
}

/// The controlling side's state of one bind: made when `Features` showed the peer agrees, kept for
/// the attach proofs.
#[derive(Debug)]
pub struct ClientBind {
    pub session_id: SessionId,
    pub secret: SessionSecret,
    pub version: u32,
    /// Set by an accepted ack.
    pub max_paths: Option<u32>,
}

impl ClientBind {
    /// `None` unless both sides advertise a common version: then no bind is sent.
    pub fn start(local: u32, remote: u32) -> Option<Self> {
        let version = negotiate(local, remote)?;
        Some(Self {
            session_id: SessionId::random(),
            secret: SessionSecret::random(),
            version,
            max_paths: None,
        })
    }

    pub fn message(&self) -> base::message_proto::Message {
        super::wire::bind(&self.session_id, &self.secret, self.version)
    }

    /// Takes the server's answer. `Ok(true)` when the session is now bound, `Ok(false)` when the
    /// server declined (the session stays single).
    pub fn on_ack(&mut self, ack: &MpBindAck) -> Result<bool, BindError> {
        if self.max_paths.is_some() || ack.session_id[..] != self.session_id.0[..] {
            return Err(BindError::UnexpectedAck);
        }
        if !ack.accepted {
            return Ok(false);
        }
        self.max_paths = Some(ack.max_paths.max(1));
        Ok(true)
    }

    /// What a task needs to attach further paths: no secret, only the derived key.
    pub fn attach_params(&self, client_id: String) -> AttachParams {
        AttachParams {
            session_id: self.session_id,
            key: self.secret.proof_key(),
            version: self.version,
            client_id,
        }
    }

    pub fn is_bound(&self) -> bool {
        self.max_paths.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::negotiate::{advertised_version, PROTOCOL_VERSION};

    fn bind_of(c: &ClientBind) -> MpBind {
        super::super::wire::multipath(&c.message()).unwrap().bind().clone()
    }

    #[test]
    fn truth_table_through_both_sides() {
        // (client option on, server option on): the bind exists only when both are.
        for (c_on, s_on) in [(false, false), (false, true), (true, false), (true, true)] {
            let c_ver = advertised_version(c_on); // LoginRequest.multipath_version
            let s_ver = advertised_version(s_on); // Features.multipath_version
            let client = ClientBind::start(c_ver, s_ver);
            assert_eq!(client.is_some(), c_on && s_on, "client c={c_on} s={s_on}");
            // A bind sent regardless (a misbehaving client) is not honoured by an off server,
            // nor under a login that did not advertise.
            let forced = ClientBind {
                session_id: SessionId::random(),
                secret: SessionSecret::random(),
                version: crate::session::negotiate::PROTOCOL_VERSION,
                max_paths: None,
            };
            let got = server_accept(s_ver, c_ver, false, &bind_of(&forced));
            assert_eq!(got.is_ok(), c_on && s_on, "server c={c_on} s={s_on}");
        }
    }

    /// Whatever each side advertises, bind, server accept and the attach parameters all carry the
    /// negotiated (lower) version, never this build's highest.
    #[test]
    fn mp2_version_matrix() {
        use crate::session::{
            path::PathKind,
            registry::Registry,
        };
        for local in 0..=2u32 {
            for remote in 0..=2u32 {
                let want = if local == 0 || remote == 0 { None } else { Some(local.min(remote)) };
                let client = ClientBind::start(local, remote);
                assert_eq!(client.as_ref().map(|c| c.version), want, "client {local}/{remote}");
                let Some(client) = client else { continue };
                assert_eq!(client.attach_params("c".into()).version, want.unwrap());
                // The controlled side (it advertised `remote`, the client sent `local`).
                let bound = server_accept(remote, local, false, &bind_of(&client)).unwrap();
                assert_eq!(bound.version, want.unwrap(), "server {local}/{remote}");
                let (reg, _rx) = Registry::new()
                    .register(bound, "c".into(), 1, MAX_PATHS, PathKind::Tcp, Default::default())
                    .unwrap();
                assert_eq!(reg.handle().version(), want.unwrap(), "attach handle {local}/{remote}");
                // A bind that names this build's highest version is refused when it is not the
                // negotiated one.
                if want != Some(PROTOCOL_VERSION) {
                    let mut high = ClientBind::start(local, remote).unwrap();
                    high.version = PROTOCOL_VERSION;
                    assert_eq!(
                        server_accept(remote, local, false, &bind_of(&high)).unwrap_err(),
                        BindError::VersionMismatch
                    );
                }
            }
        }
    }

    #[test]
    fn full_handshake_binds_and_keeps_only_the_proof_key() {
        let mut client = ClientBind::start(1, 1).unwrap();
        let b = bind_of(&client);
        let outcome = server_accept(1, 1, false, &b);
        let server = outcome.as_ref().unwrap();
        assert_eq!(server.session_id, client.session_id);
        assert_eq!(server.version, 1);
        assert_eq!(
            format!("{:?}", server.key),
            "ProofKey(<redacted>)",
            "the key never prints"
        );
        let ack = server_ack(&b, outcome.is_ok());
        let ack = super::super::wire::multipath(&ack).unwrap().bind_ack().clone();
        assert_eq!(client.on_ack(&ack), Ok(true));
        assert!(client.is_bound());
        assert_eq!(client.max_paths, Some(MAX_PATHS));
    }

    #[test]
    fn duplicate_bind_is_rejected() {
        let client = ClientBind::start(1, 1).unwrap();
        let b = bind_of(&client);
        assert!(server_accept(1, 1, false, &b).is_ok());
        assert_eq!(server_accept(1, 1, true, &b).unwrap_err(), BindError::AlreadyBound);
        // The refusal goes out as an unaccepted ack.
        let nack = server_ack(&b, false);
        let ack = super::super::wire::multipath(&nack).unwrap().bind_ack().clone();
        assert!(!ack.accepted);
    }

    #[test]
    fn malformed_binds_are_rejected() {
        let client = ClientBind::start(1, 1).unwrap();
        let good = bind_of(&client);
        let mut b = good.clone();
        b.session_id = vec![0; 3].into();
        assert_eq!(server_accept(1, 1, false, &b).unwrap_err(), BindError::BadSessionId);
        let mut b = good.clone();
        b.secret = vec![0; 31].into();
        assert_eq!(server_accept(1, 1, false, &b).unwrap_err(), BindError::BadSecret);
        let mut b = good;
        b.version = 7;
        assert_eq!(server_accept(1, 1, false, &b).unwrap_err(), BindError::VersionMismatch);
    }

    #[test]
    fn client_takes_one_matching_ack_only() {
        let mut client = ClientBind::start(1, 1).unwrap();
        let mut ack = MpBindAck::new();
        ack.session_id = vec![9; 16].into();
        ack.accepted = true;
        assert_eq!(client.on_ack(&ack), Err(BindError::UnexpectedAck), "other session");
        ack.session_id = client.session_id.0.to_vec().into();
        ack.max_paths = 3;
        assert_eq!(client.on_ack(&ack), Ok(true));
        assert_eq!(client.on_ack(&ack), Err(BindError::UnexpectedAck), "second ack");
        // A declined bind leaves the session single.
        let mut c2 = ClientBind::start(1, 1).unwrap();
        ack.session_id = c2.session_id.0.to_vec().into();
        ack.accepted = false;
        assert_eq!(c2.on_ack(&ack), Ok(false));
        assert!(!c2.is_bound());
    }
}
