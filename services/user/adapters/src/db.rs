//! SeaORM implementation of the persistence ports.
//!
//! Soft-delete rule: every query that loads members filters
//! `deleted_at IS NULL` through [`active`]. Keep new queries going through it.

use std::time::SystemTime;

use crate::events::member_changed;
use blueprint_db::audit::{self, NewAuditEntry};
use blueprint_db::outbox;
use blueprint_query::{Page, PageRequest};
use sea_orm::entity::prelude::*;
use sea_orm::sea_query::{ExprTrait, Func, OnConflict};
use sea_orm::{
    ActiveValue::Set, DatabaseConnection, DatabaseTransaction, QueryOrder, QuerySelect,
    TransactionTrait,
};
use time::OffsetDateTime;
use user_application::{
    AppError, Avatar, InfraError, Inserted, Linked, LocalLinked, NewTerms, NewTranslation, NewUser,
    NotificationRepository, OrphanedUpload, PasswordReset, PhotoSource, PublishedTerms,
    PushSubscription, PushSubscriptions, Restorable, SignInMethods, StoredTotp, TermsRepository,
    TermsTranslation, TotpState, Unlinked, UploadedPhotos, UserRepository,
};
use user_contracts::{MemberChanged, MemberStatus};
use user_domain::{
    ConsentAction, ConsentRecord, Email, Locale, Nickname, Notification, OAuthProvider, Role,
    Terms, TermsKind, User,
};

/// The `user_identities` provider of an email and password sign-in.
const LOCAL_PROVIDER: &str = "local";

pub mod users {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "users")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: String,
        pub email: Option<String>,
        pub password_hash: Option<String>,
        pub nickname: String,
        pub role: Option<String>,
        pub password_changed_at: Option<TimeDateTimeWithTimeZone>,
        pub email_verified_at: Option<TimeDateTimeWithTimeZone>,
        /// Sealed by the auth module; NULL while TOTP is off.
        pub totp_secret_enc: Option<String>,
        /// Version of the key that sealed `totp_secret_enc`.
        pub totp_key_version: Option<i16>,
        /// When TOTP was turned on; NULL means off.
        pub totp_enabled_at: Option<TimeDateTimeWithTimeZone>,
        /// Last accepted TOTP step; that step and earlier ones are refused.
        pub totp_last_used_step: Option<i64>,
        pub profile_version: i64,
        /// BCP 47 tag of the language of mail and push.
        pub locale: String,
        pub created_at: TimeDateTimeWithTimeZone,
        pub updated_at: TimeDateTimeWithTimeZone,
        /// Set by an administrator; NULL means not suspended.
        pub suspended_at: Option<TimeDateTimeWithTimeZone>,
        pub deleted_at: Option<TimeDateTimeWithTimeZone>,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

pub mod user_identities {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "user_identities")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub provider: String,
        #[sea_orm(primary_key, auto_increment = false)]
        pub provider_uid: String,
        pub user_id: String,
        pub created_at: TimeDateTimeWithTimeZone,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

/// A photo of a member, one row a source; `user_id` names a member without a constraint.
pub mod user_avatars {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "user_avatars")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub user_id: String,
        /// `UPLOAD`, or the provider as in `user_identities`.
        #[sea_orm(primary_key, auto_increment = false)]
        pub source: String,
        pub url: String,
        /// False while the file of an upload may not be stored.
        pub ready: bool,
        pub created_at: TimeDateTimeWithTimeZone,
        pub updated_at: TimeDateTimeWithTimeZone,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

pub mod notifications {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "notifications")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: String,
        pub user_id: String,
        pub kind: String,
        pub payload: String,
        pub created_at: TimeDateTimeWithTimeZone,
        pub read_at: Option<TimeDateTimeWithTimeZone>,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

pub mod terms {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "terms")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: String,
        pub kind: String,
        pub version: String,
        pub title: String,
        pub content: String,
        pub content_url: Option<String>,
        pub required: bool,
        pub effective_at: TimeDateTimeWithTimeZone,
        pub created_at: TimeDateTimeWithTimeZone,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

pub mod terms_consents {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "terms_consents")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: String,
        pub user_id: String,
        pub seq: i64,
        pub terms_id: String,
        pub action: String,
        pub occurred_at: TimeDateTimeWithTimeZone,
        /// Language of the text the member saw; `None` is the original.
        pub locale: Option<String>,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

pub mod terms_translations {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "terms_translations")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub terms_id: String,
        #[sea_orm(primary_key, auto_increment = false)]
        pub locale: String,
        pub title: String,
        pub content: String,
        pub created_at: TimeDateTimeWithTimeZone,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

pub mod mfa_recovery_codes {
    use sea_orm::entity::prelude::*;

    /// One single-use recovery code; only its SHA-256 is stored.
    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "mfa_recovery_codes")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub user_id: String,
        #[sea_orm(primary_key, auto_increment = false)]
        pub code_hash: String,
        pub used_at: Option<TimeDateTimeWithTimeZone>,
        pub created_at: TimeDateTimeWithTimeZone,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

pub mod push_subscriptions {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "push_subscriptions")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: String,
        pub user_id: String,
        pub endpoint: String,
        pub p256dh: String,
        pub auth: String,
        pub active: bool,
        pub created_at: TimeDateTimeWithTimeZone,
        pub updated_at: TimeDateTimeWithTimeZone,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

pub(crate) fn infra(e: DbErr) -> InfraError {
    InfraError(e.to_string())
}

/// Members that have not withdrawn.
/// Providers of identity rows; rows of a provider no longer supported are skipped.
fn providers(rows: Vec<user_identities::Model>) -> Vec<OAuthProvider> {
    rows.iter()
        .filter_map(|r| OAuthProvider::parse(&r.provider).ok())
        .collect()
}

fn active() -> Select<users::Entity> {
    users::Entity::find().filter(users::Column::DeletedAt.is_null())
}

/// A language this version does not know, left by a newer one, reads as the default.
fn stored_locale(raw: &str) -> Locale {
    Locale::parse(raw).unwrap_or_default()
}

fn to_user(m: users::Model) -> Result<User, InfraError> {
    let email = m
        .email
        .as_deref()
        .map(Email::parse)
        .transpose()
        .map_err(|e| InfraError(e.to_string()))?;
    let nickname = Nickname::parse(&m.nickname).map_err(|e| InfraError(e.to_string()))?;
    let role = m
        .role
        .as_deref()
        .map(Role::parse)
        .transpose()
        .map_err(|e| InfraError(e.to_string()))?;
    Ok(User {
        id: m.id,
        email,
        nickname,
        role,
        suspended: m.suspended_at.is_some(),
        locale: stored_locale(&m.locale),
    })
}

/// The stored TOTP of a row, when it is on.
fn stored_totp(m: &users::Model) -> Option<StoredTotp> {
    m.totp_enabled_at?;
    Some(StoredTotp {
        sealed: m.totp_secret_enc.clone()?,
        key_version: m.totp_key_version?,
    })
}

async fn insert_recovery_codes(
    txn: &sea_orm::DatabaseTransaction,
    user_id: &str,
    code_hashes: Vec<String>,
    now: OffsetDateTime,
) -> Result<(), InfraError> {
    if code_hashes.is_empty() {
        return Ok(());
    }
    mfa_recovery_codes::Entity::insert_many(code_hashes.into_iter().map(|code_hash| {
        mfa_recovery_codes::ActiveModel {
            user_id: Set(user_id.to_string()),
            code_hash: Set(code_hash),
            used_at: Set(None),
            created_at: Set(now),
        }
    }))
    .exec(txn)
    .await
    .map_err(infra)?;
    Ok(())
}

fn is_unique_violation(e: &DbErr) -> bool {
    matches!(e.sql_err(), Some(SqlErr::UniqueConstraintViolation(_)))
}

#[derive(Clone)]
pub struct SeaOrmUserRepository {
    db: DatabaseConnection,
}

impl SeaOrmUserRepository {
    pub fn new(db: DatabaseConnection) -> Self {
        Self { db }
    }
}

/// Inserts or replaces one photo of a member.
async fn save_photo(
    db: &impl ConnectionTrait,
    user_id: &str,
    source: &str,
    url: &str,
    ready: bool,
) -> Result<(), InfraError> {
    let now = blueprint_db::now();
    user_avatars::Entity::insert(user_avatars::ActiveModel {
        user_id: Set(user_id.to_string()),
        source: Set(source.to_string()),
        url: Set(url.to_string()),
        ready: Set(ready),
        created_at: Set(now),
        updated_at: Set(now),
    })
    .on_conflict(
        OnConflict::columns([user_avatars::Column::UserId, user_avatars::Column::Source])
            .update_columns([
                user_avatars::Column::Url,
                user_avatars::Column::Ready,
                user_avatars::Column::UpdatedAt,
            ])
            .to_owned(),
    )
    .exec_without_returning(db)
    .await
    .map_err(infra)?;
    Ok(())
}

async fn forget_photo(
    db: &impl ConnectionTrait,
    user_id: &str,
    source: &str,
) -> Result<(), InfraError> {
    user_avatars::Entity::delete_by_id((user_id.to_string(), source.to_string()))
        .exec(db)
        .await
        .map_err(infra)?;
    Ok(())
}

/// The photo shown for a member: the upload, or else that of the provider linked last.
async fn shown_photo(db: &impl ConnectionTrait, id: &str) -> Result<Option<Avatar>, DbErr> {
    let mut photos = user_avatars::Entity::find()
        .filter(user_avatars::Column::UserId.eq(id))
        .filter(user_avatars::Column::Ready.eq(true))
        .all(db)
        .await?;
    let mut take = |source: PhotoSource| {
        let at = photos.iter().position(|p| p.source == source.as_str())?;
        Some(Avatar {
            url: photos.swap_remove(at).url,
            source,
        })
    };
    if let Some(upload) = take(PhotoSource::Upload) {
        return Ok(Some(upload));
    }
    let linked = user_identities::Entity::find()
        .filter(user_identities::Column::UserId.eq(id))
        .order_by_desc(user_identities::Column::CreatedAt)
        .order_by_asc(user_identities::Column::Provider)
        .all(db)
        .await?;
    Ok(providers(linked)
        .into_iter()
        .find_map(|p| take(PhotoSource::Provider(p))))
}

/// Locks the member's row, as every change of what others see of a member does.
async fn lock_member(txn: &DatabaseTransaction, id: &str) -> Result<(), InfraError> {
    users::Entity::find_by_id(id)
        .lock_exclusive()
        .one(txn)
        .await
        .map_err(infra)?;
    Ok(())
}

/// Records the member's snapshot if the photo shown is no longer `before`.
async fn record_photo_change(
    txn: &DatabaseTransaction,
    id: &str,
    before: Option<Avatar>,
) -> Result<(), InfraError> {
    if shown_photo(txn, id).await.map_err(infra)? != before {
        record_change(txn, id).await.map_err(infra)?;
    }
    Ok(())
}

/// Photos whose member's row is gone.
fn no_owner() -> sea_orm::sea_query::SimpleExpr {
    let owner = sea_orm::sea_query::Query::select()
        .expr(Expr::value(1))
        .from(users::Entity)
        .and_where(
            Expr::col((users::Entity, users::Column::Id))
                .equals((user_avatars::Entity, user_avatars::Column::UserId)),
        )
        .to_owned();
    Expr::exists(owner).not()
}

impl UploadedPhotos for SeaOrmUserRepository {
    async fn forget_orphaned_links(&self) -> Result<(), InfraError> {
        user_avatars::Entity::delete_many()
            .filter(user_avatars::Column::Source.ne(PhotoSource::Upload.as_str()))
            .filter(no_owner())
            .exec(&self.db)
            .await
            .map_err(infra)?;
        Ok(())
    }

    async fn upload_url(&self, user_id: &str) -> Result<Option<String>, InfraError> {
        let upload = PhotoSource::Upload.as_str().to_string();
        let row = user_avatars::Entity::find_by_id((user_id.to_string(), upload))
            .one(&self.db)
            .await
            .map_err(infra)?;
        Ok(row.map(|r| r.url))
    }

    async fn begin_upload(&self, user_id: &str, url: &str) -> Result<(), InfraError> {
        save_photo(&self.db, user_id, PhotoSource::Upload.as_str(), url, false).await
    }

    async fn finish_upload(&self, user_id: &str, url: &str) -> Result<(), InfraError> {
        let txn = self.db.begin().await.map_err(infra)?;
        lock_member(&txn, user_id).await?;
        let before = shown_photo(&txn, user_id).await.map_err(infra)?;
        save_photo(&txn, user_id, PhotoSource::Upload.as_str(), url, true).await?;
        record_photo_change(&txn, user_id, before).await?;
        txn.commit().await.map_err(infra)
    }

    async fn hide_upload(&self, user_id: &str) -> Result<(), InfraError> {
        let txn = self.db.begin().await.map_err(infra)?;
        lock_member(&txn, user_id).await?;
        let before = shown_photo(&txn, user_id).await.map_err(infra)?;
        user_avatars::Entity::update_many()
            .col_expr(user_avatars::Column::Ready, Expr::value(false))
            .filter(user_avatars::Column::UserId.eq(user_id))
            .filter(user_avatars::Column::Source.eq(PhotoSource::Upload.as_str()))
            .exec(&txn)
            .await
            .map_err(infra)?;
        record_photo_change(&txn, user_id, before).await?;
        txn.commit().await.map_err(infra)
    }

    async fn forget_upload(&self, user_id: &str) -> Result<(), InfraError> {
        forget_photo(&self.db, user_id, PhotoSource::Upload.as_str()).await
    }

    async fn orphaned_uploads(
        &self,
        after: Option<&str>,
        limit: u64,
    ) -> Result<Vec<OrphanedUpload>, InfraError> {
        let mut orphans = user_avatars::Entity::find()
            .filter(user_avatars::Column::Source.eq(PhotoSource::Upload.as_str()))
            .filter(no_owner());
        if let Some(after) = after {
            orphans = orphans.filter(user_avatars::Column::UserId.gt(after));
        }
        let rows = orphans
            .order_by_asc(user_avatars::Column::UserId)
            .limit(limit)
            .all(&self.db)
            .await
            .map_err(infra)?;
        Ok(rows
            .into_iter()
            .map(|r| OrphanedUpload {
                user_id: r.user_id,
                url: r.url,
            })
            .collect())
    }
}

impl UserRepository for SeaOrmUserRepository {
    async fn insert(&self, user: NewUser) -> Result<Inserted, InfraError> {
        let now = blueprint_db::now();
        let id = uuid::Uuid::now_v7().to_string();
        let model = users::ActiveModel {
            id: Set(id.clone()),
            email: Set(user.email.as_ref().map(|e| e.as_str().to_string())),
            password_hash: Set(user.password_hash),
            nickname: Set(user.nickname.as_str().to_string()),
            role: Set(user.role.map(|r| r.as_str().to_string())),
            password_changed_at: Set(None),
            email_verified_at: Set(user.email_verified.then_some(now)),
            totp_secret_enc: Set(None),
            totp_key_version: Set(None),
            totp_enabled_at: Set(None),
            totp_last_used_step: Set(None),
            profile_version: Set(0),
            locale: Set(user.locale.as_str().to_string()),
            created_at: Set(now),
            updated_at: Set(now),
            suspended_at: Set(None),
            deleted_at: Set(None),
        };
        let txn = self.db.begin().await.map_err(infra)?;
        let created = match model.insert(&txn).await {
            Ok(m) => m,
            Err(e) if is_unique_violation(&e) => return Ok(Inserted::EmailTaken),
            Err(e) => return Err(infra(e)),
        };
        if let Some((provider, provider_uid)) = user.identity {
            let link = user_identities::ActiveModel {
                provider: Set(provider.as_str().to_string()),
                provider_uid: Set(provider_uid),
                user_id: Set(id.clone()),
                created_at: Set(now),
            }
            .insert(&txn)
            .await;
            match link {
                Ok(_) => {}
                // Dropping `txn` rolls the member back as well.
                Err(e) if is_unique_violation(&e) => return Ok(Inserted::IdentityTaken),
                Err(e) => return Err(infra(e)),
            }
        }
        let consents = user
            .agreed_terms
            .into_iter()
            .map(|(terms_id, locale)| (terms_id, ConsentAction::Agreed, locale))
            .collect();
        append_consents(&txn, &id, 0, consents, now)
            .await
            .map_err(infra)?;
        changed(record_change(&txn, &id).await.map_err(infra)?, &id)?;
        txn.commit().await.map_err(infra)?;
        Ok(Inserted::Created(to_user(created)?))
    }

