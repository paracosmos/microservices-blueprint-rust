//! SeaORM implementation of the command-side port (the write model). The
//! tables are in [`crate::tables`]; the query side reads them in
//! [`crate::read_db`].

use blueprint_db::audit::{self, NewAuditEntry};
use blueprint_db::outbox::{self, NewOutboxEvent};
use sea_orm::entity::prelude::*;
use sea_orm::{ActiveValue::Set, ConnectionTrait, DatabaseConnection, TransactionTrait};
use tmplsvc_application::commands::{ItemEventFactory, ItemStore};
use tmplsvc_application::{InfraError, OutboxEvent};
use tmplsvc_domain::{Item, ItemName};

use crate::tables::{infra, items, ms};

/// The audit action of an administrator's delete.
pub const ITEM_DELETE: &str = "item.delete";

/// Appends `event` to the outbox inside the caller's transaction.
async fn append_event<C: ConnectionTrait>(conn: &C, event: OutboxEvent) -> Result<(), InfraError> {
    let event = NewOutboxEvent {
        id: event.id,
        event_type: event.event_type,
        body: event.body,
    };
    outbox::append(conn, event).await.map_err(infra)
}

#[derive(Clone)]
pub struct SeaOrmItemStore {
    db: DatabaseConnection,
}

impl SeaOrmItemStore {
    pub fn new(db: DatabaseConnection) -> Self {
        Self { db }
    }
}

impl ItemStore for SeaOrmItemStore {
    async fn insert_item<F: ItemEventFactory>(
        &self,
        owner_id: &str,
        name: ItemName,
        events: &F,
    ) -> Result<Item, InfraError> {
        let txn = self.db.begin().await.map_err(infra)?;
        let m = items::ActiveModel {
            id: Set(uuid::Uuid::now_v7().to_string()),
            owner_id: Set(owner_id.to_string()),
            name: Set(name.as_str().to_string()),
            created_at: Set(blueprint_db::now()),
            deleted_at: Set(None),
        }
        .insert(&txn)
        .await
        .map_err(infra)?;
        let item = Item {
            created_at_ms: ms(m.created_at),
            id: m.id,
            owner_id: m.owner_id,
            name,
        };
        append_event(&txn, events.item_created(&item)).await?;
        txn.commit().await.map_err(infra)?;
        Ok(item)
    }

    async fn delete_item_as_admin<F: ItemEventFactory>(
        &self,
        id: &str,
        admin_id: &str,
        events: &F,
    ) -> Result<bool, InfraError> {
        let txn = self.db.begin().await.map_err(infra)?;
        // Only the request that flips deleted_at records the change; writing
        // first also takes the write lock before any read.
        let res = items::Entity::update_many()
            .col_expr(
                items::Column::DeletedAt,
                Expr::value(Some(blueprint_db::now())),
            )
            .filter(items::Column::Id.eq(id))
            .filter(items::Column::DeletedAt.is_null())
            .exec(&txn)
            .await
            .map_err(infra)?;
        if res.rows_affected == 0 {
            return Ok(false);
        }
        let item = items::Entity::find_by_id(id)
            .one(&txn)
            .await
            .map_err(infra)?
            .ok_or_else(|| InfraError(format!("item {id} not found after its update")))?;
        let entry = NewAuditEntry {
            id: uuid::Uuid::now_v7().to_string(),
            actor_id: admin_id,
            action: ITEM_DELETE,
            target_id: id,
            detail: serde_json::json!({ "ownerId": item.owner_id }).to_string(),
        };
        audit::append(&txn, entry).await.map_err(infra)?;
        append_event(&txn, events.item_deleted(id, &item.owner_id)).await?;
        txn.commit().await.map_err(infra)?;
        Ok(true)
    }
}

/// SQLite schema for the local fallback (`database.sqlite_fallback`).
/// Other databases are migrated by Flyway from the same folder tree; add
/// each new migration here and in [`testing::MIGRATIONS`].
pub const SQLITE_MIGRATIONS: &[blueprint_db::Migration] = &[blueprint_db::Migration {
    version: 1,
    sql: include_str!("../../../../migrations/tmplsvc/sqlite/V1__init.sql"),
}];

#[cfg(test)]
pub(crate) mod testing {
    use blueprint_db::Migration;
    use blueprint_db::testing::{Migrations, TestDb};
    use sea_orm::DatabaseConnection;

    pub const MIGRATIONS: Migrations = Migrations {
        sqlite: super::SQLITE_MIGRATIONS,
        postgresql: &[Migration {
            version: 1,
            sql: include_str!("../../../../migrations/tmplsvc/postgresql/V1__init.sql"),
        }],
        mysql: &[Migration {
            version: 1,
            sql: include_str!("../../../../migrations/tmplsvc/mysql/V1__init.sql"),
        }],
    };

    /// In-memory SQLite with the real migrations applied, so tests also
    /// check the migration files.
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
    use blueprint_db::audit::admin_audit_log;
    use blueprint_db::outbox::outbox_events;
    use sea_orm::QueryOrder;
    use tmplsvc_application::commands::ItemCommands;

    use super::*;
    use crate::events::EnvelopeFactory;
    use crate::members::testing::Members;

    #[tokio::test]
    async fn create_and_delete_write_the_change_its_event_and_the_audit_entry() {
        for test in testing::databases().await {
            let db = test.db.clone();
            let cmd = ItemCommands::new(SeaOrmItemStore::new(db.clone()), EnvelopeFactory, Members);

            let item = cmd.create("u1", "pen").await.unwrap();
            cmd.delete_as_admin(&item.id, "admin").await.unwrap();
            let again = cmd.delete_as_admin(&item.id, "admin").await;

            assert!(
                matches!(again, Err(tmplsvc_application::AppError::NotFound)),
                "{:?}",
                test.backend
            );
            let row = items::Entity::find_by_id(item.id.clone())
                .one(&db)
                .await
                .unwrap()
                .unwrap();
            assert!(row.deleted_at.is_some());
            let entries = admin_audit_log::Entity::find().all(&db).await.unwrap();
            assert_eq!(entries.len(), 1, "one entry, not one per request");
            assert_eq!(entries[0].action, ITEM_DELETE);
            assert_eq!(entries[0].target_type, "item");
            assert_eq!(entries[0].target_id, item.id);
            assert_eq!(entries[0].detail, r#"{"ownerId":"u1"}"#);
            let events = outbox_events::Entity::find()
                .order_by_asc(outbox_events::Column::Id)
                .all(&db)
                .await
                .unwrap();
            let types: Vec<&str> = events.iter().map(|e| e.event_type.as_str()).collect();
            assert_eq!(
                types,
                [tmplsvc_contracts::ITEM_CREATED, tmplsvc_contracts::ITEM_DELETED]
            );
        }
    }
}
