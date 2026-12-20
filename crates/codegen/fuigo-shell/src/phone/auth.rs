//! Members Auth is separate from all inference credentials and the pairing store.
mod client;

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use uuid::Uuid;

use self::client::AuthClient;
use super::store;

pub const LINUX_WARNING: &str = "Even in the Linux workspace sandbox, a command can copy your saved Murage refresh token and keep using your account. Sign-in alone allows billing reserve, cancel and withdraw, keep-plan, unlinking Flux and lowering caps and top-ups. For 15 minutes after sign-in it also allows opening your home door. With this computer's Remote key it could pretend to be this computer to your phone, read what you send it and show fake cards, and it could send push notifications to your paired phones. If you don't trust the commands running here, cancel now.";

const CREDENTIALS: &str = "credentials.json";
const LOCK: &str = "credentials.lock";
// Held only for one read and one write, never across network I/O: a logout takes it without waiting for a renewal.
const COMMIT: &str = "credentials.commit.lock";
// Production pins stay empty until the approved release witness has passed.
const MEMBERS: Option<client::Pins> = None;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum AuthError {
    #[error("Murage Remote sign-in is unavailable in this build.")]
    Unavailable,
    #[error(
        "Murage requires CAPTCHA. Fuigo Remote can't complete sign-in while CAPTCHA is enabled."
    )]
    Captcha,
    #[error("Murage is limiting requests. Wait before requesting another code.")]
    Throttled,
    #[error("If the address belongs to a Murage member, check for the email code.")]
    CheckEmail,
    #[error("Murage refused the request or the session could not be verified.")]
    Refused,
    #[error("Murage ended this Remote sign-in. Run fuigo remote login to sign in again.")]
    SignedOut,
    #[error("Murage Remote is reconnecting. Fuigo keeps your sign-in and tries again.")]
    Reconnecting,
    #[error("Fuigo could not connect to Members Auth.")]
    NotConnected,
    #[error("Members Auth did not confirm the operation.")]
    Unconfirmed,
    #[error(
        "The Remote session store is unavailable. Sign in outside confinement if it is read-only."
    )]
    Storage,
    #[error("The Remote session changed. Run fuigo remote login to sign in again.")]
    SessionChanged,
    #[error("The verified Murage email does not match the requested address.")]
    EmailMismatch,
    #[error("Clear local pairings before switching the signed-in Murage account.")]
    OtherSubject,
    #[error(
        "This computer is NOT signed out of Murage Remote: another Fuigo process held the sign-in. Run fuigo remote logout again."
    )]
    NotSignedOut,
}

pub(super) type Result<T> = std::result::Result<T, AuthError>;

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub struct Session {
    pub sub: Uuid,
    pub session_id: Uuid,
    pub expiry: u64,
    pub login_generation: u64,
}

#[derive(Deserialize, Serialize)]
struct Tokens {
    access_token: String,
    refresh_token: String,
}

impl Drop for Tokens {
    fn drop(&mut self) {
        use zeroize::Zeroize as _;
        self.access_token.zeroize();
        self.refresh_token.zeroize();
    }
}

#[derive(Deserialize, Serialize)]
struct Credentials {
    session: Session,
    tokens: Tokens,
}

impl Credentials {
    fn usable(&self, generation: u64) -> bool {
        self.session.login_generation == generation
            && !self.session.sub.is_nil()
            && !self.session.session_id.is_nil()
            && !self.tokens.access_token.is_empty()
            && !self.tokens.refresh_token.is_empty()
    }
}

#[derive(Default, Deserialize, Serialize)]
struct Record {
    generation: u64,
    credentials: Option<Credentials>,
}

pub struct LoginAttempt {
    generation: u64,
    address: String,
    last_request: tokio::time::Instant,
}

pub struct Candidate {
    credentials: Credentials,
    verified_email: String,
}

impl Candidate {
    pub fn email(&self) -> &str {
        &self.verified_email
    }
}

pub struct RelayAccess {
    pub session: Session,
    bearer: zeroize::Zeroizing<String>,
}

impl RelayAccess {
    pub fn bearer(&self) -> &str {
        &self.bearer
    }

