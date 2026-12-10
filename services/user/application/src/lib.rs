//! user application layer: use cases and the ports they need.
//!
//! Ports are traits whose methods return `impl Future + Send`. Adapters
//! implement them with plain `async fn`, and `app` injects them as generic
//! parameters. `Arc<dyn UserRepository>` would not compile: traits with
//! async methods are not dyn-compatible. The `Send` bound is required
//! because Tokio's multi-threaded runtime may move a task between threads.

use std::future::Future;
use std::time::SystemTime;

use user_domain::{
    DomainError, Email, Nickname, Notification, OAuthProvider, RawPassword, Role, User,
};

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

/// New account data.
#[derive(Debug, Clone)]
pub struct NewUser {
    pub email: Option<Email>,
    pub password_hash: Option<String>,
    pub nickname: Nickname,
    /// The OAuth identity to link, stored in the same transaction as the
    /// member so a member never exists without the identity that made it.
    pub identity: Option<(OAuthProvider, String)>,
    /// Set only by the startup admin bootstrap; sign-up never sets it.
    pub role: Option<Role>,
}

/// Outcome of inserting a user.
#[derive(Debug)]
pub enum Inserted {
    Created(User),
    EmailTaken,
    /// Another request linked the same OAuth identity first.
    IdentityTaken,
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
    /// Whether any active member has the admin role.
    fn any_active_admin(&self) -> impl Future<Output = Result<bool, InfraError>> + Send;
    /// Whether any member row exists, withdrawn ones included (unlike the other queries).
    fn any_user(&self) -> impl Future<Output = Result<bool, InfraError>> + Send;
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
    /// Hash checked when no account matches, so a sign-in takes as long
    /// whether or not the email exists.
    dummy_hash: tokio::sync::OnceCell<String>,
}

/// Password hashed once to fill [`UserService::dummy_hash`]; never a real
/// member's password.
const DUMMY_PASSWORD: &str = "dummy password for constant-time sign-in";

/// Nickname of accounts made by [`UserService::create_admin`].
const ADMIN_NICKNAME: &str = "admin";

impl<R: UserRepository, H: PasswordHasher> UserService<R, H> {
    pub fn new(users: R, hasher: H) -> Self {
        Self {
            users,
            hasher,
            dummy_hash: tokio::sync::OnceCell::new(),
        }
    }

    /// Spends the same hashing time as a real check, then fails.
    async fn reject_after_dummy_check(&self, password: RawPassword) -> Result<User, AppError> {
        let hash = self
            .dummy_hash
            .get_or_try_init(|| async {
                self.hasher
                    .hash(RawPassword::for_verification(DUMMY_PASSWORD)?)
                    .await
                    .map_err(AppError::from)
            })
            .await?;
        self.hasher.verify(password, hash.clone()).await?;
        Err(AppError::InvalidCredentials)
    }

    pub async fn sign_up(
        &self,
        email: &str,
        password: &str,
        nickname: &str,
    ) -> Result<User, AppError> {
        match self.insert_local(email, password, nickname, None).await? {
            Some(user) => Ok(user),
            None => Err(AppError::EmailTaken),
        }
    }

    /// Creates an admin with a password, or returns `None` when the email is
    /// already a member's (that member is left unchanged). Startup only.
    pub async fn create_admin(
        &self,
        email: &str,
        password: &str,
    ) -> Result<Option<User>, AppError> {
        self.insert_local(email, password, ADMIN_NICKNAME, Some(Role::Admin))
            .await
    }

    pub async fn has_admin(&self) -> Result<bool, AppError> {
        Ok(self.users.any_active_admin().await?)
    }

    /// Withdrawn members count too.
    pub async fn has_any_member(&self) -> Result<bool, AppError> {
        Ok(self.users.any_user().await?)
    }

