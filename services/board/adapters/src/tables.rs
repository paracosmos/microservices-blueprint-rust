//! board's tables, shared by the command side ([`crate::db`]) and the query
//! side ([`crate::read_db`]), which use the same database.
//!
//! Soft-delete rule: reads go through [`active_posts`] / [`active_comments`].

use board_application::InfraError;
use sea_orm::entity::prelude::*;
use time::OffsetDateTime;

pub mod posts {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "posts")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: String,
        pub author_id: String,
        pub title: String,
        pub content: String,
        pub created_at: TimeDateTimeWithTimeZone,
        pub updated_at: TimeDateTimeWithTimeZone,
        pub deleted_at: Option<TimeDateTimeWithTimeZone>,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

pub mod comments {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "comments")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: String,
        pub post_id: String,
        pub author_id: String,
        pub body: String,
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

pub(crate) fn active_posts() -> Select<posts::Entity> {
    posts::Entity::find().filter(posts::Column::DeletedAt.is_null())
}

pub(crate) fn active_comments() -> Select<comments::Entity> {
    comments::Entity::find().filter(comments::Column::DeletedAt.is_null())
}

pub(crate) fn ms(t: OffsetDateTime) -> i64 {
    (t.unix_timestamp_nanos() / 1_000_000) as i64
}
