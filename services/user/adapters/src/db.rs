//! SeaORM implementation of the persistence ports.
//!
//! Soft-delete rule: every query that loads members filters
//! `deleted_at IS NULL` through [`active`]. Keep new queries going through it.

use std::time::SystemTime;

use sea_orm::entity::prelude::*;
use sea_orm::sea_query::OnConflict;
use sea_orm::{
    ActiveValue::Set, Condition, DatabaseConnection, QueryOrder, QuerySelect, TransactionTrait,
};
use time::OffsetDateTime;
use user_application::{InfraError, Inserted, NewUser, NotificationRepository, UserRepository};
use user_domain::{Email, Nickname, Notification, OAuthProvider, Role, User};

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
        pub created_at: TimeDateTimeWithTimeZone,
        pub updated_at: TimeDateTimeWithTimeZone,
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

fn infra(e: DbErr) -> InfraError {
    InfraError(e.to_string())
}

/// Members that have not withdrawn.
fn active() -> Select<users::Entity> {
    users::Entity::find().filter(users::Column::DeletedAt.is_null())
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
    })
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
            created_at: Set(now),
            updated_at: Set(now),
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
                user_id: Set(id),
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

    async fn withdraw(&self, id: &str) -> Result<bool, InfraError> {
        let now = blueprint_db::now();
        let txn = self.db.begin().await.map_err(infra)?;
        let res = users::Entity::update_many()
            .col_expr(users::Column::Email, Expr::value(Option::<String>::None))
            .col_expr(
                users::Column::PasswordHash,
                Expr::value(Option::<String>::None),
            )
            .col_expr(users::Column::Nickname, Expr::value("withdrawn"))
            .col_expr(users::Column::Role, Expr::value(Option::<String>::None))
            .col_expr(users::Column::UpdatedAt, Expr::value(now))
            .col_expr(users::Column::DeletedAt, Expr::value(Some(now)))
            .filter(users::Column::Id.eq(id))
            .filter(users::Column::DeletedAt.is_null())
            .exec(&txn)
            .await
            .map_err(infra)?;
        if res.rows_affected == 0 {
            return Ok(false);
        }
        // OAuth identities are personal data too, and must be free for a new
        // account.
        user_identities::Entity::delete_many()
            .filter(user_identities::Column::UserId.eq(id))
            .exec(&txn)
            .await
            .map_err(infra)?;
        txn.commit().await.map_err(infra)?;
        Ok(true)
    }

    async fn purge_withdrawn_before(&self, cutoff: SystemTime) -> Result<u64, InfraError> {
        let cutoff = blueprint_db::truncate(OffsetDateTime::from(cutoff));
        let txn = self.db.begin().await.map_err(infra)?;
        let ids: Vec<String> = users::Entity::find()
            .select_only()
            .column(users::Column::Id)
            .filter(users::Column::DeletedAt.lt(cutoff))
            .into_tuple()
            .all(&txn)
            .await
            .map_err(infra)?;
        if ids.is_empty() {
            return Ok(0);
        }
        // Explicit child deletes: SQLite enforces ON DELETE CASCADE only with
        // PRAGMA foreign_keys=ON.
        notifications::Entity::delete_many()
            .filter(notifications::Column::UserId.is_in(ids.clone()))
            .exec(&txn)
            .await
            .map_err(infra)?;
        let res = users::Entity::delete_many()
            .filter(Condition::all().add(users::Column::Id.is_in(ids)))
            .exec(&txn)
            .await
            .map_err(infra)?;
        txn.commit().await.map_err(infra)?;
        Ok(res.rows_affected)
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
    async fn insert_if_absent(&self, n: Notification) -> Result<(), InfraError> {
        let model = notifications::ActiveModel {
            id: Set(n.id),
            user_id: Set(n.user_id),
            kind: Set(n.kind),
            payload: Set(n.payload_json),
            created_at: Set(blueprint_db::now()),
            read_at: Set(None),
        };
        let res = notifications::Entity::insert(model)
            .on_conflict(
                // `do_nothing_on` because MySQL has no DO NOTHING: it becomes
                // `ON DUPLICATE KEY UPDATE id = id` there.
                OnConflict::column(notifications::Column::Id)
                    .do_nothing_on([notifications::Column::Id])
                    .to_owned(),
            )
            .exec_without_returning(&self.db)
            .await;
        match res {
            Ok(_) | Err(DbErr::RecordNotInserted) => Ok(()),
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
        ],
    };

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
    use user_application::{CommentCreated, NotificationService, UserService};

    use super::*;
    use crate::crypto::Argon2Hasher;

    fn service(db: &DatabaseConnection) -> UserService<SeaOrmUserRepository, Argon2Hasher> {
        UserService::new(SeaOrmUserRepository::new(db.clone()), Argon2Hasher)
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
            .sign_up("Kim@Example.com", "long-enough-passphrase", "kim")
            .await
            .unwrap();
        assert!(matches!(
            svc.sign_up("kim@example.com", "long-enough-passphrase", "other")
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
        // Email was erased, so it can be registered again.
        let again = svc
            .sign_up("kim@example.com", "long-enough-passphrase", "kim2")
            .await
            .unwrap();
        assert_ne!(again.id, user.id);

        // Purge removes the withdrawn row only.
        let repo = SeaOrmUserRepository::new(db.clone());
        let soon = std::time::SystemTime::now() + std::time::Duration::from_secs(2);
        assert_eq!(repo.purge_withdrawn_before(soon).await.unwrap(), 1);
        assert!(svc.me(&again.id).await.is_ok());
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
        svc.sign_up("kim@example.com", "long-enough-passphrase", "kim")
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
    async fn oauth_creates_once_and_does_not_take_over_local_email() {
        for t in testing::databases().await {
            eprintln!("backend: {}", t.backend);
            oauth_creates_once_and_does_not_take_over_local_email_on(t.db.clone()).await;
            t.cleanup().await;
        }
    }

    async fn oauth_creates_once_and_does_not_take_over_local_email_on(db: DatabaseConnection) {
        let svc = service(&db);
        let local = svc
            .sign_up("lee@example.com", "long-enough-passphrase", "lee")
            .await
            .unwrap();

        let a = svc
            .sign_in_oauth("GOOGLE", "g-1", "lee@example.com", Some("Lee"))
            .await
            .unwrap();
        assert_ne!(a.id, local.id);
        assert_eq!(a.email, None);
        let b = svc
            .sign_in_oauth("GOOGLE", "g-1", "lee@example.com", Some("Lee"))
            .await
            .unwrap();
        assert_eq!(a.id, b.id);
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
            .sign_up("a@example.com", "long-enough-passphrase", "a")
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
        notifications
            .on_comment_created(event.clone())
            .await
            .unwrap();
        notifications.on_comment_created(event).await.unwrap();
        let list = notifications.latest(&author.id).await.unwrap();
        assert_eq!(list.len(), 1);
        let payload: serde_json::Value = serde_json::from_str(&list[0].payload_json).unwrap();
        assert_eq!(
            payload,
            serde_json::json!({"postId": "p1", "commentId": "c1"})
        );
    }
}