    async fn find_active_by_id(&self, id: &str) -> Result<Option<User>, InfraError> {
        active()
            .filter(users::Column::Id.eq(id))
            .one(&self.db)
            .await
            .map_err(infra)?
            .map(to_user)
            .transpose()
    }

    async fn any_active_admin(&self) -> Result<bool, InfraError> {
        let admin = active()
            .filter(users::Column::Role.eq(Role::Admin.as_str()))
            .filter(users::Column::SuspendedAt.is_null())
            .one(&self.db)
            .await
            .map_err(infra)?;
        Ok(admin.is_some())
    }

    async fn any_user(&self) -> Result<bool, InfraError> {
        let row = users::Entity::find().one(&self.db).await.map_err(infra)?;
        Ok(row.is_some())
    }

    async fn find_active_credentials(
        &self,
        email: &Email,
    ) -> Result<Option<(User, Option<String>)>, InfraError> {
        let Some(m) = active()
            .filter(users::Column::Email.eq(email.as_str()))
            .one(&self.db)
            .await
            .map_err(infra)?
        else {
            return Ok(None);
        };
        let hash = m.password_hash.clone();
        Ok(Some((to_user(m)?, hash)))
    }

    async fn find_active_by_identity(
        &self,
        provider: OAuthProvider,
        provider_uid: &str,
    ) -> Result<Option<User>, InfraError> {
        let Some(identity) = user_identities::Entity::find_by_id((
            provider.as_str().to_string(),
            provider_uid.to_string(),
        ))
        .one(&self.db)
        .await
        .map_err(infra)?
        else {
            return Ok(None);
        };
        self.find_active_by_id(&identity.user_id).await
    }

    async fn sign_in_methods(&self, id: &str) -> Result<Option<SignInMethods>, InfraError> {
        let Some(m) = active()
            .filter(users::Column::Id.eq(id))
            .one(&self.db)
            .await
            .map_err(infra)?
        else {
            return Ok(None);
        };
        let rows = user_identities::Entity::find()
            .filter(user_identities::Column::UserId.eq(id))
            .order_by_asc(user_identities::Column::Provider)
            .all(&self.db)
            .await
            .map_err(infra)?;
        Ok(Some(SignInMethods {
            password: m.password_hash.is_some(),
            email_verified: m.email_verified_at.is_some(),
            providers: providers(rows),
        }))
    }

    async fn avatar(&self, id: &str) -> Result<Option<Avatar>, InfraError> {
        shown_photo(&self.db, id).await.map_err(infra)
    }

    async fn keep_provider_photo(
        &self,
        id: &str,
        provider: OAuthProvider,
        provider_uid: &str,
        url: Option<&str>,
    ) -> Result<(), InfraError> {
        let source = provider.as_str();
        let kept = user_avatars::Entity::find_by_id((id.to_string(), source.to_string()))
            .one(&self.db)
            .await
            .map_err(infra)?;
        if kept.as_ref().map(|k| k.url.as_str()) == url {
            return Ok(());
        }
        let txn = self.db.begin().await.map_err(infra)?;
        // The same lock as unlinking, which removes the photo with the identity.
        let member = active()
            .filter(users::Column::Id.eq(id))
            .lock_exclusive()
            .one(&txn)
            .await
            .map_err(infra)?;
        let identity =
            user_identities::Entity::find_by_id((source.to_string(), provider_uid.to_string()))
                .one(&txn)
                .await
                .map_err(infra)?;
        if member.is_none() || identity.is_none_or(|i| i.user_id != id) {
            return Ok(());
        }
        let before = shown_photo(&txn, id).await.map_err(infra)?;
        match url {
            Some(url) => save_photo(&txn, id, source, url, true).await?,
            None => forget_photo(&txn, id, source).await?,
        }
        record_photo_change(&txn, id, before).await?;
        txn.commit().await.map_err(infra)
    }

    async fn link_identity(
        &self,
        id: &str,
        provider: OAuthProvider,
        provider_uid: &str,
        verifies_email: bool,
    ) -> Result<Linked, InfraError> {
        let now = blueprint_db::now();
        let txn = self.db.begin().await.map_err(infra)?;
        // The member row is the lock for its sign-in methods; unlinking takes it too.
        let member = active()
            .filter(users::Column::Id.eq(id))
            .lock_exclusive()
            .one(&txn)
            .await
            .map_err(infra)?
            .ok_or_else(|| InfraError(format!("member {id} is not active")))?;
        let existing = user_identities::Entity::find_by_id((
            provider.as_str().to_string(),
            provider_uid.to_string(),
        ))
        .one(&txn)
        .await
        .map_err(infra)?;
        match existing {
            Some(row) if row.user_id != id => return Ok(Linked::TakenByOther),
            Some(_) => {}
            None => {
                let same_provider = user_identities::Entity::find()
                    .filter(user_identities::Column::UserId.eq(id))
                    .filter(user_identities::Column::Provider.eq(provider.as_str()))
                    .one(&txn)
                    .await
                    .map_err(infra)?;
                if same_provider.is_some() {
                    return Ok(Linked::ProviderInUse);
                }
                let link = user_identities::ActiveModel {
                    provider: Set(provider.as_str().to_string()),
                    provider_uid: Set(provider_uid.to_string()),
                    user_id: Set(id.to_string()),
                    created_at: Set(now),
                }
                .insert(&txn)
                .await;
                match link {
                    Ok(_) => {}
                    Err(e) if is_unique_violation(&e) => return Ok(Linked::TakenByOther),
                    Err(e) => return Err(infra(e)),
                }
            }
        }
        if verifies_email && member.email_verified_at.is_none() {
            let mut verified: users::ActiveModel = member.into();
            verified.email_verified_at = Set(Some(now));
            verified.update(&txn).await.map_err(infra)?;
        }
        txn.commit().await.map_err(infra)?;
        Ok(Linked::Linked)
    }

    async fn unlink_identity(
        &self,
        id: &str,
        provider: OAuthProvider,
    ) -> Result<Unlinked, InfraError> {
        let txn = self.db.begin().await.map_err(infra)?;
        let Some(member) = active()
            .filter(users::Column::Id.eq(id))
            .lock_exclusive()
            .one(&txn)
            .await
            .map_err(infra)?
        else {
            return Ok(Unlinked::NotLinked);
        };
        let rows = user_identities::Entity::find()
            .filter(user_identities::Column::UserId.eq(id))
            .all(&txn)
            .await
            .map_err(infra)?;
        let Some(target) = rows.iter().find(|r| r.provider == provider.as_str()) else {
            return Ok(Unlinked::NotLinked);
        };
        if member.password_hash.is_none() && rows.len() == 1 {
            return Ok(Unlinked::LastMethod);
        }
        let before = shown_photo(&txn, id).await.map_err(infra)?;
        user_identities::Entity::delete_by_id((
            target.provider.clone(),
            target.provider_uid.clone(),
        ))
        .exec(&txn)
        .await
        .map_err(infra)?;
        forget_photo(&txn, id, provider.as_str()).await?;
        record_photo_change(&txn, id, before).await?;
        txn.commit().await.map_err(infra)?;
        Ok(Unlinked::Removed)
    }

    async fn find_active_totp(&self, id: &str) -> Result<Option<(User, TotpState)>, InfraError> {
        let Some(m) = active()
            .filter(users::Column::Id.eq(id))
            .one(&self.db)
            .await
            .map_err(infra)?
        else {
            return Ok(None);
        };
        let totp = stored_totp(&m);
        let recovery_codes_left = if totp.is_some() {
            mfa_recovery_codes::Entity::find()
                .filter(mfa_recovery_codes::Column::UserId.eq(id))
                .filter(mfa_recovery_codes::Column::UsedAt.is_null())
                .count(&self.db)
                .await
                .map_err(infra)?
        } else {
            0
        };
        Ok(Some((
            to_user(m)?,
            TotpState {
                totp,
                recovery_codes_left: u32::try_from(recovery_codes_left).unwrap_or(u32::MAX),
            },
        )))
    }

    async fn enable_totp(
        &self,
        id: &str,
        totp: StoredTotp,
        step: i64,
        code_hashes: Vec<String>,
    ) -> Result<bool, InfraError> {
        let now = blueprint_db::now();
        let txn = self.db.begin().await.map_err(infra)?;
        let res = users::Entity::update_many()
            .col_expr(users::Column::TotpSecretEnc, Expr::value(totp.sealed))
            .col_expr(users::Column::TotpKeyVersion, Expr::value(totp.key_version))
            .col_expr(users::Column::TotpEnabledAt, Expr::value(now))
            .col_expr(users::Column::TotpLastUsedStep, Expr::value(step))
            .col_expr(users::Column::UpdatedAt, Expr::value(now))
            .filter(users::Column::Id.eq(id))
            .filter(users::Column::DeletedAt.is_null())
            .filter(users::Column::TotpEnabledAt.is_null())
            .exec(&txn)
            .await
            .map_err(infra)?;
        if res.rows_affected != 1 {
            return Ok(false);
        }
        insert_recovery_codes(&txn, id, code_hashes, now).await?;
        txn.commit().await.map_err(infra)?;
        Ok(true)
    }

    async fn disable_totp(&self, id: &str) -> Result<bool, InfraError> {
        let txn = self.db.begin().await.map_err(infra)?;
        let res = users::Entity::update_many()
            .col_expr(
                users::Column::TotpSecretEnc,
                Expr::value(Option::<String>::None),
            )
            .col_expr(
                users::Column::TotpKeyVersion,
                Expr::value(Option::<i16>::None),
            )
            .col_expr(
                users::Column::TotpEnabledAt,
                Expr::value(Option::<OffsetDateTime>::None),
            )
            .col_expr(
                users::Column::TotpLastUsedStep,
                Expr::value(Option::<i64>::None),
            )
            .col_expr(users::Column::UpdatedAt, Expr::value(blueprint_db::now()))
            .filter(users::Column::Id.eq(id))
            .filter(users::Column::DeletedAt.is_null())
            .filter(users::Column::TotpEnabledAt.is_not_null())
            .exec(&txn)
            .await
            .map_err(infra)?;
        if res.rows_affected != 1 {
            return Ok(false);
        }
        mfa_recovery_codes::Entity::delete_many()
            .filter(mfa_recovery_codes::Column::UserId.eq(id))
            .exec(&txn)
            .await
            .map_err(infra)?;
        txn.commit().await.map_err(infra)?;
        Ok(true)
    }

    async fn spend_totp_step(&self, id: &str, step: i64) -> Result<bool, InfraError> {
        // One conditional UPDATE: of two requests with the same code, only one changes the row.
        let res = users::Entity::update_many()
            .col_expr(users::Column::TotpLastUsedStep, Expr::value(step))
            .filter(users::Column::Id.eq(id))
            .filter(users::Column::DeletedAt.is_null())
            .filter(users::Column::TotpEnabledAt.is_not_null())
            .filter(
                users::Column::TotpLastUsedStep
                    .is_null()
                    .or(users::Column::TotpLastUsedStep.lt(step)),
            )
            .exec(&self.db)
            .await
            .map_err(infra)?;
        Ok(res.rows_affected == 1)
    }

    async fn spend_recovery_code(&self, id: &str, code_hash: &str) -> Result<bool, InfraError> {
        let res = mfa_recovery_codes::Entity::update_many()
            .col_expr(
                mfa_recovery_codes::Column::UsedAt,
                Expr::value(blueprint_db::now()),
            )
            .filter(mfa_recovery_codes::Column::UserId.eq(id))
            .filter(mfa_recovery_codes::Column::CodeHash.eq(code_hash))
            .filter(mfa_recovery_codes::Column::UsedAt.is_null())
            .exec(&self.db)
            .await
            .map_err(infra)?;
        Ok(res.rows_affected == 1)
    }

    async fn replace_recovery_codes(
        &self,
        id: &str,
        code_hashes: Vec<String>,
    ) -> Result<bool, InfraError> {
        let txn = self.db.begin().await.map_err(infra)?;
        let on = active()
            .filter(users::Column::Id.eq(id))
            .filter(users::Column::TotpEnabledAt.is_not_null())
            .lock_exclusive()
            .one(&txn)
            .await
            .map_err(infra)?
            .is_some();
        if !on {
            return Ok(false);
        }
        mfa_recovery_codes::Entity::delete_many()
            .filter(mfa_recovery_codes::Column::UserId.eq(id))
            .exec(&txn)
            .await
            .map_err(infra)?;
        insert_recovery_codes(&txn, id, code_hashes, blueprint_db::now()).await?;
        txn.commit().await.map_err(infra)?;
        Ok(true)
    }

    async fn totp_sealed_with_other_keys(
        &self,
        key_version: i16,
        after: Option<&str>,
        limit: u64,
    ) -> Result<Vec<(String, StoredTotp)>, InfraError> {
        let mut query = users::Entity::find()
            .filter(users::Column::TotpEnabledAt.is_not_null())
            .filter(users::Column::TotpKeyVersion.ne(key_version));
        if let Some(after) = after {
            query = query.filter(users::Column::Id.gt(after));
        }
        let rows = query
            .order_by_asc(users::Column::Id)
            .limit(limit)
            .all(&self.db)
            .await
            .map_err(infra)?;
        Ok(rows
            .into_iter()
            .filter_map(|m| stored_totp(&m).map(|t| (m.id, t)))
            .collect())
    }

    async fn reseal_totp(
        &self,
        id: &str,
        old: &StoredTotp,
        new: StoredTotp,
    ) -> Result<bool, InfraError> {
        let res = users::Entity::update_many()
            .col_expr(users::Column::TotpSecretEnc, Expr::value(new.sealed))
            .col_expr(users::Column::TotpKeyVersion, Expr::value(new.key_version))
            .col_expr(users::Column::UpdatedAt, Expr::value(blueprint_db::now()))
            .filter(users::Column::Id.eq(id))
            .filter(users::Column::TotpSecretEnc.eq(old.sealed.as_str()))
            .filter(users::Column::TotpKeyVersion.eq(old.key_version))
            .exec(&self.db)
            .await
            .map_err(infra)?;
        Ok(res.rows_affected == 1)
    }

    async fn find_active_password(&self, id: &str) -> Result<Option<Option<String>>, InfraError> {
        Ok(active()
            .filter(users::Column::Id.eq(id))
            .one(&self.db)
            .await
            .map_err(infra)?
            .map(|m| m.password_hash))
    }

    async fn update_password(
        &self,
        id: &str,
        old_hash: &str,
        new_hash: String,
    ) -> Result<bool, InfraError> {
        let now = blueprint_db::now();
        let res = users::Entity::update_many()
            .col_expr(users::Column::PasswordHash, Expr::value(Some(new_hash)))
            .filter(users::Column::PasswordHash.eq(old_hash))
            .col_expr(users::Column::PasswordChangedAt, Expr::value(Some(now)))
            .col_expr(users::Column::UpdatedAt, Expr::value(now))
            .filter(users::Column::Id.eq(id))
            .filter(users::Column::DeletedAt.is_null())
            .exec(&self.db)
            .await
            .map_err(infra)?;
        Ok(res.rows_affected == 1)
    }

