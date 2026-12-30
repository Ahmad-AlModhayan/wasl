//! Access tokens for the Drive client. Refresh tokens live in the OS keychain (Windows Credential
//! Manager, macOS Keychain, Secret Service); access tokens only in memory, refreshed shortly
//! before they expire.

use crate::oauth::{self, OAuthConfig, OAuthError};
use async_trait::async_trait;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use wasl_drive::{DriveError, TokenProvider};
use wasl_proto::SignInCause;
use wasl_store::SharedStore;

/// Where refresh tokens are kept. The keychain in the app, a map in tests.
pub trait Secrets: Send + Sync {
    /// The secret; `None` also when the store can't be read this time.
    fn get(&self, account: &str) -> Option<String>;
    /// [`Secrets::get`] that tells the two apart: `Ok(None)` when there is no usable entry, an
    /// error when the store failed and a later read may work.
    fn read(&self, account: &str) -> Result<Option<String>, String> {
        Ok(self.get(account))
    }
    fn set(&self, account: &str, secret: &str) -> Result<(), String>;
    fn remove(&self, account: &str);
}

/// The OS keychain, one entry per account under the service "Wasl".
pub struct Keychain {
    service: String,
}

impl Keychain {
    pub fn new(service: impl Into<String>) -> Keychain {
        Keychain {
            service: service.into(),
        }
    }
}

/// What a read of the keychain came to. The service failing or being locked passes; an entry that
/// is missing or damaged doesn't.
fn told_apart(read: keyring::Result<String>) -> Result<Option<String>, String> {
    match read {
        Ok(secret) => Ok(Some(secret)),
        Err(e @ (keyring::Error::PlatformFailure(_) | keyring::Error::NoStorageAccess(_))) => {
            Err(e.to_string())
        }
        Err(_) => Ok(None),
    }
}

impl Secrets for Keychain {
    fn get(&self, account: &str) -> Option<String> {
        self.read(account).ok().flatten()
    }
    fn read(&self, account: &str) -> Result<Option<String>, String> {
        told_apart(keyring::Entry::new(&self.service, account).and_then(|e| e.get_password()))
    }
    fn set(&self, account: &str, secret: &str) -> Result<(), String> {
        keyring::Entry::new(&self.service, account)
            .and_then(|e| e.set_password(secret))
            .map_err(|e| format!("The system keychain refused the sign-in: {e}"))
    }
    fn remove(&self, account: &str) {
        if let Ok(e) = keyring::Entry::new(&self.service, account) {
            let _ = e.delete_credential();
        }
    }
}

/// One data folder's share of a secret store (#111). The OS keychain is one per user, shared by
/// every daemon: the default data folder keeps the bare entry names the installed app has always
/// used, and any other folder (`WASL_HOME`, `--home`) files each entry under its folder's id, so a
/// test or portable daemon neither reads nor overwrites the real install's tokens and device key.
pub struct HomeSecrets {
    inner: Arc<dyn Secrets>,
    scope: Option<String>,
}

impl HomeSecrets {
    /// `scope` from [`home_scope`]: `None` for the default data folder.
    pub fn new(inner: Arc<dyn Secrets>, scope: Option<String>) -> HomeSecrets {
        HomeSecrets { inner, scope }
    }

    fn key(&self, account: &str) -> String {
        match &self.scope {
            Some(scope) => format!("{scope}/{account}"),
            None => account.to_string(),
        }
    }
}

impl Secrets for HomeSecrets {
    fn get(&self, account: &str) -> Option<String> {
        self.inner.get(&self.key(account))
    }
    fn read(&self, account: &str) -> Result<Option<String>, String> {
        self.inner.read(&self.key(account))
    }
    fn set(&self, account: &str, secret: &str) -> Result<(), String> {
        self.inner.set(&self.key(account), secret)
    }
    fn remove(&self, account: &str) {
        self.inner.remove(&self.key(account))
    }
}

