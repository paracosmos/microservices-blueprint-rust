//! user application layer: use cases and the ports they need.
//!
//! Ports are traits whose methods return `impl Future + Send`. Adapters
//! implement them with plain `async fn`, and `app` injects them as generic
//! parameters. `Arc<dyn UserRepository>` would not compile: traits with
//! async methods are not dyn-compatible. The `Send` bound is required
//! because Tokio's multi-threaded runtime may move a task between threads.

use std::future::Future;
use std::time::SystemTime;

use user_domain::{DomainError, Email, Nickname, Notification, OAuthProvider, RawPassword, User};

#[derive(Debug, thiserror::Error)]
pub enum AppError {
    #[error(transparent)]
    Invalid(#[from] DomainError),
    #[error("email already registered")]
    EmailTaken,
    #[error("invalid credentials")]
    InvalidCredentials,
    #[error("not found")]
    NotFound,
    #[error("infrastructure: {0}")]
    Infra(String),
}

/// Failure of an adapter. Details are for logs, not for clients.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct InfraError(pub String);

impl From<InfraError> for AppError {
    fn from(e: InfraError) -> Self {
        AppError::Infra(e.0)
    }
}

/// An access token for a signed-in member.
#[derive(Debug)]
pub struct IssuedToken {
    pub token: String,
    /// Lifetime in seconds.
    pub expires_in: u64,
}

/// Issues access tokens. The edge proxy verifies them with the public key.
pub trait TokenIssuer: Send + Sync + 'static {
    fn issue(&self, user_id: &str) -> Result<IssuedToken, InfraError>;
}

/// New account data.
#[derive(Debug, Clone)]
pub struct NewUser {
    pub email: Option<Email>,
    pub password_hash: Option<String>,
    pub nickname: Nickname,
}

/// Outcome of inserting a user.
#[derive(Debug)]
pub enum Inserted {
    Created(User),
    EmailTaken,
}

/// Persistence of members.
///
/// Rule for every implementation: queries return active members only
/// (`deleted_at IS NULL`). This replaces Hibernate's `@SQLRestriction`,
/// which Rust ORMs do not have.
pub trait UserRepository: Send + Sync + 'static {
    fn insert(&self, user: NewUser) -> impl Future<Output = Result<Inserted, InfraError>> + Send;
    fn find_active_by_id(
        &self,
        id: &str,
    ) -> impl Future<Output = Result<Option<User>, InfraError>> + Send;
    /// The user and the stored password hash, if the account has one.
    fn find_active_credentials(
        &self,
        email: &Email,
    ) -> impl Future<Output = Result<Option<(User, Option<String>)>, InfraError>> + Send;
    fn find_active_by_identity(
        &self,
        provider: OAuthProvider,
        provider_uid: &str,
    ) -> impl Future<Output = Result<Option<User>, InfraError>> + Send;
    fn link_identity(
        &self,
        user_id: &str,
        provider: OAuthProvider,
        provider_uid: &str,
    ) -> impl Future<Output = Result<(), InfraError>> + Send;
    /// Soft delete: marks the member withdrawn and erases personal data at
    /// once, so the email can be used again. Returns false if not active.
    fn withdraw(&self, id: &str) -> impl Future<Output = Result<bool, InfraError>> + Send;
    /// Hard-deletes members withdrawn before `cutoff`. Returns the count.
    fn purge_withdrawn_before(
        &self,
        cutoff: SystemTime,
    ) -> impl Future<Output = Result<u64, InfraError>> + Send;
}

pub trait NotificationRepository: Send + Sync + 'static {
    /// Inserts unless a notification with the same id exists.
    fn insert_if_absent(
        &self,
        n: Notification,
    ) -> impl Future<Output = Result<(), InfraError>> + Send;
    fn latest_for_user(
        &self,
        user_id: &str,
        limit: u64,
    ) -> impl Future<Output = Result<Vec<Notification>, InfraError>> + Send;
}

pub trait PasswordHasher: Send + Sync + 'static {
    fn hash(
        &self,
        password: RawPassword,
    ) -> impl Future<Output = Result<String, InfraError>> + Send;
    fn verify(
        &self,
        password: RawPassword,
        hash: String,
    ) -> impl Future<Output = Result<bool, InfraError>> + Send;
}

pub struct UserService<R, H> {
    users: R,
    hasher: H,
}

impl<R: UserRepository, H: PasswordHasher> UserService<R, H> {
    pub fn new(users: R, hasher: H) -> Self {
        Self { users, hasher }
    }

    pub async fn sign_up(
        &self,
        email: &str,
        password: &str,
        nickname: &str,
    ) -> Result<User, AppError> {
        let email = Email::parse(email)?;
        let password = RawPassword::parse(password)?;
        let nickname = Nickname::parse(nickname)?;
        let hash = self.hasher.hash(password).await?;
        match self
            .users
            .insert(NewUser {
                email: Some(email),
                password_hash: Some(hash),
                nickname,
            })
            .await?
        {
            Inserted::Created(user) => Ok(user),
            Inserted::EmailTaken => Err(AppError::EmailTaken),
        }
    }

