//! user application layer: use cases and the ports they need.
//!
//! Ports are traits whose methods return `impl Future + Send`. Adapters
//! implement them with plain `async fn`, and `app` injects them as generic
//! parameters. `Arc<dyn UserRepository>` would not compile: traits with
//! async methods are not dyn-compatible. The `Send` bound is required
//! because Tokio's multi-threaded runtime may move a task between threads.

use std::future::Future;
use std::time::SystemTime;

mod admin;
mod avatar;
mod email_verification;
mod local_link;
mod mail;
mod password_reset;
pub mod photo;
mod publish;
mod push;
mod recovery;

pub use admin::{
    AdminMember, AdminMembers, Decision, MemberAdminRepository, MemberChange, MemberFilter,
    MemberSort, MemberStatus, decide,
};
pub use avatar::{
    Avatar, AvatarService, OrphanedUpload, PhotoSource, PhotoStore, Sweep, UploadedPhotos,
};
pub use email_verification::{
    EmailVerificationService, TokenIssue, VerificationMail, VerificationTokens,
};
pub use local_link::{LocalLinkService, LocalLinked};
pub use mail::{CommentNotice, MailService, Mailer};
pub use password_reset::{PasswordReset, PasswordResetService, ResetTarget};
pub use publish::{
    NewTerms, NewTranslation, PublishedTerms, TermsDraft, TermsTranslation, TranslationDraft,
};
pub use push::{
    AUTH_LEN, Delivery, MAX_SUBSCRIPTIONS, MAX_TARGETS, P256DH_LEN, PUSH_SERVICE_HOSTS, PushNotice,
    PushReport, PushSender, PushService, PushSubscription, PushSubscriptions, is_push_service,
};
pub use recovery::{RecoveryCodes, RecoveryService, Restorable};

use blueprint_query::{Page, PageRequest};
use user_domain::{
    ConsentAction, ConsentRecord, DomainError, Email, Locale, Nickname, Notification,
    OAuthProvider, RawPassword, Role, Terms, TermsKind, User,
};

/// A member's TOTP as stored: the sealed secret (auth owns the format) and
/// the version of the key that sealed it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredTotp {
    pub sealed: String,
    pub key_version: i16,
}

/// A member's second factor.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TotpState {
    /// `None` while TOTP is off.
    pub totp: Option<StoredTotp>,
    /// Recovery codes not used yet.
    pub recovery_codes_left: u32,
}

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
    /// Told only to someone who proved to be the member.
    #[error("the account is suspended")]
    Suspended,
    /// The caller is not an administrator now, whatever the token says.
    #[error("forbidden")]
    Forbidden,
    #[error("an admin cannot change their own account here")]
    OwnAccount,
    #[error("revoke the admin role first")]
    AdminTarget,
    #[error("this version already exists")]
    TermsVersionTaken,
    #[error("another version takes effect at that time")]
    TermsTimeTaken,
    #[error("this translation already exists")]
    TranslationTaken,
    /// The account signs in with OAuth only and has no password to change.
    #[error("the account has no password")]
    NoPassword,
    #[error(transparent)]
    Consent(#[from] ConsentError),
    #[error("{0}")]
    InvalidQuery(String),
    /// The OAuth identity is linked to another member.
    #[error("this provider account is linked to another member")]
    IdentityTaken,
    /// The member already has another account of this provider linked.
    #[error("another account of this provider is already linked")]
    ProviderInUse,
    /// The identity is not linked to the member.
    #[error("this sign-in method is not linked")]
    NotLinked,
    /// Removing it would leave the member no way to sign in.
    #[error("the last sign-in method cannot be removed")]
    LastSignInMethod,
    /// Any failed account recovery, told apart from no other.
    #[error("invalid recovery request")]
    InvalidRecovery,
    /// Any wrong email or code of a password reset, told apart from no other.
    #[error("invalid password reset request")]
    InvalidPasswordReset,
    /// The password was changed, or the member withdrew, during the reset.
    #[error("the password changed meanwhile; ask for a new code")]
    PasswordChangedMeanwhile,
    /// The member already signs in with an email and password.
    #[error("email and password sign-in is already linked")]
    LocalAlreadyLinked,
    /// The account has no email to send a code to.
    #[error("the account has no email")]
    NoEmail,
    /// An earlier code is too recent to replace, or its attempts are used up.
    #[error("a code was sent a moment ago; wait before asking again")]
    CodeCooldown,
    /// Any wrong, expired or used-up code of a local link, told apart from no other.
    #[error("the code is wrong or expired; ask for a new one")]
    InvalidLocalLinkCode,
    #[error("the email is already verified")]
    EmailAlreadyVerified,
    /// Any unusable email verification token, told apart from no other.
    #[error("invalid email verification")]
    InvalidEmailVerification,
    #[error("no verification mail can be sent for now")]
    VerificationMailLimit { retry_after_secs: u64 },
    #[error(transparent)]
    Photo(#[from] photo::PhotoError),
    #[error("file storage is off")]
    PhotoStorageOff,
    /// A store the change depends on does not answer; nothing was changed.
    #[error("unavailable: {0}")]
    Unavailable(String),
    #[error("infrastructure: {0}")]
    Infra(String),
}

/// A consent request that breaks the terms rules.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConsentError {
    #[error("terms {0:?} is not a version in effect")]
    NotInEffect(String),
    #[error("consent to every required terms in effect is needed")]
    RequiredMissing,
    #[error("a required consent cannot be withdrawn; delete the account instead")]
    RequiredWithdrawal,
    #[error("terms {0:?} is listed more than once")]
    Duplicate(String),
    #[error("at most {MAX_CONSENT_ITEMS} terms ids per request")]
    TooMany,
    /// Another answer of the same member was saved at the same moment.
    #[error("consents changed meanwhile; read them again")]
    Concurrent,
}

/// Largest list of terms ids in one request; there are only a few kinds.
pub const MAX_CONSENT_ITEMS: usize = 16;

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
    /// Whether the email is verified: true for OAuth sign-ups, whose
    /// provider verified it; password sign-ups do not verify it.
    pub email_verified: bool,
    /// Set only by the startup admin bootstrap; sign-up never sets it.
    pub role: Option<Role>,
    pub locale: Locale,
    /// Terms ids agreed at sign-up and the language each was read in,
    /// recorded in the same transaction.
    pub agreed_terms: Vec<(String, Locale)>,
}

/// Outcome of inserting a user.
#[derive(Debug)]
pub enum Inserted {
    Created(User),
    EmailTaken,
    /// Another request linked the same OAuth identity first.
    IdentityTaken,
}

/// Outcome of linking an OAuth identity to a member.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Linked {
    /// Linked now, or already linked to this member.
    Linked,
    /// The identity is linked to another member.
    TakenByOther,
    /// The member has another identity of the same provider.
    ProviderInUse,
}

/// Outcome of unlinking an OAuth identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unlinked {
    Removed,
    NotLinked,
    /// It is the member's only way to sign in (no password, no other identity).
    LastMethod,
}

/// How an active member can sign in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignInMethods {
    pub password: bool,
    /// Whether the account email is known to belong to the member.
    pub email_verified: bool,
    /// Linked providers, in a stable order.
    pub providers: Vec<OAuthProvider>,
}

/// Outcome of an OAuth sign-in.
#[derive(Debug, Clone)]
pub enum OAuthSignIn {
    SignedIn(User),
    /// An active account with an unverified email holds the provider's
    /// email. Its owner links the identity by signing in to it first; it is
    /// never linked automatically (pre-hijacking defence).
    LinkRequired(User),
}

impl OAuthSignIn {
    /// The signed-in member, or `None` when a link is required.
    pub fn signed_in(self) -> Option<User> {
        match self {
            OAuthSignIn::SignedIn(user) => Some(user),
            OAuthSignIn::LinkRequired(_) => None,
        }
    }
}

/// Persistence of members.
///
/// Rule for every implementation: queries return active members only
/// (`deleted_at IS NULL`). This replaces Hibernate's `@SQLRestriction`,
/// which Rust ORMs do not have.
///
/// Every change of a member's nickname or life cycle (insert, nickname
/// change, withdraw, restore, purge) also records the member's new public
/// snapshot as an event, in the same transaction (Transactional Outbox),
/// so other services' copies follow.
pub trait UserRepository: Send + Sync + 'static {
    fn insert(&self, user: NewUser) -> impl Future<Output = Result<Inserted, InfraError>> + Send;
    fn find_active_by_id(
        &self,
        id: &str,
    ) -> impl Future<Output = Result<Option<User>, InfraError>> + Send;
    /// Whether any active member who is not suspended has the admin role.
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
    /// How the active member `id` signs in; `None` if there is no such member.
    fn sign_in_methods(
        &self,
        id: &str,
    ) -> impl Future<Output = Result<Option<SignInMethods>, InfraError>> + Send;
    /// Links an identity to the active member `id`. With `verifies_email`
    /// the provider has verified the member's own email, so it is stamped
    /// verified as well.
    fn link_identity(
        &self,
        id: &str,
        provider: OAuthProvider,
        provider_uid: &str,
        verifies_email: bool,
    ) -> impl Future<Output = Result<Linked, InfraError>> + Send;
    /// Unlinks the member's identity of `provider`, unless it is the last
    /// way to sign in. Checked and done in one transaction.
    fn unlink_identity(
        &self,
        id: &str,
        provider: OAuthProvider,
    ) -> impl Future<Output = Result<Unlinked, InfraError>> + Send;
    /// The photo the member shows: the finished upload, or else the photo of
    /// the provider linked last.
    fn avatar(&self, id: &str) -> impl Future<Output = Result<Option<Avatar>, InfraError>> + Send;
    /// Keeps the provider's photo link while the active member `id` has this
    /// identity linked; `None` removes an earlier one.
    fn keep_provider_photo(
        &self,
        id: &str,
        provider: OAuthProvider,
        provider_uid: &str,
        url: Option<&str>,
    ) -> impl Future<Output = Result<(), InfraError>> + Send;
    /// Gives an active, unsuspended member without a password one, with the
    /// `local` identity and a verified email, in one locked transaction.
    fn link_password(
        &self,
        id: &str,
        hash: String,
    ) -> impl Future<Output = Result<LocalLinked, InfraError>> + Send;
    /// The stored password hash of an active member: `None` if there is no
    /// such member, `Some(None)` if the member has no password.
    fn find_active_password(
        &self,
        id: &str,
    ) -> impl Future<Output = Result<Option<Option<String>>, InfraError>> + Send;
    /// The active member, their TOTP if it is on and how many recovery codes
    /// are unused; `None` if there is no such member.
    fn find_active_totp(
        &self,
        id: &str,
    ) -> impl Future<Output = Result<Option<(User, TotpState)>, InfraError>> + Send;
    /// Turns TOTP on for an active member who has it off: stores the sealed
    /// secret, stamps `totp_enabled_at`, records `step` as used and replaces
    /// the recovery codes, in one transaction. Returns false if the member is
    /// not active or TOTP is already on.
    fn enable_totp(
        &self,
        id: &str,
        totp: StoredTotp,
        step: i64,
        code_hashes: Vec<String>,
    ) -> impl Future<Output = Result<bool, InfraError>> + Send;
    /// Turns TOTP off and deletes the recovery codes. Returns false if the
    /// member is not active or TOTP is already off.
    fn disable_totp(&self, id: &str) -> impl Future<Output = Result<bool, InfraError>> + Send;
    /// Records `step` as the last accepted one if it is later than the
    /// recorded step, atomically. Returns false for a step already used (or an
    /// earlier one), or when TOTP is off.
    fn spend_totp_step(
        &self,
        id: &str,
        step: i64,
    ) -> impl Future<Output = Result<bool, InfraError>> + Send;
    /// Marks the unused recovery code with this hash as used. Returns false if
    /// the member has no such unused code.
    fn spend_recovery_code(
        &self,
        id: &str,
        code_hash: &str,
    ) -> impl Future<Output = Result<bool, InfraError>> + Send;
    /// Replaces every recovery code of a member with TOTP on. Returns false if
    /// the member is not active or TOTP is off.
    fn replace_recovery_codes(
        &self,
        id: &str,
        code_hashes: Vec<String>,
    ) -> impl Future<Output = Result<bool, InfraError>> + Send;
    /// Up to `limit` members, by id after `after`, whose TOTP secret was
    /// sealed with a key other than `key_version`.
    fn totp_sealed_with_other_keys(
        &self,
        key_version: i16,
        after: Option<&str>,
        limit: u64,
    ) -> impl Future<Output = Result<Vec<(String, StoredTotp)>, InfraError>> + Send;
    /// Replaces `old` with `new` if the member's stored TOTP is still `old`.
    fn reseal_totp(
        &self,
        id: &str,
        old: &StoredTotp,
        new: StoredTotp,
    ) -> impl Future<Output = Result<bool, InfraError>> + Send;
    /// Replaces `old_hash` with `new_hash` and stamps `password_changed_at`.
    /// Returns false if the member is not active or the hash changed meanwhile.
    fn update_password(
        &self,
        id: &str,
        old_hash: &str,
        new_hash: String,
    ) -> impl Future<Output = Result<bool, InfraError>> + Send;
    /// Replaces `old_hash` with `new_hash` after the member proved the email
    /// with a code: stamps `password_changed_at`, and `email_verified_at` if
    /// empty. A member whose email was not verified also loses every linked
    /// provider (pre-hijacking defence). TOTP stays. `None`, changing
    /// nothing, if the member is suspended or not active, or the hash changed
    /// meanwhile.
    fn reset_password(
        &self,
        id: &str,
        old_hash: &str,
        new_hash: String,
    ) -> impl Future<Output = Result<Option<PasswordReset>, InfraError>> + Send;
    /// Stamps `email_verified_at` if empty. Returns false if the member is
    /// not active.
    fn verify_email(&self, id: &str) -> impl Future<Output = Result<bool, InfraError>> + Send;
    /// Sets what is given on an active member, in one transaction. Returns
    /// the member, or `None` if there is no active member with `id`. The
    /// language is not in the public snapshot, so it alone records no event.
    fn update_profile(
        &self,
        id: &str,
        nickname: Option<&Nickname>,
        locale: Option<Locale>,
    ) -> impl Future<Output = Result<Option<User>, InfraError>> + Send;
    /// Records the current snapshot of up to `limit` members (withdrawn ones
    /// included) with ids after `after`, in id order, to fill a new copy.
    /// Returns the last id recorded, or `None` when there were none.
    fn republish_after(
        &self,
        after: Option<&str>,
        limit: u64,
    ) -> impl Future<Output = Result<Option<String>, InfraError>> + Send;
    /// Soft delete: marks the member withdrawn and drops the admin role; the
    /// personal data stays until the purge. Returns false if not active.
    fn withdraw(&self, id: &str) -> impl Future<Output = Result<bool, InfraError>> + Send;
    /// Undoes a withdrawal made at or after `since`, unless the member is
    /// suspended. Returns false otherwise.
    fn restore(
        &self,
        id: &str,
        since: SystemTime,
    ) -> impl Future<Output = Result<bool, InfraError>> + Send;
    /// The member with `email` withdrawn at or after `since` and not
    /// suspended, if any.
    fn find_withdrawn_since(
        &self,
        email: &Email,
        since: SystemTime,
    ) -> impl Future<Output = Result<Option<Restorable>, InfraError>> + Send;
    /// Hard-deletes up to `limit` members withdrawn before `cutoff`, with
    /// their identities, consents and notifications. The records of uploaded
    /// photos stay for [`AvatarService::sweep`]. Returns the count.
    fn purge_withdrawn_before(
        &self,
        cutoff: SystemTime,
        limit: u64,
    ) -> impl Future<Output = Result<u64, InfraError>> + Send;
}

