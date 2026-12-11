//! The `outbox_events` table every service that publishes events owns.
//!
//! Write a row with [`append`] in the transaction of the change;
//! [`SeaOrmOutbox`] gives the relay ([`blueprint_messaging::outbox`]) the
//! pending rows.

use std::time::Duration;

use blueprint_messaging::outbox::{OutboxStore, PendingEvent};
use sea_orm::entity::prelude::*;
use sea_orm::{ActiveValue::Set, DatabaseConnection, QueryOrder, QuerySelect};

pub mod outbox_events {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "outbox_events")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: String,
        pub event_type: String,
        pub body: String,
        pub created_at: TimeDateTimeWithTimeZone,
        pub published_at: Option<TimeDateTimeWithTimeZone>,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

/// An event to store: the envelope id, its type and the envelope JSON.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewOutboxEvent {
    pub id: String,
    pub event_type: String,
    pub body: String,
}

fn pending_row(event: NewOutboxEvent) -> outbox_events::ActiveModel {
    outbox_events::ActiveModel {
        id: Set(event.id),
        event_type: Set(event.event_type),
        body: Set(event.body),
        created_at: Set(crate::now()),
        published_at: Set(None),
    }
}

/// Inserts `event` as pending, on `conn` (the caller's transaction).
pub async fn append<C: ConnectionTrait>(conn: &C, event: NewOutboxEvent) -> Result<(), DbErr> {
    pending_row(event).insert(conn).await.map(|_| ())
}

/// Inserts `events` as pending in one statement, on `conn`.
pub async fn append_all<C: ConnectionTrait>(
    conn: &C,
    events: Vec<NewOutboxEvent>,
) -> Result<(), DbErr> {
    if events.is_empty() {
        return Ok(());
    }
    outbox_events::Entity::insert_many(events.into_iter().map(pending_row))
        .exec(conn)
        .await
        .map(|_| ())
}

/// Rows deleted per statement by [`SeaOrmOutbox::purge_published`].
const PURGE_BATCH: u64 = 1000;

/// The relay's view of the table.
#[derive(Clone)]
pub struct SeaOrmOutbox {
    db: DatabaseConnection,
}

impl SeaOrmOutbox {
    pub fn new(db: DatabaseConnection) -> Self {
        Self { db }
    }
}

impl OutboxStore for SeaOrmOutbox {
    async fn pending(&self, limit: u64) -> Result<Vec<PendingEvent>, String> {
        Ok(outbox_events::Entity::find()
            .filter(outbox_events::Column::PublishedAt.is_null())
            .order_by_asc(outbox_events::Column::CreatedAt)
            .order_by_asc(outbox_events::Column::Id)
            .limit(limit)
            .all(&self.db)
            .await
            .map_err(|e| e.to_string())?
            .into_iter()
            .map(|m| PendingEvent {
                id: m.id,
                body: m.body,
            })
            .collect())
    }

    async fn mark_published(&self, ids: &[String]) -> Result<(), String> {
        if ids.is_empty() {
            return Ok(());
        }
        outbox_events::Entity::update_many()
            .col_expr(
                outbox_events::Column::PublishedAt,
                Expr::value(Some(crate::now())),
            )
            .filter(outbox_events::Column::Id.is_in(ids.to_vec()))
            .exec(&self.db)
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    async fn purge_published(&self, older_than: Duration) -> Result<u64, String> {
        let cutoff = crate::now() - older_than;
        let mut total = 0;
        loop {
            let ids: Vec<String> = outbox_events::Entity::find()
                .select_only()
                .column(outbox_events::Column::Id)
                .filter(outbox_events::Column::PublishedAt.lt(cutoff))
                .limit(PURGE_BATCH)
                .into_tuple()
                .all(&self.db)
                .await
                .map_err(|e| e.to_string())?;
            if ids.is_empty() {
                return Ok(total);
            }
            let batch = ids.len() as u64;
            total += outbox_events::Entity::delete_many()
                .filter(outbox_events::Column::Id.is_in(ids))
                .exec(&self.db)
                .await
                .map_err(|e| e.to_string())?
                .rows_affected;
            if batch < PURGE_BATCH {
                return Ok(total);
            }
        }
    }
}