    async fn reset_password(
        &self,
        id: &str,
        old_hash: &str,
        new_hash: String,
    ) -> Result<Option<PasswordReset>, InfraError> {
        let now = blueprint_db::now();
        let txn = self.db.begin().await.map_err(infra)?;
        // The same lock as linking and unlinking a provider.
        let Some(member) = active()
            .filter(users::Column::Id.eq(id))
            .filter(users::Column::PasswordHash.eq(old_hash))
            .filter(users::Column::SuspendedAt.is_null())
            .lock_exclusive()
            .one(&txn)
            .await
            .map_err(infra)?
        else {
            return Ok(None);
        };
        let unverified = member.email_verified_at.is_none();
        let before = shown_photo(&txn, id).await.map_err(infra)?;
        let identities_removed = if unverified {
            user_avatars::Entity::delete_many()
                .filter(user_avatars::Column::UserId.eq(id))
                .filter(user_avatars::Column::Source.ne(PhotoSource::Upload.as_str()))
                .exec(&txn)
                .await
                .map_err(infra)?;
            user_identities::Entity::delete_many()
                .filter(user_identities::Column::UserId.eq(id))
                // The row a password sign-in has, which is no provider link.
                .filter(user_identities::Column::Provider.ne(LOCAL_PROVIDER))
                .exec(&txn)
                .await
                .map_err(infra)?
                .rows_affected
        } else {
            0
        };
        let mut changed: users::ActiveModel = member.into();
        changed.password_hash = Set(Some(new_hash));
        changed.password_changed_at = Set(Some(now));
        changed.updated_at = Set(now);
        if unverified {
            changed.email_verified_at = Set(Some(now));
        }
        changed.update(&txn).await.map_err(infra)?;
        record_photo_change(&txn, id, before).await?;
        txn.commit().await.map_err(infra)?;
        Ok(Some(PasswordReset { identities_removed }))
    }

    async fn link_password(&self, id: &str, hash: String) -> Result<LocalLinked, InfraError> {
        let now = blueprint_db::now();
        let txn = self.db.begin().await.map_err(infra)?;
        // The same lock as linking and unlinking a provider.
        let Some(member) = active()
            .filter(users::Column::Id.eq(id))
            .filter(users::Column::SuspendedAt.is_null())
            .lock_exclusive()
            .one(&txn)
            .await
            .map_err(infra)?
        else {
            return Ok(LocalLinked::NotFound);
        };
        if member.password_hash.is_some() {
            return Ok(LocalLinked::AlreadyLinked);
        }
        let local = user_identities::Entity::find()
            .filter(user_identities::Column::UserId.eq(id))
            .filter(user_identities::Column::Provider.eq(LOCAL_PROVIDER))
            .one(&txn)
            .await
            .map_err(infra)?;
        if local.is_none() {
            user_identities::ActiveModel {
                provider: Set(LOCAL_PROVIDER.into()),
                provider_uid: Set(id.to_string()),
                user_id: Set(id.to_string()),
                created_at: Set(now),
            }
            .insert(&txn)
            .await
            .map_err(infra)?;
        }
        let unverified = member.email_verified_at.is_none();
        let mut changed: users::ActiveModel = member.into();
        changed.password_hash = Set(Some(hash));
        changed.password_changed_at = Set(Some(now));
        changed.updated_at = Set(now);
        if unverified {
            changed.email_verified_at = Set(Some(now));
        }
        changed.update(&txn).await.map_err(infra)?;
        txn.commit().await.map_err(infra)?;
        Ok(LocalLinked::Linked)
    }

    async fn verify_email(&self, id: &str) -> Result<bool, InfraError> {
        let now = blueprint_db::now();
        let verified_at =
            Func::coalesce([Expr::col(users::Column::EmailVerifiedAt), Expr::value(now)]);
        let res = users::Entity::update_many()
            .col_expr(users::Column::EmailVerifiedAt, verified_at.into())
            .col_expr(users::Column::UpdatedAt, Expr::value(now))
            .filter(users::Column::Id.eq(id))
            .filter(users::Column::DeletedAt.is_null())
            .exec(&self.db)
            .await
            .map_err(infra)?;
        Ok(res.rows_affected == 1)
    }

    async fn update_profile(
        &self,
        id: &str,
        nickname: Option<&Nickname>,
        locale: Option<Locale>,
    ) -> Result<Option<User>, InfraError> {
        let txn = self.db.begin().await.map_err(infra)?;
        let mut update = users::Entity::update_many()
            .col_expr(users::Column::UpdatedAt, Expr::value(blueprint_db::now()))
            .filter(users::Column::Id.eq(id))
            .filter(users::Column::DeletedAt.is_null());
        if let Some(nickname) = nickname {
            update = update.col_expr(users::Column::Nickname, Expr::value(nickname.as_str()));
        }
        if let Some(locale) = locale {
            update = update.col_expr(users::Column::Locale, Expr::value(locale.as_str()));
        }
        let res = update.exec(&txn).await.map_err(infra)?;
        if res.rows_affected != 1 {
            return Ok(None);
        }
        let member = if nickname.is_some() {
            Some(changed(record_change(&txn, id).await.map_err(infra)?, id)?)
        } else {
            active()
                .filter(users::Column::Id.eq(id))
                .one(&txn)
                .await
                .map_err(infra)?
        };
        txn.commit().await.map_err(infra)?;
        member.map(to_user).transpose()
    }

    async fn republish_after(
        &self,
        after: Option<&str>,
        limit: u64,
    ) -> Result<Option<String>, InfraError> {
        let mut select = users::Entity::find()
            .select_only()
            .column(users::Column::Id)
            .order_by_asc(users::Column::Id)
            .limit(limit);
        if let Some(after) = after {
            select = select.filter(users::Column::Id.gt(after));
        }
        let ids: Vec<String> = select.into_tuple().all(&self.db).await.map_err(infra)?;
        // One transaction each: on MySQL the first read fixes what the rest of a transaction sees.
        // Skips a member a concurrent purge deleted; its deleted event is out.
        for id in &ids {
            let txn = self.db.begin().await.map_err(infra)?;
            record_change(&txn, id).await.map_err(infra)?;
            txn.commit().await.map_err(infra)?;
        }
        Ok(ids.last().cloned())
    }

    async fn withdraw(&self, id: &str) -> Result<bool, InfraError> {
        let txn = self.db.begin().await.map_err(infra)?;
        if !withdraw(&txn, id).await? {
            return Ok(false);
        }
        txn.commit().await.map_err(infra)?;
        Ok(true)
    }

    async fn restore(&self, id: &str, since: SystemTime) -> Result<bool, InfraError> {
        let since = blueprint_db::truncate(OffsetDateTime::from(since));
        let txn = self.db.begin().await.map_err(infra)?;
        let res = users::Entity::update_many()
            .col_expr(users::Column::UpdatedAt, Expr::value(blueprint_db::now()))
            .col_expr(
                users::Column::DeletedAt,
                Expr::value(Option::<OffsetDateTime>::None),
            )
            .filter(users::Column::Id.eq(id))
            .filter(users::Column::DeletedAt.gte(since))
            .filter(users::Column::SuspendedAt.is_null())
            .exec(&txn)
            .await
            .map_err(infra)?;
        commit_if_changed(txn, id, res.rows_affected).await
    }

    async fn find_withdrawn_since(
        &self,
        email: &Email,
        since: SystemTime,
    ) -> Result<Option<Restorable>, InfraError> {
        let since = blueprint_db::truncate(OffsetDateTime::from(since));
        let found: Option<(String, String)> = users::Entity::find()
            .select_only()
            .column(users::Column::Id)
            .column(users::Column::Locale)
            .filter(users::Column::Email.eq(email.as_str()))
            .filter(users::Column::DeletedAt.gte(since))
            .filter(users::Column::SuspendedAt.is_null())
            .into_tuple()
            .one(&self.db)
            .await
            .map_err(infra)?;
        Ok(found.map(|(member_id, locale)| Restorable {
            member_id,
            locale: stored_locale(&locale),
        }))
    }

    async fn purge_withdrawn_before(
        &self,
        cutoff: SystemTime,
        limit: u64,
    ) -> Result<u64, InfraError> {
        let cutoff = blueprint_db::truncate(OffsetDateTime::from(cutoff));
        // Oldest withdrawals first, then locked in id order, the order every
        // other multi-member change locks in, so the two cannot deadlock.
        let candidates: Vec<String> = users::Entity::find()
            .select_only()
            .column(users::Column::Id)
            .filter(users::Column::DeletedAt.lt(cutoff))
            .order_by_asc(users::Column::DeletedAt)
            .limit(limit)
            .into_tuple()
            .all(&self.db)
            .await
            .map_err(infra)?;
        if candidates.is_empty() {
            return Ok(0);
        }
        let txn = self.db.begin().await.map_err(infra)?;
        // FOR UPDATE reads current rows and makes a racing restore wait; SQLite
        // has one writer, so a restore there fails this transaction instead.
        let purged: Vec<(String, i64)> = users::Entity::find()
            .select_only()
            .column(users::Column::Id)
            .column(users::Column::ProfileVersion)
            .filter(users::Column::Id.is_in(candidates))
            .filter(users::Column::DeletedAt.lt(cutoff))
            .order_by_asc(users::Column::Id)
            .lock_exclusive()
            .into_tuple()
            .all(&txn)
            .await
            .map_err(infra)?;
        if purged.is_empty() {
            return Ok(0);
        }
        let events = purged
            .iter()
            .map(|(id, version)| {
                member_changed(MemberChanged {
                    user_id: id.clone(),
                    nickname: None,
                    avatar_url: None,
                    status: MemberStatus::Deleted,
                    version: version + 1,
                })
            })
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| InfraError(e.to_string()))?;
        outbox::append_all(&txn, events).await.map_err(infra)?;
        let ids: Vec<String> = purged.into_iter().map(|(id, _)| id).collect();
        // Explicit child deletes: SQLite enforces ON DELETE CASCADE only with
        // PRAGMA foreign_keys=ON.
        notifications::Entity::delete_many()
            .filter(notifications::Column::UserId.is_in(ids.clone()))
            .exec(&txn)
            .await
            .map_err(infra)?;
        push_subscriptions::Entity::delete_many()
            .filter(push_subscriptions::Column::UserId.is_in(ids.clone()))
            .exec(&txn)
            .await
            .map_err(infra)?;
        terms_consents::Entity::delete_many()
            .filter(terms_consents::Column::UserId.is_in(ids.clone()))
            .exec(&txn)
            .await
            .map_err(infra)?;
        user_identities::Entity::delete_many()
            .filter(user_identities::Column::UserId.is_in(ids.clone()))
            .exec(&txn)
            .await
            .map_err(infra)?;
        // An upload's row leads to its file; the sweep deletes both.
        user_avatars::Entity::delete_many()
            .filter(user_avatars::Column::UserId.is_in(ids.clone()))
            .filter(user_avatars::Column::Source.ne(PhotoSource::Upload.as_str()))
            .exec(&txn)
            .await
            .map_err(infra)?;
        let res = users::Entity::delete_many()
            .filter(users::Column::Id.is_in(ids))
            .filter(users::Column::DeletedAt.lt(cutoff))
            .exec(&txn)
            .await
            .map_err(infra)?;
        txn.commit().await.map_err(infra)?;
        Ok(res.rows_affected)
    }
}

/// Withdraws an active member on `conn` and records the event. Returns false
/// if the member is not active.
pub(crate) async fn withdraw<C: ConnectionTrait>(conn: &C, id: &str) -> Result<bool, InfraError> {
    let now = blueprint_db::now();
    let res = users::Entity::update_many()
        .col_expr(users::Column::Role, Expr::value(Option::<String>::None))
        .col_expr(users::Column::UpdatedAt, Expr::value(now))
        .col_expr(users::Column::DeletedAt, Expr::value(Some(now)))
        .filter(users::Column::Id.eq(id))
        .filter(users::Column::DeletedAt.is_null())
        .exec(conn)
        .await
        .map_err(infra)?;
    if res.rows_affected != 1 {
        return Ok(false);
    }
    changed(record_change(conn, id).await.map_err(infra)?, id)?;
    Ok(true)
}

/// Commits a single-member change and records its event, or rolls back
/// when `rows` shows no member changed.
async fn commit_if_changed(
    txn: sea_orm::DatabaseTransaction,
    id: &str,
    rows: u64,
) -> Result<bool, InfraError> {
    if rows != 1 {
        return Ok(false);
    }
    changed(record_change(&txn, id).await.map_err(infra)?, id)?;
    txn.commit().await.map_err(infra)?;
    Ok(true)
}

/// Bumps `profile_version` and records the member's snapshot as an event, on
/// `conn`. Returns the member as stored, or `None` if it no longer exists.
async fn record_change<C: ConnectionTrait>(
    conn: &C,
    id: &str,
) -> Result<Option<users::Model>, DbErr> {
    let bumped = users::Entity::update_many()
        .col_expr(
            users::Column::ProfileVersion,
            Expr::col(users::Column::ProfileVersion).add(1),
        )
        .filter(users::Column::Id.eq(id))
        .exec(conn)
        .await?;
    if bumped.rows_affected != 1 {
        return Ok(None);
    }
    let Some(member) = users::Entity::find_by_id(id).one(conn).await? else {
        return Ok(None);
    };
    let (status, photo) = if member.deleted_at.is_some() {
        (MemberStatus::Withdrawn, None)
    } else {
        (MemberStatus::Active, shown_photo(conn, id).await?)
    };
    let event = member_changed(MemberChanged {
        user_id: member.id.clone(),
        nickname: Some(member.nickname.clone()),
        avatar_url: photo.map(|p| p.url),
        status,
        version: member.profile_version,
    })
    .map_err(|e| DbErr::Custom(e.to_string()))?;
    outbox::append(conn, event).await?;
    Ok(Some(member))
}

/// The member just changed in this transaction must still exist.
fn changed(member: Option<users::Model>, id: &str) -> Result<users::Model, InfraError> {
    member.ok_or_else(|| InfraError(format!("member {id} vanished inside its own change")))
}

/// Inserts history entries numbered after `last_seq`; the caller owns the
/// transaction. A unique violation means another append took those numbers.
async fn append_consents<C: ConnectionTrait>(
    conn: &C,
    user_id: &str,
    last_seq: i64,
    entries: Vec<(String, ConsentAction, Locale)>,
    at: OffsetDateTime,
) -> Result<(), DbErr> {
    if entries.is_empty() {
        return Ok(());
    }
    let rows = entries
        .into_iter()
        .zip(last_seq + 1..)
        .map(
            |((terms_id, action, locale), seq)| terms_consents::ActiveModel {
                id: Set(uuid::Uuid::now_v7().to_string()),
                user_id: Set(user_id.to_string()),
                seq: Set(seq),
                terms_id: Set(terms_id),
                action: Set(action.as_str().to_string()),
                occurred_at: Set(at),
                locale: Set(Some(locale.as_str().to_string())),
            },
        );
    terms_consents::Entity::insert_many(rows)
        .exec_without_returning(conn)
        .await?;
    Ok(())
}

fn to_terms(m: terms::Model) -> Result<Terms, InfraError> {
    Ok(Terms {
        kind: TermsKind::parse(&m.kind).map_err(|e| InfraError(e.to_string()))?,
        id: m.id,
        version: m.version,
        locale: Locale::default(),
        title: m.title,
        content: m.content,
        content_url: m.content_url,
        required: m.required,
        effective_at: m.effective_at.into(),
    })
}

fn to_published(m: terms::Model, translations: Vec<Locale>) -> Result<PublishedTerms, InfraError> {
    Ok(PublishedTerms {
        created_at: m.created_at.into(),
        terms: to_terms(m)?,
        translations,
    })
}

/// The administrator, locked until the transaction ends, or a refusal.
async fn lock_admin(txn: &DatabaseTransaction, actor_id: &str) -> Result<(), AppError> {
    active()
        .filter(users::Column::Id.eq(actor_id))
        .filter(users::Column::Role.eq(Role::Admin.as_str()))
        .filter(users::Column::SuspendedAt.is_null())
        .lock_exclusive()
        .one(txn)
        .await
        .map_err(infra)?
        .map(|_| ())
        .ok_or(AppError::Forbidden)
}

