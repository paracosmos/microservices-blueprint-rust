//! board's tables, shared by the command side ([`crate::db`]) and the query
//! side ([`crate::read_db`]), which use the same database.
//!
//! Reads go through [`visible_posts`] / [`active_comments`]; only
//! [`crate::admin_db`] sees hidden and deleted rows.

use board_application::InfraError;
use sea_orm::Condition;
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
        pub hidden_at: Option<TimeDateTimeWithTimeZone>,
        pub deleted_at: Option<TimeDateTimeWithTimeZone>,
        /// Changed only by [`crate::likes_db`], together with `post_likes`.
        pub like_count: i64,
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

pub mod post_likes {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "post_likes")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub post_id: String,
        #[sea_orm(primary_key, auto_increment = false)]
        pub user_id: String,
        pub created_at: TimeDateTimeWithTimeZone,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

pub mod post_reports {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "post_reports")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub post_id: String,
        #[sea_orm(primary_key, auto_increment = false)]
        pub reporter_id: String,
        pub reason: String,
        pub created_at: TimeDateTimeWithTimeZone,
        /// `None` until an administrator deals with it.
        pub resolved_at: Option<TimeDateTimeWithTimeZone>,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

pub(crate) fn infra(e: DbErr) -> InfraError {
    InfraError(e.to_string())
}

/// Posts everyone sees: neither deleted nor hidden.
pub(crate) fn visible() -> Condition {
    Condition::all()
        .add(posts::Column::DeletedAt.is_null())
        .add(posts::Column::HiddenAt.is_null())
}

pub(crate) fn visible_posts() -> Select<posts::Entity> {
    posts::Entity::find().filter(visible())
}

pub(crate) fn active_comments() -> Select<comments::Entity> {
    comments::Entity::find().filter(comments::Column::DeletedAt.is_null())
}

pub(crate) fn open_reports() -> Select<post_reports::Entity> {
    post_reports::Entity::find().filter(post_reports::Column::ResolvedAt.is_null())
}

pub(crate) fn ms(t: OffsetDateTime) -> i64 {
    (t.unix_timestamp_nanos() / 1_000_000) as i64
}