/// Terms versions and the append-only consent history. A version is read in
/// the asked language where it is translated, or else in the original.
pub trait TermsRepository: Send + Sync + 'static {
    /// The newest version of each kind with `effective_at <= now`.
    fn in_effect(
        &self,
        now: SystemTime,
        locale: Locale,
    ) -> impl Future<Output = Result<Vec<Terms>, InfraError>> + Send;
    /// Every version of a kind, newest first.
    fn versions(
        &self,
        kind: TermsKind,
        locale: Locale,
    ) -> impl Future<Output = Result<Vec<Terms>, InfraError>> + Send;
    /// A page of the versions of `kind` (or of all), newest first.
    fn page(
        &self,
        kind: Option<TermsKind>,
        page: &PageRequest,
    ) -> impl Future<Output = Result<Page<PublishedTerms>, InfraError>> + Send;
    /// Stores a version and its audit entry in one transaction, in which the
    /// actor must still be an administrator.
    fn publish(
        &self,
        actor_id: &str,
        terms: NewTerms,
    ) -> impl Future<Output = Result<PublishedTerms, AppError>> + Send;
    /// Stores a translation of a version under the same rules as `publish`.
    fn add_translation(
        &self,
        actor_id: &str,
        terms_id: &str,
        translation: NewTranslation,
    ) -> impl Future<Output = Result<TermsTranslation, AppError>> + Send;
    /// The newest history entry of a member for each listed terms id that
    /// has one.
    fn latest_consents(
        &self,
        user_id: &str,
        terms_ids: &[String],
    ) -> impl Future<Output = Result<Vec<ConsentRecord>, InfraError>> + Send;
    /// A page of a member's history, newest first.
    fn history(
        &self,
        user_id: &str,
        page: &PageRequest,
    ) -> impl Future<Output = Result<Page<ConsentRecord>, InfraError>> + Send;
    /// The number of the member's newest entry, 0 if none.
    fn last_seq(&self, user_id: &str) -> impl Future<Output = Result<i64, InfraError>> + Send;
    /// Appends entries numbered from `last_seq + 1`, in one transaction, each
    /// with the language the member read the version in.
    /// Returns false, adding nothing, if another append took those numbers.
    fn append(
        &self,
        user_id: &str,
        last_seq: i64,
        entries: Vec<(String, ConsentAction, Locale)>,
    ) -> impl Future<Output = Result<bool, InfraError>> + Send;
}

pub trait NotificationRepository: Send + Sync + 'static {
    /// Inserts unless a notification with the same id exists. Returns
    /// whether it was inserted.
    fn insert_if_absent(
        &self,
        n: Notification,
    ) -> impl Future<Output = Result<bool, InfraError>> + Send;
    fn latest_for_user(
        &self,
        user_id: &str,
        limit: u64,
    ) -> impl Future<Output = Result<Vec<Notification>, InfraError>> + Send;
    /// Marks the member's unread ones among `ids` as read; other ids are ignored.
    fn mark_read(
        &self,
        user_id: &str,
        ids: &[String],
        at: SystemTime,
    ) -> impl Future<Output = Result<(), InfraError>> + Send;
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

    /// `consents` comes from [`TermsService::sign_up_consents`], which
    /// checked them against the terms in effect.
    pub async fn sign_up(
        &self,
        email: &str,
        password: &str,
        nickname: &str,
        locale: Locale,
        consents: SignUpConsents,
    ) -> Result<User, AppError> {
        match self
            .insert_local(email, password, nickname, None, locale, consents.0)
            .await?
        {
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
        self.insert_local(
            email,
            password,
            ADMIN_NICKNAME,
            Some(Role::Admin),
            Locale::default(),
            Vec::new(),
        )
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
        locale: Locale,
        agreed_terms: Vec<(String, Locale)>,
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
                email_verified: false,
                role,
                locale,
                agreed_terms,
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
            not_suspended(user)
        } else {
            Err(AppError::InvalidCredentials)
        }
    }

    /// Finds the member linked to an OAuth identity, links it to the active
    /// account that holds the same email, or creates a member.
    ///
    /// Linking by email is automatic only when both sides verified it: the
    /// provider (callers pass only verified emails) and the account (an
    /// earlier provider sign-up or link). An account whose email was never
    /// verified, such as a password sign-up, could have been registered by
    /// someone else first, who would then share the provider account
    /// (pre-account hijacking, Sudhodanan and Paverd, 2022). Its owner links
    /// by signing in to it first ([`OAuthSignIn::LinkRequired`]). A withdrawn
    /// account that still holds the email is never linked.
    ///
    /// `locale` is only for a member created here.
    pub async fn sign_in_oauth(
        &self,
        provider: &str,
        provider_uid: &str,
        email: &str,
        name: Option<&str>,
        locale: Locale,
    ) -> Result<OAuthSignIn, AppError> {
        let provider = OAuthProvider::parse(provider)?;
        if provider_uid.is_empty() {
            return Err(AppError::InvalidCredentials);
        }
        if let Some(user) = self
            .users
            .find_active_by_identity(provider, provider_uid)
            .await?
        {
            return not_suspended(user).map(OAuthSignIn::SignedIn);
        }
        // The provider's verified email; a member always has one.
        let email = Email::parse(email).map_err(|_| AppError::InvalidCredentials)?;
        if let Some((holder, _)) = self.users.find_active_credentials(&email).await? {
            return self.link_by_email(holder, provider, provider_uid).await;
        }
        // The nickname is public, so the email never stands in for a missing name.
        let nickname =
            Nickname::parse(name.unwrap_or_default()).or_else(|_| Nickname::parse("member"))?;
        let new_user = NewUser {
            email: Some(email.clone()),
            password_hash: None,
            nickname,
            identity: Some((provider, provider_uid.to_string())),
            email_verified: true,
            role: None,
            locale,
            // OAuth sign-up collects no consent; the member is asked after
            // the first sign-in (`TermsService::status`, pending_required).
            agreed_terms: Vec::new(),
        };
        match self.users.insert(new_user).await? {
            Inserted::Created(user) => Ok(OAuthSignIn::SignedIn(user)),
            // A concurrent first sign-in of the same provider account, or a
            // member created meanwhile with this email; a withdrawn account
            // holding it stays 409.
            Inserted::EmailTaken => {
                if let Some(user) = self
                    .users
                    .find_active_by_identity(provider, provider_uid)
                    .await?
                {
                    return not_suspended(user).map(OAuthSignIn::SignedIn);
                }
                match self.users.find_active_credentials(&email).await? {
                    Some((holder, _)) => self.link_by_email(holder, provider, provider_uid).await,
                    None => Err(AppError::EmailTaken),
                }
            }
            // A concurrent first sign-in won: use the member it created.
            Inserted::IdentityTaken => self
                .users
                .find_active_by_identity(provider, provider_uid)
                .await?
                .ok_or(AppError::InvalidCredentials)
                .and_then(not_suspended)
                .map(OAuthSignIn::SignedIn),
        }
    }

    /// Links the identity to `holder`, the active account with the same
    /// email, if that email is verified; asks for a sign-in first otherwise.
    async fn link_by_email(
        &self,
        holder: User,
        provider: OAuthProvider,
        provider_uid: &str,
    ) -> Result<OAuthSignIn, AppError> {
        // First of all, so that a suspended account gains no sign-in method.
        let holder = not_suspended(holder)?;
        let verified = self
            .users
            .sign_in_methods(&holder.id)
            .await?
            .is_some_and(|m| m.email_verified);
        if !verified {
            return Ok(OAuthSignIn::LinkRequired(holder));
        }
        match self
            .users
            .link_identity(&holder.id, provider, provider_uid, true)
            .await?
        {
            Linked::Linked => Ok(OAuthSignIn::SignedIn(holder)),
            // A concurrent sign-in linked it first.
            Linked::TakenByOther => self
                .users
                .find_active_by_identity(provider, provider_uid)
                .await?
                .ok_or(AppError::InvalidCredentials)
                .and_then(not_suspended)
                .map(OAuthSignIn::SignedIn),
            Linked::ProviderInUse => Err(AppError::ProviderInUse),
        }
    }

    /// Links an OAuth identity to a signed-in member, who has just proven
    /// it at the provider. `provider_email` is the provider's verified
    /// email; when it is the member's own, the member's email becomes
    /// verified too.
    pub async fn link_oauth(
        &self,
        user_id: &str,
        provider: &str,
        provider_uid: &str,
        provider_email: &str,
    ) -> Result<(), AppError> {
        let provider = OAuthProvider::parse(provider)?;
        if provider_uid.is_empty() {
            return Err(AppError::InvalidCredentials);
        }
        let user = not_suspended(self.me(user_id).await?)?;
        let same_email = match (Email::parse(provider_email), &user.email) {
            (Ok(given), Some(own)) => given == *own,
            _ => false,
        };
        match self
            .users
            .link_identity(user_id, provider, provider_uid, same_email)
            .await?
        {
            Linked::Linked => Ok(()),
            Linked::TakenByOther => Err(AppError::IdentityTaken),
            Linked::ProviderInUse => Err(AppError::ProviderInUse),
        }
    }

    /// The photo the member shows.
    pub async fn avatar(&self, user_id: &str) -> Result<Option<Avatar>, AppError> {
        Ok(self.users.avatar(user_id).await?)
    }

    /// Follows the photo a provider gave at a sign-in or a link. A link that
    /// is not the provider's own counts as none.
    pub async fn follow_provider_photo(
        &self,
        user_id: &str,
        provider: &str,
        provider_uid: &str,
        url: Option<&str>,
    ) -> Result<(), AppError> {
        let provider = OAuthProvider::parse(provider)?;
        let url = url.and_then(|u| avatar::provider_photo(provider, u));
        self.users
            .keep_provider_photo(user_id, provider, provider_uid, url)
            .await?;
        Ok(())
    }

    /// How the active member signs in.
    pub async fn sign_in_methods(&self, user_id: &str) -> Result<SignInMethods, AppError> {
        self.users
            .sign_in_methods(user_id)
            .await?
            .ok_or(AppError::NotFound)
    }

    /// Unlinks the member's identity of `provider`; the last way to sign in
    /// stays.
    pub async fn unlink_oauth(&self, user_id: &str, provider: &str) -> Result<(), AppError> {
        let provider = OAuthProvider::parse(provider)?;
        if self.users.find_active_by_id(user_id).await?.is_none() {
            return Err(AppError::NotFound);
        }
        match self.users.unlink_identity(user_id, provider).await? {
            Unlinked::Removed => Ok(()),
            Unlinked::NotLinked => Err(AppError::NotLinked),
            Unlinked::LastMethod => Err(AppError::LastSignInMethod),
        }
    }

    /// Whether `current` is the member's password, without changing anything.
    pub async fn check_password(&self, user_id: &str, current: &str) -> Result<(), AppError> {
        self.verified_password(user_id, current).await.map(|_| ())
    }

    /// The stored hash, once `current` matches it.
    async fn verified_password(&self, user_id: &str, current: &str) -> Result<String, AppError> {
        let current =
            RawPassword::for_verification(current).map_err(|_| AppError::InvalidCredentials)?;
        let hash = match self.users.find_active_password(user_id).await? {
            None => return Err(AppError::NotFound),
            Some(None) => return Err(AppError::NoPassword),
            Some(Some(hash)) => hash,
        };
        if !self.hasher.verify(current, hash.clone()).await? {
            return Err(AppError::InvalidCredentials);
        }
        Ok(hash)
    }

    /// Checks the current password, then stores the new one (15 to 128
    /// characters). Ending the member's sessions is the caller's part.
    pub async fn change_password(
        &self,
        user_id: &str,
        current: &str,
        new: &str,
    ) -> Result<(), AppError> {
        let new = RawPassword::parse(new)?;
        let hash = self.verified_password(user_id, current).await?;
        let new_hash = self.hasher.hash(new).await?;
        if self.users.update_password(user_id, &hash, new_hash).await? {
            Ok(())
        } else {
            // Withdrawn or changed by a parallel request: the current
            // password checked above is no longer the stored one.
            Err(AppError::InvalidCredentials)
        }
    }

    /// The member and their second-factor state (auth owns the sealed format).
    pub async fn totp(&self, user_id: &str) -> Result<(User, TotpState), AppError> {
        self.users
            .find_active_totp(user_id)
            .await?
            .ok_or(AppError::NotFound)
    }

    /// Turns TOTP on with its first accepted step and the recovery code hashes.
    /// `Ok(false)` if TOTP is already on.
    pub async fn enable_totp(
        &self,
        user_id: &str,
        totp: StoredTotp,
        step: i64,
        code_hashes: Vec<String>,
    ) -> Result<bool, AppError> {
        self.require_active(user_id).await?;
        Ok(self
            .users
            .enable_totp(user_id, totp, step, code_hashes)
            .await?)
    }

    /// Turns TOTP off and deletes the recovery codes. `Ok(false)` if it is off.
    pub async fn disable_totp(&self, user_id: &str) -> Result<bool, AppError> {
        self.require_active(user_id).await?;
        Ok(self.users.disable_totp(user_id).await?)
    }

    /// Accepts a TOTP step once and never an earlier one (RFC 6238 section 5.2).
    pub async fn spend_totp_step(&self, user_id: &str, step: i64) -> Result<bool, AppError> {
        Ok(self.users.spend_totp_step(user_id, step).await?)
    }

    /// Spends an unused recovery code by its hash.
    pub async fn spend_recovery_code(
        &self,
        user_id: &str,
        code_hash: &str,
    ) -> Result<bool, AppError> {
        Ok(self.users.spend_recovery_code(user_id, code_hash).await?)
    }

    /// Replaces the recovery codes. `Ok(false)` if TOTP is off.
    pub async fn replace_recovery_codes(
        &self,
        user_id: &str,
        code_hashes: Vec<String>,
    ) -> Result<bool, AppError> {
        self.require_active(user_id).await?;
        Ok(self
            .users
            .replace_recovery_codes(user_id, code_hashes)
            .await?)
    }

    /// One batch of members whose TOTP was sealed with another key version.
    pub async fn totp_sealed_with_other_keys(
        &self,
        key_version: i16,
        after: Option<&str>,
        limit: u64,
    ) -> Result<Vec<(String, StoredTotp)>, AppError> {
        Ok(self
            .users
            .totp_sealed_with_other_keys(key_version, after, limit)
            .await?)
    }

    /// Stores a secret sealed again with the current key, unless it changed meanwhile.
    pub async fn reseal_totp(
        &self,
        user_id: &str,
        old: &StoredTotp,
        new: StoredTotp,
    ) -> Result<bool, AppError> {
        Ok(self.users.reseal_totp(user_id, old, new).await?)
    }

    async fn require_active(&self, user_id: &str) -> Result<(), AppError> {
        match self.users.find_active_by_id(user_id).await? {
            Some(_) => Ok(()),
            None => Err(AppError::NotFound),
        }
    }

    pub async fn me(&self, user_id: &str) -> Result<User, AppError> {
        self.users
            .find_active_by_id(user_id)
            .await?
            .ok_or(AppError::NotFound)
    }

    /// Changes the member's nickname, language or both. Other services see
    /// the nickname once the event reaches them (eventual consistency); the
    /// access token keeps the old claim until the next refresh.
    pub async fn change_profile(
        &self,
        user_id: &str,
        nickname: Option<&str>,
        locale: Option<&str>,
    ) -> Result<User, AppError> {
        if nickname.is_none() && locale.is_none() {
            return Err(AppError::InvalidQuery(
                "nickname or locale is required".into(),
            ));
        }
        let nickname = nickname.map(Nickname::parse).transpose()?;
        let locale = locale.map(Locale::parse).transpose()?;
        self.users
            .update_profile(user_id, nickname.as_ref(), locale)
            .await?
            .ok_or(AppError::NotFound)
    }

    /// Records every member's snapshot again, in batches of
    /// [`REPUBLISH_BATCH`], so a service that starts a new copy can fill it.
    /// Returns how many batches were recorded.
    pub async fn republish_members(&self) -> Result<u64, AppError> {
        let mut after: Option<String> = None;
        let mut batches = 0;
        while let Some(last) = self
            .users
            .republish_after(after.as_deref(), REPUBLISH_BATCH)
            .await?
        {
            batches += 1;
            after = Some(last);
        }
        Ok(batches)
    }

    pub async fn withdraw(&self, user_id: &str) -> Result<(), AppError> {
        if self.users.withdraw(user_id).await? {
            Ok(())
        } else {
            Err(AppError::NotFound)
        }
    }

    /// Restores the member's own account while the withdrawal is younger
    /// than `retention`.
    pub async fn restore(
        &self,
        user_id: &str,
        retention: std::time::Duration,
    ) -> Result<(), AppError> {
        if self.users.restore(user_id, cutoff(retention)).await? {
            Ok(())
        } else {
            Err(AppError::NotFound)
        }
    }

    /// Deletes members withdrawn longer than `retention` ago, in batches of
    /// [`PURGE_BATCH`]. Safe to run again or in parallel. Returns the count.
    pub async fn purge_withdrawn(&self, retention: std::time::Duration) -> Result<u64, AppError> {
        let cutoff = cutoff(retention);
        let mut total = 0;
        loop {
            let n = self
                .users
                .purge_withdrawn_before(cutoff, PURGE_BATCH)
                .await?;
            total += n;
            if n < PURGE_BATCH {
                return Ok(total);
            }
        }
    }
}

