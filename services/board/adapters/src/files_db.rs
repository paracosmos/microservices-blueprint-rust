//! SeaORM implementation of [`FileRepository`]. Reads skip soft-deleted rows
//! except the sweep's.

use board_application::InfraError;
use board_application::files::FileRepository;
use board_domain::{FileStatus, StoredFile};
use sea_orm::entity::prelude::*;
use sea_orm::sea_query::CaseStatement;
use sea_orm::{ActiveValue::Set, DatabaseConnection, QueryOrder, QuerySelect};
use time::OffsetDateTime;

pub mod files {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "files")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: String,
        pub owner_id: String,
        pub storage_key: String,
        pub storage: String,
        pub file_name: String,
        pub mime_type: String,
        pub size: i64,
        pub status: String,
        pub created_at: TimeDateTimeWithTimeZone,
        pub updated_at: TimeDateTimeWithTimeZone,
        pub deleted_at: Option<TimeDateTimeWithTimeZone>,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

fn infra(e: impl std::fmt::Display) -> InfraError {
    InfraError(e.to_string())
}

fn active() -> Select<files::Entity> {
    files::Entity::find().filter(files::Column::DeletedAt.is_null())
}

fn to_file(m: files::Model) -> Result<StoredFile, InfraError> {
    Ok(StoredFile {
        status: match m.status.as_str() {
            "PENDING" => FileStatus::Pending,
            "ACTIVE" => FileStatus::Active,
            other => return Err(InfraError(format!("unknown file status {other}"))),
        },
        size: u64::try_from(m.size).map_err(infra)?,
        created_at_ms: (m.created_at.unix_timestamp_nanos() / 1_000_000) as i64,
        storage: m.storage,
        id: m.id,
        owner_id: m.owner_id,
        storage_key: m.storage_key,
        file_name: m.file_name,
        mime_type: m.mime_type,
    })
}

#[derive(Clone)]
pub struct SeaOrmFileRepository {
    db: DatabaseConnection,
}

impl SeaOrmFileRepository {
    pub fn new(db: DatabaseConnection) -> Self {
        Self { db }
    }
}

impl FileRepository for SeaOrmFileRepository {
    fn next_id(&self) -> String {
        uuid::Uuid::now_v7().to_string()
    }

    async fn insert(&self, f: &StoredFile) -> Result<(), InfraError> {
        let now = blueprint_db::now();
        files::ActiveModel {
            id: Set(f.id.clone()),
            owner_id: Set(f.owner_id.clone()),
            storage_key: Set(f.storage_key.clone()),
            storage: Set(f.storage.clone()),
            file_name: Set(f.file_name.clone()),
            mime_type: Set(f.mime_type.clone()),
            size: Set(i64::try_from(f.size).map_err(infra)?),
            status: Set(f.status.as_str().to_string()),
            created_at: Set(now),
            updated_at: Set(now),
            deleted_at: Set(None),
        }
        .insert(&self.db)
        .await
        .map_err(infra)?;
        Ok(())
    }

    async fn find(&self, id: &str) -> Result<Option<StoredFile>, InfraError> {
        active()
            .filter(files::Column::Id.eq(id))
            .one(&self.db)
            .await
            .map_err(infra)?
            .map(to_file)
            .transpose()
    }

    async fn activate(&self, id: &str, owner_id: &str) -> Result<bool, InfraError> {
        let res = files::Entity::update_many()
            .col_expr(
                files::Column::Status,
                Expr::value(FileStatus::Active.as_str()),
            )
            .col_expr(files::Column::UpdatedAt, Expr::value(blueprint_db::now()))
            .filter(files::Column::Id.eq(id))
            .filter(files::Column::OwnerId.eq(owner_id))
            .filter(files::Column::Status.eq(FileStatus::Pending.as_str()))
            .filter(files::Column::DeletedAt.is_null())
            .exec(&self.db)
            .await
            .map_err(infra)?;
        Ok(res.rows_affected > 0)
    }

    async fn soft_delete(&self, id: &str, uploadable_since_ms: i64) -> Result<bool, InfraError> {
        soft_delete(&self.db, id, uploadable_since_ms).await
    }

    async fn claim_pending(&self, id: &str) -> Result<bool, InfraError> {
        let claimed = deletion(id)
            .filter(files::Column::Status.eq(FileStatus::Pending.as_str()))
            .exec(&self.db)
            .await
            .map_err(infra)?;
        if claimed.rows_affected > 0 {
            return Ok(true);
        }
        let still = files::Entity::find()
            .filter(files::Column::Id.eq(id))
            .filter(files::Column::Status.eq(FileStatus::Pending.as_str()))
            .one(&self.db)
            .await
            .map_err(infra)?;
        Ok(still.is_some())
    }

    async fn purge(&self, id: &str) -> Result<bool, InfraError> {
        let res = files::Entity::delete_many()
            .filter(files::Column::Id.eq(id))
            .filter(files::Column::Status.eq(FileStatus::Pending.as_str()))
            .filter(files::Column::DeletedAt.is_not_null())
            .exec(&self.db)
            .await
            .map_err(infra)?;
        Ok(res.rows_affected > 0)
    }