    /// The relay fixture's synthetic credential in the access-token slot (design 3.3); test builds only.
    #[cfg(any(test, feature = "test-support"))]
    pub fn synthetic(session: Session, bearer: &str) -> Self {
        Self {
            session,
            bearer: zeroize::Zeroizing::new(bearer.to_owned()),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Logout {
    Confirmed,
    LocalOnly,
    NotSignedIn,
}

pub struct Sessions {
    home: PathBuf,
    root: PathBuf,
    client: Option<Arc<AuthClient>>,
    changed: watch::Sender<Option<Session>>,
    #[cfg(test)]
    rotation_fault: Option<store::WriteFault>,
}

impl Sessions {
    pub fn new(home: &Path) -> Self {
        Self::with_client(home, AuthClient::production().ok())
    }

    /// A build without a configured Members service, as `new` makes it there.
    #[cfg(test)]
    pub(super) fn without_members(home: &Path) -> Self {
        Self::with_client(home, None)
    }

    fn with_client(home: &Path, client: Option<AuthClient>) -> Self {
        Self {
            home: home.to_owned(),
            root: home.join(fuigo_config::REMOTE_AUTH_DIR),
            client: client.map(Arc::new),
            changed: watch::Sender::new(None),
            #[cfg(test)]
            rotation_fault: None,
        }
    }

    pub fn available(&self) -> bool {
        self.client.is_some()
    }

    fn client(&self) -> Result<&AuthClient> {
        self.client.as_deref().ok_or(AuthError::Unavailable)
    }

    pub fn changes(&self) -> watch::Receiver<Option<Session>> {
        self.changed.subscribe()
    }

    /// Read before handling a verb and on the link timer to detect changes from other processes.
    pub fn state(&self) -> Option<Session> {
        let session = self.client.as_ref().and_then(|_| {
            let record = self.read().ok()?;
            let credentials = record.credentials?;
            (credentials.usable(record.generation) && credentials.session.expiry > now())
                .then_some(credentials.session)
        });
        self.changed.send_if_modified(|previous| {
            let changed = *previous != session;
            *previous = session;
            changed
        });
        session
    }

    fn read(&self) -> Result<Record> {
        match store::read_file(&self.root, CREDENTIALS) {
            Ok(file) => {
                serde_json::from_reader(io::BufReader::new(file)).map_err(|_| AuthError::Storage)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Record::default()),
            Err(_) => Err(AuthError::Storage),
        }
    }

    fn write(&self, record: &Record) -> Result<()> {
        store::replace(&self.root, CREDENTIALS, |file| {
            Ok(serde_json::to_writer(file, record)?)
        })
        .map_err(|_| AuthError::Storage)
    }

    /// Write `record` only while the saved login is still its generation and signed in, under the commit lock that
    /// logout takes too: a logout that cleared this computer is never undone by a renewal's save.
    async fn write_current(&self, record: &Record) -> Result<()> {
        let _commit = store::lock_async(&self.root, COMMIT)
            .await
            .map_err(|_| AuthError::Storage)?;
        match self.read()? {
            saved if saved.generation == record.generation && saved.credentials.is_some() => {
                self.write(record)
            }
            _ => Err(AuthError::SessionChanged),
        }
    }

    async fn lock(&self) -> Result<std::fs::File> {
        let file = store::open_lock(&self.root, LOCK).map_err(|_| AuthError::Storage)?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        let contention = fs2::lock_contended_error().raw_os_error();
        loop {
            match fs2::FileExt::try_lock_exclusive(&file) {
                Ok(()) => return Ok(file),
                Err(error)
                    if error.raw_os_error() == contention
                        && tokio::time::Instant::now() < deadline => {}
                Err(_) => return Err(AuthError::Storage),
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    pub async fn request_code(&self, address: String) -> Result<LoginAttempt> {
        let client = self.client()?;
        let generation = self.read()?.generation;
        client.request_code(&address).await?;
        Ok(LoginAttempt {
            generation,
            address,
            last_request: tokio::time::Instant::now(),
        })
    }

    pub async fn resend(&self, attempt: &mut LoginAttempt) -> Result<()> {
        if attempt.last_request.elapsed() < Duration::from_secs(60) {
            return Err(AuthError::Throttled);
        }
        attempt.last_request = tokio::time::Instant::now();
        self.client()?.request_code(&attempt.address).await
    }

    pub async fn verify_code(&self, attempt: LoginAttempt, code: &str) -> Result<Candidate> {
        let client = self.client()?;
        let tokens = client.verify_code(&attempt.address, code).await?;
        let generation = attempt.generation.checked_add(1).ok_or(AuthError::Storage);
        let verified = match generation {
            Ok(generation) => client.verify(&tokens, generation, false).await,
            Err(error) => Err(error),
        };
        match verified {
            Ok((session, verified_email))
                if verified_email.eq_ignore_ascii_case(&attempt.address) =>
            {
                Ok(Candidate {
                    credentials: Credentials { session, tokens },
                    verified_email,
                })
            }
            other => {
                self.end_candidate(&tokens).await;
                Err(other.err().unwrap_or(AuthError::EmailMismatch))
            }
        }
    }

    async fn end_candidate(&self, tokens: &Tokens) {
        if let Ok(client) = self.client() {
            let _ = client.logout(&tokens.access_token, false).await;
        }
    }

    pub async fn confirm(&self, candidate: Candidate, approved: bool) -> Result<()> {
        if !approved {
            self.end_candidate(&candidate.credentials.tokens).await;
            return Ok(());
        }
        let result = self.commit_login(&candidate.credentials).await;
        if result.is_err() {
            self.end_candidate(&candidate.credentials.tokens).await;
        }
        self.state();
        result
    }

    async fn commit_login(&self, credentials: &Credentials) -> Result<()> {
        let _lock = self.lock().await?;
        let _commit = store::lock_async(&self.root, COMMIT)
            .await
            .map_err(|_| AuthError::Storage)?;
        let previous = self.read()?;
        let next = previous
            .generation
            .checked_add(1)
            .ok_or(AuthError::Storage)?;
        if credentials.session.login_generation != next || credentials.session.expiry <= now() {
            return Err(AuthError::SessionChanged);
        }
        if super::devices::DeviceStore::new(&self.home)
            .has_other_subject(credentials.session.sub)?
        {
            return Err(AuthError::OtherSubject);
        }
        let written = self.write(&Record {
            generation: next,
            credentials: Some(Credentials {
                session: credentials.session,
                tokens: Tokens {
                    access_token: credentials.tokens.access_token.clone(),
                    refresh_token: credentials.tokens.refresh_token.clone(),
                },
            }),
        });
        if written.is_err() && self.read().is_ok_and(|record| record.generation == next) {
            let _ = self.write(&previous);
        }
        written
    }

    /// Renew under the stable cross-process lock (R-409). The saved refresh token stays until a verified new pair is
    /// saved: after an uncertain renewal (no network, timeout, 429, 5xx, an unreadable answer, a failed key or user
    /// lookup, a crash or a failed save) the next call sends the same token, and Members Auth answers it with the
    /// current pair. Only a named refusal, or a new token that is provably wrong, ends the login.
    async fn current_locked(
        &self,
        mut record: Record,
        expired: Option<Session>,
    ) -> Result<Credentials> {
        let client = self.client()?;
        let current = record
            .credentials
            .as_ref()
            .ok_or(AuthError::SessionChanged)?;
        if !current.usable(record.generation) {
            return Err(AuthError::SessionChanged);
        }
        if current.session.expiry > now().saturating_add(60) && expired != Some(current.session) {
            return record.credentials.take().ok_or(AuthError::SessionChanged);
        }
        // A store that cannot save the renewed pair refuses before any contact.
        self.write_current(&record).await?;
        let previous = record.credentials.take().ok_or(AuthError::SessionChanged)?;
        let mut backoff = [200, 800].into_iter().map(Duration::from_millis);
        let (session, tokens) = loop {
            let renewed = match client.refresh(&previous.tokens.refresh_token).await {
                Ok(tokens) => match client.verify(&tokens, record.generation, true).await {
                    Ok((session, _))
                        if session.sub == previous.session.sub
                            && session.session_id == previous.session.session_id =>
                    {
                        Ok((session, tokens))
                    }
                    Ok(_) | Err(AuthError::Refused) => {
                        self.end_candidate(&tokens).await;
                        return self.end_login(&record, AuthError::SessionChanged).await;
                    }
                    Err(error) => Err(error),
                },
                Err(error) => Err(error),
            };
            match renewed {
                Ok(renewed) => break renewed,
                Err(AuthError::SignedOut) => {
                    return self.end_login(&record, AuthError::SignedOut).await;
                }
                // A limit is not retried at once; the next call is the retry.
                Err(AuthError::Throttled) => return Err(AuthError::Reconnecting),
                Err(_) => match backoff.next() {
                    Some(delay) => tokio::time::sleep(delay).await,
                    None => return Err(AuthError::Reconnecting),
                },
            }
        };
        record.credentials = Some(Credentials { session, tokens });
        let save = || {
            #[cfg(test)]
            store::WRITE_FAULT.set(self.rotation_fault);
            self.write_current(&record)
        };
        let mut saved = save().await;
        for delay in [50, 250] {
            if !matches!(saved, Err(AuthError::Storage)) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(delay)).await;
            saved = save().await;
        }
        match saved {
            Ok(()) => {}
            // A logout cleared this computer meanwhile: it wins, and the renewed login ends at Members Auth too.
            Err(AuthError::SessionChanged) => {
                if let Some(credentials) = record.credentials.take() {
                    self.end_candidate(&credentials.tokens).await;
                }
                return Err(AuthError::SessionChanged);
            }
            // The previous pair is still on disk unless the rename landed; either renews on the next call.
            Err(_) => return Err(AuthError::Reconnecting),
        }
        record.credentials.take().ok_or(AuthError::SessionChanged)
    }

    /// Clear the local login after a named refusal or a provably wrong token. A login started meanwhile may still
    /// commit: the generation is unchanged.
    async fn end_login(&self, record: &Record, error: AuthError) -> Result<Credentials> {
        let _ = self
            .write_current(&Record {
                generation: record.generation,
                credentials: None,
            })
            .await;
        Err(error)
    }

    pub async fn relay_access(&self, expired: Option<Session>) -> Result<RelayAccess> {
        self.client()?;
        let _lock = self.lock().await?;
        let result = self.current_locked(self.read()?, expired).await;
        self.state();
        let mut credentials = result?;
        Ok(RelayAccess {
            session: credentials.session,
            bearer: zeroize::Zeroizing::new(std::mem::take(&mut credentials.tokens.access_token)),
        })
    }

    /// Sign out on this computer whatever the server says; a damaged record is removed, never read. This computer is
    /// cleared first under the short commit lock, without waiting for a renewal: a renewal sees the cleared record and
    /// never saves. Only the server sign-out then waits for the rotation lock (design 3.3).
    ///
    /// The record is written only while the commit lock is held: a renewal still inside its lock wait could otherwise
    /// save after this clear and bring the login back. A lock held past two bounds leaves the login as it was and says
    /// so ([`AuthError::NotSignedOut`]).
    pub async fn logout(&self, global: bool) -> Result<Logout> {
        if std::fs::symlink_metadata(&self.root)
            .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
        {
            return Ok(Logout::NotSignedIn);
        }
        let commit = match store::lock_async(&self.root, COMMIT).await {
            Ok(commit) => commit,
            Err(_) => store::lock_async(&self.root, COMMIT)
                .await
                .map_err(|_| AuthError::NotSignedOut)?,
        };
        let Ok(record) = self.read() else {
            store::remove(&self.root, CREDENTIALS).map_err(|_| AuthError::Storage)?;
            // A new generation, so a login started before the damage cannot commit.
            let _ = self.write(&Record {
                generation: now(),
                credentials: None,
            });
            self.state();
            return Ok(Logout::LocalOnly);
        };
        let generation = record.generation.checked_add(1).ok_or(AuthError::Storage)?;
        let cleared = self.write(&Record {
            generation,
            credentials: None,
        });
        drop(commit);
        self.state();
        let Some(credentials) = record.credentials else {
            cleared?;
            return Ok(Logout::NotSignedIn);
        };
        let rotation = self.lock().await;
        // Ask the server even when the local write failed or the lock wait ended; report storage afterwards.
        let confirmed = match self.sign_out_token(credentials, record.generation).await {
            Some(token) => self.client()?.relay_logout(&token, global).await.is_ok(),
            None => false,
        };
        drop(rotation);
        cleared?;
        Ok(if confirmed {
            Logout::Confirmed
        } else {
            Logout::LocalOnly
        })
    }

    /// The access token for the server sign-out: the saved one while it lasts, otherwise one renewal that is never
    /// saved.
    async fn sign_out_token(
        &self,
        credentials: Credentials,
        generation: u64,
    ) -> Option<zeroize::Zeroizing<String>> {
        let client = self.client().ok()?;
        if !credentials.usable(generation) {
            return None;
        }
        let mut tokens = if credentials.session.expiry > now().saturating_add(60) {
            credentials.tokens
        } else {
            let tokens = client
                .refresh(&credentials.tokens.refresh_token)
                .await
                .ok()?;
            match client.verify(&tokens, generation, true).await {
                Ok((session, _))
                    if session.sub == credentials.session.sub
                        && session.session_id == credentials.session.session_id => {}
                _ => return None,
            }
            tokens
        };
        Some(zeroize::Zeroizing::new(std::mem::take(
            &mut tokens.access_token,
        )))
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
#[path = "tests/auth.rs"]
pub(crate) mod tests;