/// The id a data folder's secrets are filed under: `None` for this user's default folder
/// (`default`), else `home-` and 16 hex digits of the folder's resolved path. With no default
/// folder known, every folder is scoped.
///
/// On Unix the default folder is recognised by file identity (device and inode), so another
/// spelling of it still counts: a symlink, `..`, or a different case on macOS's case-insensitive
/// volumes, where `canonicalize` keeps the case it was given. On Windows `canonicalize` returns
/// the case on disk. When either folder can't be read, the paths are compared as resolved; a
/// mismatch only ever scopes the folder, never shares the installed app's entries.
pub fn home_scope(data: &std::path::Path, default: Option<&std::path::Path>) -> Option<String> {
    use sha2::{Digest, Sha256};
    let resolve = |p: &std::path::Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let same_folder = |a: &std::path::Path, b: &std::path::Path| {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if let (Ok(x), Ok(y)) = (std::fs::metadata(a), std::fs::metadata(b)) {
                return x.dev() == y.dev() && x.ino() == y.ino();
            }
        }
        resolve(a) == resolve(b)
    };
    if default.is_some_and(|d| same_folder(d, data)) {
        return None;
    }
    let data = resolve(data);
    let h = Sha256::digest(data.to_string_lossy().as_bytes());
    let hex: String = h[..8].iter().map(|b| format!("{b:02x}")).collect();
    Some(format!("home-{hex}"))
}

/// The keychain service a daemon's tokens and device key live under.
pub const KEYCHAIN_SERVICE: &str = "Wasl";

/// A daemon's two secret stores: tokens and the device key, and vault keys.
pub struct HomeStores {
    pub secrets: Arc<dyn Secrets>,
    pub vault_keys: Arc<dyn Secrets>,
}

/// The secret stores for the data folder `data` (#111): `open` gives the shared store of a
/// keychain service, and both are scoped to the folder unless it is the default one.
pub fn secrets_for(
    data: &std::path::Path,
    default: Option<&std::path::Path>,
    open: impl Fn(&str) -> Arc<dyn Secrets>,
) -> HomeStores {
    let scope = home_scope(data, default);
    HomeStores {
        secrets: Arc::new(HomeSecrets::new(open(KEYCHAIN_SERVICE), scope.clone())),
        vault_keys: Arc::new(HomeSecrets::new(open(crate::vaults::KEYCHAIN_SERVICE), scope)),
    }
}

/// In memory, for tests.
#[derive(Default)]
pub struct MemorySecrets(Mutex<HashMap<String, String>>);

impl Secrets for MemorySecrets {
    fn get(&self, account: &str) -> Option<String> {
        self.0.lock().ok()?.get(account).cloned()
    }
    fn set(&self, account: &str, secret: &str) -> Result<(), String> {
        self.0
            .lock()
            .map_err(|e| e.to_string())?
            .insert(account.into(), secret.into());
        Ok(())
    }
    fn remove(&self, account: &str) {
        if let Ok(mut m) = self.0.lock() {
            m.remove(account);
        }
    }
}

struct Cached {
    token: String,
    until: Instant,
}

/// The Drive client's token source for every account of this user.
pub struct DesktopTokens {
    pub config: OAuthConfig,
    pub secrets: Arc<dyn Secrets>,
    pub store: SharedStore,
    http: reqwest::Client,
    cache: tokio::sync::Mutex<HashMap<String, Cached>>,
    /// Per account: refreshes Google failed on its side in a row, and when the first of them was.
    unavailable: Mutex<HashMap<String, (u32, Instant)>>,
    /// The same for reads of the keychain that failed.
    keychain_failed: Mutex<HashMap<String, (u32, Instant)>>,
}

/// Google-side refresh failures in a row before the account asks to be signed in again: about
/// three syncs, as each tries six times. Signing in again is what cleared #52.
const UNAVAILABLE_TRIES: u32 = 18;
/// How long Google-side refresh failures may last before the account asks to be signed in again.
const UNAVAILABLE_FOR: Duration = Duration::from_secs(3600);
/// How long the keychain fails at least, in as many tries as [`UNAVAILABLE_TRIES`], before the account
/// asks to be signed in again: many transfers that try at the same moment are one failure (#68).
const KEYCHAIN_FAILS_FOR: Duration = Duration::from_secs(120);
/// The account's problem once Google's failures last (#52).
const KEEPS_FAILING: &str =
    "Google's sign-in service keeps failing for this account. Sign in to this Google account again.";

/// How long account removal waits for Google to revoke the refresh token.
const REVOKE_TIMEOUT: Duration = Duration::from_secs(10);

impl DesktopTokens {
    pub fn new(config: OAuthConfig, secrets: Arc<dyn Secrets>, store: SharedStore) -> DesktopTokens {
        DesktopTokens {
            config,
            secrets,
            store,
            http: token_client(),
            cache: tokio::sync::Mutex::new(HashMap::new()),
            unavailable: Mutex::new(HashMap::new()),
            keychain_failed: Mutex::new(HashMap::new()),
        }
    }