/// Refuses a version whose name or effective time its kind already has.
async fn refuse_taken<C: ConnectionTrait>(
    conn: &C,
    new: &NewTerms,
    effective_at: OffsetDateTime,
) -> Result<(), AppError> {
    let same_kind = || terms::Entity::find().filter(terms::Column::Kind.eq(new.kind.as_str()));
    let version = same_kind().filter(terms::Column::Version.eq(new.version.as_str()));
    if version.one(conn).await.map_err(infra)?.is_some() {
        return Err(AppError::TermsVersionTaken);
    }
    let time = same_kind().filter(terms::Column::EffectiveAt.eq(effective_at));
    if time.one(conn).await.map_err(infra)?.is_some() {
        return Err(AppError::TermsTimeTaken);
    }
    Ok(())
}

fn to_record(m: terms_consents::Model) -> Result<ConsentRecord, InfraError> {
    Ok(ConsentRecord {
        action: ConsentAction::parse(&m.action).map_err(|e| InfraError(e.to_string()))?,
        terms_id: m.terms_id,
        occurred_at: m.occurred_at.into(),
    })
}

#[derive(Clone)]
pub struct SeaOrmTermsRepository {
    db: DatabaseConnection,
}

impl SeaOrmTermsRepository {
    pub fn new(db: DatabaseConnection) -> Self {
        Self { db }
    }

    /// Puts the texts in `locale` where a translation exists.
    async fn translated(
        &self,
        mut list: Vec<Terms>,
        locale: Locale,
    ) -> Result<Vec<Terms>, InfraError> {
        if locale == Locale::default() || list.is_empty() {
            return Ok(list);
        }
        let ids = list.iter().map(|t| t.id.clone());
        let rows = terms_translations::Entity::find()
            .filter(terms_translations::Column::TermsId.is_in(ids))
            .filter(terms_translations::Column::Locale.eq(locale.as_str()))
            .all(&self.db)
            .await
            .map_err(infra)?;
        for row in rows {
            if let Some(t) = list.iter_mut().find(|t| t.id == row.terms_id) {
                t.locale = locale;
                t.title = row.title;
                t.content = row.content;
            }
        }
        Ok(list)
    }

    /// Terms ids with the languages each is translated into. A language this
    /// release does not know is left out.
    async fn languages(&self, ids: Vec<String>) -> Result<Vec<(String, Locale)>, InfraError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let rows: Vec<(String, String)> = terms_translations::Entity::find()
            .select_only()
            .column(terms_translations::Column::TermsId)
            .column(terms_translations::Column::Locale)
            .filter(terms_translations::Column::TermsId.is_in(ids))
            .order_by_asc(terms_translations::Column::Locale)
            .into_tuple()
            .all(&self.db)
            .await
            .map_err(infra)?;
        Ok(rows
            .into_iter()
            .filter_map(|(id, locale)| Some((id, Locale::parse(&locale).ok()?)))
            .collect())
    }
}

impl TermsRepository for SeaOrmTermsRepository {
    async fn in_effect(&self, now: SystemTime, locale: Locale) -> Result<Vec<Terms>, InfraError> {
        let now = blueprint_db::truncate(OffsetDateTime::from(now));
        let rows = terms::Entity::find()
            .filter(terms::Column::EffectiveAt.lte(now))
            .order_by_desc(terms::Column::EffectiveAt)
            .all(&self.db)
            .await
            .map_err(infra)?;
        let mut out: Vec<Terms> = Vec::new();
        for row in rows {
            let t = to_terms(row)?;
            if !out.iter().any(|o| o.kind == t.kind) {
                out.push(t);
            }
        }
        self.translated(out, locale).await
    }

    async fn versions(&self, kind: TermsKind, locale: Locale) -> Result<Vec<Terms>, InfraError> {
        let list = terms::Entity::find()
            .filter(terms::Column::Kind.eq(kind.as_str()))
            .order_by_desc(terms::Column::EffectiveAt)
            .all(&self.db)
            .await
            .map_err(infra)?
            .into_iter()
            .map(to_terms)
            .collect::<Result<_, _>>()?;
        self.translated(list, locale).await
    }

    async fn page(
        &self,
        kind: Option<TermsKind>,
        page: &PageRequest,
    ) -> Result<Page<PublishedTerms>, InfraError> {
        let mut select = terms::Entity::find();
        if let Some(kind) = kind {
            select = select.filter(terms::Column::Kind.eq(kind.as_str()));
        }
        let total = select.clone().count(&self.db).await.map_err(infra)?;
        let rows = select
            .order_by_desc(terms::Column::EffectiveAt)
            .order_by_desc(terms::Column::Id)
            .offset(page.offset())
            .limit(page.limit())
            .all(&self.db)
            .await
            .map_err(infra)?;
        let languages = self
            .languages(rows.iter().map(|r| r.id.clone()).collect())
            .await?;
        let items = rows
            .into_iter()
            .map(|row| {
                let of_row = languages.iter().filter(|(id, _)| *id == row.id);
                let translations = of_row.map(|(_, locale)| *locale).collect();
                to_published(row, translations)
            })
            .collect::<Result<_, _>>()?;
        Ok(Page::new(items, page, total))
    }

    async fn publish(&self, actor_id: &str, new: NewTerms) -> Result<PublishedTerms, AppError> {
        let effective_at = blueprint_db::truncate(OffsetDateTime::from(new.effective_at));
        let txn = self.db.begin().await.map_err(infra)?;
        lock_admin(&txn, actor_id).await?;
        refuse_taken(&txn, &new, effective_at).await?;
        let id = uuid::Uuid::now_v7().to_string();
        let model = terms::ActiveModel {
            id: Set(id.clone()),
            kind: Set(new.kind.as_str().to_string()),
            version: Set(new.version.clone()),
            title: Set(new.title.clone()),
            content: Set(new.content.clone()),
            content_url: Set(new.content_url.clone()),
            required: Set(new.required),
            effective_at: Set(effective_at),
            created_at: Set(blueprint_db::now()),
        };
        let stored = match model.insert(&txn).await {
            Ok(stored) => stored,
            Err(e) if is_unique_violation(&e) => {
                // Another admin published it meanwhile.
                txn.rollback().await.map_err(infra)?;
                refuse_taken(&self.db, &new, effective_at).await?;
                return Err(infra(e).into());
            }
            Err(e) => return Err(infra(e).into()),
        };
        let entry = NewAuditEntry {
            id: uuid::Uuid::now_v7().to_string(),
            actor_id,
            action: "terms.publish",
            target_id: &id,
            detail: serde_json::json!({ "kind": new.kind.as_str(), "version": new.version })
                .to_string(),
        };
        audit::append(&txn, entry).await.map_err(infra)?;
        txn.commit().await.map_err(infra)?;
        Ok(to_published(stored, Vec::new())?)
    }

    async fn add_translation(
        &self,
        actor_id: &str,
        terms_id: &str,
        new: NewTranslation,
    ) -> Result<TermsTranslation, AppError> {
        let txn = self.db.begin().await.map_err(infra)?;
        lock_admin(&txn, actor_id).await?;
        // MySQL finds the id in any case, so the stored form is used from here on.
        let terms_id = terms::Entity::find_by_id(terms_id)
            .one(&txn)
            .await
            .map_err(infra)?
            .ok_or(AppError::NotFound)?
            .id;
        let model = terms_translations::ActiveModel {
            terms_id: Set(terms_id.clone()),
            locale: Set(new.locale.as_str().to_string()),
            title: Set(new.title),
            content: Set(new.content),
            created_at: Set(blueprint_db::now()),
        };
        let stored = match model.insert(&txn).await {
            Ok(stored) => stored,
            Err(e) if is_unique_violation(&e) => return Err(AppError::TranslationTaken),
            Err(e) => return Err(infra(e).into()),
        };
        let entry = NewAuditEntry {
            id: uuid::Uuid::now_v7().to_string(),
            actor_id,
            action: "terms.translate",
            target_id: &terms_id,
            detail: serde_json::json!({ "locale": new.locale.as_str() }).to_string(),
        };
        audit::append(&txn, entry).await.map_err(infra)?;
        txn.commit().await.map_err(infra)?;
        Ok(TermsTranslation {
            terms_id: stored.terms_id,
            locale: new.locale,
            title: stored.title,
            content: stored.content,
            created_at: stored.created_at.into(),
        })
    }

    async fn latest_consents(
        &self,
        user_id: &str,
        terms_ids: &[String],
    ) -> Result<Vec<ConsentRecord>, InfraError> {
        if terms_ids.is_empty() {
            return Ok(Vec::new());
        }
        let rows = terms_consents::Entity::find()
            .filter(terms_consents::Column::UserId.eq(user_id))
            .filter(terms_consents::Column::TermsId.is_in(terms_ids.iter().cloned()))
            .order_by_desc(terms_consents::Column::Seq)
            .all(&self.db)
            .await
            .map_err(infra)?;
        let mut out: Vec<ConsentRecord> = Vec::new();
        for row in rows {
            if !out.iter().any(|r| r.terms_id == row.terms_id) {
                out.push(to_record(row)?);
            }
        }
        Ok(out)
    }

    async fn history(
        &self,
        user_id: &str,
        page: &PageRequest,
    ) -> Result<Page<ConsentRecord>, InfraError> {
        let query =
            terms_consents::Entity::find().filter(terms_consents::Column::UserId.eq(user_id));
        let total = query.clone().count(&self.db).await.map_err(infra)?;
        let rows = query
            .order_by_desc(terms_consents::Column::Seq)
            .offset(page.offset())
            .limit(page.limit())
            .all(&self.db)
            .await
            .map_err(infra)?;
        let records = rows.into_iter().map(to_record).collect::<Result<_, _>>()?;
        Ok(Page::new(records, page, total))
    }

    async fn last_seq(&self, user_id: &str) -> Result<i64, InfraError> {
        let last: Option<i64> = terms_consents::Entity::find()
            .select_only()
            .column_as(terms_consents::Column::Seq.max(), "last")
            .filter(terms_consents::Column::UserId.eq(user_id))
            .into_tuple()
            .one(&self.db)
            .await
            .map_err(infra)?
            .flatten();
        Ok(last.unwrap_or(0))
    }

    async fn append(
        &self,
        user_id: &str,
        last_seq: i64,
        entries: Vec<(String, ConsentAction, Locale)>,
    ) -> Result<bool, InfraError> {
        let txn = self.db.begin().await.map_err(infra)?;
        match append_consents(&txn, user_id, last_seq, entries, blueprint_db::now()).await {
            Ok(()) => {}
            Err(e) if is_unique_violation(&e) => return Ok(false),
            Err(e) => return Err(infra(e)),
        }
        txn.commit().await.map_err(infra)?;
        Ok(true)
    }
}

#[derive(Clone)]
pub struct SeaOrmNotificationRepository {
    db: DatabaseConnection,
}

impl SeaOrmNotificationRepository {
    pub fn new(db: DatabaseConnection) -> Self {
        Self { db }
    }
}

impl NotificationRepository for SeaOrmNotificationRepository {
    async fn insert_if_absent(&self, n: Notification) -> Result<bool, InfraError> {
        let model = notifications::ActiveModel {
            id: Set(n.id),
            user_id: Set(n.user_id),
            kind: Set(n.kind),
            payload: Set(n.payload_json),
            created_at: Set(blueprint_db::truncate(OffsetDateTime::from(n.created_at))),
            read_at: Set(n
                .read_at
                .map(|at| blueprint_db::truncate(OffsetDateTime::from(at)))),
        };
        // A plain insert: a duplicate id is a unique violation on every
        // database, while MySQL's upsert reports a found row as affected.
        match notifications::Entity::insert(model)
            .exec_without_returning(&self.db)
            .await
        {
            Ok(_) => Ok(true),
            Err(e) if is_unique_violation(&e) => Ok(false),
            Err(e) => Err(infra(e)),
        }
    }

    async fn latest_for_user(
        &self,
        user_id: &str,
        limit: u64,
    ) -> Result<Vec<Notification>, InfraError> {
        let rows = notifications::Entity::find()
            .filter(notifications::Column::UserId.eq(user_id))
            .order_by_desc(notifications::Column::CreatedAt)
            .order_by_desc(notifications::Column::Id)
            .limit(limit)
            .all(&self.db)
            .await
            .map_err(infra)?;
        Ok(rows
            .into_iter()
            .map(|m| Notification {
                id: m.id,
                user_id: m.user_id,
                kind: m.kind,
                payload_json: m.payload,
                created_at: m.created_at.into(),
                read_at: m.read_at.map(Into::into),
            })
            .collect())
    }

    async fn mark_read(
        &self,
        user_id: &str,
        ids: &[String],
        at: SystemTime,
    ) -> Result<(), InfraError> {
        let at = blueprint_db::truncate(OffsetDateTime::from(at));
        notifications::Entity::update_many()
            .col_expr(notifications::Column::ReadAt, Expr::value(at))
            .filter(notifications::Column::UserId.eq(user_id))
            .filter(notifications::Column::Id.is_in(ids))
            .filter(notifications::Column::ReadAt.is_null())
            .exec(&self.db)
            .await
            .map_err(infra)?;
        Ok(())
    }
}

#[derive(Clone)]
pub struct SeaOrmPushSubscriptions {
    db: DatabaseConnection,
}

impl SeaOrmPushSubscriptions {
    pub fn new(db: DatabaseConnection) -> Self {
        Self { db }
    }

    async fn set_inactive(&self, endpoint: &str, user_id: Option<&str>) -> Result<(), InfraError> {
        let mut query = push_subscriptions::Entity::update_many()
            .col_expr(push_subscriptions::Column::Active, Expr::value(false))
            .col_expr(
                push_subscriptions::Column::UpdatedAt,
                Expr::value(blueprint_db::now()),
            )
            .filter(push_subscriptions::Column::Endpoint.eq(endpoint))
            .filter(push_subscriptions::Column::Active.eq(true));
        if let Some(user_id) = user_id {
            query = query.filter(push_subscriptions::Column::UserId.eq(user_id));
        }
        query.exec(&self.db).await.map_err(infra)?;
        Ok(())
    }
}

impl PushSubscriptions for SeaOrmPushSubscriptions {
    async fn save(
        &self,
        user_id: &str,
        sub: &PushSubscription,
        keep: u64,
    ) -> Result<(), InfraError> {
        use push_subscriptions::Column;
        let now = blueprint_db::now();
        let model = push_subscriptions::ActiveModel {
            id: Set(uuid::Uuid::now_v7().to_string()),
            user_id: Set(user_id.to_string()),
            endpoint: Set(sub.endpoint.clone()),
            p256dh: Set(sub.p256dh.clone()),
            auth: Set(sub.auth.clone()),
            active: Set(true),
            created_at: Set(now),
            updated_at: Set(now),
        };
        // One statement: ON CONFLICT on PostgreSQL and SQLite, ON DUPLICATE
        // KEY UPDATE on MySQL.
        push_subscriptions::Entity::insert(model)
            .on_conflict(
                OnConflict::column(Column::Endpoint)
                    .update_columns([
                        Column::UserId,
                        Column::P256dh,
                        Column::Auth,
                        Column::Active,
                        Column::UpdatedAt,
                    ])
                    .to_owned(),
            )
            .exec_without_returning(&self.db)
            .await
            .map_err(infra)?;
        let extra: Vec<String> = push_subscriptions::Entity::find()
            .select_only()
            .column(Column::Id)
            .filter(Column::UserId.eq(user_id))
            // The row just saved always stays.
            .filter(Column::Endpoint.ne(sub.endpoint.as_str()))
            .order_by_desc(Column::UpdatedAt)
            .order_by_desc(Column::Id)
            .offset(keep.saturating_sub(1))
            .limit(1_000)
            .into_tuple()
            .all(&self.db)
            .await
            .map_err(infra)?;
        if !extra.is_empty() {
            push_subscriptions::Entity::delete_many()
                .filter(Column::Id.is_in(extra))
                .exec(&self.db)
                .await
                .map_err(infra)?;
        }
        Ok(())
    }

