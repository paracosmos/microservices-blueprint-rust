//! The audit log over HTTP: the reason of a change, the filters of the list
//! and one entry of the answer. A handler takes the filters with `PageParams`
//! and `PeriodParams` ([`crate::query`]).

use blueprint_query::Period;
use blueprint_query::audit::{AuditEntry, AuditFilter};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[serde(rename_all = "camelCase")]
#[into_params(parameter_in = Query)]
pub struct AuditParams {
    /// Only changes by this administrator.
    pub actor_id: Option<String>,
    /// Only changes of this member, post, comment, file or terms version.
    pub target_id: Option<String>,
    /// Only this action, for example `member.suspend`.
    pub action: Option<String>,
}

impl AuditParams {
    /// An empty value counts as absent.
    pub fn filter(self, period: Period) -> AuditFilter {
        let given = |v: Option<String>| v.filter(|v| !v.is_empty());
        AuditFilter {
            actor_id: given(self.actor_id),
            target_id: given(self.target_id),
            action: given(self.action),
            period,
        }
    }
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct ReasonRequest {
    /// 1 to 500 characters, kept in the audit log for good: no names or
    /// contact details.
    pub reason: String,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct AuditEntryResponse {
    pub id: String,
    pub actor_id: String,
    pub action: String,
    pub target_type: String,
    pub target_id: String,
    /// What else is known about the change, such as the reason.
    #[schema(value_type = Object)]
    pub detail: serde_json::Value,
    pub created_at: String,
}

impl From<AuditEntry> for AuditEntryResponse {
    fn from(e: AuditEntry) -> Self {
        Self {
            id: e.id,
            actor_id: e.actor_id,
            action: e.action,
            target_type: e.target_type,
            target_id: e.target_id,
            detail: serde_json::from_str(&e.detail).unwrap_or_default(),
            created_at: OffsetDateTime::from(e.created_at)
                .format(&Rfc3339)
                .unwrap_or_default(),
        }
    }
}