    async fn stale_pending(
        &self,
        before_ms: i64,
        limit: u64,
    ) -> Result<Vec<StoredFile>, InfraError> {
        let before = instant(before_ms)?;
        files::Entity::find()
            .filter(files::Column::Status.eq(FileStatus::Pending.as_str()))
            .filter(files::Column::CreatedAt.lt(before))
            .order_by_asc(files::Column::CreatedAt)
            .order_by_asc(files::Column::Id)
            .limit(limit)
            .all(&self.db)
            .await
            .map_err(infra)?
            .into_iter()
            .map(to_file)
            .collect()
    }
}

fn instant(unix_ms: i64) -> Result<OffsetDateTime, InfraError> {
    OffsetDateTime::from_unix_timestamp_nanos(i128::from(unix_ms) * 1_000_000).map_err(infra)
}

/// Marks the file deleted, unless it is already.
fn deletion(id: &str) -> sea_orm::UpdateMany<files::Entity> {
    let now = blueprint_db::now();
    files::Entity::update_many()
        .col_expr(files::Column::DeletedAt, Expr::value(Some(now)))
        .col_expr(files::Column::UpdatedAt, Expr::value(now))
        .filter(files::Column::Id.eq(id))
        .filter(files::Column::DeletedAt.is_null())
}

/// [`FileRepository::soft_delete`] on `conn`, which may be a transaction.
pub(crate) async fn soft_delete<C: ConnectionTrait>(
    conn: &C,
    id: &str,
    uploadable_since_ms: i64,
) -> Result<bool, InfraError> {
    let young = files::Column::CreatedAt.gte(instant(uploadable_since_ms)?);
    let status = CaseStatement::new()
        .case(young, FileStatus::Pending.as_str())
        .finally(Expr::col(files::Column::Status));
    let res = deletion(id)
        .col_expr(files::Column::Status, status.into())
        .exec(conn)
        .await
        .map_err(infra)?;
    Ok(res.rows_affected > 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::testing;

    fn pending(repo: &SeaOrmFileRepository, owner: &str) -> StoredFile {
        StoredFile {
            id: repo.next_id(),
            owner_id: owner.into(),
            storage_key: "files/x.png".into(),
            storage: "s3".into(),
            file_name: "a.png".into(),
            mime_type: "image/png".into(),
            size: 4,
            status: FileStatus::Pending,
            created_at_ms: 0,
        }
    }

    #[tokio::test]
    async fn activation_deletion_and_the_sweep_follow_owner_and_status() {
        for t in testing::databases().await {
            let repo = SeaOrmFileRepository::new(t.db.clone());
            let a = pending(&repo, "owner");
            let b = pending(&repo, "owner");
            repo.insert(&a).await.unwrap();
            repo.insert(&b).await.unwrap();
            let found = repo.find(&a.id).await.unwrap().unwrap();
            assert_eq!(
                found,
                StoredFile {
                    created_at_ms: found.created_at_ms,
                    ..a.clone()
                }
            );

            assert!(
                !repo.activate(&a.id, "other").await.unwrap(),
                "{}",
                t.backend
            );
            assert!(repo.activate(&a.id, "owner").await.unwrap());
            assert!(!repo.activate(&a.id, "owner").await.unwrap());
            assert_eq!(
                repo.find(&a.id).await.unwrap().unwrap().status,
                FileStatus::Active
            );

            let later = (OffsetDateTime::now_utc().unix_timestamp() + 86_400) * 1000;
            let stale = repo.stale_pending(later, 10).await.unwrap();
            assert_eq!(
                stale.iter().map(|f| f.id.clone()).collect::<Vec<_>>(),
                vec![b.id.clone()]
            );
            assert!(repo.stale_pending(0, 10).await.unwrap().is_empty());

            assert!(!repo.claim_pending(&a.id).await.unwrap());
            assert!(!repo.purge(&b.id).await.unwrap(), "{}", t.backend);
            assert!(repo.claim_pending(&b.id).await.unwrap());
            assert!(repo.claim_pending(&b.id).await.unwrap());
            assert!(repo.find(&b.id).await.unwrap().is_none());
            assert_eq!(repo.stale_pending(later, 10).await.unwrap().len(), 1);
            assert!(repo.purge(&b.id).await.unwrap());
            assert!(repo.stale_pending(later, 10).await.unwrap().is_empty());
            assert!(!repo.purge(&a.id).await.unwrap());
            // An old one stays active and is never swept; a young one is swept later.
            let c = pending(&repo, "owner");
            repo.insert(&c).await.unwrap();
            assert!(repo.activate(&c.id, "owner").await.unwrap());
            for (id, since, swept) in [(&a.id, later, 0), (&c.id, 0, 1)] {
                assert!(repo.soft_delete(id, since).await.unwrap());
                assert!(!repo.soft_delete(id, since).await.unwrap());
                assert!(repo.find(id).await.unwrap().is_none());
                assert!(!repo.activate(id, "owner").await.unwrap());
                let stale = repo.stale_pending(later, 10).await.unwrap();
                assert_eq!(stale.len(), swept, "{}", t.backend);
            }
            t.cleanup().await;
        }
    }
}
