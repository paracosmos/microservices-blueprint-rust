//! Command side: changes to items. Each command checks the member and the
//! domain rules, then saves the change with its outbox event in one
//! transaction. Commands return what the caller cannot know yet (the new
//! item); later reads go through [`crate::queries`].

use std::future::Future;

use tmplsvc_domain::{Item, ItemName};

use crate::{AppError, InfraError, MemberAccess, OutboxEvent, ensure_active};

/// Builds tmplsvc's outbox events. Supplied by the caller so the application
/// layer does not depend on the event format.
pub trait ItemEventFactory: Send + Sync + 'static {
    fn item_created(&self, item: &Item) -> OutboxEvent;
    fn item_deleted(&self, item_id: &str, owner_id: &str) -> OutboxEvent;
}

/// Write model persistence. Every change writes its event in the same
/// transaction.
pub trait ItemStore: Send + Sync + 'static {
    fn insert_item<F: ItemEventFactory>(
        &self,
        owner_id: &str,
        name: ItemName,
        events: &F,
    ) -> impl Future<Output = Result<Item, InfraError>> + Send;
    /// Soft-deletes a non-deleted item and records the administrator's
    /// change in the audit log and the outbox, all in one transaction.
    /// `false` when there is no such item.
    fn delete_item_as_admin<F: ItemEventFactory>(
        &self,
        id: &str,
        admin_id: &str,
        events: &F,
    ) -> impl Future<Output = Result<bool, InfraError>> + Send;
}

pub struct ItemCommands<S, F, M> {
    store: S,
    events: F,
    members: M,
}

impl<S: ItemStore, F: ItemEventFactory, M: MemberAccess> ItemCommands<S, F, M> {
    pub fn new(store: S, events: F, members: M) -> Self {
        Self {
            store,
            events,
            members,
        }
    }

    pub async fn create(&self, owner_id: &str, name: &str) -> Result<Item, AppError> {
        ensure_active(&self.members, owner_id).await?;
        let name = ItemName::parse(name)?;
        Ok(self.store.insert_item(owner_id, name, &self.events).await?)
    }

    /// The administrator is checked before the item is looked up.
    pub async fn delete_as_admin(&self, id: &str, admin_id: &str) -> Result<(), AppError> {
        ensure_active(&self.members, admin_id).await?;
        if self
            .store
            .delete_item_as_admin(id, admin_id, &self.events)
            .await?
        {
            Ok(())
        } else {
            Err(AppError::NotFound)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::testing::Members;

    #[derive(Default)]
    struct FakeStore {
        items: Mutex<Vec<(Item, bool)>>,
        events: Mutex<Vec<OutboxEvent>>,
    }

    impl ItemStore for FakeStore {
        async fn insert_item<F: ItemEventFactory>(
            &self,
            owner_id: &str,
            name: ItemName,
            events: &F,
        ) -> Result<Item, InfraError> {
            let mut items = self.items.lock().unwrap();
            let item = Item {
                id: format!("i{}", items.len() + 1),
                owner_id: owner_id.to_string(),
                name,
                created_at_ms: 0,
            };
            self.events.lock().unwrap().push(events.item_created(&item));
            items.push((item.clone(), false));
            Ok(item)
        }

        async fn delete_item_as_admin<F: ItemEventFactory>(
            &self,
            id: &str,
            _admin_id: &str,
            events: &F,
        ) -> Result<bool, InfraError> {
            let mut items = self.items.lock().unwrap();
            let Some((item, deleted)) = items.iter_mut().find(|(i, d)| i.id == id && !*d) else {
                return Ok(false);
            };
            *deleted = true;
            let event = events.item_deleted(&item.id, &item.owner_id);
            self.events.lock().unwrap().push(event);
            Ok(true)
        }
    }

    struct Events;

    impl ItemEventFactory for Events {
        fn item_created(&self, item: &Item) -> OutboxEvent {
            event("created", &item.id)
        }
        fn item_deleted(&self, item_id: &str, _owner_id: &str) -> OutboxEvent {
            event("deleted", item_id)
        }
    }

    fn event(kind: &str, id: &str) -> OutboxEvent {
        OutboxEvent {
            id: format!("{kind}-{id}"),
            event_type: kind.into(),
            body: String::new(),
        }
    }

    fn commands() -> ItemCommands<FakeStore, Events, Members> {
        ItemCommands::new(FakeStore::default(), Events, Members)
    }

    #[tokio::test]
    async fn create_saves_the_trimmed_name_with_its_event() {
        let cmd = commands();
        let item = cmd.create("u1", "  pen ").await.unwrap();
        assert_eq!(item.name.as_str(), "pen");
        assert_eq!(item.owner_id, "u1");
        let events = cmd.store.events.lock().unwrap();
        assert_eq!(events[0].id, format!("created-{}", item.id));
    }

    #[tokio::test]
    async fn revoked_or_unknown_members_cannot_act() {
        let cmd = commands();
        assert!(matches!(
            cmd.create("withdrawn", "pen").await,
            Err(AppError::Forbidden)
        ));
        assert!(matches!(
            cmd.create("down", "pen").await,
            Err(AppError::Unavailable(_))
        ));
        assert!(matches!(
            cmd.delete_as_admin("i1", "withdrawn").await,
            Err(AppError::Forbidden)
        ));
        assert!(matches!(
            cmd.create("u1", " ").await,
            Err(AppError::Invalid(_))
        ));
        assert!(cmd.store.events.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_item_is_deleted_once() {
        let cmd = commands();
        let item = cmd.create("u1", "pen").await.unwrap();
        cmd.delete_as_admin(&item.id, "admin").await.unwrap();
        assert!(matches!(
            cmd.delete_as_admin(&item.id, "admin").await,
            Err(AppError::NotFound)
        ));
        assert_eq!(cmd.store.events.lock().unwrap().len(), 2);
    }
}
