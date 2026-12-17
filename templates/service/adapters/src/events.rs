//! Event format of tmplsvc events. The relay that publishes them is
//! [`blueprint_messaging::outbox`].

use blueprint_messaging::EventEnvelope;
use serde_json::json;
use tmplsvc_application::OutboxEvent;
use tmplsvc_application::commands::ItemEventFactory;
use tmplsvc_contracts::{ITEM_CREATED, ITEM_DELETED, ItemCreated, ItemDeleted};
use tmplsvc_domain::Item;

/// Builds envelopes in the shared JSON format. Payloads carry ids only.
#[derive(Debug, Clone, Default)]
pub struct EnvelopeFactory;

impl ItemEventFactory for EnvelopeFactory {
    fn item_created(&self, item: &Item) -> OutboxEvent {
        outbox_event(&EventEnvelope::new(
            ITEM_CREATED,
            tmplsvc_contracts::SOURCE,
            json!(ItemCreated {
                item_id: item.id.clone(),
                owner_id: item.owner_id.clone(),
            }),
        ))
    }

    fn item_deleted(&self, item_id: &str, owner_id: &str) -> OutboxEvent {
        outbox_event(&EventEnvelope::new(
            ITEM_DELETED,
            tmplsvc_contracts::SOURCE,
            json!(ItemDeleted {
                item_id: item_id.to_string(),
                owner_id: owner_id.to_string(),
            }),
        ))
    }
}

fn outbox_event(envelope: &EventEnvelope) -> OutboxEvent {
    OutboxEvent {
        id: envelope.event_id.clone(),
        event_type: envelope.event_type.clone(),
        // Serializing a struct of strings and a json! value cannot fail.
        body: serde_json::to_string(envelope).unwrap_or_default(),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use blueprint_db::outbox::SeaOrmOutbox;
    use blueprint_messaging::outbox::relay_once;
    use blueprint_messaging::{EventPublisher, PublishError};
    use tmplsvc_application::commands::ItemCommands;
    use tmplsvc_domain::ItemName;

    use super::*;
    use crate::db::{SeaOrmItemStore, testing};
    use crate::members::testing::Members;

    #[derive(Clone, Default)]
    struct Recorder(Arc<Mutex<Vec<EventEnvelope>>>);

    impl EventPublisher for Recorder {
        async fn publish(&self, _stream: &str, event: &EventEnvelope) -> Result<(), PublishError> {
            self.0.lock().unwrap().push(event.clone());
            Ok(())
        }
    }

    #[tokio::test]
    async fn relay_publishes_each_event_once() {
        let db = testing::sqlite().await;
        let outbox = SeaOrmOutbox::new(db.clone());
        let cmd = ItemCommands::new(SeaOrmItemStore::new(db), EnvelopeFactory, Members);
        let item = cmd.create("u1", "pen").await.unwrap();

        let rec = Recorder::default();
        let stream = tmplsvc_contracts::STREAM;
        assert_eq!(relay_once(&outbox, &rec, stream).await.unwrap(), 1);
        assert_eq!(relay_once(&outbox, &rec, stream).await.unwrap(), 0);
        let sent = rec.0.lock().unwrap();
        assert_eq!(sent[0].event_type, ITEM_CREATED);
        assert_eq!(sent[0].source, tmplsvc_contracts::SOURCE);
        assert_eq!(sent[0].payload["itemId"], item.id.as_str());
    }

    #[test]
    fn events_send_the_sample_payloads() {
        let item = Item {
            id: "i1".into(),
            owner_id: "u1".into(),
            name: ItemName::parse("pen").unwrap(),
            created_at_ms: 0,
        };
        for (event, sample) in [
            (
                EnvelopeFactory.item_created(&item),
                include_str!("../../contracts/tests/samples/item_created.json"),
            ),
            (
                EnvelopeFactory.item_deleted("i1", "u1"),
                include_str!("../../contracts/tests/samples/item_deleted.json"),
            ),
        ] {
            let sent: EventEnvelope = serde_json::from_str(&event.body).unwrap();
            let sample: serde_json::Value = serde_json::from_str(sample).unwrap();
            assert_eq!(sent.payload, sample, "{}", event.event_type);
        }
    }
}
