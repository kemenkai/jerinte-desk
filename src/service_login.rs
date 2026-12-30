//! The login a device registers with. Whoever registers is often the service, which cannot read
//! the user's `access_token`: the UI hands it over IPC, and the service keeps an encrypted copy in
//! a file of its own, as `Config` and `Config2` travel between processes as a whole. Nothing reads
//! it back over IPC. A server that asks for a login refuses the registration without one.

use hbb_common::{
    config::{self, Config},
    log, password_security,
    protobuf::{Message as _, UnknownValueRef},
    rendezvous_proto::{register_pk_response, RegisterPk, RegisterPkResponse},
};
use serde_derive::{Deserialize, Serialize};
use std::{
    fmt,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
};

pub const IPC_SET_TOKEN: &str = "service-login-set-token";
pub const IPC_CLEAR_TOKEN: &str = "service-login-clear-token";
pub const REGISTER_PK_LOGIN_TOKEN: u32 = 1007;
pub const REGISTER_PK_RESPONSE_LOGIN_ERROR: u32 = 1008;
pub const MAX_TOKEN_LEN: usize = 2048;
const TOKEN_CRYPT_VERSION: &str = "00";

#[inline]
pub fn has_account() -> bool {
    !config::is_incoming_only() && !config::is_disable_account()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoginRejectReason {
    NotLoggedIn,
    InvalidLogin,
    VerifyUnavailable,
}

impl LoginRejectReason {
    pub fn from_code(code: u64) -> Option<Self> {
        match code {
            1 => Some(Self::NotLoggedIn),
            2 => Some(Self::InvalidLogin),
            3 => Some(Self::VerifyUnavailable),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotLoggedIn => "not_logged_in",
            Self::InvalidLogin => "invalid_token",
            Self::VerifyUnavailable => "verify_unavailable",
        }
    }
}

pub fn parse_reject_reason(rpr: &RegisterPkResponse) -> Option<LoginRejectReason> {
    parse_reject_reason_with(rpr, has_account())
}

fn parse_reject_reason_with(
    rpr: &RegisterPkResponse,
    account_enabled: bool,
) -> Option<LoginRejectReason> {
    if !account_enabled {
        return None;
    }
    if rpr.result.enum_value() != Ok(register_pk_response::Result::NOT_SUPPORT) {
        return None;
    }
    match rpr.unknown_fields().get(REGISTER_PK_RESPONSE_LOGIN_ERROR) {
        Some(UnknownValueRef::Varint(code)) => LoginRejectReason::from_code(code),
        _ => None,
    }
}

#[inline]
pub fn is_valid_token(token: &str) -> bool {
    !token.is_empty()
        && token.len() <= MAX_TOKEN_LEN
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

#[inline]
fn valid_token(token: &str) -> &str {
    if is_valid_token(token) {
        token
    } else {
        ""
    }
}

fn encrypt_token(token: &str) -> Option<String> {
    if !is_valid_token(token) {
        return None;
    }
    let encrypted = password_security::encrypt_str_or_original(
        token,
        TOKEN_CRYPT_VERSION,
        MAX_TOKEN_LEN,
    );
    // Do not persist anything unless encryption demonstrably transformed the token.
    if encrypted.is_empty() || encrypted == token || !encrypted.starts_with(TOKEN_CRYPT_VERSION) {
        return None;
    }
    let (decrypted, ok, _) =
        password_security::decrypt_str_or_original(&encrypted, TOKEN_CRYPT_VERSION);
    if ok && decrypted == token {
        Some(encrypted)
    } else {
        None
    }
}

fn decrypt_valid_token(stored: &str) -> Option<String> {
    if stored.is_empty() {
        return None;
    }
    let (plain, ok, _) = password_security::decrypt_str_or_original(stored, TOKEN_CRYPT_VERSION);
    if ok && is_valid_token(&plain) {
        Some(plain)
    } else {
        None
    }
}

fn token_file_path_for(cfg_file: &Path) -> Option<PathBuf> {
    let parent = cfg_file.parent()?;
    let stem = cfg_file.file_stem()?.to_str()?;
    if stem.is_empty() {
        return None;
    }
    Some(parent.join(format!("{}_login.toml", stem)))
}

#[derive(Default, Deserialize, Serialize)]
struct LoginTokenFile {
    #[serde(default)]
    token: String,
}

impl fmt::Debug for LoginTokenFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LoginTokenFile")
            .field("has_token", &(!self.token.is_empty()))
            .finish()
    }
}

struct TokenStore {
    path_override: Option<PathBuf>,
    loaded: bool,
    token: String,
}

impl fmt::Debug for TokenStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TokenStore")
            .field("loaded", &self.loaded)
            .field("has_token", &(!self.token.is_empty()))
            .finish()
    }
}