    /// Same error for unknown email and wrong password, so callers cannot
    /// probe which emails exist.
    pub async fn sign_in_local(&self, email: &str, password: &str) -> Result<User, AppError> {
        let email = Email::parse(email).map_err(|_| AppError::InvalidCredentials)?;
        let password = RawPassword::parse(password).map_err(|_| AppError::InvalidCredentials)?;
        let Some((user, Some(hash))) = self.users.find_active_credentials(&email).await? else {
            return Err(AppError::InvalidCredentials);
        };
        if self.hasher.verify(password, hash).await? {
            Ok(user)
        } else {
            Err(AppError::InvalidCredentials)
        }
    }

    /// Finds the member linked to an OAuth identity, or creates one.
    pub async fn sign_in_oauth(
        &self,
        provider: &str,
        provider_uid: &str,
        email: &str,
        name: Option<&str>,
    ) -> Result<User, AppError> {
        let provider = OAuthProvider::parse(provider)?;
        if provider_uid.is_empty() {
            return Err(AppError::InvalidCredentials);
        }
        if let Some(user) = self
            .users
            .find_active_by_identity(provider, provider_uid)
            .await?
        {
            return Ok(user);
        }
        let email = Email::parse(email).ok();
        let nickname = Nickname::parse(name.unwrap_or_default()).or_else(|_| {
            Nickname::parse(email.as_ref().map_or("member", |e| {
                e.as_str().split('@').next().unwrap_or("member")
            }))
        })?;
        // An existing local account with the same email is not linked
        // automatically: that would let whoever controls the OAuth account
        // take over the local one. The email stays with the local account.
        let user = match self
            .users
            .insert(NewUser {
                email: email.clone(),
                password_hash: None,
                nickname: nickname.clone(),
            })
            .await?
        {
            Inserted::Created(user) => user,
            Inserted::EmailTaken => match self
                .users
                .insert(NewUser {
                    email: None,
                    password_hash: None,
                    nickname,
                })
                .await?
            {
                Inserted::Created(user) => user,
                Inserted::EmailTaken => {
                    return Err(AppError::Infra(
                        "insert without email reported a conflict".into(),
                    ));
                }
            },
        };
        self.users
            .link_identity(&user.id, provider, provider_uid)
            .await?;
        Ok(user)
    }

    pub async fn me(&self, user_id: &str) -> Result<User, AppError> {
        self.users
            .find_active_by_id(user_id)
            .await?
            .ok_or(AppError::NotFound)
    }

    pub async fn withdraw(&self, user_id: &str) -> Result<(), AppError> {
        if self.users.withdraw(user_id).await? {
            Ok(())
        } else {
            Err(AppError::NotFound)
        }
    }

    pub async fn purge_withdrawn(&self, older_than: std::time::Duration) -> Result<u64, AppError> {
        let cutoff = SystemTime::now()
            .checked_sub(older_than)
            .unwrap_or(SystemTime::UNIX_EPOCH);
        Ok(self.users.purge_withdrawn_before(cutoff).await?)
    }
}

pub struct NotificationService<N, R> {
    notifications: N,
    users: R,
}

/// A comment was written on someone's post.
#[derive(Debug, Clone)]
pub struct CommentCreated {
    pub event_id: String,
    pub post_id: String,
    pub comment_id: String,
    pub post_author_id: String,
    pub commenter_id: String,
}

impl<N: NotificationRepository, R: UserRepository> NotificationService<N, R> {
    pub fn new(notifications: N, users: R) -> Self {
        Self {
            notifications,
            users,
        }
    }

    /// Idempotent: handling the same event twice stores one notification.
    pub async fn on_comment_created(&self, e: CommentCreated) -> Result<(), AppError> {
        if e.post_author_id == e.commenter_id {
            return Ok(());
        }
        if self
            .users
            .find_active_by_id(&e.post_author_id)
            .await?
            .is_none()
        {
            return Ok(());
        }
        let payload_json = format!(
            "{{\"postId\":{},\"commentId\":{}}}",
            json_string(&e.post_id),
            json_string(&e.comment_id)
        );
        self.notifications
            .insert_if_absent(Notification {
                id: e.event_id,
                user_id: e.post_author_id,
                kind: "COMMENT_ON_POST".to_string(),
                payload_json,
            })
            .await?;
        Ok(())
    }

    pub async fn latest(&self, user_id: &str) -> Result<Vec<Notification>, AppError> {
        Ok(self.notifications.latest_for_user(user_id, 50).await?)
    }
}

fn json_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}
