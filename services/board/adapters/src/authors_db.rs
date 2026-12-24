//! SeaORM implementation of the author copy (`member_profiles`). The query
//! side reads it in [`crate::read_db`].

use board_application::InfraError;
use board_application::authors::{AuthorProfiles, AuthorSnapshot, AuthorStatus};
use sea_orm::entity::prelude::*;
use sea_orm::{ActiveValue::Set, DatabaseConnection};

pub mod member_profiles {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "member_profiles")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub user_id: String,
        pub nickname: Option<String>,
        #[sea_orm(column_type = "String(StringLen::N(2048))", nullable)]
        pub avatar_url: Option<String>,
        pub status: String,
        pub version: i64,
        pub updated_at: TimeDateTimeWithTimeZone,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

fn infra(e: DbErr) -> InfraError {
    InfraError(e.to_string())
}

/// Stored status of an active member.
pub const ACTIVE: &str = "active";

fn status_str(s: AuthorStatus) -> &'static str {
    match s {
        AuthorStatus::Active => ACTIVE,
        AuthorStatus::Withdrawn => "withdrawn",
        AuthorStatus::Deleted => "deleted",
    }
}

#[derive(Clone)]
pub struct SeaOrmAuthorProfiles {
    db: DatabaseConnection,
}

impl SeaOrmAuthorProfiles {
    pub fn new(db: DatabaseConnection) -> Self {
        Self { db }
    }

    /// Overwrites the stored copy if it is older. Returns whether it did.
    async fn update_if_older(&self, s: &AuthorSnapshot) -> Result<bool, DbErr> {
        let res = member_profiles::Entity::update_many()
            .col_expr(
                member_profiles::Column::Nickname,
                Expr::value(s.nickname.clone()),
            )
            .col_expr(
                member_profiles::Column::AvatarUrl,
                Expr::value(s.avatar_url.clone()),
            )
            .col_expr(
                member_profiles::Column::Status,
                Expr::value(status_str(s.status)),
            )
            .col_expr(member_profiles::Column::Version, Expr::value(s.version))
            .col_expr(
                member_profiles::Column::UpdatedAt,
                Expr::value(blueprint_db::now()),
            )
            .filter(member_profiles::Column::UserId.eq(s.user_id.as_str()))
            .filter(member_profiles::Column::Version.lt(s.version))
            .exec(&self.db)
            .await?;
        Ok(res.rows_affected == 1)
    }
}

impl AuthorProfiles for SeaOrmAuthorProfiles {
    /// Stores the snapshot if newer; safe under concurrent delivery.
    async fn apply(&self, s: &AuthorSnapshot) -> Result<bool, InfraError> {
        if self.update_if_older(s).await.map_err(infra)? {
            return Ok(true);
        }
        let inserted = member_profiles::ActiveModel {
            user_id: Set(s.user_id.clone()),
            nickname: Set(s.nickname.clone()),
            avatar_url: Set(s.avatar_url.clone()),
            status: Set(status_str(s.status).to_string()),
            version: Set(s.version),
            updated_at: Set(blueprint_db::now()),
        }
        .insert(&self.db)
        .await;
        match inserted {
            Ok(_) => Ok(true),
            Err(e) if matches!(e.sql_err(), Some(SqlErr::UniqueConstraintViolation(_))) => {
                self.update_if_older(s).await.map_err(infra)
            }
            Err(e) => Err(infra(e)),
        }
    }
}

#[cfg(test)]
mod tests {
    use board_application::authors::AuthorService;

    use super::*;
    use crate::db::testing;
    use crate::read_db::active_authors;

    fn snap(user: &str, nickname: Option<&str>, status: AuthorStatus, v: i64) -> AuthorSnapshot {
        AuthorSnapshot {
            user_id: user.into(),
            nickname: nickname.map(str::to_string),
            avatar_url: nickname.map(|n| format!("https://photos.test/{n}")),
            status,
            version: v,
        }
    }

    #[tokio::test]
    async fn copies_keep_the_newest_snapshot_and_name_only_active_members() {
        for t in testing::databases().await {
            eprintln!("backend: {}", t.backend);
            copies_on(t.db.clone()).await;
            t.cleanup().await;
        }
    }

    async fn copies_on(db: DatabaseConnection) {
        // given
        let svc = AuthorService::new(
            SeaOrmAuthorProfiles::new(db.clone()),
            crate::likes_db::SeaOrmLikeStore::new(db.clone()),
            crate::reports_db::SeaOrmReportStore::new(db.clone()),
        );
        use AuthorStatus::{Active, Deleted, Withdrawn};
        // when
        assert!(svc.apply(snap("a", Some("lee"), Active, 2)).await.unwrap());
        assert!(!svc.apply(snap("a", Some("kim"), Active, 1)).await.unwrap());
        assert!(!svc.apply(snap("a", Some("lee"), Active, 2)).await.unwrap());
        assert!(svc.apply(snap("b", Some("park"), Active, 1)).await.unwrap());
        assert!(
            svc.apply(snap("c", Some("choi"), Withdrawn, 3))
                .await
                .unwrap()
        );
        assert!(svc.apply(snap("d", None, Deleted, 5)).await.unwrap());
        // then
        let names = active_authors(&db, ["a", "b", "c", "d", "e"])
            .await
            .unwrap();
        assert_eq!(names.len(), 2);
        let photo = names["a"].avatar_url.as_deref();
        assert_eq!(photo, Some("https://photos.test/lee"));
        assert_eq!(names["a"].nickname, "lee");
        assert_eq!(names["b"].nickname, "park");
        assert!(svc.apply(snap("c", Some("choi"), Active, 4)).await.unwrap());
        assert_eq!(
            active_authors(&db, ["c"]).await.unwrap()["c"].nickname,
            "choi"
        );
    }
}
