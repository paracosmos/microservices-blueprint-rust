//! SeaORM implementation of the administrators' port for files. Unlike
//! [`crate::files_db`], its queries see deleted rows too.

use blueprint_db::search::within;
use blueprint_query::{Page, PageRequest, Sort};
use board_application::InfraError;
use board_application::file_moderation::{
    FileFilter, FileModerationStore, FileSort, FileState, ModeratedFile,
};
use board_domain::FileStatus;
use sea_orm::entity::prelude::*;
use sea_orm::{
    Condition, DatabaseConnection, PaginatorTrait, QueryOrder, QuerySelect, TransactionTrait,
};
use serde_json::json;

use crate::admin_db::record;
use crate::files_db::{files, soft_delete};
use crate::tables::{infra, ms};

#[derive(Clone)]
pub struct SeaOrmFileModerationStore {
    db: DatabaseConnection,
}

impl SeaOrmFileModerationStore {
    pub fn new(db: DatabaseConnection) -> Self {
        Self { db }
    }
}

fn to_file(m: files::Model) -> Result<ModeratedFile, InfraError> {
    Ok(ModeratedFile {
        size: u64::try_from(m.size).map_err(|e| InfraError(e.to_string()))?,
        pending: m.status == FileStatus::Pending.as_str(),
        created_at_ms: ms(m.created_at),
        deleted_at_ms: m.deleted_at.map(ms),
        id: m.id,
        owner_id: m.owner_id,
        file_name: m.file_name,
        mime_type: m.mime_type,
        storage_key: m.storage_key,
    })
}

/// The rows [`ModeratedFile::status`] gives this status.
fn has_status(status: FileState) -> Condition {
    use files::Column::{DeletedAt, Status};
    let all = Condition::all();
    match status {
        FileState::Deleted => all.add(DeletedAt.is_not_null()),
        FileState::Pending => all
            .add(DeletedAt.is_null())
            .add(Status.eq(FileStatus::Pending.as_str())),
        FileState::Active => all
            .add(DeletedAt.is_null())
            .add(Status.eq(FileStatus::Active.as_str())),
    }
}

impl FileModerationStore for SeaOrmFileModerationStore {
    async fn file(&self, id: &str) -> Result<Option<ModeratedFile>, InfraError> {
        files::Entity::find_by_id(id)
            .one(&self.db)
            .await
            .map_err(infra)?
            .map(to_file)
            .transpose()
    }

    async fn files(
        &self,
        filter: &FileFilter,
        page: &PageRequest,
        sort: Sort<FileSort>,
    ) -> Result<Page<ModeratedFile>, InfraError> {
        use files::Column;
        let mut select =
            files::Entity::find().filter(within(Column::CreatedAt, &filter.period).map_err(infra)?);
        if let Some(status) = filter.status {
            select = select.filter(has_status(status));
        }
        if let Some(owner_id) = &filter.owner_id {
            select = select.filter(Column::OwnerId.eq(owner_id.as_str()));
        }
        let total = select.clone().count(&self.db).await.map_err(infra)?;
        let column = match sort.field {
            FileSort::CreatedAt => Column::CreatedAt,
        };
        let order = blueprint_db::order(sort.direction);
        let rows = select
            .order_by(column, order.clone())
            .order_by(Column::Id, order)
            .offset(page.offset())
            .limit(page.limit())
            .all(&self.db)
            .await
            .map_err(infra)?;
        let items = rows.into_iter().map(to_file).collect::<Result<_, _>>()?;
        Ok(Page::new(items, page, total))
    }

    async fn delete_file(
        &self,
        actor_id: &str,
        id: &str,
        uploadable_since_ms: i64,
    ) -> Result<bool, InfraError> {
        let txn = self.db.begin().await.map_err(infra)?;
        if !soft_delete(&txn, id, uploadable_since_ms).await? {
            return Ok(false);
        }
        let file = files::Entity::find_by_id(id)
            .one(&txn)
            .await
            .map_err(infra)?
            .ok_or_else(|| InfraError(format!("file {id} is gone")))?;
        let detail = json!({ "ownerId": file.owner_id });
        record(&txn, actor_id, "file.delete", &file.id, detail).await?;
        txn.commit().await.map_err(infra)?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use blueprint_query::audit::AuditFilter;
    use board_application::files::FileRepository;
    use board_application::moderation::ModerationStore;
    use board_domain::StoredFile;

    use super::*;
    use crate::admin_db::SeaOrmModerationStore;
    use crate::db::testing;
    use crate::files_db::SeaOrmFileRepository;

    #[tokio::test]
    async fn files_are_found_by_status_and_owner_and_deleted_once() {
        for t in testing::databases().await {
            let repo = SeaOrmFileRepository::new(t.db.clone());
            let store = SeaOrmFileModerationStore::new(t.db.clone());
            let mut ids = Vec::new();
            for (owner, active) in [("a", false), ("a", true), ("b", true), ("b", true)] {
                let id = repo.next_id();
                let file = StoredFile {
                    id: id.clone(),
                    owner_id: owner.into(),
                    storage_key: format!("files/{id}.png"),
                    storage: "S3".into(),
                    file_name: "a.png".into(),
                    mime_type: "image/png".into(),
                    size: 4,
                    status: FileStatus::Pending,
                    created_at_ms: 0,
                };
                repo.insert(&file).await.unwrap();
                assert!(!active || repo.activate(&id, owner).await.unwrap());
                ids.push(id);
            }
            // The third file counts as young, the fourth as old.
            for (id, since) in [(&ids[2], 0), (&ids[3], 4_000_000_000_000)] {
                for want in [true, false] {
                    let done = store.delete_file("admin", id, since).await;
                    assert_eq!(done.unwrap(), want, "{}", t.backend);
                }
            }
            for (id, pending) in [(&ids[2], true), (&ids[3], false)] {
                let file = store.file(id).await.unwrap().unwrap();
                assert_eq!(file.pending, pending, "{}", t.backend);
                assert_eq!(file.status(), FileState::Deleted);
            }
            let log = SeaOrmModerationStore::new(t.db.clone());
            let (all, page) = (AuditFilter::default(), PageRequest::default());
            let log = log.audit(&all, &page).await.unwrap();
            assert_eq!(log.total_elements, 2, "{}", t.backend);
            assert_eq!(log.items[0].detail, r#"{"ownerId":"b"}"#);
            assert_eq!(log.items[0].action, "file.delete");

            let status = |s| FileFilter {
                status: Some(s),
                ..FileFilter::default()
            };
            let of_a = FileFilter {
                owner_id: Some("a".into()),
                ..FileFilter::default()
            };
            for (filter, want) in [
                (FileFilter::default(), &ids[..]),
                (status(FileState::Pending), &ids[..1]),
                (status(FileState::Active), &ids[1..2]),
                (status(FileState::Deleted), &ids[2..]),
                (of_a, &ids[..2]),
            ] {
                let text = format!("{}: {filter:?}", t.backend);
                let sort = Sort::asc(FileSort::CreatedAt);
                let found = store.files(&filter, &PageRequest::default(), sort).await;
                let found = found.unwrap();
                assert_eq!(found.total_elements as usize, want.len(), "{text}");
                let found: Vec<_> = found.items.into_iter().map(|f| f.id).collect();
                assert_eq!(found, want, "{text}");
            }
            t.cleanup().await;
        }
    }
}
