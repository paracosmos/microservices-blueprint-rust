//! Query side: views of items for readers and administrators, and the
//! audit log. Views are plain data shaped for the API and never change state.

use std::future::Future;

use blueprint_query::audit::{AuditEntry, AuditFilter};
use blueprint_query::{Page, PageRequest, Period, SearchText, Sort, SortField};

use crate::{AppError, InfraError, MemberAccess, ensure_active};

/// An item as shown to readers and administrators.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemView {
    pub id: String,
    pub owner_id: String,
    pub name: String,
    pub created_at_ms: i64,
    /// Set once an administrator deleted the item; readers never see those.
    pub deleted_at_ms: Option<i64>,
}

/// What items can be sorted by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemSort {
    CreatedAt,
    Name,
}

impl SortField for ItemSort {
    const NAMES: &'static [&'static str] = &["createdAt", "name"];

    fn parse(name: &str) -> Option<Self> {
        match name {
            "createdAt" => Some(Self::CreatedAt),
            "name" => Some(Self::Name),
            _ => None,
        }
    }
}

/// Which items an administrator lists by their state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemStatus {
    Active,
    Deleted,
}

impl ItemStatus {
    /// The names of the `status` filter.
    pub const CHOICES: &'static [(&'static str, Self)] =
        &[("active", Self::Active), ("deleted", Self::Deleted)];
}

/// An administrator's list filter; `None` matches all.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AdminItemFilter {
    /// Part of the name, case ignored.
    pub text: Option<SearchText>,
    pub status: Option<ItemStatus>,
    /// Created within.
    pub period: Period,
}

/// Read model persistence. Lists are paged in the database.
pub trait ItemReadModel: Send + Sync + 'static {
    /// A non-deleted item.
    fn item(&self, id: &str) -> impl Future<Output = Result<Option<ItemView>, InfraError>> + Send;
    /// Non-deleted items created within `period`.
    fn items(
        &self,
        page: &PageRequest,
        period: &Period,
        sort: Sort<ItemSort>,
    ) -> impl Future<Output = Result<Page<ItemView>, InfraError>> + Send;
    /// Items `filter` matches, deleted ones included.
    fn admin_items(
        &self,
        filter: &AdminItemFilter,
        page: &PageRequest,
        sort: Sort<ItemSort>,
    ) -> impl Future<Output = Result<Page<ItemView>, InfraError>> + Send;
    /// Entries of this service's audit log, newest first.
    fn audit(
        &self,
        filter: &AuditFilter,
        page: &PageRequest,
    ) -> impl Future<Output = Result<Page<AuditEntry>, InfraError>> + Send;
}

/// What anyone may read.
pub struct ItemQueries<Q> {
    read: Q,
}

impl<Q: ItemReadModel> ItemQueries<Q> {
    pub fn new(read: Q) -> Self {
        Self { read }
    }

    pub async fn item(&self, id: &str) -> Result<ItemView, AppError> {
        self.read.item(id).await?.ok_or(AppError::NotFound)
    }

    pub async fn items(
        &self,
        page: &PageRequest,
        period: &Period,
        sort: Sort<ItemSort>,
    ) -> Result<Page<ItemView>, AppError> {
        Ok(self.read.items(page, period, sort).await?)
    }
}

/// What administrators read. Each call checks that the administrator is
/// still active first.
pub struct AdminItemQueries<Q, M> {
    read: Q,
    members: M,
}

impl<Q: ItemReadModel, M: MemberAccess> AdminItemQueries<Q, M> {
    pub fn new(read: Q, members: M) -> Self {
        Self { read, members }
    }

    pub async fn items(
        &self,
        admin_id: &str,
        filter: &AdminItemFilter,
        page: &PageRequest,
        sort: Sort<ItemSort>,
    ) -> Result<Page<ItemView>, AppError> {
        ensure_active(&self.members, admin_id).await?;
        Ok(self.read.admin_items(filter, page, sort).await?)
    }

    pub async fn audit(
        &self,
        admin_id: &str,
        filter: &AuditFilter,
        page: &PageRequest,
    ) -> Result<Page<AuditEntry>, AppError> {
        ensure_active(&self.members, admin_id).await?;
        Ok(self.read.audit(filter, page).await?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Members;

    struct Empty;

    impl ItemReadModel for Empty {
        async fn item(&self, _id: &str) -> Result<Option<ItemView>, InfraError> {
            Ok(None)
        }
        async fn items(
            &self,
            page: &PageRequest,
            _period: &Period,
            _sort: Sort<ItemSort>,
        ) -> Result<Page<ItemView>, InfraError> {
            Ok(Page::new(Vec::new(), page, 0))
        }
        async fn admin_items(
            &self,
            _filter: &AdminItemFilter,
            page: &PageRequest,
            _sort: Sort<ItemSort>,
        ) -> Result<Page<ItemView>, InfraError> {
            Ok(Page::new(Vec::new(), page, 0))
        }
        async fn audit(
            &self,
            _filter: &AuditFilter,
            page: &PageRequest,
        ) -> Result<Page<AuditEntry>, InfraError> {
            Ok(Page::new(Vec::new(), page, 0))
        }
    }

    #[tokio::test]
    async fn a_missing_item_is_not_found() {
        let q = ItemQueries::new(Empty);
        assert!(matches!(q.item("nope").await, Err(AppError::NotFound)));
    }

    #[tokio::test]
    async fn administrators_are_checked_before_every_read() {
        let q = AdminItemQueries::new(Empty, Members);
        let page = PageRequest::default();
        let sort = Sort::desc(ItemSort::CreatedAt);
        let filter = AdminItemFilter::default();
        assert!(q.items("admin", &filter, &page, sort).await.is_ok());
        assert!(matches!(
            q.items("withdrawn", &filter, &page, sort).await,
            Err(AppError::Forbidden)
        ));
        assert!(matches!(
            q.audit("down", &AuditFilter::default(), &page).await,
            Err(AppError::Unavailable(_))
        ));
    }
}