impl TokenStore {
    const fn new() -> Self {
        Self {
            path_override: None,
            loaded: false,
            token: String::new(),
        }
    }

    #[cfg(test)]
    fn with_path(path: PathBuf) -> Self {
        Self {
            path_override: Some(path),
            loaded: false,
            token: String::new(),
        }
    }

    fn path(&self) -> Option<PathBuf> {
        self.path_override
            .clone()
            .or_else(|| token_file_path_for(&Config::file()))
    }

    fn ensure_loaded(&mut self) {
        if self.loaded {
            return;
        }
        self.loaded = true;
        let Some(path) = self.path() else {
            return;
        };
        if !path.exists() {
            return;
        }
        let stored: LoginTokenFile = config::load_path(path);
        self.token = decrypt_valid_token(&stored.token).unwrap_or_default();
    }

    fn get_token(&mut self) -> &str {
        self.ensure_loaded();
        valid_token(&self.token)
    }

    fn set_token(&mut self, raw: &str) -> bool {
        self.ensure_loaded();
        let next = valid_token(raw);
        if next.is_empty() || self.token == next {
            return false;
        }
        self.token = next.to_owned();
        self.persist();
        true
    }

    fn clear_token(&mut self, expected: &str) -> bool {
        self.ensure_loaded();
        let expected = valid_token(expected);
        if expected.is_empty() || self.token != expected {
            return false;
        }
        self.token.clear();
        self.persist();
        true
    }

    fn persist(&self) {
        let Some(path) = self.path() else {
            return;
        };
        if self.token.is_empty() {
            if path.exists() {
                if let Err(err) = config::store_path(path, LoginTokenFile::default()) {
                    log::warn!("Failed to clear login token file: {err}");
                }
            }
            return;
        }
        if let Some(encrypted) = encrypt_token(&self.token) {
            if let Err(err) = config::store_path(path, LoginTokenFile { token: encrypted }) {
                log::warn!("Failed to persist login token: {err}");
            }
        } else {
            // Keep token in memory only and clear any stale disk entry without writing plaintext.
            if path.exists() {
                if let Err(err) = config::store_path(path, LoginTokenFile::default()) {
                    log::warn!("Failed to clear stale login token file: {err}");
                }
            }
        }
    }
}

static STORE: OnceLock<Mutex<TokenStore>> = OnceLock::new();

fn store() -> &'static Mutex<TokenStore> {
    STORE.get_or_init(|| Mutex::new(TokenStore::new()))
}

pub fn set_token(raw: &str) -> bool {
    store().lock().unwrap().set_token(raw)
}

pub fn clear_token(expected: &str) -> bool {
    store().lock().unwrap().clear_token(expected)
}

fn current_token() -> String {
    store().lock().unwrap().get_token().to_owned()
}

pub fn mark_register_pk(rk: &mut RegisterPk, encrypted_stream: bool) {
    let enabled = has_account();
    let token = if enabled && encrypted_stream {
        current_token()
    } else {
        String::new()
    };
    mark_register_pk_with(rk, enabled, encrypted_stream, &token);
}

fn mark_register_pk_with(
    rk: &mut RegisterPk,
    account_enabled: bool,
    encrypted_stream: bool,
    token: &str,
) {
    if !account_enabled {
        return;
    }
    let payload = if encrypted_stream {
        valid_token(token).as_bytes().to_vec()
    } else {
        Vec::new()
    };
    rk.mut_unknown_fields()
        .add_length_delimited(REGISTER_PK_LOGIN_TOKEN, payload);
}

/// Registers again at once, also through an entry that refused the login before.
pub fn login_changed() {
    #[cfg(not(target_os = "ios"))]
    crate::server_entries::repick();
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn ipc_sender() -> &'static std::sync::mpsc::Sender<(&'static str, String)> {
    static SENDER: OnceLock<std::sync::mpsc::Sender<(&'static str, String)>> = OnceLock::new();
    SENDER.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<(&'static str, String)>();
        std::thread::spawn(move || {
            for (key, value) in rx {
                hbb_common::allow_err!(crate::ipc::set_config(key, value));
            }
        });
        tx
    })
}

fn apply_in_process(prev_valid: &str, next_valid: &str) {
    if !next_valid.is_empty() {
        if set_token(next_valid) {
            login_changed();
        }
    } else if !prev_valid.is_empty() && clear_token(prev_valid) {
        login_changed();
    }
}

