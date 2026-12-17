//! The append-only `admin_audit_log` table every service with an admin API
//! owns. Write a row with [`append`] in the transaction of the change, so no
//! change goes unrecorded and no entry is left of one that failed.

use blueprint_query::audit::{AuditEntry, AuditFilter};
use blueprint_query::{Page, PageRequest};
use sea_orm::entity::prelude::*;
use sea_orm::{ActiveValue::Set, PaginatorTrait, QueryOrder, QuerySelect};

pub mod admin_audit_log {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "admin_audit_log")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: String,
        pub actor_id: String,
        pub action: String,
        pub target_type: String,
        pub target_id: String,
        pub detail: String,
        pub created_at: TimeDateTimeWithTimeZone,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

/// A change to record. `detail` must hold no personal data: the entry stays
/// after the member is deleted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewAuditEntry<'a> {
    pub id: String,
    pub actor_id: &'a str,
    /// `<target type>.<verb>`; the part before the dot is the target type.
    pub action: &'a str,
    pub target_id: &'a str,
    /// A JSON object.
    pub detail: String,
}

/// Inserts `entry` on `conn` (the caller's transaction).
pub async fn append<C: ConnectionTrait>(conn: &C, entry: NewAuditEntry<'_>) -> Result<(), DbErr> {
    let target_type = entry.action.split('.').next().unwrap_or_default();
    admin_audit_log::ActiveModel {
        id: Set(entry.id),
        actor_id: Set(entry.actor_id.to_string()),
        action: Set(entry.action.to_string()),
        target_type: Set(target_type.to_string()),
        target_id: Set(entry.target_id.to_string()),
        detail: Set(entry.detail),
        created_at: Set(crate::now()),
    }
    .insert(conn)
    .await
    .map(|_| ())
}

/// A page of the entries `filter` matches, newest first.
pub async fn page<C: ConnectionTrait>(
    conn: &C,
    filter: &AuditFilter,
    page: &PageRequest,
) -> Result<Page<AuditEntry>, DbErr> {
    use admin_audit_log::Column;
    let mut select = admin_audit_log::Entity::find()
        .filter(crate::search::within(Column::CreatedAt, &filter.period)?);
    for (column, value) in [
        (Column::ActorId, &filter.actor_id),
        (Column::TargetId, &filter.target_id),
        (Column::Action, &filter.action),
    ] {
        if let Some(value) = value {
            select = select.filter(column.eq(value.as_str()));
        }
    }
    let total = select.clone().count(conn).await?;
    let rows = select
        .order_by_desc(Column::CreatedAt)
        .order_by_desc(Column::Id)
        .offset(page.offset())
        .limit(page.limit())
        .all(conn)
        .await?;
    let items = rows
        .into_iter()
        .map(|m| AuditEntry {
            id: m.id,
            actor_id: m.actor_id,
            action: m.action,
            target_type: m.target_type,
            target_id: m.target_id,
            detail: m.detail,
            created_at: m.created_at.into(),
        })
        .collect();
    Ok(Page::new(items, page, total))
}
