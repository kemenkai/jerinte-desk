//! Session secret, attach proof and the controlled side's attach verifier.
//!
//! The client makes a 256-bit secret and sends it once over the first, already authenticated and
//! encrypted path (`MpBind`). A later path proves it belongs to the session by answering a
//! one-use challenge with an HMAC-SHA256 under a key derived from that secret. The rendezvous and
//! relay servers never see the secret, so they cannot attach a path.

use std::{
    collections::VecDeque,
    fmt,
    time::{Duration, Instant},
};

use hbb_common::sodiumoxide::{randombytes::randombytes_into, utils::memcmp};
use hmac::{Hmac, Mac};
use sha2::Sha256;

use super::path::PathKind;

pub const SECRET_LEN: usize = 32;
pub const SESSION_ID_LEN: usize = 16;
pub const CHALLENGE_LEN: usize = 32;
pub const NONCE_LEN: usize = 16;
pub const PROOF_LEN: usize = 32;

const PROOF_LABEL: &[u8] = b"jerinte-mp-v1/attach";
const KEY_LABEL: &[u8] = b"jerinte-mp-v1/proof-key";

fn random<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    randombytes_into(&mut b);
    b
}

/// Overwrite key material before it is freed; volatile so the compiler keeps the writes.
fn wipe(b: &mut [u8]) {
    for x in b.iter_mut() {
        // SAFETY: `x` is a valid, aligned `&mut u8`.
        unsafe { std::ptr::write_volatile(x, 0) };
    }
}

fn hmac_sha256(key: &[u8; 32], parts: &[&[u8]]) -> [u8; 32] {
    // HMAC pads a short key with zeros up to the block size, so padding by hand is equivalent
    // and spares a fallible `new_from_slice`.
    let mut k = [0u8; 64];
    k[..32].copy_from_slice(key);
    let mut mac = <Hmac<Sha256> as Mac>::new(&k.into());
    for p in parts {
        mac.update(p);
    }
    wipe(&mut k);
    mac.finalize().into_bytes().into()
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct SessionId(pub [u8; SESSION_ID_LEN]);

impl SessionId {
    pub fn random() -> Self {
        Self(random())
    }

    pub fn from_slice(b: &[u8]) -> Option<Self> {
        b.try_into().ok().map(Self)
    }
}

impl fmt::Debug for SessionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SessionId(")?;
        for b in &self.0[..4] {
            write!(f, "{b:02x}")?;
        }
        write!(f, "..)")
    }
}

/// The 256-bit secret the client binds the session with. Never logged, wiped on drop.
#[derive(Clone)]
pub struct SessionSecret([u8; SECRET_LEN]);

impl SessionSecret {
    pub fn random() -> Self {
        Self(random())
    }

    pub fn from_slice(b: &[u8]) -> Option<Self> {
        b.try_into().ok().map(Self)
    }

    pub fn as_bytes(&self) -> &[u8; SECRET_LEN] {
        &self.0
    }

    /// The key the proofs are made with. The controlled side keeps this instead of the secret.
    pub fn proof_key(&self) -> ProofKey {
        ProofKey(hmac_sha256(&self.0, &[KEY_LABEL]))
    }
}

impl Drop for SessionSecret {
    fn drop(&mut self) {
        wipe(&mut self.0);
    }
}

impl fmt::Debug for SessionSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SessionSecret(<redacted>)")
    }
}

#[derive(Clone)]
pub struct ProofKey([u8; 32]);

impl Drop for ProofKey {
    fn drop(&mut self) {
        wipe(&mut self.0);
    }
}

impl fmt::Debug for ProofKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ProofKey(<redacted>)")
    }
}

/// What `AttachHello` carries (decoded form of `MpAttachHello`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachHello {
    pub session_id: SessionId,
    pub client_id: String,
    pub path_kind: PathKind,
    pub nonce: [u8; NONCE_LEN],
    pub proof: [u8; PROOF_LEN],
    pub version: u32,
    pub challenge: [u8; CHALLENGE_LEN],
}

/// Fresh random nonce for a hello.
pub fn new_nonce() -> [u8; NONCE_LEN] {
    random()
}