    async fn deactivate(&self, user_id: &str, endpoint: &str) -> Result<(), InfraError> {
        self.set_inactive(endpoint, Some(user_id)).await
    }

    async fn deactivate_endpoint(&self, endpoint: &str) -> Result<(), InfraError> {
        self.set_inactive(endpoint, None).await
    }

    async fn active_for(
        &self,
        user_id: &str,
        limit: u64,
    ) -> Result<Vec<PushSubscription>, InfraError> {
        let rows = push_subscriptions::Entity::find()
            .filter(push_subscriptions::Column::UserId.eq(user_id))
            .filter(push_subscriptions::Column::Active.eq(true))
            .order_by_desc(push_subscriptions::Column::UpdatedAt)
            .order_by_desc(push_subscriptions::Column::Id)
            .limit(limit)
            .all(&self.db)
            .await
            .map_err(infra)?;
        Ok(rows
            .into_iter()
            .map(|m| PushSubscription {
                endpoint: m.endpoint,
                p256dh: m.p256dh,
                auth: m.auth,
            })
            .collect())
    }
}

/// SQLite schema for the local fallback (`database.sqlite_fallback`).
/// Other databases are migrated by Flyway from the same folder tree.
pub const SQLITE_MIGRATIONS: &[blueprint_db::Migration] = &[
    blueprint_db::Migration {
        version: 1,
        sql: include_str!("../../../../migrations/user/sqlite/V1__init.sql"),
    },
    blueprint_db::Migration {
        version: 2,
        sql: include_str!("../../../../migrations/user/sqlite/V2__role.sql"),
    },
    blueprint_db::Migration {
        version: 3,
        sql: include_str!("../../../../migrations/user/sqlite/V3__terms.sql"),
    },
    blueprint_db::Migration {
        version: 4,
        sql: include_str!("../../../../migrations/user/sqlite/V4__password_changed_at.sql"),
    },
    blueprint_db::Migration {
        version: 5,
        sql: include_str!("../../../../migrations/user/sqlite/V5__push_subscriptions.sql"),
    },
    blueprint_db::Migration {
        version: 6,
        sql: include_str!("../../../../migrations/user/sqlite/V6__member_events.sql"),
    },
    blueprint_db::Migration {
        version: 7,
        sql: include_str!("../../../../migrations/user/sqlite/V7__remove_apple_identities.sql"),
    },
    blueprint_db::Migration {
        version: 8,
        sql: include_str!("../../../../migrations/user/sqlite/V8__email_verified_at.sql"),
    },
    blueprint_db::Migration {
        version: 9,
        sql: include_str!("../../../../migrations/user/sqlite/V9__totp_secret.sql"),
    },
    blueprint_db::Migration {
        version: 10,
        sql: include_str!(
            "../../../../migrations/user/sqlite/V10__totp_state_and_recovery_codes.sql"
        ),
    },
    blueprint_db::Migration {
        version: 11,
        sql: include_str!("../../../../migrations/user/sqlite/V11__admin_audit_log.sql"),
    },
    blueprint_db::Migration {
        version: 12,
        sql: include_str!("../../../../migrations/user/sqlite/V12__member_suspension.sql"),
    },
    blueprint_db::Migration {
        version: 13,
        sql: include_str!("../../../../migrations/user/sqlite/V13__users_created_at_index.sql"),
    },
    blueprint_db::Migration {
        version: 14,
        sql: include_str!("../../../../migrations/user/sqlite/V14__audit_target_id_index.sql"),
    },
    blueprint_db::Migration {
        version: 15,
        sql: include_str!("../../../../migrations/user/sqlite/V15__user_locale.sql"),
    },
    blueprint_db::Migration {
        version: 16,
        sql: include_str!("../../../../migrations/user/sqlite/V16__terms_translations.sql"),
    },
    blueprint_db::Migration {
        version: 17,
        sql: include_str!("../../../../migrations/user/sqlite/V17__user_avatars.sql"),
    },
];

#[cfg(test)]
pub(crate) mod testing {
    use blueprint_db::Migration;
    use blueprint_db::testing::{Migrations, TestDb};
    use sea_orm::DatabaseConnection;

    pub const MIGRATIONS: Migrations = Migrations {
        sqlite: super::SQLITE_MIGRATIONS,
        postgresql: &[
            Migration {
                version: 1,
                sql: include_str!("../../../../migrations/user/postgresql/V1__init.sql"),
            },
            Migration {
                version: 2,
                sql: include_str!("../../../../migrations/user/postgresql/V2__role.sql"),
            },
            Migration {
                version: 3,
                sql: include_str!("../../../../migrations/user/postgresql/V3__terms.sql"),
            },
            Migration {
                version: 4,
                sql: include_str!(
                    "../../../../migrations/user/postgresql/V4__password_changed_at.sql"
                ),
            },
            Migration {
                version: 5,
                sql: include_str!(
                    "../../../../migrations/user/postgresql/V5__push_subscriptions.sql"
                ),
            },
            Migration {
                version: 6,
                sql: include_str!("../../../../migrations/user/postgresql/V6__member_events.sql"),
            },
            Migration {
                version: 7,
                sql: include_str!(
                    "../../../../migrations/user/postgresql/V7__remove_apple_identities.sql"
                ),
            },
            Migration {
                version: 8,
                sql: include_str!(
                    "../../../../migrations/user/postgresql/V8__email_verified_at.sql"
                ),
            },
            Migration {
                version: 9,
                sql: include_str!("../../../../migrations/user/postgresql/V9__totp_secret.sql"),
            },
            Migration {
                version: 10,
                sql: include_str!(
                    "../../../../migrations/user/postgresql/V10__totp_state_and_recovery_codes.sql"
                ),
            },
            Migration {
                version: 11,
                sql: include_str!(
                    "../../../../migrations/user/postgresql/V11__admin_audit_log.sql"
                ),
            },
            Migration {
                version: 12,
                sql: include_str!(
                    "../../../../migrations/user/postgresql/V12__member_suspension.sql"
                ),
            },
            Migration {
                version: 13,
                sql: include_str!(
                    "../../../../migrations/user/postgresql/V13__users_created_at_index.sql"
                ),
            },
            Migration {
                version: 14,
                sql: include_str!(
                    "../../../../migrations/user/postgresql/V14__audit_target_id_index.sql"
                ),
            },
            Migration {
                version: 15,
                sql: include_str!("../../../../migrations/user/postgresql/V15__user_locale.sql"),
            },
            Migration {
                version: 16,
                sql: include_str!(
                    "../../../../migrations/user/postgresql/V16__terms_translations.sql"
                ),
            },
            Migration {
                version: 17,
                sql: include_str!("../../../../migrations/user/postgresql/V17__user_avatars.sql"),
            },
        ],
        mysql: &[
            Migration {
                version: 1,
                sql: include_str!("../../../../migrations/user/mysql/V1__init.sql"),
            },
            Migration {
                version: 2,
                sql: include_str!("../../../../migrations/user/mysql/V2__role.sql"),
            },
            Migration {
                version: 3,
                sql: include_str!("../../../../migrations/user/mysql/V3__terms.sql"),
            },
            Migration {
                version: 4,
                sql: include_str!("../../../../migrations/user/mysql/V4__password_changed_at.sql"),
            },
            Migration {
                version: 5,
                sql: include_str!("../../../../migrations/user/mysql/V5__push_subscriptions.sql"),
            },
            Migration {
                version: 6,
                sql: include_str!("../../../../migrations/user/mysql/V6__member_events.sql"),
            },
            Migration {
                version: 7,
                sql: include_str!(
                    "../../../../migrations/user/mysql/V7__remove_apple_identities.sql"
                ),
            },
            Migration {
                version: 8,
                sql: include_str!("../../../../migrations/user/mysql/V8__email_verified_at.sql"),
            },
            Migration {
                version: 9,
                sql: include_str!("../../../../migrations/user/mysql/V9__totp_secret.sql"),
            },
            Migration {
                version: 10,
                sql: include_str!(
                    "../../../../migrations/user/mysql/V10__totp_state_and_recovery_codes.sql"
                ),
            },
            Migration {
                version: 11,
                sql: include_str!("../../../../migrations/user/mysql/V11__admin_audit_log.sql"),
            },
            Migration {
                version: 12,
                sql: include_str!("../../../../migrations/user/mysql/V12__member_suspension.sql"),
            },
            Migration {
                version: 13,
                sql: include_str!(
                    "../../../../migrations/user/mysql/V13__users_created_at_index.sql"
                ),
            },
            Migration {
                version: 14,
                sql: include_str!(
                    "../../../../migrations/user/mysql/V14__audit_target_id_index.sql"
                ),
            },
            Migration {
                version: 15,
                sql: include_str!("../../../../migrations/user/mysql/V15__user_locale.sql"),
            },
            Migration {
                version: 16,
                sql: include_str!("../../../../migrations/user/mysql/V16__terms_translations.sql"),
            },
            Migration {
                version: 17,
                sql: include_str!("../../../../migrations/user/mysql/V17__user_avatars.sql"),
            },
        ],
    };

    /// A password of test accounts, made anew for each run.
    pub static PASSPHRASE: std::sync::LazyLock<String> =
        std::sync::LazyLock::new(|| uuid::Uuid::now_v7().to_string());

    /// A password that is not [`PASSPHRASE`].
    pub fn wrong_password() -> String {
        format!("{}-wrong", *PASSPHRASE)
    }

    /// In-memory SQLite with the real migration applied, so tests also
    /// check the migration file.
    pub async fn sqlite() -> DatabaseConnection {
        blueprint_db::testing::sqlite(MIGRATIONS.sqlite).await.db
    }

    /// SQLite plus PostgreSQL and MySQL when their test URLs are set.
    pub async fn databases() -> Vec<TestDb> {
        blueprint_db::testing::databases(&MIGRATIONS).await
    }
}

#[cfg(test)]
mod tests {
    use sea_orm::{ActiveModelTrait, ConnectionTrait};
    use user_application::{
        AppError, CommentCreated, NotificationService, OAuthSignIn, SignUpConsents, UserService,
    };

    use super::*;
    use crate::crypto::Argon2Hasher;

    fn service(db: &DatabaseConnection) -> UserService<SeaOrmUserRepository, Argon2Hasher> {
        UserService::new(SeaOrmUserRepository::new(db.clone()), Argon2Hasher)
    }

    /// The member snapshots recorded in the outbox, oldest first.
    async fn member_events(db: &DatabaseConnection) -> Vec<MemberChanged> {
        use blueprint_db::outbox::SeaOrmOutbox;
        use blueprint_messaging::EventEnvelope;
        use blueprint_messaging::outbox::OutboxStore;

        SeaOrmOutbox::new(db.clone())
            .pending(100)
            .await
            .unwrap()
            .into_iter()
            .map(|row| {
                let env: EventEnvelope = serde_json::from_str(&row.body).unwrap();
                assert_eq!(env.event_type, user_contracts::MEMBER_CHANGED);
                serde_json::from_value(env.payload).unwrap()
            })
            .collect()
    }

    #[tokio::test]
    async fn totp_state_and_recovery_codes_are_kept() {
        for t in testing::databases().await {
            eprintln!("backend: {}", t.backend);
            totp_state_and_recovery_codes_are_kept_on(t.db.clone()).await;
            t.cleanup().await;
        }
    }

    async fn totp_state_and_recovery_codes_are_kept_on(db: DatabaseConnection) {
        let svc = service(&db);
        let kim = svc
            .sign_up(
                "kim@example.com",
                "long-enough-passphrase",
                "kim",
                Locale::Ko,
                SignUpConsents::unchecked(Vec::new()),
            )
            .await
            .unwrap();
        let off = svc.totp(&kim.id).await.unwrap().1;
        assert_eq!(off, TotpState::default());
        let stored = StoredTotp {
            sealed: "A".repeat(64),
            key_version: 1,
        };
        let hashes: Vec<String> = (0..3).map(|i| format!("{i:064}")).collect();

        // On: the secret, its key version, the first step and the codes, at once.
        assert!(
            svc.enable_totp(&kim.id, stored.clone(), 100, hashes.clone())
                .await
                .unwrap()
        );
        assert!(
            !svc.enable_totp(&kim.id, stored.clone(), 100, hashes.clone())
                .await
                .unwrap(),
            "already on"
        );
        let on = svc.totp(&kim.id).await.unwrap().1;
        assert_eq!(on.totp.as_ref(), Some(&stored));
        assert_eq!(on.recovery_codes_left, 3);

        // A step works once, and never one at or before the last.
        assert!(!svc.spend_totp_step(&kim.id, 100).await.unwrap());
        assert!(!svc.spend_totp_step(&kim.id, 99).await.unwrap());
        assert!(svc.spend_totp_step(&kim.id, 101).await.unwrap());
        assert!(!svc.spend_totp_step(&kim.id, 101).await.unwrap());

        // A recovery code works once.
        assert!(svc.spend_recovery_code(&kim.id, &hashes[0]).await.unwrap());
        assert!(!svc.spend_recovery_code(&kim.id, &hashes[0]).await.unwrap());
        assert!(!svc.spend_recovery_code("nobody", &hashes[1]).await.unwrap());
        assert_eq!(svc.totp(&kim.id).await.unwrap().1.recovery_codes_left, 2);
        let fresh = vec!["f".repeat(64)];
        assert!(
            svc.replace_recovery_codes(&kim.id, fresh.clone())
                .await
                .unwrap()
        );
        assert!(!svc.spend_recovery_code(&kim.id, &hashes[1]).await.unwrap());
        assert_eq!(svc.totp(&kim.id).await.unwrap().1.recovery_codes_left, 1);

        // Rotation: rows sealed with other versions, then resealed once.
        assert_eq!(
            svc.totp_sealed_with_other_keys(2, None, 10).await.unwrap(),
            vec![(kim.id.clone(), stored.clone())]
        );
        assert!(
            svc.totp_sealed_with_other_keys(1, None, 10)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            svc.totp_sealed_with_other_keys(2, Some(&kim.id), 10)
                .await
                .unwrap()
                .is_empty()
        );
        let resealed = StoredTotp {
            sealed: "B".repeat(64),
            key_version: 2,
        };
        assert!(
            svc.reseal_totp(&kim.id, &stored, resealed.clone())
                .await
                .unwrap()
        );
        assert!(
            !svc.reseal_totp(&kim.id, &stored, resealed.clone())
                .await
                .unwrap(),
            "changed meanwhile"
        );
        assert_eq!(
            svc.totp(&kim.id).await.unwrap().1.totp,
            Some(resealed.clone())
        );

        // Off: everything goes, codes included; turning on again starts fresh.
        assert!(svc.disable_totp(&kim.id).await.unwrap());
        assert!(!svc.disable_totp(&kim.id).await.unwrap(), "already off");
        assert_eq!(svc.totp(&kim.id).await.unwrap().1, TotpState::default());
        assert!(!svc.spend_totp_step(&kim.id, 500).await.unwrap());
        assert!(!svc.replace_recovery_codes(&kim.id, fresh).await.unwrap());
        assert!(
            svc.enable_totp(&kim.id, resealed, 7, hashes.clone())
                .await
                .unwrap()
        );
        assert!(svc.spend_totp_step(&kim.id, 8).await.unwrap());

        // A purged member's codes go with the row.
        svc.withdraw(&kim.id).await.unwrap();
        assert!(matches!(
            svc.enable_totp(&kim.id, stored, 1, Vec::new()).await,
            Err(AppError::NotFound)
        ));
        tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
        svc.purge_withdrawn(std::time::Duration::ZERO)
            .await
            .unwrap();
        let left = mfa_recovery_codes::Entity::find().count(&db).await.unwrap();
        assert_eq!(left, 0);
    }

    #[tokio::test]
    async fn every_member_change_records_a_newer_snapshot() {
        for t in testing::databases().await {
            eprintln!("backend: {}", t.backend);
            every_member_change_records_a_newer_snapshot_on(t.db.clone()).await;
            t.cleanup().await;
        }
    }