/// Members deleted per purge transaction.
pub const PURGE_BATCH: u64 = 500;

/// Members recorded per republish transaction.
pub const REPUBLISH_BATCH: u64 = 100;

/// The member, unless suspended. Call it only once the credentials are right.
fn not_suspended(user: User) -> Result<User, AppError> {
    if user.suspended {
        return Err(AppError::Suspended);
    }
    Ok(user)
}

pub(crate) fn cutoff(age: std::time::Duration) -> SystemTime {
    SystemTime::now()
        .checked_sub(age)
        .unwrap_or(SystemTime::UNIX_EPOCH)
}

/// Terms ids checked against the terms in effect, the only input that
/// [`UserService::sign_up`] accepts.
#[derive(Debug, Clone)]
pub struct SignUpConsents(Vec<(String, Locale)>);

impl SignUpConsents {
    /// Skips the check: for tests that do not exercise terms.
    #[cfg(any(test, feature = "testing"))]
    pub fn unchecked(ids: Vec<String>) -> Self {
        Self(ids.into_iter().map(|id| (id, Locale::default())).collect())
    }
}

/// A member's answers to the versions in effect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Consents {
    pub items: Vec<ConsentStatus>,
    /// Required versions in effect the member has not agreed to (a new
    /// version, or an OAuth sign-up); the client asks for these.
    pub pending_required: Vec<String>,
}

/// A member's consent to one terms version in effect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsentStatus {
    pub terms: Terms,
    /// The newest history entry, `None` if the member never answered.
    pub latest: Option<ConsentRecord>,
}

impl ConsentStatus {
    pub fn agreed(&self) -> bool {
        self.latest
            .as_ref()
            .is_some_and(|r| r.action == ConsentAction::Agreed)
    }
}

pub struct TermsService<T, R> {
    terms: T,
    users: R,
}

impl<T: TermsRepository, R: UserRepository> TermsService<T, R> {
    pub fn new(terms: T, users: R) -> Self {
        Self { terms, users }
    }

    pub async fn in_effect(&self, locale: Locale) -> Result<Vec<Terms>, AppError> {
        Ok(self.terms.in_effect(SystemTime::now(), locale).await?)
    }

    pub async fn versions(&self, kind: &str, locale: Locale) -> Result<Vec<Terms>, AppError> {
        let kind = TermsKind::parse(kind)?;
        Ok(self.terms.versions(kind, locale).await?)
    }

    /// Every id must be a version in effect, and every required version in
    /// effect must be listed. `locale` is the language the terms were shown in.
    pub async fn sign_up_consents(
        &self,
        ids: &[String],
        locale: Locale,
    ) -> Result<SignUpConsents, AppError> {
        let current = self.in_effect(locale).await?;
        let ids = unique(ids)?;
        if let Some(stale) = ids.iter().find(|id| !current.iter().any(|t| &t.id == *id)) {
            return Err(ConsentError::NotInEffect(stale.clone()).into());
        }
        if current.iter().any(|t| t.required && !ids.contains(&t.id)) {
            return Err(ConsentError::RequiredMissing.into());
        }
        let read = current.into_iter().filter(|t| ids.contains(&t.id));
        Ok(SignUpConsents(read.map(|t| (t.id, t.locale)).collect()))
    }

    /// The member's answer to each version in effect.
    pub async fn status(&self, user_id: &str, locale: Locale) -> Result<Consents, AppError> {
        self.active(user_id).await?;
        let current = self.in_effect(locale).await?;
        let ids: Vec<String> = current.iter().map(|t| t.id.clone()).collect();
        let latest = self.terms.latest_consents(user_id, &ids).await?;
        let items: Vec<ConsentStatus> = current
            .into_iter()
            .map(|terms| ConsentStatus {
                latest: latest.iter().find(|r| r.terms_id == terms.id).cloned(),
                terms,
            })
            .collect();
        let pending_required = items
            .iter()
            .filter(|s| s.terms.required && !s.agreed())
            .map(|s| s.terms.id.clone())
            .collect();
        Ok(Consents {
            items,
            pending_required,
        })
    }

    /// Records agreements and withdrawals of versions in effect. An answer
    /// equal to the current one adds no entry. `locale` is the language the
    /// terms were shown in.
    pub async fn answer(
        &self,
        user_id: &str,
        answers: &[(String, bool)],
        locale: Locale,
    ) -> Result<(), AppError> {
        let ids: Vec<String> = answers.iter().map(|(id, _)| id.clone()).collect();
        unique(&ids)?;
        // The entry number is read first: an answer that lands after it makes
        // the append conflict instead of being decided on stale state.
        let last_seq = self.terms.last_seq(user_id).await?;
        let status = self.status(user_id, locale).await?;
        let mut entries = Vec::new();
        for (id, agree) in answers {
            let Some(s) = status.items.iter().find(|s| &s.terms.id == id) else {
                return Err(ConsentError::NotInEffect(id.clone()).into());
            };
            if *agree == s.agreed() {
                continue;
            }
            if !agree && s.terms.required {
                return Err(ConsentError::RequiredWithdrawal.into());
            }
            let action = if *agree {
                ConsentAction::Agreed
            } else {
                ConsentAction::Withdrawn
            };
            entries.push((id.clone(), action, s.terms.locale));
        }
        if entries.is_empty() || self.terms.append(user_id, last_seq, entries).await? {
            Ok(())
        } else {
            Err(ConsentError::Concurrent.into())
        }
    }

    /// A page of the member's history, newest first.
    pub async fn history(
        &self,
        user_id: &str,
        page: &PageRequest,
    ) -> Result<Page<ConsentRecord>, AppError> {
        self.active(user_id).await?;
        Ok(self.terms.history(user_id, page).await?)
    }

    async fn active(&self, user_id: &str) -> Result<(), AppError> {
        match self.users.find_active_by_id(user_id).await? {
            Some(_) => Ok(()),
            None => Err(AppError::NotFound),
        }
    }
}

/// The ids in order; at most [`MAX_CONSENT_ITEMS`], none listed twice.
fn unique(ids: &[String]) -> Result<Vec<String>, ConsentError> {
    if ids.len() > MAX_CONSENT_ITEMS {
        return Err(ConsentError::TooMany);
    }
    let mut seen = std::collections::HashSet::with_capacity(ids.len());
    if let Some(dup) = ids.iter().find(|id| !seen.insert(id.as_str())) {
        return Err(ConsentError::Duplicate(dup.clone()));
    }
    Ok(ids.to_vec())
}

/// The most notifications listed, and marked as read, at once.
pub const NOTIFICATION_LIMIT: usize = 50;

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
    /// Returns whether this call stored it, so other channels send once.
    pub async fn on_comment_created(&self, e: &CommentCreated) -> Result<bool, AppError> {
        if e.post_author_id == e.commenter_id {
            return Ok(false);
        }
        if self
            .users
            .find_active_by_id(&e.post_author_id)
            .await?
            .is_none()
        {
            return Ok(false);
        }
        let payload_json = serde_json::json!({
            "postId": e.post_id,
            "commentId": e.comment_id,
        })
        .to_string();
        Ok(self
            .notifications
            .insert_if_absent(Notification {
                id: e.event_id.clone(),
                user_id: e.post_author_id.clone(),
                kind: "COMMENT_ON_POST".to_string(),
                payload_json,
                created_at: SystemTime::now(),
                read_at: None,
            })
            .await?)
    }

    pub async fn latest(&self, user_id: &str) -> Result<Vec<Notification>, AppError> {
        Ok(self
            .notifications
            .latest_for_user(user_id, NOTIFICATION_LIMIT as u64)
            .await?)
    }

    pub async fn mark_read(&self, user_id: &str, ids: &[String]) -> Result<(), AppError> {
        Ok(self
            .notifications
            .mark_read(user_id, ids, SystemTime::now())
            .await?)
    }
}

