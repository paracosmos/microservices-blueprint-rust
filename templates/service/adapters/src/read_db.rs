//! SeaORM implementation of the query-side port: item views and the audit
//! log, paged in the database.

use blueprint_query::audit::{AuditEntry, AuditFilter};
use blueprint_query::{Page, PageRequest, Period, Sort};
use sea_orm::entity::prelude::*;
use sea_orm::{Condition, DatabaseConnection, PaginatorTrait, QueryOrder, QuerySelect};
use tmplsvc_application::InfraError;
use tmplsvc_application::queries::{
    AdminItemFilter, ItemReadModel, ItemSort, ItemStatus, ItemView,
};

use crate::tables::{active_items, infra, items, ms};

fn view(m: items::Model) -> ItemView {
    ItemView {
        created_at_ms: ms(m.created_at),
        deleted_at_ms: m.deleted_at.map(ms),
        id: m.id,
        owner_id: m.owner_id,
        name: m.name,
    }
}

#[derive(Clone)]
pub struct SeaOrmItemReadModel {
    db: DatabaseConnection,
}

impl SeaOrmItemReadModel {
    pub fn new(db: DatabaseConnection) -> Self {
        Self { db }
    }

    /// One page of `select` in `sort` order, with the id as the tie-breaker.
    async fn page(
        &self,
        select: Select<items::Entity>,
        page: &PageRequest,
        sort: Sort<ItemSort>,
    ) -> Result<Page<ItemView>, InfraError> {
        let total = select.clone().count(&self.db).await.map_err(infra)?;
        let column = match sort.field {
            ItemSort::CreatedAt => items::Column::CreatedAt,
            ItemSort::Name => items::Column::Name,
        };
        let order = blueprint_db::order(sort.direction);
        let rows = select
            .order_by(column, order.clone())
            .order_by(items::Column::Id, order)
            .offset(page.offset())
            .limit(page.limit())
            .all(&self.db)
            .await
            .map_err(infra)?;
        Ok(Page::new(rows.into_iter().map(view).collect(), page, total))
    }
}

fn created_within(period: &Period) -> Result<Condition, InfraError> {
    blueprint_db::search::within(items::Column::CreatedAt, period).map_err(infra)
}

impl ItemReadModel for SeaOrmItemReadModel {
    async fn item(&self, id: &str) -> Result<Option<ItemView>, InfraError> {
        let row = active_items()
            .filter(items::Column::Id.eq(id))
            .one(&self.db)
            .await
            .map_err(infra)?;
        Ok(row.map(view))
    }

    async fn items(
        &self,
        page: &PageRequest,
        period: &Period,
        sort: Sort<ItemSort>,
    ) -> Result<Page<ItemView>, InfraError> {
        let select = active_items().filter(created_within(period)?);
        self.page(select, page, sort).await
    }

    async fn admin_items(
        &self,
        filter: &AdminItemFilter,
        page: &PageRequest,
        sort: Sort<ItemSort>,
    ) -> Result<Page<ItemView>, InfraError> {
        let mut select = items::Entity::find().filter(created_within(&filter.period)?);
        if let Some(text) = &filter.text {
            select = select.filter(blueprint_db::search::contains(items::Column::Name, text));
        }
        select = match filter.status {
            Some(ItemStatus::Active) => select.filter(items::Column::DeletedAt.is_null()),
            Some(ItemStatus::Deleted) => select.filter(items::Column::DeletedAt.is_not_null()),
            None => select,
        };
        self.page(select, page, sort).await
    }

    async fn audit(
        &self,
        filter: &AuditFilter,
        page: &PageRequest,
    ) -> Result<Page<AuditEntry>, InfraError> {
        blueprint_db::audit::page(&self.db, filter, page)
            .await
            .map_err(infra)
    }
}

#[cfg(test)]
mod tests {
    use blueprint_query::SearchText;
    use tmplsvc_application::commands::ItemCommands;

    use super::*;
    use crate::db::{SeaOrmItemStore, testing};
    use crate::events::EnvelopeFactory;
    use crate::members::testing::Members;

    #[tokio::test]
    async fn lists_are_paged_sorted_and_filtered_in_the_database() {
        for test in testing::databases().await {
            // given
            let db = test.db.clone();
            let cmd = ItemCommands::new(SeaOrmItemStore::new(db.clone()), EnvelopeFactory, Members);
            for n in 0..25 {
                cmd.create("u1", &format!("item {n:02}")).await.unwrap();
            }
            let pen = cmd.create("u1", "Red Pen").await.unwrap();
            cmd.delete_as_admin(&pen.id, "admin").await.unwrap();
            let read = SeaOrmItemReadModel::new(db);
            let by_name = Sort::asc(ItemSort::Name);
            let backend = test.backend;

            // when
            let second = read
                .items(&PageRequest::new(1, 10).unwrap(), &Period::default(), by_name)
                .await
                .unwrap();
            let all = read
                .admin_items(&AdminItemFilter::default(), &PageRequest::default(), by_name)
                .await
                .unwrap();
            let deleted = AdminItemFilter {
                status: Some(ItemStatus::Deleted),
                ..AdminItemFilter::default()
            };
            let deleted = read
                .admin_items(&deleted, &PageRequest::default(), by_name)
                .await
                .unwrap();
            let pens = AdminItemFilter {
                text: Some(SearchText::parse("pen").unwrap()),
                ..AdminItemFilter::default()
            };
            let pens = read
                .admin_items(&pens, &PageRequest::default(), by_name)
                .await
                .unwrap();
            let future = Period::parse(Some("2999-01-01"), None).unwrap();
            let none = read
                .items(&PageRequest::default(), &future, Sort::desc(ItemSort::CreatedAt))
                .await
                .unwrap();

            // then
            assert_eq!(second.total_elements, 25, "{backend}: the deleted item is hidden");
            let names: Vec<&str> = second.items.iter().map(|i| i.name.as_str()).collect();
            assert_eq!(names.first(), Some(&"item 10"), "{backend}");
            assert_eq!(names.len(), 10, "{backend}");
            assert_eq!(all.total_elements, 26, "{backend}");
            assert_eq!(deleted.items.len(), 1, "{backend}");
            assert!(deleted.items[0].deleted_at_ms.is_some(), "{backend}");
            assert_eq!(pens.items[0].id, pen.id, "{backend}: case ignored");
            assert_eq!(none.total_elements, 0, "{backend}");
            assert!(read.item(&pen.id).await.unwrap().is_none(), "{backend}");
        }
    }

    #[tokio::test]
    async fn the_audit_log_lists_the_administrators_changes() {
        let db = testing::sqlite().await;
        let cmd = ItemCommands::new(SeaOrmItemStore::new(db.clone()), EnvelopeFactory, Members);
        let item = cmd.create("u1", "pen").await.unwrap();
        cmd.delete_as_admin(&item.id, "admin").await.unwrap();
        let read = SeaOrmItemReadModel::new(db);

        let filter = AuditFilter {
            target_id: Some(item.id.clone()),
            ..AuditFilter::default()
        };
        let found = read.audit(&filter, &PageRequest::default()).await.unwrap();

        assert_eq!(found.total_elements, 1);
        assert_eq!(found.items[0].actor_id, "admin");
        assert_eq!(found.items[0].action, crate::db::ITEM_DELETE);
    }
}