pub fn on_local_token_updated(prev: &str, next: &str) {
    if !has_account() {
        return;
    }
    let prev_valid = valid_token(prev);
    let next_valid = valid_token(next);
    if prev_valid == next_valid {
        return;
    }
    #[cfg(any(target_os = "android", target_os = "ios"))]
    apply_in_process(prev_valid, next_valid);
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    if crate::common::is_server_running() {
        apply_in_process(prev_valid, next_valid);
    } else if !next_valid.is_empty() {
        hbb_common::allow_err!(ipc_sender().send((IPC_SET_TOKEN, next_valid.to_owned())));
    } else if !prev_valid.is_empty() {
        hbb_common::allow_err!(ipc_sender().send((IPC_CLEAR_TOKEN, prev_valid.to_owned())));
    }
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn initial_ipc_message() -> Option<crate::ipc::Data> {
    if !has_account() {
        return None;
    }
    let token = config::LocalConfig::get_option("access_token");
    let valid = valid_token(&token);
    if valid.is_empty() {
        return None;
    }
    Some(crate::ipc::Data::Config((
        IPC_SET_TOKEN.to_owned(),
        Some(valid.to_owned()),
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new() -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(1);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "rustdesk_service_login_test_{}_{}",
                std::process::id(),
                n
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self { path }
        }

        fn login_file(&self) -> PathBuf {
            self.path.join("RustDesk_login.toml")
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn token_validation_and_redacted_debug() {
        assert!(is_valid_token("abcXYZ019-_."));
        assert!(is_valid_token(&"a".repeat(MAX_TOKEN_LEN)));
        assert!(!is_valid_token(""));
        assert!(!is_valid_token(&"a".repeat(MAX_TOKEN_LEN + 1)));
        assert!(!is_valid_token("bad token"));
        assert!(!is_valid_token("bad\ntoken"));
        assert!(!is_valid_token("bad$token"));
        assert!(!is_valid_token("中文token"));

        let dir = TempDir::new();
        let mut store = TokenStore::with_path(dir.login_file());
        assert!(store.set_token("secret_tok.123"));
        let dbg_store = format!("{store:?}");
        assert!(!dbg_store.contains("secret_tok.123"));

        let file = LoginTokenFile {
            token: "secret_tok.123".to_owned(),
        };
        let dbg_file = format!("{file:?}");
        assert!(!dbg_file.contains("secret_tok.123"));
    }

    #[test]
    fn store_persists_encrypted_and_clears_only_matching() {
        let dir = TempDir::new();
        let path = dir.login_file();

        let mut store = TokenStore::with_path(path.clone());
        assert_eq!(store.get_token(), "");
        // Invalid values are ignored / treated as no token.
        assert!(!store.set_token("invalid token!"));
        assert_eq!(store.get_token(), "");

        assert!(store.set_token("user_token_1.abc"));
        assert!(!store.set_token("user_token_1.abc"));

        let raw_on_disk = std::fs::read_to_string(&path).unwrap();
        assert!(!raw_on_disk.contains("user_token_1.abc"));
        assert!(raw_on_disk.contains(TOKEN_CRYPT_VERSION));

        #[cfg(not(windows))]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        // Reloading from disk recovers the original token.
        let mut reloaded = TokenStore::with_path(path.clone());
        assert_eq!(reloaded.get_token(), "user_token_1.abc");

        // Logout from another token must not clear the current token.
        assert!(!reloaded.clear_token("other_user_token"));
        assert!(!reloaded.clear_token("bad token!"));
        assert_eq!(reloaded.get_token(), "user_token_1.abc");

        // Logout with the matching token clears memory and disk.
        assert!(reloaded.clear_token("user_token_1.abc"));
        assert_eq!(reloaded.get_token(), "");
        let mut after_clear = TokenStore::with_path(path);
        assert_eq!(after_clear.get_token(), "");
    }

    #[test]
    fn unencrypted_token_stays_in_memory_without_plaintext_on_disk() {
        let dir = TempDir::new();
        let path = dir.login_file();
        let mut store = TokenStore::with_path(path.clone());
        // Seed a valid encrypted token first.
        assert!(store.set_token("prior_token"));
        assert!(path.exists());

        // A valid token matching password_security::is_encrypted makes encrypt_str_or_original
        // return the original string without encrypting.
        let unencryptable = "00AAAAAAAAAAAAAAAAAAAAAAAA";
        assert!(is_valid_token(unencryptable));
        assert_eq!(encrypt_token(unencryptable), None);

        assert!(store.set_token(unencryptable));
        assert_eq!(store.get_token(), unencryptable);
        let raw_on_disk = std::fs::read_to_string(&path).unwrap();
        assert!(!raw_on_disk.contains(unencryptable));

        // On reload, nothing was left behind on disk for that token.
        let mut reloaded = TokenStore::with_path(path.clone());
        assert_eq!(reloaded.get_token(), "");

        // Manually injected plaintext on disk must also be rejected as absent.
        config::store_path(
            path.clone(),
            LoginTokenFile {
                token: "plaintext_token".to_owned(),
            },
        )
        .unwrap();
        let mut tampered = TokenStore::with_path(path);
        assert_eq!(tampered.get_token(), "");
    }

    #[test]
    fn wire_register_pk_encodes_field_1007_by_account_and_transport() {
        fn roundtrip(rk: &RegisterPk) -> RegisterPk {
            let mut msg = hbb_common::rendezvous_proto::RendezvousMessage::new();
            msg.set_register_pk(rk.clone());
            let bytes = msg.write_to_bytes().unwrap();
            let decoded =
                hbb_common::rendezvous_proto::RendezvousMessage::parse_from_bytes(&bytes).unwrap();
            match decoded.union {
                Some(hbb_common::rendezvous_proto::rendezvous_message::Union::RegisterPk(r)) => r,
                other => panic!("unexpected union: {other:?}"),
            }
        }

        let mut no_account = RegisterPk::new();
        mark_register_pk_with(&mut no_account, false, true, "tok_123");
        let no_account = roundtrip(&no_account);
        assert!(no_account.unknown_fields().get(REGISTER_PK_LOGIN_TOKEN).is_none());

        let mut unencrypted = RegisterPk::new();
        mark_register_pk_with(&mut unencrypted, true, false, "tok_123");
        let unencrypted = roundtrip(&unencrypted);
        assert!(matches!(
            unencrypted.unknown_fields().get(REGISTER_PK_LOGIN_TOKEN),
            Some(UnknownValueRef::LengthDelimited(b""))
        ));

        let mut invalid_tok = RegisterPk::new();
        mark_register_pk_with(&mut invalid_tok, true, true, "bad tok!");
        let invalid_tok = roundtrip(&invalid_tok);
        assert!(matches!(
            invalid_tok.unknown_fields().get(REGISTER_PK_LOGIN_TOKEN),
            Some(UnknownValueRef::LengthDelimited(b""))
        ));

        let mut encrypted = RegisterPk::new();
        mark_register_pk_with(&mut encrypted, true, true, "tok_123.XYZ");
        let encrypted = roundtrip(&encrypted);
        assert!(matches!(
            encrypted.unknown_fields().get(REGISTER_PK_LOGIN_TOKEN),
            Some(UnknownValueRef::LengthDelimited(b"tok_123.XYZ"))
        ));
    }

    #[test]
    fn wire_register_pk_response_parses_field_1008() {
        fn roundtrip(rpr: &RegisterPkResponse) -> RegisterPkResponse {
            let mut msg = hbb_common::rendezvous_proto::RendezvousMessage::new();
            msg.set_register_pk_response(rpr.clone());
            let bytes = msg.write_to_bytes().unwrap();
            let decoded =
                hbb_common::rendezvous_proto::RendezvousMessage::parse_from_bytes(&bytes).unwrap();
            match decoded.union {
                Some(
                    hbb_common::rendezvous_proto::rendezvous_message::Union::RegisterPkResponse(r),
                ) => r,
                other => panic!("unexpected union: {other:?}"),
            }
        }

        let mut missing_1008 = RegisterPkResponse::new();
        missing_1008.result = register_pk_response::Result::NOT_SUPPORT.into();
        let missing_1008 = roundtrip(&missing_1008);
        assert_eq!(parse_reject_reason_with(&missing_1008, true), None);

        for (code, expected) in [
            (1, Some(LoginRejectReason::NotLoggedIn)),
            (2, Some(LoginRejectReason::InvalidLogin)),
            (3, Some(LoginRejectReason::VerifyUnavailable)),
            (99, None),
        ] {
            let mut rpr = RegisterPkResponse::new();
            rpr.result = register_pk_response::Result::NOT_SUPPORT.into();
            rpr.mut_unknown_fields()
                .add_varint(REGISTER_PK_RESPONSE_LOGIN_ERROR, code);
            let rpr = roundtrip(&rpr);
            assert_eq!(parse_reject_reason_with(&rpr, true), expected);
            assert_eq!(parse_reject_reason_with(&rpr, false), None);

            let mut wrong_result = RegisterPkResponse::new();
            wrong_result.result = register_pk_response::Result::NOT_DEPLOYED.into();
            wrong_result
                .mut_unknown_fields()
                .add_varint(REGISTER_PK_RESPONSE_LOGIN_ERROR, code);
            let wrong_result = roundtrip(&wrong_result);
            assert_eq!(parse_reject_reason_with(&wrong_result, true), None);
        }
    }

    #[test]
    fn token_file_path_uses_config_directory() {
        let p = token_file_path_for(Path::new("/var/lib/rustdesk/RustDesk.toml")).unwrap();
        assert_eq!(p, PathBuf::from("/var/lib/rustdesk/RustDesk_login.toml"));
    }
}