/// Use-case rules checked against in-memory fakes of the ports. The SeaORM
/// adapters are tested separately against real databases.
#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    /// A member, its password hash and whether it is withdrawn.
    type Row = (User, Option<String>, bool);

    /// Clones share the same rows.
    #[derive(Default, Clone)]
    struct FakeUsers {
        rows: Arc<Mutex<Vec<Row>>>,
        identities: Arc<Mutex<Vec<(OAuthProvider, String, String)>>>,
        withdrawn_at: Arc<Mutex<std::collections::HashMap<String, SystemTime>>>,
        /// Members whose email is verified.
        verified: Arc<Mutex<std::collections::HashSet<String>>>,
        /// Identity lookups that still miss, as when another request has not committed yet.
        stale_identity_lookups: Arc<std::sync::atomic::AtomicUsize>,
        /// Provider photo by member.
        photos: Arc<Mutex<std::collections::HashMap<String, (OAuthProvider, String)>>>,
        /// TOTP by member: stored secret, last used step, recovery code hashes and whether used.
        totp: Arc<Mutex<std::collections::HashMap<String, FakeTotp>>>,
    }

    #[derive(Debug, Clone)]
    struct FakeTotp {
        stored: StoredTotp,
        last_step: i64,
        codes: Vec<(String, bool)>,
    }

    impl FakeUsers {
        fn suspend(&self, id: &str) {
            let mut rows = self.rows.lock().unwrap();
            rows.iter_mut().find(|r| r.0.id == id).unwrap().0.suspended = true;
        }
    }

    impl UserRepository for FakeUsers {
        async fn insert(&self, u: NewUser) -> Result<Inserted, InfraError> {
            let mut rows = self.rows.lock().unwrap();
            // Like the UNIQUE column: a withdrawn member keeps the email
            // until the purge.
            if u.email.is_some() && rows.iter().any(|(r, _, _)| r.email == u.email) {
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
                suspended: false,
                locale: u.locale,
            };
            if let Some((p, uid)) = u.identity {
                identities.push((p, uid, user.id.clone()));
            }
            if u.email_verified {
                self.verified.lock().unwrap().insert(user.id.clone());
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
            use std::sync::atomic::Ordering;
            if self
                .stale_identity_lookups
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                .is_ok()
            {
                return Ok(None);
            }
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

        async fn sign_in_methods(&self, id: &str) -> Result<Option<SignInMethods>, InfraError> {
            let Some(password) = self.find_active_password(id).await? else {
                return Ok(None);
            };
            let mut providers: Vec<OAuthProvider> = self
                .identities
                .lock()
                .unwrap()
                .iter()
                .filter(|(_, _, u)| u == id)
                .map(|(p, _, _)| *p)
                .collect();
            providers.sort_by_key(|p| p.as_str());
            Ok(Some(SignInMethods {
                password: password.is_some(),
                email_verified: self.verified.lock().unwrap().contains(id),
                providers,
            }))
        }

        async fn avatar(&self, id: &str) -> Result<Option<Avatar>, InfraError> {
            let photos = self.photos.lock().unwrap();
            Ok(photos.get(id).map(|(provider, url)| Avatar {
                url: url.clone(),
                source: PhotoSource::Provider(*provider),
            }))
        }

        async fn keep_provider_photo(
            &self,
            id: &str,
            provider: OAuthProvider,
            _: &str,
            url: Option<&str>,
        ) -> Result<(), InfraError> {
            let mut photos = self.photos.lock().unwrap();
            match url {
                Some(url) => photos.insert(id.into(), (provider, url.into())),
                None => photos.remove(id),
            };
            Ok(())
        }

        async fn link_identity(
            &self,
            id: &str,
            provider: OAuthProvider,
            uid: &str,
            verifies_email: bool,
        ) -> Result<Linked, InfraError> {
            let mut identities = self.identities.lock().unwrap();
            if let Some((_, _, owner)) = identities
                .iter()
                .find(|(p, u, _)| *p == provider && u == uid)
            {
                return Ok(if owner == id {
                    Linked::Linked
                } else {
                    Linked::TakenByOther
                });
            }
            if identities.iter().any(|(p, _, u)| *p == provider && u == id) {
                return Ok(Linked::ProviderInUse);
            }
            identities.push((provider, uid.to_string(), id.to_string()));
            if verifies_email {
                self.verified.lock().unwrap().insert(id.to_string());
            }
            Ok(Linked::Linked)
        }

        async fn unlink_identity(
            &self,
            id: &str,
            provider: OAuthProvider,
        ) -> Result<Unlinked, InfraError> {
            let has_password = matches!(self.find_active_password(id).await?, Some(Some(_)));
            let mut identities = self.identities.lock().unwrap();
            let Some(at) = identities
                .iter()
                .position(|(p, _, u)| *p == provider && u == id)
            else {
                return Ok(Unlinked::NotLinked);
            };
            let others = identities.iter().filter(|(_, _, u)| u == id).count() - 1;
            if !has_password && others == 0 {
                return Ok(Unlinked::LastMethod);
            }
            identities.remove(at);
            Ok(Unlinked::Removed)
        }

        async fn find_active_totp(
            &self,
            id: &str,
        ) -> Result<Option<(User, TotpState)>, InfraError> {
            let user = self.find_active_by_id(id).await?;
            Ok(user.map(|u| {
                let state = self
                    .totp
                    .lock()
                    .unwrap()
                    .get(&u.id)
                    .map(|t| TotpState {
                        totp: Some(t.stored.clone()),
                        recovery_codes_left: t.codes.iter().filter(|(_, used)| !used).count()
                            as u32,
                    })
                    .unwrap_or_default();
                (u, state)
            }))
        }

        async fn enable_totp(
            &self,
            id: &str,
            totp: StoredTotp,
            step: i64,
            code_hashes: Vec<String>,
        ) -> Result<bool, InfraError> {
            if self.find_active_by_id(id).await?.is_none() {
                return Ok(false);
            }
            let mut all = self.totp.lock().unwrap();
            if all.contains_key(id) {
                return Ok(false);
            }
            all.insert(
                id.into(),
                FakeTotp {
                    stored: totp,
                    last_step: step,
                    codes: code_hashes.into_iter().map(|h| (h, false)).collect(),
                },
            );
            Ok(true)
        }

        async fn disable_totp(&self, id: &str) -> Result<bool, InfraError> {
            Ok(self.totp.lock().unwrap().remove(id).is_some())
        }

        async fn spend_totp_step(&self, id: &str, step: i64) -> Result<bool, InfraError> {
            let mut all = self.totp.lock().unwrap();
            match all.get_mut(id) {
                Some(t) if t.last_step < step => {
                    t.last_step = step;
                    Ok(true)
                }
                _ => Ok(false),
            }
        }

        async fn spend_recovery_code(&self, id: &str, code_hash: &str) -> Result<bool, InfraError> {
            let mut all = self.totp.lock().unwrap();
            let Some(code) = all
                .get_mut(id)
                .and_then(|t| t.codes.iter_mut().find(|(h, used)| h == code_hash && !used))
            else {
                return Ok(false);
            };
            code.1 = true;
            Ok(true)
        }

        async fn replace_recovery_codes(
            &self,
            id: &str,
            code_hashes: Vec<String>,
        ) -> Result<bool, InfraError> {
            let mut all = self.totp.lock().unwrap();
            let Some(t) = all.get_mut(id) else {
                return Ok(false);
            };
            t.codes = code_hashes.into_iter().map(|h| (h, false)).collect();
            Ok(true)
        }

        async fn totp_sealed_with_other_keys(
            &self,
            key_version: i16,
            after: Option<&str>,
            limit: u64,
        ) -> Result<Vec<(String, StoredTotp)>, InfraError> {
            let all = self.totp.lock().unwrap();
            let mut found: Vec<_> = all
                .iter()
                .filter(|(id, t)| {
                    t.stored.key_version != key_version && after.is_none_or(|a| id.as_str() > a)
                })
                .map(|(id, t)| (id.clone(), t.stored.clone()))
                .collect();
            found.sort_by(|a, b| a.0.cmp(&b.0));
            found.truncate(limit as usize);
            Ok(found)
        }

        async fn reseal_totp(
            &self,
            id: &str,
            old: &StoredTotp,
            new: StoredTotp,
        ) -> Result<bool, InfraError> {
            let mut all = self.totp.lock().unwrap();
            match all.get_mut(id) {
                Some(t) if t.stored == *old => {
                    t.stored = new;
                    Ok(true)
                }
                _ => Ok(false),
            }
        }

        async fn find_active_password(
            &self,
            id: &str,
        ) -> Result<Option<Option<String>>, InfraError> {
            Ok(self
                .rows
                .lock()
                .unwrap()
                .iter()
                .find(|(u, _, deleted)| !deleted && u.id == id)
                .map(|(_, h, _)| h.clone()))
        }

        async fn link_password(&self, id: &str, hash: String) -> Result<LocalLinked, InfraError> {
            let mut rows = self.rows.lock().unwrap();
            let Some(row) = rows
                .iter_mut()
                .find(|(u, _, deleted)| !deleted && !u.suspended && u.id == id)
            else {
                return Ok(LocalLinked::NotFound);
            };
            if row.1.is_some() {
                return Ok(LocalLinked::AlreadyLinked);
            }
            row.1 = Some(hash);
            Ok(LocalLinked::Linked)
        }

        async fn update_password(
            &self,
            id: &str,
            old_hash: &str,
            hash: String,
        ) -> Result<bool, InfraError> {
            let mut rows = self.rows.lock().unwrap();
            match rows
                .iter_mut()
                .find(|(u, h, deleted)| !deleted && u.id == id && h.as_deref() == Some(old_hash))
            {
                Some(row) => {
                    row.1 = Some(hash);
                    Ok(true)
                }
                None => Ok(false),
            }
        }

        async fn reset_password(
            &self,
            id: &str,
            old_hash: &str,
            hash: String,
        ) -> Result<Option<PasswordReset>, InfraError> {
            if !self.update_password(id, old_hash, hash).await? {
                return Ok(None);
            }
            let mut identities = self.identities.lock().unwrap();
            let before = identities.len();
            if self.verified.lock().unwrap().insert(id.to_string()) {
                identities.retain(|(_, _, owner)| owner != id);
            }
            Ok(Some(PasswordReset {
                identities_removed: (before - identities.len()) as u64,
            }))
        }

        async fn verify_email(&self, id: &str) -> Result<bool, InfraError> {
            let active = self.find_active_by_id(id).await?.is_some();
            if active {
                self.verified.lock().unwrap().insert(id.to_string());
            }
            Ok(active)
        }

        async fn update_profile(
            &self,
            id: &str,
            nickname: Option<&Nickname>,
            locale: Option<Locale>,
        ) -> Result<Option<User>, InfraError> {
            let mut rows = self.rows.lock().unwrap();
            Ok(rows
                .iter_mut()
                .find(|(u, _, deleted)| !deleted && u.id == id)
                .map(|row| {
                    if let Some(nickname) = nickname {
                        row.0.nickname = nickname.clone();
                    }
                    row.0.locale = locale.unwrap_or(row.0.locale);
                    row.0.clone()
                }))
        }

        async fn republish_after(
            &self,
            after: Option<&str>,
            limit: u64,
        ) -> Result<Option<String>, InfraError> {
            let mut ids: Vec<String> = self
                .rows
                .lock()
                .unwrap()
                .iter()
                .map(|(u, _, _)| u.id.clone())
                .filter(|id| after.is_none_or(|a| id.as_str() > a))
                .collect();
            ids.sort();
            ids.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
            Ok(ids.pop())
        }

        async fn withdraw(&self, id: &str) -> Result<bool, InfraError> {
            let mut rows = self.rows.lock().unwrap();
            match rows
                .iter_mut()
                .find(|(u, _, deleted)| !deleted && u.id == id)
            {
                Some(row) => {
                    row.0.role = None;
                    row.2 = true;
                    self.withdrawn_at
                        .lock()
                        .unwrap()
                        .insert(id.to_string(), SystemTime::now());
                    Ok(true)
                }
                None => Ok(false),
            }
        }

        async fn restore(&self, id: &str, since: SystemTime) -> Result<bool, InfraError> {
            let mut rows = self.rows.lock().unwrap();
            let at = self.withdrawn_at.lock().unwrap().get(id).copied();
            match rows
                .iter_mut()
                .find(|(u, _, deleted)| *deleted && u.id == id)
            {
                Some(row) if at.is_some_and(|at| at >= since) => {
                    row.2 = false;
                    Ok(true)
                }
                _ => Ok(false),
            }
        }

        async fn find_withdrawn_since(
            &self,
            email: &Email,
            since: SystemTime,
        ) -> Result<Option<Restorable>, InfraError> {
            let at = self.withdrawn_at.lock().unwrap();
            Ok(self
                .rows
                .lock()
                .unwrap()
                .iter()
                .find(|(u, _, deleted)| {
                    *deleted
                        && u.email.as_ref() == Some(email)
                        && at.get(&u.id).is_some_and(|t| *t >= since)
                })
                .map(|(u, _, _)| Restorable {
                    member_id: u.id.clone(),
                    locale: u.locale,
                }))
        }

        async fn purge_withdrawn_before(
            &self,
            cutoff: SystemTime,
            limit: u64,
        ) -> Result<u64, InfraError> {
            let mut rows = self.rows.lock().unwrap();
            let at = self.withdrawn_at.lock().unwrap();
            let mut left = limit;
            let before = rows.len();
            rows.retain(|(u, _, deleted)| {
                let due = *deleted && at.get(&u.id).is_some_and(|t| *t < cutoff);
                if due && left > 0 {
                    left -= 1;
                    false
                } else {
                    true
                }
            });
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
        async fn insert_if_absent(&self, n: Notification) -> Result<bool, InfraError> {
            let mut rows = self.0.lock().unwrap();
            if rows.iter().any(|r| r.id == n.id) {
                return Ok(false);
            }
            rows.push(n);
            Ok(true)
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

        async fn mark_read(
            &self,
            user_id: &str,
            ids: &[String],
            at: SystemTime,
        ) -> Result<(), InfraError> {
            for n in self.0.lock().unwrap().iter_mut() {
                if n.user_id == user_id && ids.contains(&n.id) {
                    n.read_at.get_or_insert(at);
                }
            }
            Ok(())
        }
    }

    fn users() -> UserService<FakeUsers, FakeHasher> {
        UserService::new(FakeUsers::default(), FakeHasher)
    }

    #[tokio::test]
    async fn sign_up_rejects_invalid_input_and_taken_email() {
        let svc = users();
        assert!(matches!(
            svc.sign_up(
                "not-an-email",
                "long-enough-passphrase",
                "kim",
                Locale::Ko,
                SignUpConsents::unchecked(Vec::new())
            )
            .await,
            Err(AppError::Invalid(DomainError::InvalidEmail))
        ));
        assert!(matches!(
            svc.sign_up(
                "kim@example.com",
                "short",
                "kim",
                Locale::Ko,
                SignUpConsents::unchecked(Vec::new())
            )
            .await,
            Err(AppError::Invalid(DomainError::InvalidPassword))
        ));
        svc.sign_up(
            "kim@example.com",
            "long-enough-passphrase",
            "kim",
            Locale::Ko,
            SignUpConsents::unchecked(Vec::new()),
        )
        .await
        .unwrap();
        assert!(matches!(
            svc.sign_up(
                "KIM@example.com",
                "long-enough-passphrase",
                "kim2",
                Locale::Ko,
                SignUpConsents::unchecked(Vec::new())
            )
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
        svc.sign_up(
            "kim@example.com",
            "long-enough-passphrase",
            "kim",
            Locale::Ko,
            SignUpConsents::unchecked(Vec::new()),
        )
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
        svc.sign_up(
            "kim@example.com",
            "long-enough-passphrase",
            "kim",
            Locale::Ko,
            SignUpConsents::unchecked(Vec::new()),
        )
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
        signed_in(&svc, "GOOGLE", "g-1", "lee@example.com").await;
        assert!(matches!(
            svc.sign_in_local("lee@example.com", "long-enough-passphrase")
                .await,
            Err(AppError::InvalidCredentials)
        ));
    }

    #[tokio::test]
    async fn a_concurrent_first_oauth_sign_in_uses_the_member_it_created() {
        let repo = FakeUsers::default();
        let svc = UserService::new(repo.clone(), FakeHasher);
        let first = svc
            .sign_in_oauth("GITHUB", "gh-1", "kim@example.com", Some("Kim"), Locale::Ko)
            .await
            .unwrap()
            .signed_in()
            .unwrap();
        // The second request looked before the first one committed.
        repo.stale_identity_lookups
            .store(1, std::sync::atomic::Ordering::SeqCst);
        let second = svc
            .sign_in_oauth("GITHUB", "gh-1", "kim@example.com", Some("Kim"), Locale::Ko)
            .await
            .unwrap()
            .signed_in()
            .unwrap();
        assert_eq!(first.id, second.id);
    }

    async fn signed_in(
        svc: &UserService<FakeUsers, FakeHasher>,
        p: &str,
        uid: &str,
        email: &str,
    ) -> User {
        svc.sign_in_oauth(p, uid, email, Some("Lee"), Locale::Ko)
            .await
            .unwrap()
            .signed_in()
            .unwrap()
    }

    #[tokio::test]
    async fn oauth_reuses_the_linked_member_and_the_provider_account_decides() {
        let svc = users();
        let first = signed_in(&svc, "GOOGLE", "g-1", "lee2@example.com").await;
        let again = signed_in(&svc, "GOOGLE", "g-1", "other@example.com").await;
        assert_eq!(again.id, first.id, "the provider account decides");
        assert!(matches!(
            svc.sign_in_oauth("GOOGLE", "g-2", "", None, Locale::Ko)
                .await,
            Err(AppError::InvalidCredentials)
        ));
    }

    #[tokio::test]
    async fn a_second_provider_with_the_same_verified_email_joins_the_member() {
        let svc = users();
        let by_github = signed_in(&svc, "GITHUB", "gh-1", "lee@example.com").await;
        let by_google = signed_in(&svc, "GOOGLE", "g-1", "LEE@example.com").await;
        assert_eq!(by_google.id, by_github.id, "linked, not a second member");
        assert_eq!(
            signed_in(&svc, "GOOGLE", "g-1", "lee@example.com").await.id,
            by_github.id
        );
        let methods = svc.sign_in_methods(&by_github.id).await.unwrap();
        assert_eq!(
            methods.providers,
            [OAuthProvider::GitHub, OAuthProvider::Google]
        );
    }

    #[tokio::test]
    async fn an_unverified_password_account_is_never_linked_by_email() {
        let svc = users();
        let local = svc
            .sign_up(
                "lee@example.com",
                "long-enough-passphrase",
                "lee",
                Locale::Ko,
                SignUpConsents::unchecked(Vec::new()),
            )
            .await
            .unwrap();
        let OAuthSignIn::LinkRequired(holder) = svc
            .sign_in_oauth("GOOGLE", "g-1", "lee@example.com", Some("Lee"), Locale::Ko)
            .await
            .unwrap()
        else {
            panic!("an unverified account must not be linked automatically");
        };
        assert_eq!(holder.id, local.id);
        assert!(
            svc.sign_in_methods(&local.id)
                .await
                .unwrap()
                .providers
                .is_empty()
        );
        // The owner signs in with the password, then links: now verified.
        svc.link_oauth(&local.id, "GOOGLE", "g-1", "lee@example.com")
            .await
            .unwrap();
        assert!(svc.sign_in_methods(&local.id).await.unwrap().email_verified);
        assert_eq!(
            signed_in(&svc, "GOOGLE", "g-1", "lee@example.com").await.id,
            local.id
        );
        assert_eq!(
            signed_in(&svc, "GITHUB", "gh-1", "lee@example.com")
                .await
                .id,
            local.id,
            "a verified account takes the next provider automatically"
        );
    }

    #[tokio::test]
    async fn linking_another_email_does_not_verify_the_account_email() {
        let svc = users();
        let victim = "lee@example.com";
        // Someone registered the address first and linked their own account.
        let squatter = svc
            .sign_up(
                victim,
                "long-enough-passphrase",
                "lee",
                Locale::Ko,
                SignUpConsents::unchecked(Vec::new()),
            )
            .await
            .unwrap();
        svc.link_oauth(&squatter.id, "GITHUB", "gh-9", "squatter@example.com")
            .await
            .unwrap();
        assert!(
            !svc.sign_in_methods(&squatter.id)
                .await
                .unwrap()
                .email_verified
        );
        assert!(matches!(
            svc.sign_in_oauth("GOOGLE", "g-1", victim, Some("Lee"), Locale::Ko)
                .await,
            Ok(OAuthSignIn::LinkRequired(_))
        ));
    }

    #[tokio::test]
    async fn link_and_unlink_keep_one_way_to_sign_in() {
        let svc = users();
        let lee = signed_in(&svc, "GOOGLE", "g-1", "lee@example.com").await;
        let kim = signed_in(&svc, "GOOGLE", "g-2", "kim@example.com").await;
        assert!(matches!(
            svc.link_oauth(&kim.id, "GOOGLE", "g-1", "lee@example.com")
                .await,
            Err(AppError::IdentityTaken)
        ));
        assert!(matches!(
            svc.link_oauth(&lee.id, "GOOGLE", "g-3", "lee@example.com")
                .await,
            Err(AppError::ProviderInUse)
        ));
        svc.link_oauth(&lee.id, "GOOGLE", "g-1", "lee@example.com")
            .await
            .expect("linking again is a no-op");
        assert!(matches!(
            svc.unlink_oauth(&lee.id, "GOOGLE").await,
            Err(AppError::LastSignInMethod)
        ));
        assert!(matches!(
            svc.unlink_oauth(&lee.id, "GITHUB").await,
            Err(AppError::NotLinked)
        ));
        svc.link_oauth(&lee.id, "GITHUB", "gh-1", "other@example.com")
            .await
            .unwrap();
        svc.unlink_oauth(&lee.id, "GOOGLE").await.unwrap();
        assert_eq!(
            svc.sign_in_methods(&lee.id).await.unwrap().providers,
            [OAuthProvider::GitHub]
        );
        assert!(matches!(
            svc.unlink_oauth(&lee.id, "GITHUB").await,
            Err(AppError::LastSignInMethod)
        ));
    }

    #[tokio::test]
    async fn a_withdrawn_account_holding_the_email_is_not_linked() {
        let svc = users();
        let gone = signed_in(&svc, "GITHUB", "gh-1", "lee@example.com").await;
        svc.withdraw(&gone.id).await.unwrap();
        assert!(matches!(
            svc.sign_in_oauth("GOOGLE", "g-1", "lee@example.com", None, Locale::Ko)
                .await,
            Err(AppError::EmailTaken)
        ));
    }

    #[tokio::test]
    async fn oauth_rejects_unknown_provider_and_empty_subject() {
        let svc = users();
        assert!(matches!(
            svc.sign_in_oauth("KAKAO", "k-1", "a@example.com", None, Locale::Ko)
                .await,
            Err(AppError::Invalid(DomainError::UnknownProvider(_)))
        ));
        assert!(matches!(
            svc.sign_in_oauth("GITHUB", "", "a@example.com", None, Locale::Ko)
                .await,
            Err(AppError::InvalidCredentials)
        ));
    }

    #[tokio::test]
    async fn oauth_nickname_without_a_name_is_member_not_the_email() {
        let svc = users();
        let user = svc
            .sign_in_oauth("GITHUB", "a-1", "park@example.com", Some("  "), Locale::Ko)
            .await
            .unwrap()
            .signed_in()
            .unwrap();
        assert_eq!(user.nickname.as_str(), "member");
    }

    #[tokio::test]
    async fn nickname_change_is_validated_and_needs_an_active_member() {
        // given
        let svc = UserService::new(FakeUsers::default(), FakeHasher);
        let user = svc
            .sign_up(
                "kim@example.com",
                "long-enough-passphrase",
                "kim",
                Locale::Ko,
                SignUpConsents::unchecked(Vec::new()),
            )
            .await
            .unwrap();
        // when
        let changed = svc
            .change_profile(&user.id, Some("  lee "), None)
            .await
            .unwrap();
        // then
        assert_eq!(changed.nickname.as_str(), "lee");
        assert_eq!(svc.me(&user.id).await.unwrap().nickname.as_str(), "lee");
        assert!(matches!(
            svc.change_profile(&user.id, Some(" "), None).await,
            Err(AppError::Invalid(DomainError::InvalidNickname))
        ));
        svc.withdraw(&user.id).await.unwrap();
        assert!(matches!(
            svc.change_profile(&user.id, Some("park"), None).await,
            Err(AppError::NotFound)
        ));
    }

    #[tokio::test]
    async fn a_profile_change_keeps_what_is_not_given() {
        let svc = users();
        let passphrase = uuid::Uuid::now_v7().to_string();
        let user = svc
            .sign_up(
                "kim@example.com",
                &passphrase,
                "kim",
                Locale::En,
                SignUpConsents::unchecked(Vec::new()),
            )
            .await
            .unwrap();
        assert_eq!(user.locale, Locale::En);
        for (nickname, locale, want) in [
            (Some("lee"), None, ("lee", Locale::En)),
            (None, Some("ko"), ("lee", Locale::Ko)),
            (Some("park"), Some("en"), ("park", Locale::En)),
        ] {
            let changed = svc
                .change_profile(&user.id, nickname, locale)
                .await
                .unwrap();
            assert_eq!((changed.nickname.as_str(), changed.locale), want);
        }
        assert!(matches!(
            svc.change_profile(&user.id, None, None).await,
            Err(AppError::InvalidQuery(_))
        ));
        assert!(matches!(
            svc.change_profile(&user.id, Some("choi"), Some("fr")).await,
            Err(AppError::Invalid(DomainError::UnknownLocale(_)))
        ));
        assert_eq!(svc.me(&user.id).await.unwrap().nickname.as_str(), "park");
    }

    #[tokio::test]
    async fn an_oauth_sign_in_sets_the_language_only_of_a_new_member() {
        let svc = users();
        for (locale, want) in [(Locale::En, Locale::En), (Locale::Ko, Locale::En)] {
            let user = svc
                .sign_in_oauth("GOOGLE", "g-1", "lee@example.com", Some("Lee"), locale)
                .await
                .unwrap()
                .signed_in()
                .unwrap();
            assert_eq!(user.locale, want);
        }
    }

    #[tokio::test]
    async fn republishing_walks_every_member_once() {
        // given
        let users = FakeUsers::default();
        let svc = UserService::new(users, FakeHasher);
        for i in 0..3 {
            svc.sign_up(
                &format!("m{i}@example.com"),
                "long-enough-passphrase",
                "m",
                Locale::Ko,
                SignUpConsents::unchecked(Vec::new()),
            )
            .await
            .unwrap();
        }
        // when
        let batches = svc.republish_members().await.unwrap();
        // then
        assert_eq!(batches, 1, "three members fit one batch");
    }

    #[tokio::test]
    async fn withdrawn_member_is_gone_and_withdrawing_twice_is_not_found() {
        let svc = users();
        let user = svc
            .sign_up(
                "kim@example.com",
                "long-enough-passphrase",
                "kim",
                Locale::Ko,
                SignUpConsents::unchecked(Vec::new()),
            )
            .await
            .unwrap();
        svc.withdraw(&user.id).await.unwrap();
        assert!(matches!(svc.me(&user.id).await, Err(AppError::NotFound)));
        assert!(matches!(
            svc.withdraw(&user.id).await,
            Err(AppError::NotFound)
        ));
        let day = std::time::Duration::from_secs(86_400);
        // Within the retention the member can come back; once, then it is active.
        svc.restore(&user.id, day).await.unwrap();
        assert!(svc.me(&user.id).await.is_ok());
        assert!(matches!(
            svc.restore(&user.id, day).await,
            Err(AppError::NotFound)
        ));

        svc.withdraw(&user.id).await.unwrap();
        assert_eq!(svc.purge_withdrawn(day).await.unwrap(), 0, "too young");
        std::thread::sleep(std::time::Duration::from_millis(5));
        assert!(matches!(
            svc.restore(&user.id, std::time::Duration::from_millis(1))
                .await,
            Err(AppError::NotFound)
        ));
        assert_eq!(
            svc.purge_withdrawn(std::time::Duration::from_millis(1))
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            svc.purge_withdrawn(std::time::Duration::ZERO)
                .await
                .unwrap(),
            0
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
                email_verified: false,
                role: None,
                locale: Locale::Ko,
                agreed_terms: Vec::new(),
            })
            .await
            .unwrap()
        {
            Inserted::Created(u) => u,
            _ => unreachable!(),
        };
        let svc = NotificationService::new(FakeNotifications::default(), accounts);

        assert!(
            !svc.on_comment_created(&event("e0", &author.id, &author.id))
                .await
                .unwrap()
        );
        assert!(
            !svc.on_comment_created(&event("e1", "ghost", "x"))
                .await
                .unwrap()
        );
        assert!(svc.latest(&author.id).await.unwrap().is_empty());

        assert!(
            svc.on_comment_created(&event("e2", &author.id, "x"))
                .await
                .unwrap()
        );
        assert!(
            !svc.on_comment_created(&event("e2", &author.id, "x"))
                .await
                .unwrap(),
            "a redelivered event is stored, and so sent, once"
        );
        let list = svc.latest(&author.id).await.unwrap();
        assert_eq!(list.len(), 1);
        let payload: serde_json::Value = serde_json::from_str(&list[0].payload_json).unwrap();
        assert_eq!(
            payload,
            serde_json::json!({"postId": "p\"1", "commentId": "c1"})
        );
    }

    #[derive(Default)]
    struct FakeTerms {
        terms: Vec<Terms>,
        /// Ids of the versions with an English translation.
        translated: Vec<String>,
        log: Mutex<Vec<(String, ConsentRecord)>>,
        /// Language of each appended entry.
        read_in: Mutex<Vec<(String, Locale)>>,
        /// An entry another writer adds right after `last_seq` is read.
        racing: Mutex<Option<(String, ConsentRecord)>>,
    }

    impl TermsRepository for FakeTerms {
        async fn in_effect(
            &self,
            now: SystemTime,
            locale: Locale,
        ) -> Result<Vec<Terms>, InfraError> {
            let mut out: Vec<Terms> = Vec::new();
            for t in self.terms.iter().filter(|t| t.effective_at <= now) {
                match out.iter_mut().find(|o| o.kind == t.kind) {
                    Some(o) if o.effective_at < t.effective_at => *o = t.clone(),
                    Some(_) => {}
                    None => out.push(t.clone()),
                }
            }
            for t in &mut out {
                if self.translated.contains(&t.id) {
                    t.locale = locale;
                }
            }
            Ok(out)
        }

        async fn versions(&self, kind: TermsKind, _: Locale) -> Result<Vec<Terms>, InfraError> {
            Ok(self
                .terms
                .iter()
                .filter(|t| t.kind == kind)
                .cloned()
                .collect())
        }

        async fn page(
            &self,
            _: Option<TermsKind>,
            _: &PageRequest,
        ) -> Result<Page<PublishedTerms>, InfraError> {
            unreachable!("tested with the database")
        }

        async fn publish(&self, _: &str, _: NewTerms) -> Result<PublishedTerms, AppError> {
            unreachable!("tested with the database")
        }

        async fn add_translation(
            &self,
            _: &str,
            _: &str,
            _: NewTranslation,
        ) -> Result<TermsTranslation, AppError> {
            unreachable!("tested with the database")
        }

        async fn latest_consents(
            &self,
            user_id: &str,
            terms_ids: &[String],
        ) -> Result<Vec<ConsentRecord>, InfraError> {
            let log = self.log.lock().unwrap();
            Ok(terms_ids
                .iter()
                .filter_map(|id| {
                    log.iter()
                        .rev()
                        .find(|(u, r)| u == user_id && &r.terms_id == id)
                        .map(|(_, r)| r.clone())
                })
                .collect())
        }

        async fn history(
            &self,
            user_id: &str,
            page: &PageRequest,
        ) -> Result<Page<ConsentRecord>, InfraError> {
            let all: Vec<ConsentRecord> = self
                .log
                .lock()
                .unwrap()
                .iter()
                .rev()
                .filter(|(u, _)| u == user_id)
                .map(|(_, r)| r.clone())
                .collect();
            let total = all.len() as u64;
            let items = all
                .into_iter()
                .skip(usize::try_from(page.offset()).unwrap())
                .take(usize::try_from(page.limit()).unwrap())
                .collect();
            Ok(Page::new(items, page, total))
        }

        async fn last_seq(&self, user_id: &str) -> Result<i64, InfraError> {
            let mut log = self.log.lock().unwrap();
            // Entries are numbered without gaps, so the count is the newest number.
            let seq = i64::try_from(log.iter().filter(|(u, _)| u == user_id).count()).unwrap();
            log.extend(self.racing.lock().unwrap().take());
            Ok(seq)
        }

        async fn append(
            &self,
            user_id: &str,
            last_seq: i64,
            entries: Vec<(String, ConsentAction, Locale)>,
        ) -> Result<bool, InfraError> {
            let mut log = self.log.lock().unwrap();
            let current = log.iter().filter(|(u, _)| u == user_id).count();
            if i64::try_from(current).unwrap() != last_seq {
                return Ok(false);
            }
            for (terms_id, action, locale) in entries {
                self.read_in
                    .lock()
                    .unwrap()
                    .push((terms_id.clone(), locale));
                log.push((
                    user_id.to_string(),
                    ConsentRecord {
                        terms_id,
                        action,
                        occurred_at: SystemTime::now(),
                    },
                ));
            }
            Ok(true)
        }
    }

    fn terms(id: &str, kind: TermsKind, required: bool, days_ago: u64) -> Terms {
        Terms {
            id: id.into(),
            kind,
            version: id.into(),
            locale: Locale::Ko,
            title: id.into(),
            content: "text".into(),
            content_url: None,
            required,
            effective_at: SystemTime::now() - std::time::Duration::from_secs(days_ago * 86_400),
        }
    }

    /// tos-1 replaced by tos-2, tos-3 not yet in effect, optional marketing.
    fn terms_service(users: FakeUsers) -> TermsService<FakeTerms, FakeUsers> {
        let mut future = terms("tos-3", TermsKind::TermsOfService, true, 0);
        future.effective_at = SystemTime::now() + std::time::Duration::from_secs(86_400);
        TermsService::new(
            FakeTerms {
                terms: vec![
                    terms("tos-1", TermsKind::TermsOfService, true, 30),
                    terms("tos-2", TermsKind::TermsOfService, true, 1),
                    future,
                    terms("mkt-1", TermsKind::Marketing, false, 30),
                ],
                ..FakeTerms::default()
            },
            users,
        )
    }

    fn ids(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_string()).collect()
    }

    #[tokio::test]
    async fn sign_up_needs_every_required_version_in_effect() {
        let svc = terms_service(FakeUsers::default());
        let current: Vec<String> = svc
            .in_effect(Locale::Ko)
            .await
            .unwrap()
            .into_iter()
            .map(|t| t.id)
            .collect();
        assert_eq!(current.len(), 2);
        assert!(current.contains(&"tos-2".to_string()));

        assert!(
            svc.sign_up_consents(&ids(&["tos-2"]), Locale::Ko)
                .await
                .is_ok()
        );
        assert!(
            svc.sign_up_consents(&ids(&["tos-2", "mkt-1"]), Locale::Ko)
                .await
                .is_ok()
        );
        for (list, want) in [
            (ids(&[]), ConsentError::RequiredMissing),
            (ids(&["mkt-1"]), ConsentError::RequiredMissing),
            (ids(&["tos-1"]), ConsentError::NotInEffect("tos-1".into())),
            (ids(&["tos-3"]), ConsentError::NotInEffect("tos-3".into())),
            (
                ids(&["tos-2", "tos-2"]),
                ConsentError::Duplicate("tos-2".into()),
            ),
        ] {
            match svc.sign_up_consents(&list, Locale::Ko).await {
                Err(AppError::Consent(got)) => assert_eq!(got, want, "{list:?}"),
                other => panic!("{list:?}: {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn an_answer_racing_another_is_a_conflict() {
        let users = FakeUsers::default();
        let Inserted::Created(member) = users
            .insert(NewUser {
                email: None,
                password_hash: None,
                nickname: Nickname::parse("kim").unwrap(),
                identity: None,
                email_verified: false,
                role: None,
                locale: Locale::Ko,
                agreed_terms: Vec::new(),
            })
            .await
            .unwrap()
        else {
            unreachable!()
        };
        let svc = terms_service(users);
        let id = member.id.as_str();
        *svc.terms.racing.lock().unwrap() = Some((
            id.to_string(),
            ConsentRecord {
                terms_id: "tos-2".into(),
                action: ConsentAction::Agreed,
                occurred_at: SystemTime::now(),
            },
        ));
        assert!(matches!(
            svc.answer(id, &[("mkt-1".into(), true)], Locale::Ko).await,
            Err(AppError::Consent(ConsentError::Concurrent))
        ));
        assert_eq!(
            svc.history(id, &PageRequest::default())
                .await
                .unwrap()
                .total_elements,
            1
        );
    }

    #[tokio::test]
    async fn answers_append_history_and_keep_required_consent() {
        let users = FakeUsers::default();
        let Inserted::Created(member) = users
            .insert(NewUser {
                email: None,
                password_hash: None,
                nickname: Nickname::parse("kim").unwrap(),
                identity: None,
                email_verified: false,
                role: None,
                locale: Locale::Ko,
                agreed_terms: Vec::new(),
            })
            .await
            .unwrap()
        else {
            unreachable!()
        };
        let svc = terms_service(users);
        let id = member.id.as_str();

        let status = svc.status(id, Locale::Ko).await.unwrap();
        assert_eq!(status.pending_required, ids(&["tos-2"]));
        // Declining a required version never agreed to changes nothing.
        svc.answer(id, &[("tos-2".into(), false)], Locale::Ko)
            .await
            .unwrap();

        svc.answer(
            id,
            &[("tos-2".into(), true), ("mkt-1".into(), true)],
            Locale::Ko,
        )
        .await
        .unwrap();
        // The same answer again adds nothing.
        svc.answer(id, &[("mkt-1".into(), true)], Locale::Ko)
            .await
            .unwrap();
        svc.answer(id, &[("mkt-1".into(), false)], Locale::Ko)
            .await
            .unwrap();
        assert!(matches!(
            svc.answer(id, &[("tos-2".into(), false)], Locale::Ko).await,
            Err(AppError::Consent(ConsentError::RequiredWithdrawal))
        ));
        assert!(matches!(
            svc.answer(id, &[("tos-1".into(), true)], Locale::Ko).await,
            Err(AppError::Consent(ConsentError::NotInEffect(_)))
        ));

        let page = svc.history(id, &PageRequest::default()).await.unwrap();
        assert_eq!((page.total_elements, page.size), (3, 20));
        let actions: Vec<_> = page
            .items
            .iter()
            .map(|r| (r.terms_id.as_str(), r.action))
            .collect();
        assert_eq!(
            actions,
            [
                ("mkt-1", ConsentAction::Withdrawn),
                ("mkt-1", ConsentAction::Agreed),
                ("tos-2", ConsentAction::Agreed),
            ]
        );
        assert!(matches!(
            svc.status("nobody", Locale::Ko).await,
            Err(AppError::NotFound)
        ));
    }

    #[tokio::test]
    async fn a_consent_keeps_the_language_the_version_was_read_in() {
        let users = FakeUsers::default();
        let mut svc = terms_service(users.clone());
        svc.terms.translated = ids(&["tos-2"]);
        let both = ids(&["mkt-1", "tos-2"]);
        let mut read = svc.sign_up_consents(&both, Locale::En).await.unwrap().0;
        read.sort_by(|a, b| a.0.cmp(&b.0));
        // Marketing has no translation, so the member read the original.
        let want = [
            ("mkt-1".to_string(), Locale::Ko),
            ("tos-2".to_string(), Locale::En),
        ];
        assert_eq!(read, want);

        let consents = SignUpConsents::unchecked(Vec::new());
        let kim = UserService::new(users, FakeHasher)
            .sign_up(
                "kim@example.com",
                &"x".repeat(20),
                "kim",
                Locale::Ko,
                consents,
            )
            .await
            .unwrap();
        let answers = [("mkt-1".into(), true), ("tos-2".into(), true)];
        svc.answer(&kim.id, &answers, Locale::En).await.unwrap();
        assert_eq!(*svc.terms.read_in.lock().unwrap(), want);
    }

    #[derive(Default)]
    struct FakeMailer(Mutex<Vec<(String, String)>>);

    impl FakeMailer {
        fn sent(&self) -> Vec<(String, String)> {
            self.0.lock().unwrap().clone()
        }

        /// Keeps a mail; one in English is marked `en:`.
        fn keep(&self, to: &Email, locale: Locale, text: String) -> Result<(), InfraError> {
            let text = match locale {
                Locale::Ko => text,
                Locale::En => format!("en: {text}"),
            };
            self.0.lock().unwrap().push((to.as_str().into(), text));
            Ok(())
        }
    }

    impl Mailer for Arc<FakeMailer> {
        async fn send_recovery_code(
            &self,
            to: &Email,
            l: Locale,
            code: &str,
        ) -> Result<(), InfraError> {
            self.keep(to, l, format!("code {code}"))
        }

        async fn send_password_reset_code(
            &self,
            to: &Email,
            l: Locale,
            code: &str,
        ) -> Result<(), InfraError> {
            self.keep(to, l, format!("reset {code}"))
        }

        async fn send_password_changed(&self, to: &Email, l: Locale) -> Result<(), InfraError> {
            self.keep(to, l, "changed".into())
        }

        async fn send_local_link_code(
            &self,
            to: &Email,
            l: Locale,
            code: &str,
        ) -> Result<(), InfraError> {
            self.keep(to, l, format!("link {code}"))
        }

        async fn send_local_linked(&self, to: &Email, l: Locale) -> Result<(), InfraError> {
            self.keep(to, l, "linked".into())
        }

        async fn send_email_verification(
            &self,
            to: &Email,
            l: Locale,
            link: &str,
        ) -> Result<(), InfraError> {
            self.keep(to, l, link.into())
        }

        async fn send_comment_notice(
            &self,
            to: &Email,
            l: Locale,
            n: &CommentNotice,
        ) -> Result<(), InfraError> {
            let text = format!("{} {} {}", n.receiver_name, n.commenter_name, n.post_url);
            self.keep(to, l, text)
        }
    }

    /// One live code per email; the third check of a code drops it.
    #[derive(Default)]
    struct FakeCodes(Mutex<std::collections::HashMap<String, (String, u32)>>);

    impl RecoveryCodes for FakeCodes {
        async fn issue(&self, email: &Email) -> Result<Option<String>, InfraError> {
            let mut codes = self.0.lock().unwrap();
            let attempts = codes.get(email.as_str()).map_or(0, |c| c.1);
            let code = format!("C{}", codes.len() + 1);
            codes.insert(email.as_str().into(), (code.clone(), attempts));
            Ok(Some(code))
        }

        async fn check(&self, email: &Email, code: &str) -> Result<bool, InfraError> {
            let mut codes = self.0.lock().unwrap();
            let Some(entry) = codes.get_mut(email.as_str()) else {
                return Ok(false);
            };
            entry.1 += 1;
            if entry.1 > 2 {
                codes.remove(email.as_str());
                return Ok(false);
            }
            Ok(entry.0 == code)
        }

        async fn consume(&self, email: &Email, code: &str) -> Result<bool, InfraError> {
            let mut codes = self.0.lock().unwrap();
            let right = codes.get(email.as_str()).is_some_and(|c| c.0 == code);
            if right {
                codes.remove(email.as_str());
            }
            Ok(right)
        }

        async fn clear(&self, email: &Email) -> Result<(), InfraError> {
            self.0.lock().unwrap().remove(email.as_str());
            Ok(())
        }
    }

    async fn member(users: &FakeUsers, email: Option<&str>, nickname: &str) -> User {
        match users
            .insert(NewUser {
                email: email.map(|e| Email::parse(e).unwrap()),
                password_hash: None,
                nickname: Nickname::parse(nickname).unwrap(),
                identity: None,
                email_verified: false,
                role: None,
                locale: Locale::Ko,
                agreed_terms: Vec::new(),
            })
            .await
            .unwrap()
        {
            Inserted::Created(u) => u,
            _ => unreachable!(),
        }
    }

    #[tokio::test]
    async fn recovery_mails_a_code_only_to_a_withdrawn_member_and_restores_once() {
        let users = FakeUsers::default();
        let gone = member(&users, Some("gone@example.com"), "gone").await;
        member(&users, Some("here@example.com"), "here").await;
        users.withdraw(&gone.id).await.unwrap();
        let mailer = Arc::new(FakeMailer::default());
        let svc = RecoveryService::new(
            users.clone(),
            FakeCodes::default(),
            mailer.clone(),
            std::time::Duration::from_secs(3600),
        );
        let gone_email = Email::parse("gone@example.com").unwrap();
        let here_email = Email::parse("here@example.com").unwrap();

        svc.request(&here_email).await.unwrap();
        svc.request(&Email::parse("nobody@example.com").unwrap())
            .await
            .unwrap();
        assert!(
            mailer.sent().is_empty(),
            "only withdrawn members get a code"
        );
        assert!(matches!(
            svc.verify(&here_email, "C1").await,
            Err(AppError::InvalidRecovery)
        ));

        svc.request(&gone_email).await.unwrap();
        assert_eq!(
            mailer.sent(),
            vec![("gone@example.com".into(), "code C1".into())]
        );
        assert!(matches!(
            svc.verify(&gone_email, "wrong").await,
            Err(AppError::InvalidRecovery)
        ));
        let id = svc.verify(&gone_email, " c1 ").await.unwrap();
        assert_eq!(id, gone.id);
        svc.finish(&id).await.unwrap();
        assert!(
            matches!(svc.finish(&id).await, Err(AppError::InvalidRecovery)),
            "a restored member is not restored twice"
        );
        svc.spend(&gone_email).await.unwrap();
        assert!(users.find_active_by_id(&gone.id).await.unwrap().is_some());
        assert!(
            matches!(
                svc.verify(&gone_email, "C1").await,
                Err(AppError::InvalidRecovery)
            ),
            "the code is spent"
        );
    }

    #[tokio::test]
    async fn recovery_codes_stop_working_after_the_attempt_limit() {
        let users = FakeUsers::default();
        let gone = member(&users, Some("gone@example.com"), "gone").await;
        users.withdraw(&gone.id).await.unwrap();
        let svc = RecoveryService::new(
            users,
            FakeCodes::default(),
            Arc::new(FakeMailer::default()),
            std::time::Duration::from_secs(3600),
        );
        let email = Email::parse("gone@example.com").unwrap();
        svc.request(&email).await.unwrap();
        for _ in 0..2 {
            assert!(svc.verify(&email, "bad").await.is_err());
        }
        assert!(matches!(
            svc.verify(&email, "C1").await,
            Err(AppError::InvalidRecovery)
        ));
    }

    #[tokio::test]
    async fn a_reset_code_goes_only_to_an_active_member_with_a_password() {
        let users = FakeUsers::default();
        member(&users, Some("social@example.com"), "social").await;
        let gone = member(&users, Some("gone@example.com"), "gone").await;
        let kim = member(&users, Some("kim@example.com"), "kim").await;
        for row in users.rows.lock().unwrap().iter_mut() {
            if row.0.id != "u1" {
                row.1 = Some("old".into());
            }
        }
        users.withdraw(&gone.id).await.unwrap();
        let banned = member(&users, Some("banned@example.com"), "banned").await;
        users.rows.lock().unwrap().last_mut().unwrap().1 = Some("old".into());
        users.suspend(&banned.id);
        let mailer = Arc::new(FakeMailer::default());
        let svc = PasswordResetService::new(
            users.clone(),
            FakeHasher,
            FakeCodes::default(),
            mailer.clone(),
        );
        for email in [
            "social@example.com",
            "gone@example.com",
            "banned@example.com",
            "nobody@example.com",
        ] {
            let email = Email::parse(email).unwrap();
            svc.request(&email).await.unwrap();
            assert!(matches!(
                svc.verify(&email, "C1").await.err(),
                Some(AppError::InvalidPasswordReset)
            ));
        }
        assert!(mailer.sent().is_empty());

        let email = Email::parse("kim@example.com").unwrap();
        svc.request(&email).await.unwrap();
        assert_eq!(
            mailer.sent(),
            vec![("kim@example.com".into(), "reset C1".into())]
        );
        let target = svc.verify(&email, " c1 ").await.ok().unwrap();
        assert_eq!(target.member_id, kim.id);
        let done = svc.finish(&email, "c1", &target, "new".into()).await;
        assert_eq!(done.unwrap().identities_removed, 0);
        assert!(
            matches!(
                svc.finish(&email, "C1", &target, "again".into()).await,
                Err(AppError::InvalidPasswordReset)
            ),
            "the code is spent"
        );

        // A code for a password that another change has replaced since.
        svc.request(&email).await.unwrap();
        let target = svc.verify(&email, "C1").await.ok().unwrap();
        users
            .update_password(&kim.id, "new", "other".into())
            .await
            .unwrap();
        assert!(matches!(
            svc.finish(&email, "C1", &target, "late".into()).await,
            Err(AppError::PasswordChangedMeanwhile)
        ));
    }

    #[tokio::test]
    async fn a_local_sign_in_links_once_to_an_active_member_without_a_password() {
        let users = FakeUsers::default();
        let social = member(&users, Some("social@example.com"), "social").await;
        let kim = member(&users, Some("kim@example.com"), "kim").await;
        users.rows.lock().unwrap()[1].1 = Some("old".into());
        let banned = member(&users, Some("banned@example.com"), "banned").await;
        users.suspend(&banned.id);
        let gone = member(&users, Some("gone@example.com"), "gone").await;
        users.withdraw(&gone.id).await.unwrap();
        let quiet = member(&users, None, "quiet").await;
        let mailer = Arc::new(FakeMailer::default());
        let svc = LocalLinkService::new(
            users.clone(),
            FakeHasher,
            FakeCodes::default(),
            mailer.clone(),
        );

        for (id, want) in [
            (&kim.id, "LocalAlreadyLinked"),
            (&banned.id, "NotFound"),
            (&gone.id, "NotFound"),
            (&quiet.id, "NoEmail"),
        ] {
            let err = svc.send_code(id).await.unwrap_err();
            assert!(format!("{err:?}").starts_with(want), "{id}: {err:?}");
        }
        assert!(mailer.sent().is_empty());
        assert!(matches!(
            LocalLinkService::<FakeUsers, FakeHasher, FakeCodes, Arc<FakeMailer>>::validate(
                "short"
            ),
            Err(AppError::Invalid(_))
        ));

        svc.send_code(&social.id).await.unwrap();
        assert_eq!(
            mailer.sent(),
            vec![("social@example.com".into(), "link C1".into())]
        );
        assert!(matches!(
            svc.check_code(&social.id, "C9").await,
            Err(AppError::InvalidLocalLinkCode)
        ));
        svc.check_code(&social.id, " c1 ").await.unwrap();
        let (email, locale) = svc.link(&social.id, "c1", "hash".into()).await.unwrap();
        assert_eq!(email.as_str(), "social@example.com");
        assert_eq!(users.rows.lock().unwrap()[0].1.as_deref(), Some("hash"));
        assert!(
            matches!(
                svc.link(&social.id, "C1", "again".into()).await,
                Err(AppError::LocalAlreadyLinked)
            ),
            "linked once"
        );
        svc.notify(&email, locale).await.unwrap();
        assert_eq!(mailer.sent().last().unwrap().1, "linked");
    }

    struct OneToken;

    impl VerificationTokens for OneToken {
        async fn issue(&self, _: &str) -> Result<TokenIssue, InfraError> {
            Ok(TokenIssue::Issued("t1".into()))
        }
        async fn owner(&self, _: &str) -> Result<Option<String>, InfraError> {
            unreachable!()
        }
        async fn drop_token(&self, _: &str) -> Result<(), InfraError> {
            unreachable!()
        }
    }

    fn speaks_english(users: &FakeUsers, id: &str) {
        let mut rows = users.rows.lock().unwrap();
        rows.iter_mut().find(|r| r.0.id == id).unwrap().0.locale = Locale::En;
    }

    #[tokio::test]
    async fn account_mail_is_in_the_language_of_the_member() {
        let users = FakeUsers::default();
        let gone = member(&users, Some("gone@example.com"), "gone").await;
        let kim = member(&users, Some("kim@example.com"), "kim").await;
        let social = member(&users, Some("social@example.com"), "social").await;
        for m in [&gone, &kim, &social] {
            speaks_english(&users, &m.id);
        }
        users.rows.lock().unwrap()[1].1 = Some("old".into());
        users.withdraw(&gone.id).await.unwrap();
        let mailer = Arc::new(FakeMailer::default());

        RecoveryService::new(
            users.clone(),
            FakeCodes::default(),
            mailer.clone(),
            std::time::Duration::from_secs(3600),
        )
        .request(&Email::parse("gone@example.com").unwrap())
        .await
        .unwrap();

        let reset = PasswordResetService::new(
            users.clone(),
            FakeHasher,
            FakeCodes::default(),
            mailer.clone(),
        );
        let email = Email::parse("kim@example.com").unwrap();
        reset.request(&email).await.unwrap();
        let target = reset.verify(&email, "C1").await.ok().unwrap();
        reset.notify(&email, target.locale).await.unwrap();

        let link = LocalLinkService::new(
            users.clone(),
            FakeHasher,
            FakeCodes::default(),
            mailer.clone(),
        );
        link.send_code(&social.id).await.unwrap();
        let (to, locale) = link.link(&social.id, "C1", "hash".into()).await.unwrap();
        link.notify(&to, locale).await.unwrap();

        let verification =
            EmailVerificationService::new(users.clone(), OneToken, mailer.clone(), "https://web");
        let mail = verification.prepare(&kim.id).await.unwrap();
        verification.send(&mail).await.unwrap();

        let texts: Vec<_> = mailer.sent().into_iter().map(|(_, text)| text).collect();
        assert_eq!(
            texts,
            [
                "en: code C1",
                "en: reset C1",
                "en: changed",
                "en: link C1",
                "en: linked",
                "en: https://web/verify-email#token=t1"
            ]
        );
    }

    struct DownMailer;

    impl Mailer for DownMailer {
        async fn send_recovery_code(
            &self,
            _: &Email,
            _: Locale,
            _: &str,
        ) -> Result<(), InfraError> {
            unreachable!()
        }
        async fn send_password_reset_code(
            &self,
            _: &Email,
            _: Locale,
            _: &str,
        ) -> Result<(), InfraError> {
            unreachable!()
        }
        async fn send_password_changed(&self, _: &Email, _: Locale) -> Result<(), InfraError> {
            unreachable!()
        }
        async fn send_local_link_code(
            &self,
            _: &Email,
            _: Locale,
            _: &str,
        ) -> Result<(), InfraError> {
            Err(InfraError("mail down".into()))
        }
        async fn send_local_linked(&self, _: &Email, _: Locale) -> Result<(), InfraError> {
            unreachable!()
        }
        async fn send_email_verification(
            &self,
            _: &Email,
            _: Locale,
            _: &str,
        ) -> Result<(), InfraError> {
            unreachable!()
        }
        async fn send_comment_notice(
            &self,
            _: &Email,
            _: Locale,
            _: &CommentNotice,
        ) -> Result<(), InfraError> {
            unreachable!()
        }
    }

    #[tokio::test]
    async fn an_unsent_local_link_code_is_dropped() {
        let users = FakeUsers::default();
        let social = member(&users, Some("social@example.com"), "social").await;
        let svc = LocalLinkService::new(users, FakeHasher, FakeCodes::default(), DownMailer);
        assert!(matches!(
            svc.send_code(&social.id).await,
            Err(AppError::Unavailable(_))
        ));
        assert!(matches!(
            svc.check_code(&social.id, "C1").await,
            Err(AppError::InvalidLocalLinkCode)
        ));
    }

    #[tokio::test]
    async fn no_local_link_without_a_live_code() {
        let users = FakeUsers::default();
        let social = member(&users, Some("social@example.com"), "social").await;
        let svc = LocalLinkService::new(
            users.clone(),
            FakeHasher,
            FakeCodes::default(),
            Arc::new(FakeMailer::default()),
        );
        assert!(matches!(
            svc.check_code(&social.id, "C1").await,
            Err(AppError::InvalidLocalLinkCode)
        ));
        assert!(matches!(
            svc.link(&social.id, "C1", "hash".into()).await,
            Err(AppError::InvalidLocalLinkCode)
        ));
        assert!(users.rows.lock().unwrap()[0].1.is_none());
    }

    #[tokio::test]
    async fn comment_notice_goes_to_the_author_email_with_names_and_link() {
        let users = FakeUsers::default();
        let author = member(&users, Some("author@example.com"), "author").await;
        let quiet = member(&users, None, "quiet").await;
        let banned = member(&users, Some("banned@example.com"), "banned").await;
        users.suspend(&banned.id);
        let commenter = member(&users, Some("c@example.com"), "commenter").await;
        let mailer = Arc::new(FakeMailer::default());
        let svc = MailService::new(users.clone(), mailer.clone(), "https://web.example/");

        svc.comment_notice(&event("e1", &author.id, &commenter.id))
            .await
            .unwrap();
        svc.comment_notice(&event("e2", &quiet.id, &commenter.id))
            .await
            .unwrap();
        svc.comment_notice(&event("e4", &banned.id, &commenter.id))
            .await
            .unwrap();
        users.withdraw(&commenter.id).await.unwrap();
        svc.comment_notice(&event("e3", &author.id, &commenter.id))
            .await
            .unwrap();
        assert_eq!(
            mailer.sent(),
            vec![
                (
                    "author@example.com".into(),
                    "author commenter https://web.example/posts/p%221".into()
                ),
                (
                    "author@example.com".into(),
                    "author 누군가 https://web.example/posts/p%221".into()
                ),
            ]
        );
    }

    #[tokio::test]
    async fn a_comment_is_told_in_the_language_of_the_author() {
        let users = FakeUsers::default();
        let author = member(&users, Some("author@example.com"), "author").await;
        let commenter = member(&users, None, "commenter").await;
        speaks_english(&users, &author.id);
        let mailer = Arc::new(FakeMailer::default());
        let mail = MailService::new(users.clone(), mailer.clone(), "https://web.example");
        let sender = Arc::new(FakeSender::default());
        let push = PushService::new(FakeSubs::default(), sender.clone(), users.clone());
        push.subscribe(&author.id, &push_sub("a")).await.unwrap();

        let comment = event("e1", &author.id, &commenter.id);
        mail.comment_notice(&comment).await.unwrap();
        push.comment_notice(&comment).await.unwrap();
        users.withdraw(&commenter.id).await.unwrap();
        mail.comment_notice(&comment).await.unwrap();
        push.comment_notice(&comment).await.unwrap();

        let mails: Vec<_> = mailer.sent().into_iter().map(|(_, text)| text).collect();
        assert_eq!(
            mails,
            [
                "en: author commenter https://web.example/posts/p%221",
                "en: author Someone https://web.example/posts/p%221"
            ]
        );
        let pushes: Vec<_> = sender
            .0
            .lock()
            .unwrap()
            .iter()
            .map(|s| s.1.clone())
            .collect();
        assert_eq!(
            pushes,
            [
                r#"{"body":"commenter left a comment.","title":"New comment","url":"/posts/p%221"}"#,
                r#"{"body":"Someone left a comment.","title":"New comment","url":"/posts/p%221"}"#
            ]
        );
    }

    /// Subscriptions as (member, subscription, active), in save order.
    #[derive(Default, Clone)]
    struct FakeSubs(Arc<Mutex<Vec<(String, PushSubscription, bool)>>>);

    impl PushSubscriptions for FakeSubs {
        async fn save(
            &self,
            user_id: &str,
            sub: &PushSubscription,
            keep: u64,
        ) -> Result<(), InfraError> {
            let mut rows = self.0.lock().unwrap();
            rows.retain(|(_, s, _)| s.endpoint != sub.endpoint);
            rows.push((user_id.into(), sub.clone(), true));
            let mine = rows.iter().filter(|(u, _, _)| u == user_id).count();
            let mut extra = mine.saturating_sub(usize::try_from(keep).unwrap());
            rows.retain(|(u, _, _)| {
                let drop = extra > 0 && u == user_id;
                if drop {
                    extra -= 1;
                }
                !drop
            });
            Ok(())
        }

        async fn deactivate(&self, user_id: &str, endpoint: &str) -> Result<(), InfraError> {
            for (u, s, active) in self.0.lock().unwrap().iter_mut() {
                if u == user_id && s.endpoint == endpoint {
                    *active = false;
                }
            }
            Ok(())
        }

        async fn deactivate_endpoint(&self, endpoint: &str) -> Result<(), InfraError> {
            for (_, s, active) in self.0.lock().unwrap().iter_mut() {
                if s.endpoint == endpoint {
                    *active = false;
                }
            }
            Ok(())
        }

        async fn active_for(
            &self,
            user_id: &str,
            limit: u64,
        ) -> Result<Vec<PushSubscription>, InfraError> {
            Ok(self
                .0
                .lock()
                .unwrap()
                .iter()
                .rev()
                .filter(|(u, _, active)| u == user_id && *active)
                .take(usize::try_from(limit).unwrap())
                .map(|(_, s, _)| s.clone())
                .collect())
        }
    }

    /// Answers by the endpoint's last path segment: `gone`, `down` or delivered.
    #[derive(Default)]
    struct FakeSender(Mutex<Vec<(String, String)>>);

    impl PushSender for Arc<FakeSender> {
        async fn send(
            &self,
            sub: &PushSubscription,
            payload: &[u8],
        ) -> Result<Delivery, InfraError> {
            self.0.lock().unwrap().push((
                sub.endpoint.clone(),
                String::from_utf8(payload.to_vec()).unwrap(),
            ));
            match sub.endpoint.rsplit('/').next() {
                Some("gone") => Ok(Delivery::Gone),
                Some("down") => Err(InfraError("push service down".into())),
                _ => Ok(Delivery::Delivered),
            }
        }
    }

    fn plain(_: Locale) -> PushNotice {
        PushNotice {
            title: "t".into(),
            body: "b".into(),
        }
    }

    fn push_sub(last: &str) -> PushSubscription {
        PushSubscription::parse(
            &format!("https://fcm.googleapis.com/fcm/send/{last}"),
            "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4",
            "BTBZMqHH6r4Tts7J_aSIgg",
        )
        .unwrap()
    }

    #[tokio::test]
    async fn push_reaches_active_subscriptions_and_drops_gone_ones() {
        let users = FakeUsers::default();
        let author = member(&users, None, "author").await;
        let commenter = member(&users, None, "commenter").await;
        let subs = FakeSubs::default();
        let sender = Arc::new(FakeSender::default());
        let svc = PushService::new(subs.clone(), sender.clone(), users.clone());

        for last in ["a", "gone", "down", "off"] {
            svc.subscribe(&author.id, &push_sub(last)).await.unwrap();
        }
        svc.unsubscribe(&author.id, "https://fcm.googleapis.com/fcm/send/off")
            .await
            .unwrap();
        // Another member cannot switch off the author's subscription.
        svc.unsubscribe(&commenter.id, "https://fcm.googleapis.com/fcm/send/a")
            .await
            .unwrap();

        let report = svc
            .comment_notice(&event("e1", &author.id, &commenter.id))
            .await
            .unwrap();
        assert_eq!(
            (report.delivered, report.gone, report.failed.len()),
            (1, 1, 1)
        );
        assert_eq!(
            sender.0.lock().unwrap()[0].1,
            r#"{"body":"commenter 님이 댓글을 남겼습니다.","title":"댓글이 달렸어요","url":"/posts/p%221"}"#
        );
        let again = svc.send_to(&author.id, plain, None).await.unwrap();
        assert_eq!((again.delivered, again.gone), (1, 0));

        // An endpoint subscribed again moves to the new member.
        svc.subscribe(&commenter.id, &push_sub("a")).await.unwrap();
        let none = svc.send_to(&author.id, plain, None).await.unwrap();
        assert_eq!(none.delivered, 0);

        svc.subscribe(&commenter.id, &push_sub("d")).await.unwrap();
        users.suspend(&commenter.id);
        let suspended = svc.send_to(&commenter.id, plain, None).await.unwrap();
        assert_eq!(suspended, PushReport::default());

        svc.subscribe(&author.id, &push_sub("b")).await.unwrap();
        users.withdraw(&author.id).await.unwrap();
        let withdrawn = svc.send_to(&author.id, plain, None).await.unwrap();
        assert_eq!(withdrawn, PushReport::default());
        assert!(matches!(
            svc.subscribe(&author.id, &push_sub("c")).await,
            Err(AppError::NotFound)
        ));
    }

    #[tokio::test]
    async fn one_send_reaches_at_most_the_latest_targets() {
        let users = FakeUsers::default();
        let author = member(&users, None, "author").await;
        let sender = Arc::new(FakeSender::default());
        let svc = PushService::new(FakeSubs::default(), sender.clone(), users);
        for i in 0..MAX_TARGETS + 2 {
            svc.subscribe(&author.id, &push_sub(&format!("s{i}")))
                .await
                .unwrap();
        }
        let report = svc.send_to(&author.id, plain, None).await.unwrap();
        assert_eq!(report.delivered as u64, MAX_TARGETS);
        assert!(
            !sender
                .0
                .lock()
                .unwrap()
                .iter()
                .any(|(e, _)| e.ends_with("/s0"))
        );
    }

    #[tokio::test]
    async fn a_member_keeps_at_most_the_latest_subscriptions() {
        let users = FakeUsers::default();
        let author = member(&users, None, "author").await;
        let subs = FakeSubs::default();
        let svc = PushService::new(subs.clone(), Arc::new(FakeSender::default()), users);
        for i in 0..MAX_SUBSCRIPTIONS + 3 {
            svc.subscribe(&author.id, &push_sub(&format!("s{i}")))
                .await
                .unwrap();
        }
        let rows = subs.0.lock().unwrap();
        assert_eq!(rows.len() as u64, MAX_SUBSCRIPTIONS);
        assert!(rows[0].1.endpoint.ends_with("/s3"));
    }
}
