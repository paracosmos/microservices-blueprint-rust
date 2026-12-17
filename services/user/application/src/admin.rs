//! What administrators do to members. Every change is recorded in the audit
//! log, in the transaction that makes it.

use std::future::Future;
use std::time::SystemTime;

use blueprint_query::audit::{AuditEntry, AuditFilter};
use blueprint_query::{Page, PageRequest, Period, SearchText, Sort, SortField};
use user_domain::Role;

use crate::{AppError, InfraError};

/// Longest reason of a change, in characters.
pub const MAX_REASON_CHARS: usize = 500;

/// A member as administrators see them, withdrawn ones included.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdminMember {
    pub id: String,
    pub email: Option<String>,
    pub nickname: String,
    pub role: Option<Role>,
    pub email_verified: bool,
    pub created_at: SystemTime,
    pub suspended_at: Option<SystemTime>,
    pub withdrawn_at: Option<SystemTime>,
}

impl AdminMember {
    /// A withdrawn member counts as withdrawn even if also suspended.
    pub fn status(&self) -> MemberStatus {
        if self.withdrawn_at.is_some() {
            MemberStatus::Withdrawn
        } else if self.suspended_at.is_some() {
            MemberStatus::Suspended
        } else {
            MemberStatus::Active
        }
    }

    fn is_acting_admin(&self) -> bool {
        self.role == Some(Role::Admin) && self.status() == MemberStatus::Active
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemberStatus {
    Active,
    Suspended,
    Withdrawn,
}

impl MemberStatus {
    pub const ALL: [Self; 3] = [Self::Active, Self::Suspended, Self::Withdrawn];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Suspended => "suspended",
            Self::Withdrawn => "withdrawn",
        }
    }
}

/// Which members to list; a field that is `None` matches all.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MemberFilter {
    /// Part of the email or the nickname.
    pub text: Option<SearchText>,
    pub status: Option<MemberStatus>,
    pub role: Option<Role>,
    /// When the member signed up.
    pub period: Period,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemberSort {
    CreatedAt,
}

impl SortField for MemberSort {
    const NAMES: &'static [&'static str] = &["createdAt"];

    fn parse(name: &str) -> Option<Self> {
        (name == "createdAt").then_some(Self::CreatedAt)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemberChange {
    Suspend,
    Unsuspend,
    Withdraw,
}

impl MemberChange {
    /// The action in the audit log.
    pub fn action(self) -> &'static str {
        match self {
            Self::Suspend => "member.suspend",
            Self::Unsuspend => "member.unsuspend",
            Self::Withdraw => "member.withdraw",
        }
    }
}

/// Why an administrator makes a change: trimmed, 1 to [`MAX_REASON_CHARS`]
/// characters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reason(String);

