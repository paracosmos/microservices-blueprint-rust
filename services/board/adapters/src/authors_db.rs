//! SeaORM implementation of the author read model (`member_profiles`).

use std::collections::HashMap;

use board_application::InfraError;
use board_application::authors::{AuthorProfiles, AuthorSnapshot, AuthorStatus};
use sea_orm::entity::prelude::*;
use sea_orm::{
    ActiveValue::Set, ConnectionTrait, DatabaseConnection, DatabaseTransaction, QuerySelect,
    TransactionTrait,
};

use crate::db::append_event;
use crate::events::EnvelopeFactory;

pub mod member_profiles {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "member_profiles")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub user_id: String,
        pub nickname: Option<String>,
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

fn status_str(s: AuthorStatus) -> &'static str {
    match s {
        AuthorStatus::Active => "active",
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
}

/// Overwrites the stored copy if it is older. Returns whether it did.
async fn update_if_older<C: ConnectionTrait>(conn: &C, s: &AuthorSnapshot) -> Result<bool, DbErr> {
    let res = member_profiles::Entity::update_many()
        .col_expr(
            member_profiles::Column::Nickname,
            Expr::value(s.nickname.clone()),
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
        .exec(conn)
        .await?;
    Ok(res.rows_affected == 1)
}

/// Stores the snapshot if newer; safe under concurrent delivery. Runs in
/// `txn`; a lost insert race is rolled back to a savepoint.
async fn store(txn: &DatabaseTransaction, s: &AuthorSnapshot) -> Result<bool, DbErr> {
    if update_if_older(txn, s).await? {
        return Ok(true);
    }
    let savepoint = txn.begin().await?;
    let inserted = member_profiles::ActiveModel {
        user_id: Set(s.user_id.clone()),
        nickname: Set(s.nickname.clone()),
        status: Set(status_str(s.status).to_string()),
        version: Set(s.version),
        updated_at: Set(blueprint_db::now()),
    }
    .insert(&savepoint)
    .await;
    match inserted {
        Ok(_) => {
            savepoint.commit().await?;
            Ok(true)
        }
        Err(e) if matches!(e.sql_err(), Some(SqlErr::UniqueConstraintViolation(_))) => {
            savepoint.rollback().await?;
            update_if_older(txn, s).await
        }
        Err(e) => Err(e),
    }
}

impl AuthorProfiles for SeaOrmAuthorProfiles {
    /// Stores the snapshot if newer and, in the same transaction, records
    /// `board.author.changed` so the search index follows.
    async fn apply(&self, s: &AuthorSnapshot) -> Result<bool, InfraError> {
        let txn = self.db.begin().await.map_err(infra)?;
        let stored = store(&txn, s).await.map_err(infra)?;
        if stored {
            append_event(&txn, EnvelopeFactory::author_changed(&s.user_id)).await?;
        }
        txn.commit().await.map_err(infra)?;
        Ok(stored)
    }

    async fn nicknames(&self, user_ids: &[String]) -> Result<HashMap<String, String>, InfraError> {
        let rows: Vec<(String, Option<String>)> = member_profiles::Entity::find()
            .select_only()
            .column(member_profiles::Column::UserId)
            .column(member_profiles::Column::Nickname)
            .filter(member_profiles::Column::UserId.is_in(user_ids.to_vec()))
            .filter(member_profiles::Column::Status.eq(status_str(AuthorStatus::Active)))
            .into_tuple()
            .all(&self.db)
            .await
            .map_err(infra)?;
        Ok(rows
            .into_iter()
            .filter_map(|(id, nickname)| Some((id, nickname?)))
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use blueprint_db::outbox::SeaOrmOutbox;
    use blueprint_messaging::outbox::OutboxStore;
    use board_application::authors::AuthorService;

    use super::*;
    use crate::db::testing;

    fn snap(user: &str, nickname: Option<&str>, status: AuthorStatus, v: i64) -> AuthorSnapshot {
        AuthorSnapshot {
            user_id: user.into(),
            nickname: nickname.map(str::to_string),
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
        let svc = AuthorService::new(SeaOrmAuthorProfiles::new(db.clone()));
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
        let names = svc.nicknames(["a", "b", "c", "d", "e"]).await.unwrap();
        assert_eq!(names.len(), 2);
        assert_eq!(names["a"], "lee");
        assert_eq!(names["b"], "park");
        assert!(svc.apply(snap("c", Some("choi"), Active, 4)).await.unwrap());
        assert_eq!(svc.nicknames(["c"]).await.unwrap()["c"], "choi");
        let changes = SeaOrmOutbox::new(db).pending(20).await.unwrap();
        assert_eq!(changes.len(), 5, "one author change per stored snapshot");
        assert!(
            changes
                .iter()
                .all(|e| e.body.contains("board.author.changed"))
        );
    }
}