    /// A member with email and password; `None` when the email is taken.
    async fn insert_local(
        &self,
        email: &str,
        password: &str,
        nickname: &str,
        role: Option<Role>,
    ) -> Result<Option<User>, AppError> {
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
                identity: None,
                role,
            })
            .await?
        {
            Inserted::Created(user) => Ok(Some(user)),
            Inserted::EmailTaken => Ok(None),
            Inserted::IdentityTaken => Err(AppError::Infra(
                "insert without identity reported an identity conflict".into(),
            )),
        }
    }

    /// Same error and the same hashing work for an unknown email and a
    /// wrong password, so neither the answer nor its timing tells which
    /// emails exist (OWASP Authentication Cheat Sheet).
    pub async fn sign_in_local(&self, email: &str, password: &str) -> Result<User, AppError> {
        let password =
            RawPassword::for_verification(password).map_err(|_| AppError::InvalidCredentials)?;
        let Ok(email) = Email::parse(email) else {
            return self.reject_after_dummy_check(password).await;
        };
        let Some((user, Some(hash))) = self.users.find_active_credentials(&email).await? else {
            return self.reject_after_dummy_check(password).await;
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
        let identity = Some((provider, provider_uid.to_string()));
        let mut new_user = NewUser {
            email,
            password_hash: None,
            nickname,
            identity,
            role: None,
        };
        loop {
            match self.users.insert(new_user.clone()).await? {
                Inserted::Created(user) => return Ok(user),
                Inserted::EmailTaken if new_user.email.is_some() => new_user.email = None,
                Inserted::EmailTaken => {
                    return Err(AppError::Infra(
                        "insert without email reported a conflict".into(),
                    ));
                }
                // A concurrent first sign-in won: use the member it created.
                Inserted::IdentityTaken => {
                    return self
                        .users
                        .find_active_by_identity(provider, provider_uid)
                        .await?
                        .ok_or(AppError::InvalidCredentials);
                }
            }
        }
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
        let payload_json = serde_json::json!({
            "postId": e.post_id,
            "commentId": e.comment_id,
        })
        .to_string();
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

/// Use-case rules checked against in-memory fakes of the ports. The SeaORM
/// adapters are tested separately against real databases.
#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    #[derive(Default)]
    struct FakeUsers {
        rows: Mutex<Vec<(User, Option<String>, bool)>>,
        identities: Mutex<Vec<(OAuthProvider, String, String)>>,
    }

    impl UserRepository for FakeUsers {
        async fn insert(&self, u: NewUser) -> Result<Inserted, InfraError> {
            let mut rows = self.rows.lock().unwrap();
            if u.email.is_some()
                && rows
                    .iter()
                    .any(|(r, _, deleted)| !deleted && r.email == u.email)
            {
                return Ok(Inserted::EmailTaken);
            }
            let mut identities = self.identities.lock().unwrap();
            if let Some((p, uid)) = &u.identity
                && identities.iter().any(|(ip, iu, _)| ip == p && iu == uid)
            {
                return Ok(Inserted::IdentityTaken);
            }
            let user = User {
                id: format!("u{}", rows.len() + 1),
                email: u.email,
                nickname: u.nickname,
                role: u.role,
            };
            if let Some((p, uid)) = u.identity {
                identities.push((p, uid, user.id.clone()));
            }
            rows.push((user.clone(), u.password_hash, false));
            Ok(Inserted::Created(user))
        }

        async fn find_active_by_id(&self, id: &str) -> Result<Option<User>, InfraError> {
            Ok(self
                .rows
                .lock()
                .unwrap()
                .iter()
                .find(|(u, _, deleted)| !deleted && u.id == id)
                .map(|(u, _, _)| u.clone()))
        }

        async fn any_active_admin(&self) -> Result<bool, InfraError> {
            Ok(self
                .rows
                .lock()
                .unwrap()
                .iter()
                .any(|(u, _, deleted)| !deleted && u.role == Some(Role::Admin)))
        }

        async fn any_user(&self) -> Result<bool, InfraError> {
            Ok(!self.rows.lock().unwrap().is_empty())
        }

        async fn find_active_credentials(
            &self,
            email: &Email,
        ) -> Result<Option<(User, Option<String>)>, InfraError> {
            Ok(self
                .rows
                .lock()
                .unwrap()
                .iter()
                .find(|(u, _, deleted)| !deleted && u.email.as_ref() == Some(email))
                .map(|(u, h, _)| (u.clone(), h.clone())))
        }

        async fn find_active_by_identity(
            &self,
            provider: OAuthProvider,
            uid: &str,
        ) -> Result<Option<User>, InfraError> {
            let user_id = self
                .identities
                .lock()
                .unwrap()
                .iter()
                .find(|(p, u, _)| *p == provider && u == uid)
                .map(|(_, _, id)| id.clone());
            match user_id {
                Some(id) => self.find_active_by_id(&id).await,
                None => Ok(None),
            }
        }

        async fn withdraw(&self, id: &str) -> Result<bool, InfraError> {
            let mut rows = self.rows.lock().unwrap();
            match rows
                .iter_mut()
                .find(|(u, _, deleted)| !deleted && u.id == id)
            {
                Some(row) => {
                    row.0.email = None;
                    row.1 = None;
                    row.2 = true;
                    Ok(true)
                }
                None => Ok(false),
            }
        }

        async fn purge_withdrawn_before(&self, _cutoff: SystemTime) -> Result<u64, InfraError> {
            let mut rows = self.rows.lock().unwrap();
            let before = rows.len();
            rows.retain(|(_, _, deleted)| !deleted);
            Ok((before - rows.len()) as u64)
        }
    }

    /// Stores `hashed:<password>`; enough to tell right from wrong.
    struct FakeHasher;

    impl PasswordHasher for FakeHasher {
        async fn hash(&self, p: RawPassword) -> Result<String, InfraError> {
            Ok(format!("hashed:{}", p.expose()))
        }

        async fn verify(&self, p: RawPassword, hash: String) -> Result<bool, InfraError> {
            Ok(hash == format!("hashed:{}", p.expose()))
        }
    }

    #[derive(Default)]
    struct FakeNotifications(Mutex<Vec<Notification>>);

    impl NotificationRepository for FakeNotifications {
        async fn insert_if_absent(&self, n: Notification) -> Result<(), InfraError> {
            let mut rows = self.0.lock().unwrap();
            if !rows.iter().any(|r| r.id == n.id) {
                rows.push(n);
            }
            Ok(())
        }

        async fn latest_for_user(
            &self,
            user_id: &str,
            limit: u64,
        ) -> Result<Vec<Notification>, InfraError> {
            Ok(self
                .0
                .lock()
                .unwrap()
                .iter()
                .filter(|n| n.user_id == user_id)
                .take(limit as usize)
                .cloned()
                .collect())
        }
    }

    fn users() -> UserService<FakeUsers, FakeHasher> {
        UserService::new(FakeUsers::default(), FakeHasher)
    }

    #[tokio::test]
    async fn sign_up_rejects_invalid_input_and_taken_email() {
        let svc = users();
        assert!(matches!(
            svc.sign_up("not-an-email", "long-enough-passphrase", "kim")
                .await,
            Err(AppError::Invalid(DomainError::InvalidEmail))
        ));
        assert!(matches!(
            svc.sign_up("kim@example.com", "short", "kim").await,
            Err(AppError::Invalid(DomainError::InvalidPassword))
        ));
        svc.sign_up("kim@example.com", "long-enough-passphrase", "kim")
            .await
            .unwrap();
        assert!(matches!(
            svc.sign_up("KIM@example.com", "long-enough-passphrase", "kim2")
                .await,
            Err(AppError::EmailTaken)
        ));
    }

    #[tokio::test]
    async fn create_admin_checks_the_policy_and_leaves_existing_members_alone() {
        let svc = users();
        assert!(!svc.has_admin().await.unwrap());
        assert!(matches!(
            svc.create_admin("root@example.com", "short").await,
            Err(AppError::Invalid(DomainError::InvalidPassword))
        ));
        svc.sign_up("kim@example.com", "long-enough-passphrase", "kim")
            .await
            .unwrap();
        assert!(
            svc.create_admin("KIM@example.com", "another-long-passphrase")
                .await
                .unwrap()
                .is_none()
        );
        assert!(!svc.has_admin().await.unwrap());

        let admin = svc
            .create_admin("root@example.com", "long-enough-passphrase")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(admin.role, Some(Role::Admin));
        assert!(svc.has_admin().await.unwrap());
        let signed_in = svc
            .sign_in_local("root@example.com", "long-enough-passphrase")
            .await
            .unwrap();
        assert_eq!(signed_in.role, Some(Role::Admin));
    }

    #[tokio::test]
    async fn sign_in_gives_one_error_for_unknown_email_and_wrong_password() {
        let svc = users();
        svc.sign_up("kim@example.com", "long-enough-passphrase", "kim")
            .await
            .unwrap();
        for (email, password) in [
            ("nobody@example.com", "long-enough-passphrase"),
            ("kim@example.com", "wrong-password"),
            ("not-an-email", "long-enough-passphrase"),
            ("kim@example.com", ""),
        ] {
            assert!(matches!(
                svc.sign_in_local(email, password).await,
                Err(AppError::InvalidCredentials)
            ));
        }
        assert!(
            svc.sign_in_local("kim@example.com", "long-enough-passphrase")
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn oauth_account_without_password_cannot_sign_in_locally() {
        let svc = users();
        svc.sign_in_oauth("GOOGLE", "g-1", "lee@example.com", None)
            .await
            .unwrap();
        assert!(matches!(
            svc.sign_in_local("lee@example.com", "long-enough-passphrase")
                .await,
            Err(AppError::InvalidCredentials)
        ));
    }

    #[tokio::test]
    async fn oauth_reuses_the_linked_member_and_leaves_a_local_email_alone() {
        let svc = users();
        let local = svc
            .sign_up("lee@example.com", "long-enough-passphrase", "lee")
            .await
            .unwrap();
        let first = svc
            .sign_in_oauth("GOOGLE", "g-1", "lee@example.com", Some("Lee"))
            .await
            .unwrap();
        assert_ne!(first.id, local.id);
        assert_eq!(first.email, None);
        let again = svc
            .sign_in_oauth("GOOGLE", "g-1", "other@example.com", None)
            .await
            .unwrap();
        assert_eq!(again.id, first.id);
    }

    #[tokio::test]
    async fn oauth_rejects_unknown_provider_and_empty_subject() {
        let svc = users();
        assert!(matches!(
            svc.sign_in_oauth("KAKAO", "k-1", "a@example.com", None)
                .await,
            Err(AppError::Invalid(DomainError::UnknownProvider(_)))
        ));
        assert!(matches!(
            svc.sign_in_oauth("APPLE", "", "a@example.com", None).await,
            Err(AppError::InvalidCredentials)
        ));
    }

    #[tokio::test]
    async fn oauth_nickname_falls_back_to_the_email_local_part() {
        let svc = users();
        let user = svc
            .sign_in_oauth("APPLE", "a-1", "park@example.com", Some("  "))
            .await
            .unwrap();
        assert_eq!(user.nickname.as_str(), "park");
    }

    #[tokio::test]
    async fn withdrawn_member_is_gone_and_withdrawing_twice_is_not_found() {
        let svc = users();
        let user = svc
            .sign_up("kim@example.com", "long-enough-passphrase", "kim")
            .await
            .unwrap();
        svc.withdraw(&user.id).await.unwrap();
        assert!(matches!(svc.me(&user.id).await, Err(AppError::NotFound)));
        assert!(matches!(
            svc.withdraw(&user.id).await,
            Err(AppError::NotFound)
        ));
        assert_eq!(
            svc.purge_withdrawn(std::time::Duration::ZERO)
                .await
                .unwrap(),
            1
        );
    }

    fn event(id: &str, author: &str, commenter: &str) -> CommentCreated {
        CommentCreated {
            event_id: id.into(),
            post_id: "p\"1".into(),
            comment_id: "c1".into(),
            post_author_id: author.into(),
            commenter_id: commenter.into(),
        }
    }

    #[tokio::test]
    async fn notifications_skip_self_comments_and_unknown_authors_and_dedupe() {
        let accounts = FakeUsers::default();
        let author = match accounts
            .insert(NewUser {
                email: None,
                password_hash: None,
                nickname: Nickname::parse("a").unwrap(),
                identity: None,
                role: None,
            })
            .await
            .unwrap()
        {
            Inserted::Created(u) => u,
            _ => unreachable!(),
        };
        let svc = NotificationService::new(FakeNotifications::default(), accounts);

        svc.on_comment_created(event("e0", &author.id, &author.id))
            .await
            .unwrap();
        svc.on_comment_created(event("e1", "ghost", "x"))
            .await
            .unwrap();
        assert!(svc.latest(&author.id).await.unwrap().is_empty());

        svc.on_comment_created(event("e2", &author.id, "x"))
            .await
            .unwrap();
        svc.on_comment_created(event("e2", &author.id, "x"))
            .await
            .unwrap();
        let list = svc.latest(&author.id).await.unwrap();
        assert_eq!(list.len(), 1);
        let payload: serde_json::Value = serde_json::from_str(&list[0].payload_json).unwrap();
        assert_eq!(
            payload,
            serde_json::json!({"postId": "p\"1", "commentId": "c1"})
        );
    }
}