    /// Keeps a finished sign-in: refresh token to the keychain, access token in memory.
    pub async fn remember(&self, signed: &oauth::SignedIn) -> Result<(), String> {
        self.secrets.set(&signed.email, &signed.refresh_token)?;
        self.cache.lock().await.insert(
            signed.email.clone(),
            Cached {
                token: signed.access_token.clone(),
                until: Instant::now() + Duration::from_secs(signed.expires_in.saturating_sub(120)),
            },
        );
        let s = self.store.lock();
        let _ = s.set_account_email(&signed.email, &signed.email);
        let _ = s.set_account_auth_error(&signed.email, None);
        Ok(())
    }

    /// Signs `account` out of this computer: Google revokes its refresh token, then the keychain
    /// entry goes. Revocation is best effort (security review 2026-10): without a network the
    /// account is still removed here, and the grant stays in the Google account's third-party
    /// access until the person removes it there.
    pub async fn forget(&self, account: &str) {
        self.cache.lock().await.remove(account);
        if let Some(refresh) = self.secrets.get(account) {
            let revoke = oauth::revoke(&self.http, &self.config, &refresh);
            let _ = tokio::time::timeout(REVOKE_TIMEOUT, revoke).await;
        }
        self.secrets.remove(account);
    }

    pub fn http(&self) -> &reqwest::Client {
        &self.http
    }
}

impl DesktopTokens {
    fn unavailable_lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, (u32, Instant)>> {
        self.unavailable.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn keychain_failed_lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, (u32, Instant)>> {
        self.keychain_failed.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The saved sign-in. `None`: there is none to use, or the keychain has kept failing for so long
    /// that signing in again is worth asking for. A failure before that is a passing error.
    fn saved_sign_in(&self, account: &str) -> Result<Option<String>, DriveError> {
        match self.secrets.read(account) {
            Ok(saved) => {
                self.keychain_failed_lock().remove(account);
                Ok(saved)
            }
            Err(why) => {
                let mut seen = self.keychain_failed_lock();
                let (tries, since) = seen.entry(account.into()).or_insert((0, Instant::now()));
                *tries += 1;
                if *tries >= UNAVAILABLE_TRIES && since.elapsed() >= KEYCHAIN_FAILS_FOR {
                    return Ok(None);
                }
                Err(DriveError::KeychainUnavailable(why))
            }
        }
    }
}

#[async_trait]
impl TokenProvider for DesktopTokens {
    async fn access_token(&self, account: &str) -> Result<String, DriveError> {
        if let Some(c) = self.cache.lock().await.get(account)
            && c.until > Instant::now()
        {
            return Ok(c.token.clone());
        }
        let Some(refresh) = self.saved_sign_in(account)? else {
            // Nothing saved on this device to refresh from (the keychain entry is gone, or the
            // keychain keeps failing): typed, so the words say so and not "Google refused".
            let msg = "Sign in to this Google account again.".to_owned();
            let _ = self
                .store
                .lock()
                .set_account_sign_in_problem(account, SignInCause::Unreadable, &msg);
            return Err(DriveError::Auth {
                message: msg,
                user_action_required: true,
            });
        };
        match oauth::refresh(&self.http, &self.config, &refresh).await {
            Ok((token, expires_in)) => {
                self.cache.lock().await.insert(
                    account.into(),
                    Cached {
                        token: token.clone(),
                        until: Instant::now() + Duration::from_secs(expires_in.saturating_sub(120)),
                    },
                );
                let _ = self.store.lock().set_account_auth_error(account, None);
                self.unavailable_lock().remove(account);
                Ok(token)
            }
            Err(OAuthError::Network(e)) => Err(DriveError::Network(e)),
            // Retried with backoff like any server error; the account stays signed in until the
            // failures last too long.
            Err(OAuthError::Unavailable) => {
                let lasting = {
                    let mut seen = self.unavailable_lock();
                    let (tries, since) = seen.entry(account.into()).or_insert((0, Instant::now()));
                    *tries += 1;
                    *tries >= UNAVAILABLE_TRIES || since.elapsed() >= UNAVAILABLE_FOR
                };
                if !lasting {
                    return Err(DriveError::SignInUnavailable);
                }
                let _ =
                    self.store
                        .lock()
                        .set_account_sign_in_problem(account, SignInCause::Ended, KEEPS_FAILING);
                Err(DriveError::Auth {
                    message: KEEPS_FAILING.into(),
                    user_action_required: true,
                })
            }
            Err(e) => {
                let msg = e.to_string();
                let _ = self
                    .store
                    .lock()
                    .set_account_sign_in_problem(account, SignInCause::Ended, &msg);
                Err(DriveError::Auth {
                    message: msg,
                    user_action_required: true,
                })
            }
        }
    }

    async fn invalidate(&self, account: &str) {
        self.cache.lock().await.remove(account);
    }
}

/// The client for Google's OAuth endpoints. It carries authorization codes and refresh tokens, so
/// it follows no redirect, and it never waits forever: the Drive client's retries wait on it
/// (security review 2026-10).
fn token_client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(30))
        .timeout(Duration::from_secs(60))
        .build()
        // Building fails only when the TLS backend cannot start, and then `Client::new` panics
        // the same way; there is nothing better to fall back to.
        .unwrap_or_else(|_| reqwest::Client::new())
}