    async fn every_member_change_records_a_newer_snapshot_on(db: DatabaseConnection) {
        // given
        let svc = service(&db);
        let day = std::time::Duration::from_secs(86_400);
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
        svc.change_profile(&user.id, Some("lee"), None)
            .await
            .unwrap();
        svc.withdraw(&user.id).await.unwrap();
        svc.restore(&user.id, day).await.unwrap();
        svc.withdraw(&user.id).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
        svc.purge_withdrawn(std::time::Duration::ZERO)
            .await
            .unwrap();
        // then
        let seen: Vec<(Option<String>, MemberStatus, i64)> = member_events(&db)
            .await
            .into_iter()
            .map(|e| {
                assert_eq!(e.user_id, user.id);
                (e.nickname, e.status, e.version)
            })
            .collect();
        let kim = || Some("kim".to_string());
        let lee = || Some("lee".to_string());
        assert_eq!(
            seen,
            vec![
                (kim(), MemberStatus::Active, 1),
                (lee(), MemberStatus::Active, 2),
                (lee(), MemberStatus::Withdrawn, 3),
                (lee(), MemberStatus::Active, 4),
                (lee(), MemberStatus::Withdrawn, 5),
                (None, MemberStatus::Deleted, 6),
            ]
        );
    }

    #[tokio::test]
    async fn a_member_language_is_stored_and_changes_alone() {
        for t in testing::databases().await {
            eprintln!("backend: {}", t.backend);
            a_member_language_is_stored_and_changes_alone_on(t.db.clone()).await;
            t.cleanup().await;
        }
    }

    async fn a_member_language_is_stored_and_changes_alone_on(db: DatabaseConnection) {
        // given
        let svc = service(&db);
        let consents = SignUpConsents::unchecked(Vec::new());
        let passphrase = uuid::Uuid::now_v7().to_string();
        let kim = svc
            .sign_up("kim@example.com", &passphrase, "kim", Locale::En, consents)
            .await
            .unwrap();
        assert_eq!(svc.me(&kim.id).await.unwrap().locale, Locale::En);
        let before = member_events(&db).await.len();
        // when
        let changed = svc.change_profile(&kim.id, None, Some("ko")).await.unwrap();
        // then
        assert_eq!(
            (changed.nickname.as_str(), changed.locale),
            ("kim", Locale::Ko)
        );
        assert_eq!(svc.me(&kim.id).await.unwrap(), changed);
        assert_eq!(
            member_events(&db).await.len(),
            before,
            "other services do not hold the language"
        );
        let both = svc
            .change_profile(&kim.id, Some("lee"), Some("en"))
            .await
            .unwrap();
        assert_eq!((both.nickname.as_str(), both.locale), ("lee", Locale::En));
        assert_eq!(svc.me(&kim.id).await.unwrap(), both);
        assert_eq!(member_events(&db).await.len(), before + 1);
        svc.withdraw(&kim.id).await.unwrap();
        let hour = std::time::Duration::from_secs(3600);
        let restorable = SeaOrmUserRepository::new(db.clone())
            .find_withdrawn_since(
                &Email::parse("kim@example.com").unwrap(),
                std::time::SystemTime::now() - hour,
            )
            .await
            .unwrap();
        assert_eq!(restorable.unwrap().locale, Locale::En);
        svc.restore(&kim.id, hour).await.unwrap();
        // A value this version does not know reads as the default.
        db.execute_unprepared("UPDATE users SET locale = 'xx'")
            .await
            .unwrap();
        assert_eq!(svc.me(&kim.id).await.unwrap().locale, Locale::Ko);
        svc.withdraw(&kim.id).await.unwrap();
        assert!(matches!(
            svc.change_profile(&kim.id, None, Some("en")).await,
            Err(AppError::NotFound)
        ));
    }

    #[tokio::test]
    async fn failed_changes_record_nothing_and_republish_covers_everyone() {
        for t in testing::databases().await {
            eprintln!("backend: {}", t.backend);
            failed_changes_record_nothing_and_republish_covers_everyone_on(t.db.clone()).await;
            t.cleanup().await;
        }
    }

    async fn failed_changes_record_nothing_and_republish_covers_everyone_on(
        db: DatabaseConnection,
    ) {
        // given
        let svc = service(&db);
        let a = svc
            .sign_up(
                "a@example.com",
                "long-enough-passphrase",
                "a",
                Locale::Ko,
                SignUpConsents::unchecked(Vec::new()),
            )
            .await
            .unwrap();
        let b = svc
            .sign_up(
                "b@example.com",
                "long-enough-passphrase",
                "b",
                Locale::Ko,
                SignUpConsents::unchecked(Vec::new()),
            )
            .await
            .unwrap();
        svc.withdraw(&b.id).await.unwrap();
        // when
        assert!(svc.change_profile(&b.id, Some("x"), None).await.is_err());
        assert!(svc.withdraw(&b.id).await.is_err());
        let before = member_events(&db).await.len();
        svc.republish_members().await.unwrap();
        // then
        let events = member_events(&db).await;
        assert_eq!(before, 3, "two sign-ups and one withdrawal");
        let again = &events[before..];
        assert_eq!(again.len(), 2);
        let of = |id: &str| again.iter().find(|e| e.user_id == id).unwrap().clone();
        assert_eq!(
            (of(&a.id).status, of(&a.id).version),
            (MemberStatus::Active, 2)
        );
        assert_eq!(
            (of(&b.id).status, of(&b.id).version),
            (MemberStatus::Withdrawn, 3)
        );
    }

    #[tokio::test]
    async fn sign_up_sign_in_withdraw_and_reuse_email() {
        for t in testing::databases().await {
            eprintln!("backend: {}", t.backend);
            sign_up_sign_in_withdraw_and_reuse_email_on(t.db.clone()).await;
            t.cleanup().await;
        }
    }

    async fn sign_up_sign_in_withdraw_and_reuse_email_on(db: DatabaseConnection) {
        let svc = service(&db);

        let user = svc
            .sign_up(
                "Kim@Example.com",
                "long-enough-passphrase",
                "kim",
                Locale::Ko,
                SignUpConsents::unchecked(Vec::new()),
            )
            .await
            .unwrap();
        assert!(matches!(
            svc.sign_up(
                "kim@example.com",
                "long-enough-passphrase",
                "other",
                Locale::Ko,
                SignUpConsents::unchecked(Vec::new())
            )
            .await,
            Err(user_application::AppError::EmailTaken)
        ));
        assert_eq!(
            svc.sign_in_local("kim@example.com", "long-enough-passphrase")
                .await
                .unwrap()
                .id,
            user.id
        );
        assert!(
            svc.sign_in_local("kim@example.com", "wrong-password")
                .await
                .is_err()
        );
        // Another spelling is another account on every database.
        assert!(
            svc.sign_in_local("kím@example.com", "long-enough-passphrase")
                .await
                .is_err()
        );

        svc.withdraw(&user.id).await.unwrap();
        assert!(
            svc.me(&user.id).await.is_err(),
            "withdrawn member must not load"
        );
        assert!(
            svc.sign_in_local("kim@example.com", "long-enough-passphrase")
                .await
                .is_err()
        );
        // The email stays with the withdrawn member until the purge.
        let retry = || {
            svc.sign_up(
                "kim@example.com",
                "long-enough-passphrase",
                "kim2",
                Locale::Ko,
                SignUpConsents::unchecked(Vec::new()),
            )
        };
        assert!(matches!(retry().await, Err(AppError::EmailTaken)));
        let day = std::time::Duration::from_secs(86_400);
        svc.restore(&user.id, day).await.unwrap();
        assert!(
            svc.sign_in_local("kim@example.com", "long-enough-passphrase")
                .await
                .is_ok()
        );
        svc.withdraw(&user.id).await.unwrap();

        let repo = SeaOrmUserRepository::new(db.clone());
        let kim = Email::parse("kim@example.com").unwrap();
        let hour_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        assert_eq!(
            repo.find_withdrawn_since(&kim, hour_ago).await.unwrap(),
            Some(Restorable {
                member_id: user.id.clone(),
                locale: Locale::Ko,
            })
        );
        let later = std::time::SystemTime::now() + std::time::Duration::from_secs(3600);
        assert_eq!(repo.find_withdrawn_since(&kim, later).await.unwrap(), None);
        assert_eq!(
            repo.find_withdrawn_since(&Email::parse("lee@example.com").unwrap(), hour_ago)
                .await
                .unwrap(),
            None
        );

        // Purge removes the withdrawn row only, then the email is free.
        let soon = std::time::SystemTime::now() + std::time::Duration::from_secs(2);
        let other = svc
            .sign_up(
                "lee@example.com",
                "long-enough-passphrase",
                "lee",
                Locale::Ko,
                SignUpConsents::unchecked(Vec::new()),
            )
            .await
            .unwrap();
        assert_eq!(repo.purge_withdrawn_before(soon, 10).await.unwrap(), 1);
        assert_eq!(repo.purge_withdrawn_before(soon, 10).await.unwrap(), 0);
        assert!(svc.me(&other.id).await.is_ok());
        assert!(matches!(
            svc.restore(&user.id, day).await,
            Err(AppError::NotFound)
        ));
        let again = retry().await.unwrap();
        assert_ne!(again.id, user.id);
    }

    #[tokio::test]
    async fn admin_is_stored_with_its_role() {
        for t in testing::databases().await {
            eprintln!("backend: {}", t.backend);
            admin_is_stored_with_its_role_on(t.db.clone()).await;
            t.cleanup().await;
        }
    }