/// HMAC over (challenge, session id, client id, path kind, nonce, version), each field
/// unambiguously framed.
pub fn compute_proof(
    key: &ProofKey,
    challenge: &[u8; CHALLENGE_LEN],
    session_id: &SessionId,
    client_id: &str,
    path_kind: PathKind,
    nonce: &[u8; NONCE_LEN],
    version: u32,
) -> [u8; PROOF_LEN] {
    hmac_sha256(
        &key.0,
        &[
            PROOF_LABEL,
            &version.to_be_bytes(),
            challenge,
            &session_id.0,
            &(client_id.len() as u32).to_be_bytes(),
            client_id.as_bytes(),
            &path_kind.code().to_be_bytes(),
            nonce,
        ],
    )
}

/// Client side: answer a challenge.
pub fn make_hello(
    key: &ProofKey,
    challenge: [u8; CHALLENGE_LEN],
    session_id: SessionId,
    client_id: &str,
    path_kind: PathKind,
    version: u32,
) -> AttachHello {
    let nonce = new_nonce();
    let proof = compute_proof(
        key,
        &challenge,
        &session_id,
        client_id,
        path_kind,
        &nonce,
        version,
    );
    AttachHello {
        session_id,
        client_id: client_id.to_owned(),
        path_kind,
        nonce,
        proof,
        version,
        challenge,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachError {
    UnsupportedVersion,
    SessionMismatch,
    ClientMismatch,
    UnknownChallenge,
    ChallengeExpired,
    BadProof,
    NonceReplayed,
    /// Too many challenges asked for in a short time.
    RateLimited,
    /// Too many recent failures; the session takes no attach for a while.
    Locked,
    /// Too many challenges handed out and not yet answered.
    TooManyOutstanding,
    /// The session has all the paths it allows.
    PathLimit,
}

impl fmt::Display for AttachError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for AttachError {}

#[derive(Debug, Clone, Copy)]
pub struct AttachLimits {
    pub challenge_ttl: Duration,
    pub max_outstanding: usize,
    pub issue_max: usize,
    pub issue_window: Duration,
    pub fail_max: usize,
    pub fail_window: Duration,
    pub nonce_ttl: Duration,
    pub nonce_cap: usize,
}

impl Default for AttachLimits {
    fn default() -> Self {
        Self {
            challenge_ttl: Duration::from_secs(10),
            max_outstanding: 4,
            issue_max: 10,
            issue_window: Duration::from_secs(30),
            fail_max: 5,
            fail_window: Duration::from_secs(60),
            nonce_ttl: Duration::from_secs(120),
            nonce_cap: 256,
        }
    }
}

/// Counts events inside a sliding window.
#[derive(Debug)]
struct RateWindow {
    window: Duration,
    max: usize,
    events: VecDeque<Instant>,
}

impl RateWindow {
    fn new(window: Duration, max: usize) -> Self {
        Self {
            window,
            max,
            events: VecDeque::new(),
        }
    }

    fn prune(&mut self, now: Instant) {
        while let Some(&t) = self.events.front() {
            if now.saturating_duration_since(t) >= self.window {
                self.events.pop_front();
            } else {
                break;
            }
        }
    }

    fn full(&mut self, now: Instant) -> bool {
        self.prune(now);
        self.events.len() >= self.max
    }

    fn record(&mut self, now: Instant) {
        self.events.push_back(now);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Challenge {
    pub bytes: [u8; CHALLENGE_LEN],
    pub ttl: Duration,
}

/// The controlled side's check of attach attempts for one session. All times are passed in.
#[derive(Debug)]
pub struct AttachVerifier {
    session_id: SessionId,
    client_id: String,
    key: ProofKey,
    version: u32,
    limits: AttachLimits,
    challenges: Vec<([u8; CHALLENGE_LEN], Instant)>,
    nonces: VecDeque<(Instant, [u8; NONCE_LEN])>,
    issued: RateWindow,
    failures: RateWindow,
}

impl AttachVerifier {
    pub fn new(
        session_id: SessionId,
        client_id: String,
        key: ProofKey,
        version: u32,
        limits: AttachLimits,
    ) -> Self {
        Self {
            session_id,
            client_id,
            key,
            version,
            issued: RateWindow::new(limits.issue_window, limits.issue_max),
            failures: RateWindow::new(limits.fail_window, limits.fail_max),
            limits,
            challenges: Vec::new(),
            nonces: VecDeque::new(),
        }
    }

    /// Answer an `MpAttachInit`.
    pub fn issue_challenge(&mut self, now: Instant) -> Result<Challenge, AttachError> {
        if self.failures.full(now) {
            return Err(AttachError::Locked);
        }
        let ttl = self.limits.challenge_ttl;
        self.challenges
            .retain(|(_, at)| now.saturating_duration_since(*at) <= ttl);
        if self.challenges.len() >= self.limits.max_outstanding {
            return Err(AttachError::TooManyOutstanding);
        }
        if self.issued.full(now) {
            return Err(AttachError::RateLimited);
        }
        self.issued.record(now);
        let bytes = random();
        self.challenges.push((bytes, now));
        Ok(Challenge { bytes, ttl })
    }

    /// Forgets a challenge that will not be answered (the attach timed out or broke off).
    pub fn cancel(&mut self, challenge: &[u8; CHALLENGE_LEN]) {
        self.challenges.retain(|(c, _)| c != challenge);
    }

    /// Challenges handed out and neither answered nor expired.
    pub fn outstanding(&self) -> usize {
        self.challenges.len()
    }

    /// Check an `MpAttachHello`. The challenge it names is spent whatever the outcome.
    pub fn verify(&mut self, now: Instant, hello: &AttachHello) -> Result<(), AttachError> {
        if self.failures.full(now) {
            return Err(AttachError::Locked);
        }
        if hello.version != self.version {
            return Err(AttachError::UnsupportedVersion);
        }
        if hello.session_id != self.session_id {
            return Err(self.fail(now, AttachError::SessionMismatch));
        }
        if hello.client_id != self.client_id {
            return Err(self.fail(now, AttachError::ClientMismatch));
        }
        let Some(i) = self
            .challenges
            .iter()
            .position(|(c, _)| memcmp(c, &hello.challenge))
        else {
            return Err(self.fail(now, AttachError::UnknownChallenge));
        };
        let (_, issued_at) = self.challenges.swap_remove(i);
        if now.saturating_duration_since(issued_at) > self.limits.challenge_ttl {
            return Err(AttachError::ChallengeExpired);
        }
        let want = compute_proof(
            &self.key,
            &hello.challenge,
            &hello.session_id,
            &hello.client_id,
            hello.path_kind,
            &hello.nonce,
            hello.version,
        );
        if !memcmp(&want, &hello.proof) {
            return Err(self.fail(now, AttachError::BadProof));
        }
        self.prune_nonces(now);
        if self.nonces.iter().any(|(_, n)| n == &hello.nonce) {
            return Err(self.fail(now, AttachError::NonceReplayed));
        }
        if self.nonces.len() >= self.limits.nonce_cap {
            self.nonces.pop_front();
        }
        self.nonces.push_back((now, hello.nonce));
        Ok(())
    }

    fn fail(&mut self, now: Instant, e: AttachError) -> AttachError {
        self.failures.record(now);
        e
    }

    fn prune_nonces(&mut self, now: Instant) {
        while let Some(&(t, _)) = self.nonces.front() {
            if now.saturating_duration_since(t) > self.limits.nonce_ttl {
                self.nonces.pop_front();
            } else {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VER: u32 = 1;

    fn setup() -> (SessionId, ProofKey, AttachVerifier) {
        let sid = SessionId::random();
        let key = SessionSecret::random().proof_key();
        let v = AttachVerifier::new(
            sid,
            "client-1".into(),
            key.clone(),
            VER,
            AttachLimits::default(),
        );
        (sid, key, v)
    }

    fn hello(key: &ProofKey, ch: &Challenge, sid: SessionId, client: &str) -> AttachHello {
        make_hello(key, ch.bytes, sid, client, PathKind::Tcp, VER)
    }

    #[test]
    fn hmac_matches_known_vector() {
        // HMAC-SHA256, key = 00 01 .. 1f, message "abc" (computed with Python's hmac module).
        let mut key = [0u8; 32];
        for (i, b) in key.iter_mut().enumerate() {
            *b = i as u8;
        }
        let got = hmac_sha256(&key, &[b"a", b"bc"]);
        let hex: String = got.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            hex,
            "f0133729c4163dede81e21cd47839256da58171238c8a0d874397c73b14e1e47"
        );
    }

    #[test]
    fn debug_never_shows_secret() {
        let s = SessionSecret::random();
        let shown = format!("{s:?} {:?}", s.proof_key());
        assert!(shown.contains("redacted"));
        let hex: String = s.as_bytes().iter().map(|b| format!("{b:02x}")).collect();
        assert!(!shown.contains(&hex));
    }

    #[test]
    fn accepts_valid_proof() {
        let (sid, key, mut v) = setup();
        let t = Instant::now();
        let ch = v.issue_challenge(t).unwrap();
        assert_eq!(v.verify(t, &hello(&key, &ch, sid, "client-1")), Ok(()));
    }

    #[test]
    fn rejects_wrong_secret() {
        let (sid, _, mut v) = setup();
        let other = SessionSecret::random().proof_key();
        let t = Instant::now();
        let ch = v.issue_challenge(t).unwrap();
        assert_eq!(
            v.verify(t, &hello(&other, &ch, sid, "client-1")),
            Err(AttachError::BadProof)
        );
    }

    #[test]
    fn rejects_wrong_session_and_client() {
        let (sid, key, mut v) = setup();
        let t = Instant::now();
        let ch = v.issue_challenge(t).unwrap();
        assert_eq!(
            v.verify(t, &hello(&key, &ch, SessionId::random(), "client-1")),
            Err(AttachError::SessionMismatch)
        );
        assert_eq!(
            v.verify(t, &hello(&key, &ch, sid, "client-2")),
            Err(AttachError::ClientMismatch)
        );
        // Neither rejection spent the challenge.
        assert_eq!(v.verify(t, &hello(&key, &ch, sid, "client-1")), Ok(()));
    }

    #[test]
    fn rejects_cross_session_proof() {
        // A proof made for session A, relabelled as session B, fails on B's verifier.
        let (sid_a, key_a, _) = setup();
        let (sid_b, _, mut vb) = setup();
        let t = Instant::now();
        let ch = vb.issue_challenge(t).unwrap();
        let mut h = hello(&key_a, &ch, sid_a, "client-1");
        h.session_id = sid_b;
        assert_eq!(vb.verify(t, &h), Err(AttachError::BadProof));
    }

    #[test]
    fn rejects_tampered_fields() {
        let (sid, key, mut v) = setup();
        let t = Instant::now();
        let ch = v.issue_challenge(t).unwrap();
        let mut h = hello(&key, &ch, sid, "client-1");
        h.path_kind = PathKind::Relay;
        assert_eq!(v.verify(t, &h), Err(AttachError::BadProof));
        let ch = v.issue_challenge(t).unwrap();
        let mut h = hello(&key, &ch, sid, "client-1");
        h.nonce[0] ^= 1;
        assert_eq!(v.verify(t, &h), Err(AttachError::BadProof));
    }

    #[test]
    fn rejects_expired_challenge() {
        let (sid, key, mut v) = setup();
        let t = Instant::now();
        let ch = v.issue_challenge(t).unwrap();
        let h = hello(&key, &ch, sid, "client-1");
        let late = t + ch.ttl + Duration::from_millis(1);
        assert_eq!(v.verify(late, &h), Err(AttachError::ChallengeExpired));
        // Expiry spent it too.
        assert_eq!(v.verify(t, &h), Err(AttachError::UnknownChallenge));
    }

    #[test]
    fn challenge_is_one_use() {
        let (sid, key, mut v) = setup();
        let t = Instant::now();
        let ch = v.issue_challenge(t).unwrap();
        let h = hello(&key, &ch, sid, "client-1");
        assert_eq!(v.verify(t, &h), Ok(()));
        assert_eq!(v.verify(t, &h), Err(AttachError::UnknownChallenge));
    }

    #[test]
    fn rejects_replayed_nonce() {
        let (sid, key, mut v) = setup();
        let t = Instant::now();
        let ch1 = v.issue_challenge(t).unwrap();
        let h1 = hello(&key, &ch1, sid, "client-1");
        assert_eq!(v.verify(t, &h1), Ok(()));
        // Same nonce, fresh challenge, valid proof: still refused.
        let ch2 = v.issue_challenge(t).unwrap();
        let proof = compute_proof(
            &key,
            &ch2.bytes,
            &sid,
            "client-1",
            PathKind::Tcp,
            &h1.nonce,
            VER,
        );
        let h2 = AttachHello {
            challenge: ch2.bytes,
            proof,
            ..h1.clone()
        };
        assert_eq!(v.verify(t, &h2), Err(AttachError::NonceReplayed));
        // After the replay window the nonce is forgotten.
        let later = t + AttachLimits::default().nonce_ttl + Duration::from_secs(1);
        let ch3 = v.issue_challenge(later).unwrap();
        let proof = compute_proof(
            &key,
            &ch3.bytes,
            &sid,
            "client-1",
            PathKind::Tcp,
            &h1.nonce,
            VER,
        );
        let h3 = AttachHello {
            challenge: ch3.bytes,
            proof,
            ..h1
        };
        assert_eq!(v.verify(later, &h3), Ok(()));
    }

    #[test]
    fn rejects_other_version() {
        let (sid, key, mut v) = setup();
        let t = Instant::now();
        let ch = v.issue_challenge(t).unwrap();
        let h = make_hello(&key, ch.bytes, sid, "client-1", PathKind::Tcp, VER + 1);
        assert_eq!(v.verify(t, &h), Err(AttachError::UnsupportedVersion));
    }

    #[test]
    fn unknown_challenge() {
        let (sid, key, mut v) = setup();
        let t = Instant::now();
        let fake = Challenge {
            bytes: [7; CHALLENGE_LEN],
            ttl: Duration::ZERO,
        };
        assert_eq!(
            v.verify(t, &hello(&key, &fake, sid, "client-1")),
            Err(AttachError::UnknownChallenge)
        );
    }

    #[test]
    fn outstanding_and_issue_rate_limits() {
        let (_, _, mut v) = setup();
        let t = Instant::now();
        let lim = AttachLimits::default();
        for _ in 0..lim.max_outstanding {
            v.issue_challenge(t).unwrap();
        }
        assert_eq!(v.issue_challenge(t), Err(AttachError::TooManyOutstanding));
        // Once the old ones expire, the issue rate cap (per window) applies.
        let mut now = t;
        let mut issued = lim.max_outstanding;
        loop {
            now += lim.challenge_ttl + Duration::from_millis(1);
            if now.duration_since(t) >= lim.issue_window {
                break;
            }
            match v.issue_challenge(now) {
                Ok(_) => issued += 1,
                Err(e) => {
                    assert_eq!(e, AttachError::RateLimited);
                    break;
                }
            }
        }
        assert!(issued <= lim.issue_max);
        // The window slides: asking later works again.
        let later = t + lim.issue_window + Duration::from_secs(1);
        assert!(v.issue_challenge(later).is_ok());
    }

    #[test]
    fn repeated_failures_lock_then_recover() {
        let (sid, key, mut v) = setup();
        let lim = AttachLimits::default();
        let t = Instant::now();
        let wrong = SessionSecret::random().proof_key();
        for _ in 0..lim.fail_max {
            let ch = v.issue_challenge(t).unwrap();
            assert_eq!(
                v.verify(t, &hello(&wrong, &ch, sid, "client-1")),
                Err(AttachError::BadProof)
            );
        }
        assert_eq!(v.issue_challenge(t), Err(AttachError::Locked));
        let later = t + lim.fail_window + Duration::from_secs(1);
        let ch = v.issue_challenge(later).unwrap();
        assert_eq!(v.verify(later, &hello(&key, &ch, sid, "client-1")), Ok(()));
    }
}
