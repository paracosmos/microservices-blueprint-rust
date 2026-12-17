//! tmplsvc's tables, shared by the command side ([`crate::db`]) and the query
//! side ([`crate::read_db`]), which use the same database.
//!
//! Soft-delete rule: readers go through [`active_items`].

use sea_orm::entity::prelude::*;
use time::OffsetDateTime;
use tmplsvc_application::InfraError;

pub mod items {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "items")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: String,
        pub owner_id: String,
        pub name: String,
        pub created_at: TimeDateTimeWithTimeZone,
        pub deleted_at: Option<TimeDateTimeWithTimeZone>,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

pub(crate) fn infra(e: DbErr) -> InfraError {
    InfraError(e.to_string())
}

pub(crate) fn active_items() -> Select<items::Entity> {
    items::Entity::find().filter(items::Column::DeletedAt.is_null())
}

pub(crate) fn ms(t: OffsetDateTime) -> i64 {
    (t.unix_timestamp_nanos() / 1_000_000) as i64
}