    async fn admin_is_stored_with_its_role_on(db: DatabaseConnection) {
        let svc = service(&db);
        assert!(!svc.has_any_member().await.unwrap());
        svc.sign_up(
            "kim@example.com",
            "long-enough-passphrase",
            "kim",
            Locale::Ko,
            SignUpConsents::unchecked(Vec::new()),
        )
        .await
        .unwrap();
        assert!(svc.has_any_member().await.unwrap());
        assert!(!svc.has_admin().await.unwrap());

        let admin = svc
            .create_admin("root@example.com", "long-enough-passphrase")
            .await
            .unwrap()
            .unwrap();
        assert!(svc.has_admin().await.unwrap());
        assert_eq!(svc.me(&admin.id).await.unwrap().role, Some(Role::Admin));

        svc.withdraw(&admin.id).await.unwrap();
        assert!(
            !svc.has_admin().await.unwrap(),
            "withdrawn admins do not count"
        );
        let row = users::Entity::find_by_id(admin.id.clone())
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            row.role, None,
            "a restored account must not come back as admin"
        );
        svc.withdraw(
            &svc.sign_in_local("kim@example.com", "long-enough-passphrase")
                .await
                .unwrap()
                .id,
        )
        .await
        .unwrap();
        assert!(
            svc.has_any_member().await.unwrap(),
            "withdrawn members still count"
        );
    }

    #[tokio::test]
    async fn oauth_links_verified_accounts_only() {
        for t in testing::databases().await {
            eprintln!("backend: {}", t.backend);
            oauth_links_verified_accounts_only_on(t.db.clone()).await;
            t.cleanup().await;
        }
    }

    async fn oauth_links_verified_accounts_only_on(db: DatabaseConnection) {
        use user_application::OAuthSignIn;

        let svc = service(&db);
        let signed_in = |r: Result<OAuthSignIn, AppError>| r.unwrap().signed_in().unwrap();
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

        // A password sign-up never verified its email: no automatic link.
        assert!(matches!(
            svc.sign_in_oauth("GOOGLE", "g-1", "lee@example.com", Some("Lee"), Locale::Ko)
                .await,
            Ok(OAuthSignIn::LinkRequired(ref u)) if u.id == local.id
        ));
        assert!(!svc.sign_in_methods(&local.id).await.unwrap().email_verified);

        // An OAuth sign-up is verified; the same email from another provider joins it.
        let a = signed_in(
            svc.sign_in_oauth("GITHUB", "gh-1", "kim@example.com", Some("Kim"), Locale::Ko)
                .await,
        );
        assert_ne!(a.id, local.id);
        let b = signed_in(
            svc.sign_in_oauth("GOOGLE", "g-2", "kim@example.com", Some("Kim"), Locale::Ko)
                .await,
        );
        assert_eq!(a.id, b.id);
        let again = signed_in(
            svc.sign_in_oauth("GOOGLE", "g-2", "kim@example.com", None, Locale::Ko)
                .await,
        );
        assert_eq!(again.id, a.id);
        let methods = svc.sign_in_methods(&a.id).await.unwrap();
        assert!(methods.email_verified && !methods.password);
        assert_eq!(
            methods.providers,
            [OAuthProvider::GitHub, OAuthProvider::Google]
        );

        // Linking after a password sign-in verifies the email.
        svc.link_oauth(&local.id, "GOOGLE", "g-1", "lee@example.com")
            .await
            .unwrap();
        assert!(svc.sign_in_methods(&local.id).await.unwrap().email_verified);
        assert!(matches!(
            svc.link_oauth(&local.id, "GITHUB", "gh-1", "kim@example.com")
                .await,
            Err(AppError::IdentityTaken)
        ));
        assert!(matches!(
            svc.link_oauth(&local.id, "GOOGLE", "g-3", "lee@example.com")
                .await,
            Err(AppError::ProviderInUse)
        ));

        // Unlinking keeps one way to sign in.
        svc.unlink_oauth(&a.id, "GOOGLE").await.unwrap();
        assert!(matches!(
            svc.unlink_oauth(&a.id, "GITHUB").await,
            Err(AppError::LastSignInMethod)
        ));
        assert!(matches!(
            svc.unlink_oauth(&a.id, "GOOGLE").await,
            Err(AppError::NotLinked)
        ));
        svc.unlink_oauth(&local.id, "GOOGLE").await.unwrap();
        assert!(
            svc.sign_in_methods(&local.id)
                .await
                .unwrap()
                .providers
                .is_empty()
        );
    }

    #[tokio::test]
    async fn push_subscriptions_move_with_the_endpoint_and_go_with_the_purge() {
        for t in testing::databases().await {
            eprintln!("backend: {}", t.backend);
            push_subscriptions_on(t.db.clone()).await;
            t.cleanup().await;
        }
    }

    async fn push_subscriptions_on(db: DatabaseConnection) {
        let svc = service(&db);
        let mut ids = Vec::new();
        for name in ["pa", "pb"] {
            let u = svc
                .sign_up(
                    &format!("{name}@example.com"),
                    "long-enough-passphrase",
                    name,
                    Locale::Ko,
                    SignUpConsents::unchecked(Vec::new()),
                )
                .await
                .unwrap();
            ids.push(u.id);
        }
        let (a, b) = (&ids[0], &ids[1]);
        let sub = |last: &str, auth: &str| PushSubscription {
            endpoint: format!("https://fcm.googleapis.com/fcm/send/{last}"),
            p256dh: "p".into(),
            auth: auth.into(),
        };
        let repo = SeaOrmPushSubscriptions::new(db.clone());
        repo.save(a, &sub("one", "x"), 10).await.unwrap();
        repo.save(a, &sub("two", "x"), 10).await.unwrap();
        // Saved again: one row, with the new keys. Order is by second, so
        // rows saved within one second come back in either order.
        repo.save(a, &sub("one", "y"), 10).await.unwrap();
        let mut list = repo.active_for(a, 10).await.unwrap();
        list.sort_by(|l, r| l.endpoint.cmp(&r.endpoint));
        assert_eq!(list, vec![sub("one", "y"), sub("two", "x")]);
        assert_eq!(repo.active_for(a, 1).await.unwrap().len(), 1);

        repo.deactivate(b, &sub("two", "x").endpoint).await.unwrap();
        assert_eq!(repo.active_for(a, 10).await.unwrap().len(), 2);
        repo.deactivate(a, &sub("two", "x").endpoint).await.unwrap();
        assert_eq!(repo.active_for(a, 10).await.unwrap(), vec![sub("one", "y")]);
        repo.save(b, &sub("one", "z"), 10).await.unwrap();
        assert!(repo.active_for(a, 10).await.unwrap().is_empty());
        repo.deactivate_endpoint(&sub("one", "z").endpoint)
            .await
            .unwrap();
        assert!(repo.active_for(b, 10).await.unwrap().is_empty());
        repo.save(b, &sub("one", "z"), 10).await.unwrap();
        // Rows beyond the latest `keep` are deleted.
        repo.save(b, &sub("three", "z"), 1).await.unwrap();
        let rows = push_subscriptions::Entity::find()
            .filter(push_subscriptions::Column::UserId.eq(b.as_str()))
            .all(&db)
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].endpoint.ends_with("/three"));

        let users = SeaOrmUserRepository::new(db.clone());
        svc.withdraw(b).await.unwrap();
        let purged = users
            .purge_withdrawn_before(SystemTime::now() + std::time::Duration::from_secs(60), 10)
            .await
            .unwrap();
        assert_eq!(purged, 1);
        let left = push_subscriptions::Entity::find().all(&db).await.unwrap();
        assert!(left.iter().all(|m| m.user_id == *a), "{left:?}");
    }

    #[tokio::test]
    async fn comment_notification_is_idempotent() {
        for t in testing::databases().await {
            eprintln!("backend: {}", t.backend);
            comment_notification_is_idempotent_on(t.db.clone()).await;
            t.cleanup().await;
        }
    }

    async fn comment_notification_is_idempotent_on(db: DatabaseConnection) {
        let svc = service(&db);
        let author = svc
            .sign_up(
                "a@example.com",
                "long-enough-passphrase",
                "a",
                Locale::Ko,
                SignUpConsents::unchecked(Vec::new()),
            )
            .await
            .unwrap();
        let notifications = NotificationService::new(
            SeaOrmNotificationRepository::new(db.clone()),
            SeaOrmUserRepository::new(db.clone()),
        );
        let event = CommentCreated {
            event_id: "evt-1".into(),
            post_id: "p1".into(),
            comment_id: "c1".into(),
            post_author_id: author.id.clone(),
            commenter_id: "someone".into(),
        };
        assert!(notifications.on_comment_created(&event).await.unwrap());
        assert!(
            !notifications.on_comment_created(&event).await.unwrap(),
            "a redelivered event is not stored again"
        );
        let list = notifications.latest(&author.id).await.unwrap();
        assert_eq!(list.len(), 1);
        let payload: serde_json::Value = serde_json::from_str(&list[0].payload_json).unwrap();
        assert_eq!(
            payload,
            serde_json::json!({"postId": "p1", "commentId": "c1"})
        );
        assert_eq!(list[0].read_at, None);

        let repo = SeaOrmNotificationRepository::new(db.clone());
        let ids = ["evt-1".to_string(), "unknown".to_string()];
        let first = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000);
        let part = std::time::Duration::from_millis(500);
        let later = first + std::time::Duration::from_secs(60);
        for (member, at, want) in [
            ("someone", first, None),
            (author.id.as_str(), first, Some(first)),
            (author.id.as_str(), later, Some(first)),
        ] {
            repo.mark_read(member, &ids, at + part).await.unwrap();
            let list = notifications.latest(&author.id).await.unwrap();
            assert_eq!(list[0].read_at, want, "as {member} at {at:?}");
        }

        let before = notifications.latest(&author.id).await.unwrap();
        assert!(!notifications.on_comment_created(&event).await.unwrap());
        let after = notifications.latest(&author.id).await.unwrap();
        assert_eq!(after[0].created_at, before[0].created_at);
        assert_eq!(after[0].read_at, Some(first), "a redelivery keeps it read");

        for (id, millis) in [("a", 10_000), ("c", 20_000), ("b", 20_500)] {
            let n = Notification {
                id: id.into(),
                created_at: before[0].created_at + std::time::Duration::from_millis(millis),
                read_at: None,
                ..before[0].clone()
            };
            assert!(repo.insert_if_absent(n).await.unwrap());
        }
        let list = notifications.latest(&author.id).await.unwrap();
        let ids: Vec<_> = list.iter().map(|n| n.id.as_str()).collect();
        assert_eq!(ids, ["c", "b", "a", "evt-1"], "newest first, then by id");
    }

    #[tokio::test]
    async fn consent_history_is_recorded_with_sign_up_and_purged_with_the_member() {
        for t in testing::databases().await {
            eprintln!("backend: {}", t.backend);
            consent_history_on(t.db.clone()).await;
            t.cleanup().await;
        }
    }

    async fn consent_history_on(db: DatabaseConnection) {
        let now = blueprint_db::now();
        for (id, kind, version, required, days) in [
            ("tos-1", "TOS", "1", true, 10),
            ("tos-2", "TOS", "2", true, 1),
            ("mkt-1", "MARKETING", "1", false, 10),
        ] {
            terms::ActiveModel {
                id: Set(id.into()),
                kind: Set(kind.into()),
                version: Set(version.into()),
                title: Set(kind.into()),
                content: Set("text".into()),
                content_url: Set(None),
                required: Set(required),
                effective_at: Set(now - time::Duration::days(days)),
                created_at: Set(now),
            }
            .insert(&db)
            .await
            .unwrap();
        }
        let repo = SeaOrmTermsRepository::new(db.clone());
        let users = SeaOrmUserRepository::new(db.clone());
        let terms_svc = user_application::TermsService::new(repo.clone(), users.clone());
        let mut current: Vec<String> = terms_svc
            .in_effect(Locale::Ko)
            .await
            .unwrap()
            .into_iter()
            .map(|t| t.id)
            .collect();
        current.sort();
        assert_eq!(current, ["mkt-1", "tos-2"]);
        let versions = terms_svc.versions("TOS", Locale::En).await.unwrap();
        assert_eq!(versions[0].id, "tos-2");

        let consents = terms_svc
            .sign_up_consents(&["tos-2".to_string()], Locale::Ko)
            .await
            .unwrap();
        let svc = service(&db);
        let passphrase = uuid::Uuid::now_v7().to_string();
        let kim = svc
            .sign_up("kim@example.com", &passphrase, "kim", Locale::Ko, consents)
            .await
            .unwrap();
        terms_svc
            .answer(&kim.id, &[("mkt-1".into(), true)], Locale::Ko)
            .await
            .unwrap();
        terms_svc
            .answer(&kim.id, &[("mkt-1".into(), false)], Locale::Ko)
            .await
            .unwrap();
        let page = terms_svc
            .history(&kim.id, &PageRequest::default())
            .await
            .unwrap();
        let entries: Vec<_> = page
            .items
            .iter()
            .map(|r| (r.terms_id.as_str(), r.action))
            .collect();
        assert_eq!(
            entries,
            [
                ("mkt-1", ConsentAction::Withdrawn),
                ("mkt-1", ConsentAction::Agreed),
                ("tos-2", ConsentAction::Agreed),
            ]
        );
        let status = terms_svc.status(&kim.id, Locale::Ko).await.unwrap();
        assert!(status.items.iter().all(|s| s.agreed() == s.terms.required));

        svc.withdraw(&kim.id).await.unwrap();
        let purged = users
            .purge_withdrawn_before(SystemTime::now() + std::time::Duration::from_secs(60), 10)
            .await
            .unwrap();
        assert_eq!(purged, 1);
        assert_eq!(
            repo.history(&kim.id, &PageRequest::default())
                .await
                .unwrap()
                .total_elements,
            0
        );
    }

    #[tokio::test]
    async fn password_change_needs_the_current_password() {
        for t in testing::databases().await {
            eprintln!("backend: {}", t.backend);
            password_change_on(t.db.clone()).await;
            t.cleanup().await;
        }
    }

    async fn password_change_on(db: DatabaseConnection) {
        let svc = service(&db);
        let kim = svc
            .sign_up(
                "kim@example.com",
                "long-enough-passphrase",
                "kim",
                Locale::Ko,
                SignUpConsents::unchecked(Vec::new()),
            )
            .await
            .unwrap();
        assert!(matches!(
            svc.change_password(&kim.id, "wrong-passphrase-1", "another-long-passphrase")
                .await,
            Err(AppError::InvalidCredentials)
        ));
        assert!(matches!(
            svc.change_password(&kim.id, "long-enough-passphrase", "short")
                .await,
            Err(AppError::Invalid(_))
        ));
        svc.change_password(&kim.id, "long-enough-passphrase", "another-long-passphrase")
            .await
            .unwrap();
        let row = users::Entity::find_by_id(kim.id.clone())
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert!(row.password_changed_at.is_some());
        assert!(
            svc.sign_in_local("kim@example.com", "long-enough-passphrase")
                .await
                .is_err()
        );
        assert!(
            svc.sign_in_local("kim@example.com", "another-long-passphrase")
                .await
                .is_ok()
        );

        let oauth = svc
            .sign_in_oauth("GOOGLE", "g-9", "g9@example.com", Some("g"), Locale::Ko)
            .await
            .unwrap()
            .signed_in()
            .unwrap();
        assert!(matches!(
            svc.change_password(&oauth.id, "anything-at-all-123", "another-long-passphrase")
                .await,
            Err(AppError::NoPassword)
        ));
    }

    #[tokio::test]
    async fn a_password_reset_unlinks_the_providers_of_an_unverified_account() {
        for t in testing::databases().await {
            eprintln!("backend: {}", t.backend);
            password_reset_on(t.db.clone()).await;
            t.cleanup().await;
        }
    }

    async fn password_reset_on(db: DatabaseConnection) {
        let svc = service(&db);
        let repo = SeaOrmUserRepository::new(db.clone());
        let row = |id: String| {
            let db = db.clone();
            async move {
                users::Entity::find_by_id(id)
                    .one(&db)
                    .await
                    .unwrap()
                    .unwrap()
            }
        };
        let providers = |id: String| {
            let db = db.clone();
            async move {
                let mut found: Vec<String> = user_identities::Entity::find()
                    .filter(user_identities::Column::UserId.eq(id))
                    .all(&db)
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|i| i.provider)
                    .collect();
                found.sort();
                found
            }
        };
        let kim = svc
            .sign_up(
                "kim@example.com",
                &uuid::Uuid::now_v7().to_string(),
                "kim",
                Locale::Ko,
                SignUpConsents::unchecked(Vec::new()),
            )
            .await
            .unwrap();
        repo.link_identity(&kim.id, OAuthProvider::GitHub, "gh-1", false)
            .await
            .unwrap();
        user_identities::ActiveModel {
            provider: Set("local".into()),
            provider_uid: Set(kim.id.clone()),
            user_id: Set(kim.id.clone()),
            created_at: Set(blueprint_db::now()),
        }
        .insert(&db)
        .await
        .unwrap();
        let totp = StoredTotp {
            sealed: "sealed".into(),
            key_version: 1,
        };
        assert!(
            repo.enable_totp(&kim.id, totp, 1, vec!["h1".into()])
                .await
                .unwrap()
        );
        repo.keep_provider_photo(&kim.id, OAuthProvider::GitHub, "gh-1", Some("https://x/1"))
            .await
            .unwrap();
        let before = row(kim.id.clone()).await;
        assert!(before.email_verified_at.is_none());
        let old = before.password_hash.clone().unwrap();

        assert_eq!(
            repo.reset_password(&kim.id, "another hash", "new-1".into())
                .await
                .unwrap(),
            None
        );
        assert_eq!(row(kim.id.clone()).await, before, "nothing changed");
        assert_eq!(providers(kim.id.clone()).await.len(), 2);

        let done = repo
            .reset_password(&kim.id, &old, "new-1".into())
            .await
            .unwrap();
        assert_eq!(
            done,
            Some(PasswordReset {
                identities_removed: 1
            })
        );
        let after = row(kim.id.clone()).await;
        assert_eq!(after.password_hash.as_deref(), Some("new-1"));
        assert!(after.password_changed_at.is_some());
        assert!(after.email_verified_at.is_some());
        assert_eq!(providers(kim.id.clone()).await, ["local"]);
        let photos = user_avatars::Entity::find().all(&db).await.unwrap();
        assert!(photos.is_empty(), "the photo goes with the provider");
        let sent = member_events(&db).await;
        assert_eq!(sent.last().unwrap().avatar_url, None);
        assert_eq!(
            sent[sent.len() - 2].avatar_url.as_deref(),
            Some("https://x/1")
        );
        let (_, totp) = repo.find_active_totp(&kim.id).await.unwrap().unwrap();
        assert!(totp.totp.is_some(), "TOTP stays");
        assert_eq!(totp.recovery_codes_left, 1);

        repo.link_identity(&kim.id, OAuthProvider::GitHub, "gh-2", false)
            .await
            .unwrap();
        let done = repo
            .reset_password(&kim.id, "new-1", "new-2".into())
            .await
            .unwrap();
        assert_eq!(
            done,
            Some(PasswordReset {
                identities_removed: 0
            }),
            "a verified account keeps its providers"
        );
        assert_eq!(
            row(kim.id.clone()).await.email_verified_at,
            after.email_verified_at
        );

        svc.withdraw(&kim.id).await.unwrap();
        assert_eq!(
            repo.reset_password(&kim.id, "new-2", "new-3".into())
                .await
                .unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn the_photo_follows_the_upload_and_then_the_last_linked_provider() {
        for t in testing::databases().await {
            eprintln!("backend: {}", t.backend);
            photos_on(t.db.clone()).await;
            t.cleanup().await;
        }
    }

    async fn photos_on(db: DatabaseConnection) {
        const GOOGLE: &str = "https://lh3.googleusercontent.com/a/1";
        const GITHUB: &str = "https://avatars.githubusercontent.com/u/1?v=4";
        const UPLOAD: &str = "https://photos.example/avatars/1";
        let svc = service(&db);
        let repo = SeaOrmUserRepository::new(db.clone());
        let shown = |id: String| {
            let svc = service(&db);
            async move { svc.avatar(&id).await.unwrap().map(|a| a.url) }
        };
        let kim = svc
            .sign_in_oauth("GOOGLE", "g-1", "kim@example.com", Some("kim"), Locale::Ko)
            .await
            .unwrap()
            .signed_in()
            .unwrap()
            .id;
        let follow = async |provider: &str, uid: &str, url: Option<&str>| {
            svc.follow_provider_photo(&kim, provider, uid, url)
                .await
                .unwrap();
        };
        assert_eq!(shown(kim.clone()).await, None);
        follow("GOOGLE", "g-1", Some(GOOGLE)).await;
        assert_eq!(shown(kim.clone()).await.as_deref(), Some(GOOGLE));
        follow("GITHUB", "gh-1", Some(GITHUB)).await;
        assert_eq!(
            shown(kim.clone()).await.as_deref(),
            Some(GOOGLE),
            "GitHub is not linked"
        );

        repo.link_identity(&kim, OAuthProvider::GitHub, "gh-1", false)
            .await
            .unwrap();
        follow("GITHUB", "gh-1", Some(GITHUB)).await;
        // A sign-in with the provider linked first does not take the photo back.
        follow(
            "GOOGLE",
            "g-1",
            Some("https://lh3.googleusercontent.com/a/2"),
        )
        .await;
        assert_eq!(shown(kim.clone()).await.as_deref(), Some(GITHUB));

        repo.begin_upload(&kim, UPLOAD).await.unwrap();
        assert_eq!(shown(kim.clone()).await.as_deref(), Some(GITHUB));
        let versioned = format!("{UPLOAD}?v=2");
        repo.finish_upload(&kim, &versioned).await.unwrap();
        assert_eq!(shown(kim.clone()).await, Some(versioned.clone()));
        repo.hide_upload(&kim).await.unwrap();
        assert_eq!(shown(kim.clone()).await.as_deref(), Some(GITHUB));
        assert_eq!(repo.upload_url(&kim).await.unwrap(), Some(versioned));

        // The provider no longer gives a photo, or gives one from elsewhere.
        follow("GITHUB", "gh-1", Some("https://example.com/kim.png")).await;
        assert_ne!(shown(kim.clone()).await.as_deref(), Some(GITHUB));
        follow("GITHUB", "gh-1", Some(GITHUB)).await;
        repo.unlink_identity(&kim, OAuthProvider::GitHub)
            .await
            .unwrap();
        follow("GITHUB", "gh-1", Some(GITHUB)).await;
        let sources = || async {
            let mut found: Vec<String> = user_avatars::Entity::find()
                .all(&db)
                .await
                .unwrap()
                .into_iter()
                .map(|p| p.source)
                .collect();
            found.sort();
            found
        };
        assert_eq!(sources().await, ["GOOGLE", "UPLOAD"]);

        assert!(repo.orphaned_uploads(None, 10).await.unwrap().is_empty());
        svc.withdraw(&kim).await.unwrap();
        assert!(repo.restore(&kim, SystemTime::UNIX_EPOCH).await.unwrap());
        svc.withdraw(&kim).await.unwrap();
        assert!(repo.orphaned_uploads(None, 10).await.unwrap().is_empty());
        let soon = SystemTime::now() + std::time::Duration::from_secs(60);
        assert_eq!(repo.purge_withdrawn_before(soon, 10).await.unwrap(), 1);
        assert_eq!(sources().await, ["UPLOAD"], "the row leads to the file");
        let sent: Vec<Option<String>> = member_events(&db)
            .await
            .into_iter()
            .map(|e| e.avatar_url)
            .collect();
        let sent: Vec<Option<&str>> = sent.iter().map(Option::as_deref).collect();
        const GOOGLE_2: &str = "https://lh3.googleusercontent.com/a/2";
        assert_eq!(
            sent,
            [
                None,
                Some(GOOGLE),
                Some(GITHUB),
                Some("https://photos.example/avatars/1?v=2"),
                Some(GITHUB),
                Some(GOOGLE_2),
                Some(GITHUB),
                Some(GOOGLE_2),
                None,
                Some(GOOGLE_2),
                None,
                None,
            ],
            "one event for each change of the photo shown"
        );
        // A release that does not know the table leaves links behind.
        save_photo(&db, &kim, "GITHUB", "https://x.example", true)
            .await
            .unwrap();
        repo.forget_orphaned_links().await.unwrap();
        assert_eq!(sources().await, ["UPLOAD"]);
        let orphans = repo.orphaned_uploads(None, 10).await.unwrap();
        assert_eq!(orphans.len(), 1);
        assert_eq!(orphans[0].user_id, kim);
        assert!(
            repo.orphaned_uploads(Some(&kim), 10)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn a_local_sign_in_links_once_beside_the_providers() {
        for t in testing::databases().await {
            eprintln!("backend: {}", t.backend);
            local_link_on(t.db.clone()).await;
            t.cleanup().await;
        }
    }

    async fn local_link_on(db: DatabaseConnection) {
        let svc = service(&db);
        let repo = SeaOrmUserRepository::new(db.clone());
        let social = |sub: &'static str, email: &'static str| {
            let svc = &svc;
            async move {
                svc.sign_in_oauth("GOOGLE", sub, email, Some(sub), Locale::Ko)
                    .await
                    .unwrap()
                    .signed_in()
                    .unwrap()
            }
        };
        let lee = social("g-lee", "lee@example.com").await;
        let rows = |id: String| {
            let db = db.clone();
            async move {
                let mut found: Vec<String> = user_identities::Entity::find()
                    .filter(user_identities::Column::UserId.eq(id))
                    .all(&db)
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|i| i.provider)
                    .collect();
                found.sort();
                found
            }
        };

        assert_eq!(
            repo.link_password(&lee.id, "hash-1".into()).await.unwrap(),
            LocalLinked::Linked
        );
        let after = users::Entity::find_by_id(lee.id.clone())
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(after.password_hash.as_deref(), Some("hash-1"));
        assert!(after.password_changed_at.is_some());
        assert!(after.email_verified_at.is_some());
        assert_eq!(rows(lee.id.clone()).await, ["GOOGLE", "local"]);
        let methods = repo.sign_in_methods(&lee.id).await.unwrap().unwrap();
        assert!(methods.password);
        assert_eq!(
            methods.providers,
            [OAuthProvider::Google],
            "local is no provider"
        );
        assert_eq!(
            repo.link_password(&lee.id, "hash-2".into()).await.unwrap(),
            LocalLinked::AlreadyLinked
        );
        // With a password, Google is no longer the last way to sign in.
        assert_eq!(
            repo.unlink_identity(&lee.id, OAuthProvider::Google)
                .await
                .unwrap(),
            Unlinked::Removed
        );
        assert_eq!(rows(lee.id.clone()).await, ["local"]);

        let park = social("g-park", "park@example.com").await;
        users::Entity::update_many()
            .col_expr(
                users::Column::SuspendedAt,
                Expr::value(Some(blueprint_db::now())),
            )
            .filter(users::Column::Id.eq(park.id.as_str()))
            .exec(&db)
            .await
            .unwrap();
        assert_eq!(
            repo.link_password(&park.id, "hash".into()).await.unwrap(),
            LocalLinked::NotFound
        );
        let choi = social("g-choi", "choi@example.com").await;
        svc.withdraw(&choi.id).await.unwrap();
        assert_eq!(
            repo.link_password(&choi.id, "hash".into()).await.unwrap(),
            LocalLinked::NotFound
        );
        assert_eq!(rows(choi.id.clone()).await, ["GOOGLE"]);
    }

    #[tokio::test]
    async fn verifying_an_email_stamps_it_once_and_only_for_an_active_member() {
        for t in testing::databases().await {
            eprintln!("backend: {}", t.backend);
            verify_email_on(t.db.clone()).await;
            t.cleanup().await;
        }
    }

    async fn verify_email_on(db: DatabaseConnection) {
        let repo = SeaOrmUserRepository::new(db.clone());
        let svc = service(&db);
        let consents = SignUpConsents::unchecked(Vec::new());
        let passphrase = uuid::Uuid::now_v7().to_string();
        let kim = svc
            .sign_up("kim@example.com", &passphrase, "kim", Locale::Ko, consents)
            .await
            .unwrap();
        let verified_at = async || {
            let row = users::Entity::find_by_id(&kim.id).one(&db).await.unwrap();
            row.unwrap().email_verified_at
        };
        let google = async || {
            svc.sign_in_oauth("GOOGLE", "g-1", "kim@example.com", None, Locale::Ko)
                .await
                .unwrap()
        };
        assert!(matches!(google().await, OAuthSignIn::LinkRequired(_)));

        assert!(repo.verify_email(&kim.id).await.unwrap());
        assert!(verified_at().await.is_some());
        assert!(matches!(google().await, OAuthSignIn::SignedIn(_)));
        assert!(repo.verify_email(&kim.id).await.unwrap(), "a repeat");

        let earlier = blueprint_db::now() - time::Duration::hours(1);
        users::Entity::update_many()
            .col_expr(users::Column::EmailVerifiedAt, Expr::value(earlier))
            .filter(users::Column::Id.eq(&kim.id))
            .exec(&db)
            .await
            .unwrap();
        assert!(repo.verify_email(&kim.id).await.unwrap());
        assert_eq!(verified_at().await, Some(earlier), "the first time stays");

        svc.withdraw(&kim.id).await.unwrap();
        assert!(!repo.verify_email(&kim.id).await.unwrap());
        assert!(!repo.verify_email("nobody").await.unwrap());
    }

    #[tokio::test]
    async fn a_password_reset_waits_for_a_provider_being_linked() {
        for t in testing::databases().await {
            // SQLite has one writer and the test database one connection.
            if t.backend != "sqlite" {
                eprintln!("backend: {}", t.backend);
                reset_during_a_link_on(t.db.clone()).await;
            }
            t.cleanup().await;
        }
    }

    async fn reset_during_a_link_on(db: DatabaseConnection) {
        let repo = SeaOrmUserRepository::new(db.clone());
        let consents = SignUpConsents::unchecked(Vec::new());
        let passphrase = uuid::Uuid::now_v7().to_string();
        let kim = service(&db)
            .sign_up("kim@example.com", &passphrase, "kim", Locale::Ko, consents)
            .await
            .unwrap();
        // The steps of `link_identity`, not committed yet.
        let link = db.begin().await.unwrap();
        let member = active()
            .filter(users::Column::Id.eq(&kim.id))
            .lock_exclusive()
            .one(&link)
            .await
            .unwrap()
            .unwrap();
        user_identities::ActiveModel {
            provider: Set("GITHUB".into()),
            provider_uid: Set("gh-1".into()),
            user_id: Set(kim.id.clone()),
            created_at: Set(blueprint_db::now()),
        }
        .insert(&link)
        .await
        .unwrap();

        let old = member.password_hash.unwrap();
        let id = kim.id.clone();
        let reset =
            tokio::spawn(async move { repo.reset_password(&id, &old, "new-1".into()).await });
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(!reset.is_finished(), "waits for the link");
        link.commit().await.unwrap();
        assert_eq!(
            reset.await.unwrap().unwrap(),
            Some(PasswordReset {
                identities_removed: 1
            }),
            "the new link goes too"
        );
    }

    #[tokio::test]
    async fn republishing_sends_a_photo_changed_meanwhile() {
        for t in testing::databases().await {
            // SQLite has one writer and the test database one connection.
            if t.backend != "sqlite" {
                eprintln!("backend: {}", t.backend);
                photo_during_a_republish_on(t.db.clone()).await;
            }
            t.cleanup().await;
        }
    }

    async fn photo_during_a_republish_on(db: DatabaseConnection) {
        const NEW: &str = "https://photos.example/avatars/1?v=2";
        let repo = SeaOrmUserRepository::new(db.clone());
        let mut ids = Vec::new();
        for name in ["a", "b"] {
            let user = service(&db)
                .sign_in_oauth(
                    "GOOGLE",
                    name,
                    &format!("{name}@example.com"),
                    None,
                    Locale::Ko,
                )
                .await
                .unwrap()
                .signed_in()
                .unwrap();
            ids.push(user.id);
        }
        ids.sort();
        let last = ids.remove(1);
        // The steps of `finish_upload`, not committed yet.
        let upload = db.begin().await.unwrap();
        lock_member(&upload, &last).await.unwrap();
        save_photo(&upload, &last, PhotoSource::Upload.as_str(), NEW, true)
            .await
            .unwrap();

        let republish = tokio::spawn(async move { repo.republish_after(None, 10).await });
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(!republish.is_finished(), "waits for the upload");
        upload.commit().await.unwrap();
        republish.await.unwrap().unwrap();
        let sent = member_events(&db).await;
        let newest = sent
            .iter()
            .filter(|e| e.user_id == last)
            .max_by_key(|e| e.version)
            .unwrap();
        assert_eq!(newest.avatar_url.as_deref(), Some(NEW));
    }

    #[tokio::test]
    async fn consent_rows_cannot_be_updated_and_a_taken_seq_is_reported() {
        for t in testing::databases().await {
            eprintln!("backend: {}", t.backend);
            append_only_on(t.db.clone()).await;
            t.cleanup().await;
        }
    }

    async fn append_only_on(db: DatabaseConnection) {
        let now = blueprint_db::now();
        terms::ActiveModel {
            id: Set("mkt".into()),
            kind: Set("MARKETING".into()),
            version: Set("1".into()),
            title: Set("m".into()),
            content: Set("text".into()),
            content_url: Set(None),
            required: Set(false),
            effective_at: Set(now),
            created_at: Set(now),
        }
        .insert(&db)
        .await
        .unwrap();
        let kim = service(&db)
            .sign_up(
                "kim@example.com",
                "long-enough-passphrase",
                "kim",
                Locale::Ko,
                SignUpConsents::unchecked(vec!["mkt".into()]),
            )
            .await
            .unwrap();
        let repo = SeaOrmTermsRepository::new(db.clone());
        // seq 1 is taken by the sign-up entry: a writer that read before it
        // must not add a second entry 1.
        let txn = db.begin().await.unwrap();
        let taken = append_consents(
            &txn,
            &kim.id,
            0,
            vec![("mkt".into(), ConsentAction::Withdrawn, Locale::En)],
            now,
        )
        .await;
        assert!(taken.as_ref().is_err_and(is_unique_violation), "{taken:?}");
        drop(txn);
        assert!(
            !repo
                .append(
                    &kim.id,
                    0,
                    vec![("mkt".into(), ConsentAction::Withdrawn, Locale::En)]
                )
                .await
                .unwrap()
        );
        let last = repo.last_seq(&kim.id).await.unwrap();
        assert!(
            repo.append(
                &kim.id,
                last,
                vec![("mkt".into(), ConsentAction::Withdrawn, Locale::En)]
            )
            .await
            .unwrap()
        );

        let read_in: Vec<Option<String>> = terms_consents::Entity::find()
            .select_only()
            .column(terms_consents::Column::Locale)
            .order_by_asc(terms_consents::Column::Seq)
            .into_tuple()
            .all(&db)
            .await
            .unwrap();
        assert_eq!(read_in, [Some("ko".to_string()), Some("en".to_string())]);
        // An entry of a release that did not record the language.
        db.execute_unprepared(&format!(
            "INSERT INTO terms_consents (id, user_id, seq, terms_id, action, occurred_at) \
             SELECT 'old', user_id, 3, terms_id, 'agreed', occurred_at \
             FROM terms_consents WHERE user_id = '{}' AND seq = 1",
            kim.id
        ))
        .await
        .unwrap();
        let latest = repo
            .latest_consents(&kim.id, &["mkt".into()])
            .await
            .unwrap();
        assert_eq!(latest[0].action, ConsentAction::Agreed);
        db.execute_unprepared(
            "INSERT INTO terms_translations (terms_id, locale, title, content, created_at) \
             VALUES ('mkt', 'en', 't', 'c', '2026-01-01 00:00:00')",
        )
        .await
        .unwrap();

        for sql in [
            "UPDATE terms SET content = 'changed'",
            "UPDATE terms_translations SET content = 'changed'",
            "UPDATE terms_consents SET action = 'agreed'",
        ] {
            assert!(db.execute_unprepared(sql).await.is_err(), "{sql}");
        }
    }

    #[tokio::test]
    async fn the_audit_log_is_filtered_and_append_only() {
        use blueprint_db::audit::{self, NewAuditEntry};
        use blueprint_query::audit::AuditFilter;

        for t in testing::databases().await {
            for (id, actor, action, target) in [
                ("a1", "admin-1", "member.suspend", "m1"),
                ("a2", "admin-1", "member.unsuspend", "m1"),
                ("a3", "admin-2", "terms.publish", "t1"),
            ] {
                let entry = NewAuditEntry {
                    id: id.into(),
                    actor_id: actor,
                    action,
                    target_id: target,
                    detail: r#"{"reason":"spam"}"#.into(),
                };
                audit::append(&t.db, entry).await.unwrap();
            }
            let page = PageRequest::new(0, 2).unwrap();
            let ids = async |filter: AuditFilter| {
                let found = audit::page(&t.db, &filter, &page).await.unwrap();
                let ids: Vec<String> = found.items.into_iter().map(|e| e.id).collect();
                (ids.join(","), found.total_elements)
            };
            let all = AuditFilter::default;
            assert_eq!(ids(all()).await, ("a3,a2".into(), 3), "{}", t.backend);
            let filter = AuditFilter {
                actor_id: Some("admin-1".into()),
                target_id: Some("m1".into()),
                action: Some("member.suspend".into()),
                ..all()
            };
            assert_eq!(ids(filter).await, ("a1".into(), 1), "{}", t.backend);
            let past = blueprint_query::Period::parse(None, Some("2020-01-01")).unwrap();
            let filter = AuditFilter {
                period: past,
                ..all()
            };
            assert_eq!(ids(filter).await, (String::new(), 0), "{}", t.backend);

            let first = audit::page(&t.db, &all(), &page)
                .await
                .unwrap()
                .items
                .remove(0);
            assert_eq!(first.target_type, "terms");
            for sql in [
                "UPDATE admin_audit_log SET actor_id = 'x' WHERE id = 'a1'",
                "DELETE FROM admin_audit_log WHERE id = 'a1'",
            ] {
                assert!(t.db.execute_unprepared(sql).await.is_err(), "{sql}");
            }
            t.cleanup().await;
        }
    }
}