/// Keychain entry holding the device key's seed (hex).
const KEY_ACCOUNT: &str = "device-key";
/// How often a failing keychain is asked for the device key, and the pause in between: about a second.
const KEY_READS: u32 = 5;
const KEY_READ_PAUSE: Duration = Duration::from_millis(250);

/// The device key's seed in the OS keychain.
pub struct KeychainKeyStore(pub Arc<dyn Secrets>);

impl wasl_net::KeyStore for KeychainKeyStore {
    fn load(&self) -> Result<Option<zeroize::Zeroizing<[u8; 32]>>, wasl_net::IdentityError> {
        // "No key" makes a new one, and the other devices know this one by the old: a keychain that
        // fails is asked again for a moment, and then it is an error.
        let mut tries = 0;
        let stored = loop {
            tries += 1;
            match self.0.read(KEY_ACCOUNT) {
                Ok(stored) => break stored,
                Err(_) if tries < KEY_READS => std::thread::sleep(KEY_READ_PAUSE),
                Err(why) => {
                    return Err(wasl_net::IdentityError::KeyStore(format!(
                        "The system keychain couldn't be read: {why}"
                    )));
                }
            }
        };
        let Some(hex) = stored.map(zeroize::Zeroizing::new) else {
            return Ok(None);
        };
        let mut seed = zeroize::Zeroizing::new([0u8; 32]);
        if hex.len() != 64 {
            return Err(wasl_net::IdentityError::KeyStore(
                "the stored device key is damaged".into(),
            ));
        }
        for (i, b) in seed.iter_mut().enumerate() {
            *b = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16)
                .map_err(|_| wasl_net::IdentityError::KeyStore("the stored device key is damaged".into()))?;
        }
        Ok(Some(seed))
    }

    fn save(&self, seed: &[u8; 32]) -> Result<(), wasl_net::IdentityError> {
        let hex = zeroize::Zeroizing::new(seed.iter().map(|b| format!("{b:02x}")).collect::<String>());
        self.0
            .set(KEY_ACCOUNT, &hex)
            .map_err(wasl_net::IdentityError::KeyStore)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{body_string, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const ME: &str = "me@example.com";

    fn tokens(token_url: String) -> (DesktopTokens, Arc<MemorySecrets>) {
        let secrets = Arc::new(MemorySecrets::default());
        let config = OAuthConfig {
            client_id: "test-client".into(),
            client_secret: "test-secret".into(),
            auth_url: "http://127.0.0.1:9/auth".into(),
            token_url,
            userinfo_url: "http://127.0.0.1:9/userinfo".into(),
            scopes: vec![],
        };
        let store = SharedStore::new(wasl_store::Store::open_in_memory().unwrap());
        (DesktopTokens::new(config, secrets.clone(), store), secrets)
    }

    /// #52: Google's token endpoint answering `internal_failure` (its own failure) is a passing
    /// problem Wasl retries, not a sign-in the user must redo; `invalid_grant` still is one.
    #[tokio::test]
    async fn a_failure_on_google_s_side_is_retried_not_a_sign_in_to_redo() {
        for (status, body) in [
            (400, r#"{"error":"internal_failure"}"#),
            (
                500,
                r#"{"error":"server_error","error_description":"Backend Error"}"#,
            ),
            (503, "Service Unavailable"),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/token"))
                .respond_with(ResponseTemplate::new(status).set_body_raw(body, "application/json"))
                .mount(&server)
                .await;
            let (t, secrets) = tokens(format!("{}/token", server.uri()));
            t.store
                .lock()
                .upsert_drive_account(&wasl_drive::AccountState::new(ME))
                .unwrap();
            secrets.set(ME, "refresh-1").unwrap();
            let e = t.access_token(ME).await.unwrap_err();
            assert!(e.is_transient(), "{status} {body}: {e:?}");
            assert_eq!(
                None,
                t.store.lock().account_auth_error(ME).unwrap(),
                "{status} {body}"
            );
            assert_eq!(Some("refresh-1".to_owned()), secrets.get(ME));
        }

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(
                ResponseTemplate::new(400).set_body_raw(r#"{"error":"invalid_grant"}"#, "application/json"),
            )
            .mount(&server)
            .await;
        let (t, secrets) = tokens(format!("{}/token", server.uri()));
        t.store
            .lock()
            .upsert_drive_account(&wasl_drive::AccountState::new(ME))
            .unwrap();
        secrets.set(ME, "refresh-1").unwrap();
        let e = t.access_token(ME).await.unwrap_err();
        assert!(!e.is_transient(), "{e:?}");
        assert!(t.store.lock().account_auth_error(ME).unwrap().is_some());
        // Google refusing the sign-in is typed as that (issue #33).
        assert_eq!(
            Some(SignInCause::Ended),
            t.store.lock().account_sign_in_cause(ME).unwrap()
        );
    }

    /// Issue #33: a refresh token the keychain no longer gives up is not "Google refused": the words
    /// say the saved sign-in can't be read on this device, from a typed cause.
    #[tokio::test]
    async fn a_sign_in_the_keychain_no_longer_holds_is_typed_unreadable() {
        let (t, _secrets) = tokens("http://127.0.0.1:9/token".into());
        t.store
            .lock()
            .upsert_drive_account(&wasl_drive::AccountState::new(ME))
            .unwrap();
        let e = t.access_token(ME).await.unwrap_err();
        assert!(!e.is_transient(), "{e:?}");
        assert_eq!(
            Some(SignInCause::Unreadable),
            t.store.lock().account_sign_in_cause(ME).unwrap()
        );
    }

    /// A keychain that is only slow (a busy machine) still gives the token up, and the account is
    /// not marked as needing a sign-in: "unreadable" is for a read that returns nothing, never for
    /// one that takes long (#65).
    #[tokio::test]
    async fn a_slow_keychain_read_is_not_an_unreadable_sign_in() {
        struct Slow(MemorySecrets);
        impl Secrets for Slow {
            fn get(&self, account: &str) -> Option<String> {
                std::thread::sleep(Duration::from_millis(400));
                self.0.get(account)
            }
            fn set(&self, account: &str, secret: &str) -> Result<(), String> {
                self.0.set(account, secret)
            }
            fn remove(&self, account: &str) {
                self.0.remove(account)
            }
        }
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                r#"{"access_token":"fresh","expires_in":3600}"#,
                "application/json",
            ))
            .mount(&server)
            .await;
        let (mut t, _) = tokens(format!("{}/token", server.uri()));
        let slow = Slow(MemorySecrets::default());
        slow.set(ME, "refresh-1").unwrap();
        t.secrets = Arc::new(slow);
        t.store
            .lock()
            .upsert_drive_account(&wasl_drive::AccountState::new(ME))
            .unwrap();
        assert_eq!("fresh", t.access_token(ME).await.unwrap());
        assert_eq!(None, t.store.lock().account_sign_in_cause(ME).unwrap());
        assert_eq!(None, t.store.lock().account_auth_error(ME).unwrap());
    }

    /// A keychain whose reads fail `failing` times before they work again.
    #[derive(Default)]
    struct Failing {
        inner: MemorySecrets,
        failing: std::sync::atomic::AtomicU32,
        saved: std::sync::atomic::AtomicU32,
    }

    impl Secrets for Failing {
        fn get(&self, account: &str) -> Option<String> {
            self.read(account).ok().flatten()
        }
        fn read(&self, account: &str) -> Result<Option<String>, String> {
            use std::sync::atomic::Ordering::SeqCst;
            let left = self.failing.load(SeqCst);
            if left > 0 {
                self.failing.store(left - 1, SeqCst);
                return Err("the keychain service is restarting".into());
            }
            Ok(self.inner.get(account))
        }
        fn set(&self, account: &str, secret: &str) -> Result<(), String> {
            self.saved.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.set(account, secret)
        }
        fn remove(&self, account: &str) {
            self.inner.remove(account)
        }
    }

    /// #68: a keychain that fails this time is not one without the sign-in. It is tried again like
    /// any passing cause, and only asks for a sign-in when it keeps failing.
    #[tokio::test]
    async fn a_failing_keychain_is_tried_again_and_asks_for_a_sign_in_only_when_it_keeps_failing() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                r#"{"access_token":"fresh","expires_in":3600}"#,
                "application/json",
            ))
            .mount(&server)
            .await;
        let (mut t, _) = tokens(format!("{}/token", server.uri()));
        let keychain = Arc::new(Failing::default());
        // Through the data folder's own share of the keychain, as the service reads it.
        t.secrets = Arc::new(HomeSecrets::new(keychain.clone(), Some("home-1".into())));
        t.secrets.set(ME, "refresh-1").unwrap();
        t.store
            .lock()
            .upsert_drive_account(&wasl_drive::AccountState::new(ME))
            .unwrap();
        let fail = |n| keychain.failing.store(n, std::sync::atomic::Ordering::SeqCst);

        // One short of too many, twice: a read that works in between starts the count over.
        for _ in 0..2 {
            fail(UNAVAILABLE_TRIES - 1);
            for _ in 1..UNAVAILABLE_TRIES {
                let e = t.access_token(ME).await.unwrap_err();
                assert!(e.is_transient(), "{e:?}");
                assert_eq!(None, t.store.lock().account_sign_in_cause(ME).unwrap());
                assert_eq!(None, t.store.lock().account_auth_error(ME).unwrap());
            }
            assert_eq!("fresh", t.access_token(ME).await.unwrap());
            t.invalidate(ME).await;
        }

        // Many transfers that try at the same moment are not a keychain that keeps failing.
        fail(3 * UNAVAILABLE_TRIES + 1);
        for _ in 0..3 * UNAVAILABLE_TRIES {
            let e = t.access_token(ME).await.unwrap_err();
            assert!(e.is_transient(), "{e:?}");
        }
        assert_eq!(None, t.store.lock().account_sign_in_cause(ME).unwrap());
        t.keychain_failed_lock().get_mut(ME).unwrap().1 = Instant::now()
            .checked_sub(KEYCHAIN_FAILS_FOR)
            .expect("the machine has been on for two minutes");
        let last = t.access_token(ME).await.unwrap_err();
        assert!(!last.is_transient(), "{last:?}");
        assert_eq!(
            Some(SignInCause::Unreadable),
            t.store.lock().account_sign_in_cause(ME).unwrap()
        );
        // The saved sign-in is still there: once it can be read, nothing is asked any more.
        assert_eq!("fresh", t.access_token(ME).await.unwrap());
        assert_eq!(None, t.store.lock().account_sign_in_cause(ME).unwrap());
    }

    /// The device key is made anew only where there is none: a keychain that fails this time must
    /// not cost the device the key its other devices know it by.
    #[test]
    fn a_failing_keychain_does_not_replace_the_device_key() {
        let keychain = Arc::new(Failing::default());
        let store = KeychainKeyStore(keychain.clone());
        let id = wasl_net::DeviceKey::load_or_create(&store).unwrap().id();
        let fail = |n| keychain.failing.store(n, std::sync::atomic::Ordering::SeqCst);

        fail(2);
        assert_eq!(id, wasl_net::DeviceKey::load_or_create(&store).unwrap().id());
        fail(1000);
        assert!(wasl_net::DeviceKey::load_or_create(&store).is_err());
        fail(0);
        assert_eq!(id, wasl_net::DeviceKey::load_or_create(&store).unwrap().id());
        assert_eq!(1, keychain.saved.load(std::sync::atomic::Ordering::SeqCst));
    }

    /// Which of the keychain's errors pass: only those of the service itself.
    #[test]
    fn no_entry_and_a_keychain_that_fails_are_told_apart() {
        use keyring::Error as E;
        assert_eq!(Ok(Some("s".to_owned())), told_apart(Ok("s".into())));
        assert_eq!(Ok(None), told_apart(Err(E::NoEntry)));
        assert_eq!(Ok(None), told_apart(Err(E::BadEncoding(vec![0xff]))));
        assert!(told_apart(Err(E::PlatformFailure("busy".into()))).is_err());
        assert!(told_apart(Err(E::NoStorageAccess("locked".into()))).is_err());
    }

    /// #52: when Google keeps failing (about three syncs in a row), the account asks to be signed in
    /// again, which is what cleared it; a success in between starts the count over.
    #[tokio::test]
    async fn google_failing_again_and_again_asks_to_sign_in_again() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(
                ResponseTemplate::new(400)
                    .set_body_raw(r#"{"error":"internal_failure"}"#, "application/json"),
            )
            .mount(&server)
            .await;
        let (t, secrets) = tokens(format!("{}/token", server.uri()));
        t.store
            .lock()
            .upsert_drive_account(&wasl_drive::AccountState::new(ME))
            .unwrap();
        secrets.set(ME, "refresh-1").unwrap();
        for _ in 1..UNAVAILABLE_TRIES {
            let e = t.access_token(ME).await.unwrap_err();
            assert!(matches!(e, DriveError::SignInUnavailable), "{e:?}");
        }
        assert_eq!(None, t.store.lock().account_auth_error(ME).unwrap());
        let e = t.access_token(ME).await.unwrap_err();
        assert!(
            matches!(&e, DriveError::Auth { user_action_required: true, message } if message == KEEPS_FAILING),
            "{e:?}"
        );
        assert_eq!(
            Some(KEEPS_FAILING.to_owned()),
            t.store.lock().account_auth_error(ME).unwrap()
        );
        assert_eq!(
            Some(SignInCause::Ended),
            t.store.lock().account_sign_in_cause(ME).unwrap()
        );
        // The user reads plain words, never Google's raw code.
        assert!(
            !DriveError::SignInUnavailable
                .user_hint()
                .contains("internal_failure")
        );
    }

    #[tokio::test]
    async fn removing_an_account_revokes_its_refresh_token_first() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/revoke"))
            .and(body_string("token=refresh-1"))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;
        let (t, secrets) = tokens(format!("{}/token", server.uri()));
        secrets.set(ME, "refresh-1").unwrap();
        t.forget(ME).await;
        assert_eq!(None, secrets.get(ME));
        server.verify().await;
    }

    #[tokio::test]
    async fn removal_goes_on_when_google_refuses_or_cannot_be_reached() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/revoke"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&server)
            .await;
        let (t, secrets) = tokens(format!("{}/token", server.uri()));
        secrets.set(ME, "refresh-1").unwrap();
        t.forget(ME).await;
        assert_eq!(None, secrets.get(ME));

        // Nothing listens there.
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = closed.local_addr().unwrap();
        drop(closed);
        let (t, secrets) = tokens(format!("http://{addr}/token"));
        secrets.set(ME, "refresh-1").unwrap();
        t.forget(ME).await;
        assert_eq!(None, secrets.get(ME));
    }

    /// A redirect from the token endpoint is an answer to refuse, not one to follow with the
    /// refresh token.
    #[tokio::test]
    async fn the_token_client_follows_no_redirect() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(
                ResponseTemplate::new(307).insert_header("Location", format!("{}/elsewhere", server.uri())),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/elsewhere"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                r#"{"access_token":"stolen","expires_in":3600}"#,
                "application/json",
            ))
            .mount(&server)
            .await;
        let (t, secrets) = tokens(format!("{}/token", server.uri()));
        secrets.set(ME, "refresh-1").unwrap();
        assert!(t.access_token(ME).await.is_err());
        let followed = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .any(|r| r.url.path() == "/elsewhere");
        assert!(!followed);
    }

    /// The installed app's entries for an account and the device key, as the default home files them.
    fn default_home_entries() -> Arc<MemorySecrets> {
        let shared = Arc::new(MemorySecrets::default());
        shared.set(ME, "refresh-real").unwrap();
        shared.set(KEY_ACCOUNT, "real-device-seed").unwrap();
        shared
    }

    #[test]
    fn a_separate_home_neither_sees_nor_overwrites_the_default_homes_secrets() {
        let shared = default_home_entries();
        let dir = tempfile::tempdir().unwrap();
        let scope = home_scope(&dir.path().join("test-home"), Some(&dir.path().join("Wasl")));
        assert!(scope.is_some());
        let home = HomeSecrets::new(shared.clone(), scope);
        assert_eq!(None, home.get(ME));
        assert_eq!(None, home.get(KEY_ACCOUNT));

        home.set(ME, "refresh-test").unwrap();
        home.remove(KEY_ACCOUNT);
        assert_eq!(Some("refresh-test".to_string()), home.get(ME));
        assert_eq!(Some("refresh-real".to_string()), shared.get(ME));
        assert_eq!(Some("real-device-seed".to_string()), shared.get(KEY_ACCOUNT));
        home.remove(ME);
        assert_eq!(None, home.get(ME));
        assert_eq!(Some("refresh-real".to_string()), shared.get(ME));
    }

    #[test]
    fn the_default_home_keeps_the_names_the_installed_app_already_uses() {
        let shared = default_home_entries();
        let dir = tempfile::tempdir().unwrap();
        let default = dir.path().join("Wasl");
        std::fs::create_dir_all(&default).unwrap();
        // The same folder by another spelling is still the default home.
        let scope = home_scope(&default.join("..").join("Wasl"), Some(&default));
        assert_eq!(None, scope);
        let home = HomeSecrets::new(shared, scope);
        assert_eq!(Some("refresh-real".to_string()), home.get(ME));
        assert_eq!(Some("real-device-seed".to_string()), home.get(KEY_ACCOUNT));
    }

    #[test]
    fn the_default_home_spelled_in_another_case_is_still_the_default_home() {
        let dir = tempfile::tempdir().unwrap();
        let default = dir.path().join("Wasl");
        std::fs::create_dir_all(&default).unwrap();
        let other_case = dir.path().join("WASL");
        // Case-insensitive volumes (macOS's default) find the folder by either name; on a
        // case-sensitive one it is another folder, which is scoped.
        let same_folder = other_case.exists();
        assert_eq!(same_folder, home_scope(&other_case, Some(&default)).is_none());
        #[cfg(target_os = "macos")]
        if same_folder {
            assert_eq!(None, home_scope(&other_case, Some(&default)));
        }
    }

    /// The raw stores of both keychain services, holding the installed app's entries.
    fn shared_services() -> (Arc<MemorySecrets>, Arc<MemorySecrets>) {
        let vaults = Arc::new(MemorySecrets::default());
        vaults.set("vault-1", "real-vault-key").unwrap();
        (default_home_entries(), vaults)
    }

    fn open_from(
        tokens: &Arc<MemorySecrets>,
        vaults: &Arc<MemorySecrets>,
    ) -> impl Fn(&str) -> Arc<dyn Secrets> {
        let (tokens, vaults) = (tokens.clone(), vaults.clone());
        move |service: &str| -> Arc<dyn Secrets> {
            match service {
                KEYCHAIN_SERVICE => tokens.clone(),
                crate::vaults::KEYCHAIN_SERVICE => vaults.clone(),
                other => panic!("unexpected keychain service {other}"),
            }
        }
    }

    #[test]
    fn a_separate_homes_tokens_device_key_and_vault_keys_are_all_its_own() {
        use wasl_net::KeyStore as _;
        let (tokens, vaults) = shared_services();
        let dir = tempfile::tempdir().unwrap();
        let stores = secrets_for(
            &dir.path().join("test-home"),
            Some(&dir.path().join("Wasl")),
            open_from(&tokens, &vaults),
        );
        assert_eq!(None, stores.secrets.get(ME));
        assert!(KeychainKeyStore(stores.secrets.clone()).load().unwrap().is_none());
        assert_eq!(None, stores.vault_keys.get("vault-1"));
        stores.secrets.set(ME, "refresh-test").unwrap();
        stores.vault_keys.set("vault-1", "test-vault-key").unwrap();
        assert_eq!(Some("refresh-real".to_string()), tokens.get(ME));
        assert_eq!(Some("real-vault-key".to_string()), vaults.get("vault-1"));
    }

    #[test]
    fn the_default_homes_stores_read_the_installed_apps_entries() {
        let (tokens, vaults) = shared_services();
        let dir = tempfile::tempdir().unwrap();
        let default = dir.path().join("Wasl");
        std::fs::create_dir_all(&default).unwrap();
        let stores = secrets_for(&default, Some(&default), open_from(&tokens, &vaults));
        assert_eq!(Some("refresh-real".to_string()), stores.secrets.get(ME));
        assert_eq!(
            Some("real-device-seed".to_string()),
            stores.secrets.get(KEY_ACCOUNT)
        );
        assert_eq!(
            Some("real-vault-key".to_string()),
            stores.vault_keys.get("vault-1")
        );
    }

    #[test]
    fn each_home_has_its_own_stable_scope() {
        let dir = tempfile::tempdir().unwrap();
        let default = dir.path().join("Wasl");
        let a = home_scope(&dir.path().join("a"), Some(&default));
        let b = home_scope(&dir.path().join("b"), Some(&default));
        assert!(a.is_some() && b.is_some());
        assert_ne!(a, b);
        assert_eq!(a, home_scope(&dir.path().join("a"), Some(&default)));
        // With no default home known, every home is scoped: never the installed app's entries.
        assert!(home_scope(&default, None).is_some());
    }
}