impl Reason {
    pub fn parse(raw: &str) -> Result<Self, AppError> {
        let reason = raw.trim();
        if !(1..=MAX_REASON_CHARS).contains(&reason.chars().count()) {
            return Err(AppError::InvalidQuery(format!(
                "reason must be 1 to {MAX_REASON_CHARS} characters"
            )));
        }
        Ok(Self(reason.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Apply,
    /// The member already is in that state: nothing to change or record.
    AlreadyDone,
}

/// Whether `actor` may make `change` to `target`. The repository asks again
/// with both rows locked.
pub fn decide(
    actor: Option<&AdminMember>,
    target: Option<&AdminMember>,
    change: MemberChange,
) -> Result<Decision, AppError> {
    let actor = actor
        .filter(|a| a.is_acting_admin())
        .ok_or(AppError::Forbidden)?;
    let target = target.ok_or(AppError::NotFound)?;
    if actor.id == target.id {
        return Err(AppError::OwnAccount);
    }
    let withdrawn = target.withdrawn_at.is_some();
    let suspended = target.suspended_at.is_some();
    let done = match change {
        MemberChange::Suspend | MemberChange::Withdraw if withdrawn => {
            return Err(AppError::NotFound);
        }
        MemberChange::Suspend | MemberChange::Withdraw if target.role.is_some() => {
            return Err(AppError::AdminTarget);
        }
        MemberChange::Suspend => suspended,
        MemberChange::Unsuspend => !suspended,
        MemberChange::Withdraw => false,
    };
    Ok(if done {
        Decision::AlreadyDone
    } else {
        Decision::Apply
    })
}

/// Members and the audit log, for administrators.
pub trait MemberAdminRepository: Send + Sync + 'static {
    /// The member, withdrawn ones included.
    fn find(
        &self,
        id: &str,
    ) -> impl Future<Output = Result<Option<AdminMember>, InfraError>> + Send;
    fn page(
        &self,
        filter: &MemberFilter,
        page: &PageRequest,
        sort: Sort<MemberSort>,
    ) -> impl Future<Output = Result<Page<AdminMember>, InfraError>> + Send;
    /// Locks both members, asks [`decide`], then makes the change and records
    /// it, all in one transaction.
    fn change(
        &self,
        actor_id: &str,
        target_id: &str,
        change: MemberChange,
        reason: &Reason,
    ) -> impl Future<Output = Result<Decision, AppError>> + Send;
    fn audit(
        &self,
        filter: &AuditFilter,
        page: &PageRequest,
    ) -> impl Future<Output = Result<Page<AuditEntry>, InfraError>> + Send;
}

/// The use cases. Each asks the database whether the actor still is an
/// administrator: the role in an access token outlives a revoked one.
pub struct AdminMembers<A> {
    members: A,
}

impl<A: MemberAdminRepository> AdminMembers<A> {
    pub fn new(members: A) -> Self {
        Self { members }
    }

    pub async fn require_admin(&self, actor_id: &str) -> Result<(), AppError> {
        match self.members.find(actor_id).await? {
            Some(actor) if actor.is_acting_admin() => Ok(()),
            _ => Err(AppError::Forbidden),
        }
    }

    /// Whether the member is neither suspended nor withdrawn.
    pub async fn is_active(&self, id: &str) -> Result<bool, AppError> {
        let member = self.members.find(id).await?;
        Ok(member.is_some_and(|m| m.status() == MemberStatus::Active))
    }

    /// Whether the member is suspended; false for an unknown one.
    pub async fn is_suspended(&self, id: &str) -> Result<bool, AppError> {
        let member = self.members.find(id).await?;
        Ok(member.is_some_and(|m| m.suspended_at.is_some()))
    }

    pub async fn search(
        &self,
        actor_id: &str,
        filter: &MemberFilter,
        page: &PageRequest,
        sort: Sort<MemberSort>,
    ) -> Result<Page<AdminMember>, AppError> {
        self.require_admin(actor_id).await?;
        Ok(self.members.page(filter, page, sort).await?)
    }

    pub async fn get(&self, actor_id: &str, id: &str) -> Result<AdminMember, AppError> {
        self.require_admin(actor_id).await?;
        self.members.find(id).await?.ok_or(AppError::NotFound)
    }

    /// What [`AdminMembers::change`] would do, and the member as it is now.
    /// Callers ask before they touch the member's sessions.
    pub async fn check(
        &self,
        actor_id: &str,
        target_id: &str,
        change: MemberChange,
    ) -> Result<(Decision, AdminMember), AppError> {
        let actor = self.members.find(actor_id).await?;
        let target = self.members.find(target_id).await?;
        let decision = decide(actor.as_ref(), target.as_ref(), change)?;
        Ok((decision, target.ok_or(AppError::NotFound)?))
    }

    pub async fn change(
        &self,
        actor_id: &str,
        target_id: &str,
        change: MemberChange,
        reason: &Reason,
    ) -> Result<Decision, AppError> {
        self.members
            .change(actor_id, target_id, change, reason)
            .await
    }

    pub async fn audit(
        &self,
        actor_id: &str,
        filter: &AuditFilter,
        page: &PageRequest,
    ) -> Result<Page<AuditEntry>, AppError> {
        self.require_admin(actor_id).await?;
        Ok(self.members.audit(filter, page).await?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn member(id: &str) -> AdminMember {
        AdminMember {
            id: id.into(),
            email: None,
            nickname: id.into(),
            role: None,
            email_verified: false,
            created_at: SystemTime::UNIX_EPOCH,
            suspended_at: None,
            withdrawn_at: None,
        }
    }

    fn admin(id: &str) -> AdminMember {
        AdminMember {
            role: Some(Role::Admin),
            ..member(id)
        }
    }

    const NOW: Option<SystemTime> = Some(SystemTime::UNIX_EPOCH);
    const ALL: [MemberChange; 3] = [
        MemberChange::Suspend,
        MemberChange::Unsuspend,
        MemberChange::Withdraw,
    ];

    #[test]
    fn only_a_current_admin_changes_members() {
        let target = member("m");
        let former = [
            member("a"),
            AdminMember {
                suspended_at: NOW,
                ..admin("a")
            },
            AdminMember {
                withdrawn_at: NOW,
                ..admin("a")
            },
        ];
        for change in ALL {
            assert!(matches!(
                decide(None, Some(&target), change),
                Err(AppError::Forbidden)
            ));
            for actor in &former {
                let refused = decide(Some(actor), Some(&target), change);
                assert!(matches!(refused, Err(AppError::Forbidden)), "{change:?}");
            }
        }
    }

    #[test]
    fn own_account_admins_and_missing_members_are_refused() {
        let actor = admin("a");
        for change in ALL {
            assert!(matches!(
                decide(Some(&actor), Some(&actor), change),
                Err(AppError::OwnAccount)
            ));
            assert!(matches!(
                decide(Some(&actor), None, change),
                Err(AppError::NotFound)
            ));
        }
        for change in [MemberChange::Suspend, MemberChange::Withdraw] {
            assert!(matches!(
                decide(Some(&actor), Some(&admin("b")), change),
                Err(AppError::AdminTarget)
            ));
        }
    }

    #[test]
    fn a_change_depends_on_the_state_of_the_member() {
        use Decision::{AlreadyDone, Apply};
        let actor = admin("a");
        let suspended = AdminMember {
            suspended_at: NOW,
            ..member("m")
        };
        let withdrawn = AdminMember {
            withdrawn_at: NOW,
            ..member("m")
        };
        let both = AdminMember {
            withdrawn_at: NOW,
            ..suspended.clone()
        };
        assert_eq!(both.status(), MemberStatus::Withdrawn);
        for (target, expected) in [
            (member("m"), [Some(Apply), Some(AlreadyDone), Some(Apply)]),
            (suspended, [Some(AlreadyDone), Some(Apply), Some(Apply)]),
            (withdrawn, [None, Some(AlreadyDone), None]),
            (both, [None, Some(Apply), None]),
        ] {
            for (change, expected) in ALL.into_iter().zip(expected) {
                match (decide(Some(&actor), Some(&target), change), expected) {
                    (Ok(got), Some(want)) => assert_eq!(got, want, "{change:?}"),
                    (Err(AppError::NotFound), None) => {}
                    (got, want) => panic!("{change:?}: {got:?}, not {want:?}"),
                }
            }
        }
    }

    #[test]
    fn a_reason_is_trimmed_and_bounded() {
        assert_eq!(Reason::parse("  spam ").unwrap().as_str(), "spam");
        assert!(Reason::parse(&"가".repeat(500)).is_ok());
        for bad in ["", "   ", &"가".repeat(501)] {
            assert_eq!(
                Reason::parse(bad).unwrap_err().to_string(),
                "reason must be 1 to 500 characters"
            );
        }
    }
}
