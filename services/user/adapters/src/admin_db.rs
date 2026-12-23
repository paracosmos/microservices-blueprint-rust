//! SeaORM implementation of the administrators' port. Unlike [`crate::db`],
//! its queries see withdrawn members too.

use blueprint_db::audit::{self, NewAuditEntry};
use blueprint_db::search::{contains, within};
use blueprint_query::audit::{AuditEntry, AuditFilter, Reason};
use blueprint_query::{Page, PageRequest, Sort};
use sea_orm::entity::prelude::*;
use sea_orm::{
    ActiveValue::Set, Condition, DatabaseConnection, PaginatorTrait, QueryOrder, QuerySelect,
    TransactionTrait,
};
use user_application::{
    AdminMember, AppError, Decision, InfraError, MemberAdminRepository, MemberChange, MemberFilter,
    MemberSort, MemberStatus, decide,
};
use user_domain::Role;

use crate::db::{infra, users, withdraw};

#[derive(Clone)]
pub struct SeaOrmMemberAdmin {
    db: DatabaseConnection,
}

impl SeaOrmMemberAdmin {
    pub fn new(db: DatabaseConnection) -> Self {
        Self { db }
    }
}

fn to_member(m: users::Model) -> Result<AdminMember, InfraError> {
    let role = m
        .role
        .as_deref()
        .map(Role::parse)
        .transpose()
        .map_err(|e| InfraError(e.to_string()))?;
    Ok(AdminMember {
        id: m.id,
        email: m.email,
        nickname: m.nickname,
        role,
        email_verified: m.email_verified_at.is_some(),
        created_at: m.created_at.into(),
        suspended_at: m.suspended_at.map(Into::into),
        withdrawn_at: m.deleted_at.map(Into::into),
    })
}

/// The rows [`AdminMember::status`] gives this status.
fn has_status(status: MemberStatus) -> Condition {
    use users::Column::{DeletedAt, SuspendedAt};
    let all = Condition::all();
    match status {
        MemberStatus::Withdrawn => all.add(DeletedAt.is_not_null()),
        MemberStatus::Suspended => all.add(DeletedAt.is_null()).add(SuspendedAt.is_not_null()),
        MemberStatus::Active => all.add(DeletedAt.is_null()).add(SuspendedAt.is_null()),
    }
}

impl MemberAdminRepository for SeaOrmMemberAdmin {
    async fn find(&self, id: &str) -> Result<Option<AdminMember>, InfraError> {
        users::Entity::find_by_id(id)
            .one(&self.db)
            .await
            .map_err(infra)?
            .map(to_member)
            .transpose()
    }

    async fn page(
        &self,
        filter: &MemberFilter,
        page: &PageRequest,
        sort: Sort<MemberSort>,
    ) -> Result<Page<AdminMember>, InfraError> {
        use users::Column;
        let mut select =
            users::Entity::find().filter(within(Column::CreatedAt, &filter.period).map_err(infra)?);
        if let Some(text) = &filter.text {
            select = select.filter(
                Condition::any()
                    .add(contains(Column::Email, text))
                    .add(contains(Column::Nickname, text)),
            );
        }
        if let Some(status) = filter.status {
            select = select.filter(has_status(status));
        }
        if let Some(role) = filter.role {
            select = select.filter(Column::Role.eq(role.as_str()));
        }
        let total = select.clone().count(&self.db).await.map_err(infra)?;
        let column = match sort.field {
            MemberSort::CreatedAt => Column::CreatedAt,
        };
        let order = blueprint_db::order(sort.direction);
        let rows = select
            .order_by(column, order.clone())
            .order_by(Column::Id, order)
            .offset(page.offset())
            .limit(page.limit())
            .all(&self.db)
            .await
            .map_err(infra)?;
        let items = rows.into_iter().map(to_member).collect::<Result<_, _>>()?;
        Ok(Page::new(items, page, total))
    }

    async fn change(
        &self,
        actor_id: &str,
        target_id: &str,
        change: MemberChange,
        reason: &Reason,
    ) -> Result<Decision, AppError> {
        let txn = self.db.begin().await.map_err(infra)?;
        // In id order, like every other change of several members, so two
        // changes cannot deadlock. SQLite has one writer and no row locks.
        let locked = users::Entity::find()
            .filter(users::Column::Id.is_in([actor_id, target_id]))
            .order_by_asc(users::Column::Id)
            .lock_exclusive()
            .all(&txn)
            .await
            .map_err(infra)?
            .into_iter()
            .map(to_member)
            .collect::<Result<Vec<_>, _>>()?;
        let find = |id: &str| locked.iter().find(|m| m.id == id);
        if decide(find(actor_id), find(target_id), change)? == Decision::AlreadyDone {
            return Ok(Decision::AlreadyDone);
        }
        let now = blueprint_db::now();
        match change {
            MemberChange::Withdraw => {
                if !withdraw(&txn, target_id).await? {
                    return Err(AppError::NotFound);
                }
            }
            MemberChange::Suspend | MemberChange::Unsuspend => {
                users::ActiveModel {
                    id: Set(target_id.to_string()),
                    suspended_at: Set((change == MemberChange::Suspend).then_some(now)),
                    updated_at: Set(now),
                    ..Default::default()
                }
                .update(&txn)
                .await
                .map_err(infra)?;
            }
        }
        let entry = NewAuditEntry {
            id: uuid::Uuid::now_v7().to_string(),
            actor_id,
            action: change.action(),
            target_id,
            detail: serde_json::json!({ "reason": reason.as_str() }).to_string(),
        };
        audit::append(&txn, entry).await.map_err(infra)?;
        txn.commit().await.map_err(infra)?;
        Ok(Decision::Apply)
    }

    async fn audit(
        &self,
        filter: &AuditFilter,
        page: &PageRequest,
    ) -> Result<Page<AuditEntry>, InfraError> {
        audit::page(&self.db, filter, page).await.map_err(infra)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use blueprint_query::SearchText;
    use sea_orm::ConnectionTrait;
    use user_application::{
        AdminMembers, OAuthSignIn, SignUpConsents, UserRepository, UserService,
    };
    use user_domain::{Email, Locale};

    use super::*;
    use crate::crypto::Argon2Hasher;
    use crate::db::{SeaOrmUserRepository, testing, user_identities};

    type Users = UserService<SeaOrmUserRepository, Argon2Hasher>;

    fn services(db: &DatabaseConnection) -> (Users, AdminMembers<SeaOrmMemberAdmin>) {
        (
            UserService::new(SeaOrmUserRepository::new(db.clone()), Argon2Hasher),
            AdminMembers::new(SeaOrmMemberAdmin::new(db.clone())),
        )
    }

    async fn sign_up(users: &Users, email: &str, nickname: &str) -> String {
        let consents = SignUpConsents::unchecked(Vec::new());
        let user = users
            .sign_up(email, &testing::PASSPHRASE, nickname, Locale::Ko, consents)
            .await;
        user.unwrap().id
    }

    fn reason() -> Reason {
        Reason::parse("spam").unwrap()
    }

    async fn audit_rows(db: &DatabaseConnection) -> Vec<AuditEntry> {
        let all = PageRequest::new(0, 100).unwrap();
        let found = audit::page(db, &AuditFilter::default(), &all).await;
        found.unwrap().items
    }

    #[tokio::test]
    async fn members_are_found_by_text_status_and_role() {
        for t in testing::databases().await {
            let (users, admin) = services(&t.db);
            let root = users
                .create_admin("root@example.com", &testing::PASSPHRASE)
                .await;
            let root = root.unwrap().unwrap().id;
            let odd = sign_up(&users, "a_b@example.com", "50%! Off").await;
            let plain = sign_up(&users, "axb@example.com", "Plain").await;
            let gone = sign_up(&users, "gone@example.com", "gone").await;
            admin
                .change(&root, &gone, MemberChange::Suspend, &reason())
                .await
                .unwrap();
            admin
                .change(&root, &plain, MemberChange::Suspend, &reason())
                .await
                .unwrap();
            users.withdraw(&gone).await.unwrap();

            let page = PageRequest::default();
            let find = async |filter: MemberFilter| {
                let sort = Sort::asc(MemberSort::CreatedAt);
                let found = admin.search(&root, &filter, &page, sort).await.unwrap();
                assert_eq!(found.items.len() as u64, found.total_elements);
                let mut ids: Vec<String> = found.items.into_iter().map(|m| m.id).collect();
                ids.sort();
                ids
            };
            let text = |q: &str| MemberFilter {
                text: Some(SearchText::parse(q).unwrap()),
                ..MemberFilter::default()
            };
            let status = |s| MemberFilter {
                status: Some(s),
                ..MemberFilter::default()
            };
            assert_eq!(find(text("A_B@")).await, vec![odd.clone()], "{}", t.backend);
            assert_eq!(find(text("%")).await, vec![odd.clone()], "{}", t.backend);
            assert_eq!(
                find(text("%! off")).await,
                vec![odd.clone()],
                "{}",
                t.backend
            );
            assert_eq!(
                find(text("PLAIN")).await,
                vec![plain.clone()],
                "{}",
                t.backend
            );
            assert_eq!(find(status(MemberStatus::Suspended)).await, [plain]);
            assert_eq!(find(status(MemberStatus::Withdrawn)).await, [gone]);
            let mut active = vec![root.clone(), odd];
            active.sort();
            assert_eq!(find(status(MemberStatus::Active)).await, active);
            let admins = MemberFilter {
                role: Some(Role::Admin),
                ..MemberFilter::default()
            };
            assert_eq!(find(admins).await, vec![root.clone()]);
            assert_eq!(find(MemberFilter::default()).await.len(), 4);
            t.cleanup().await;
        }
    }

    #[tokio::test]
    async fn a_change_is_recorded_once_and_not_made_without_its_record() {
        for t in testing::databases().await {
            let (users, admin) = services(&t.db);
            let root = users
                .create_admin("root@example.com", &testing::PASSPHRASE)
                .await;
            let root = root.unwrap().unwrap().id;
            let kim = sign_up(&users, "kim@example.com", "kim").await;

            for expected in [Decision::Apply, Decision::AlreadyDone] {
                let done = admin
                    .change(&root, &kim, MemberChange::Suspend, &reason())
                    .await;
                assert_eq!(done.unwrap(), expected, "{}", t.backend);
            }
            let rows = audit_rows(&t.db).await;
            assert_eq!(rows.len(), 1, "{}", t.backend);
            assert_eq!(
                (rows[0].actor_id.as_str(), rows[0].target_id.as_str()),
                (root.as_str(), kim.as_str())
            );
            assert_eq!(
                (rows[0].action.as_str(), rows[0].detail.as_str()),
                ("member.suspend", r#"{"reason":"spam"}"#)
            );

            t.db.execute_unprepared("ALTER TABLE admin_audit_log RENAME TO audit_gone")
                .await
                .unwrap();
            for change in [MemberChange::Unsuspend, MemberChange::Withdraw] {
                let failed = admin.change(&root, &kim, change, &reason()).await;
                assert!(matches!(failed, Err(AppError::Infra(_))), "{failed:?}");
            }
            let now = admin.get(&root, &kim).await.unwrap();
            assert_eq!(now.status(), MemberStatus::Suspended, "{}", t.backend);
            t.cleanup().await;
        }
    }

    #[tokio::test]
    async fn a_former_admin_can_do_nothing() {
        let db = testing::sqlite().await;
        let (users, admin) = services(&db);
        let root = users
            .create_admin("root@example.com", &testing::PASSPHRASE)
            .await;
        let root = root.unwrap().unwrap().id;
        let kim = sign_up(&users, "kim@example.com", "kim").await;
        db.execute_unprepared("UPDATE users SET role = NULL")
            .await
            .unwrap();

        let page = PageRequest::default();
        let sort = Sort::desc(MemberSort::CreatedAt);
        let refused = [
            admin.get(&root, &kim).await.err(),
            admin
                .search(&root, &MemberFilter::default(), &page, sort)
                .await
                .err(),
            admin
                .audit(&root, &AuditFilter::default(), &page)
                .await
                .err(),
            admin
                .change(&root, &kim, MemberChange::Suspend, &reason())
                .await
                .err(),
        ];
        for e in refused {
            assert!(matches!(e, Some(AppError::Forbidden)), "{e:?}");
        }
        assert!(audit_rows(&db).await.is_empty());
    }

    #[tokio::test]
    async fn a_suspended_member_cannot_sign_in_reset_or_restore() {
        for t in testing::databases().await {
            let (users, admin) = services(&t.db);
            let root = users
                .create_admin("root@example.com", &testing::PASSPHRASE)
                .await;
            let root = root.unwrap().unwrap().id;
            let kim = sign_up(&users, "kim@example.com", "kim").await;
            let oauth = async |uid: &str, email: &str| {
                users
                    .sign_in_oauth("GOOGLE", uid, email, Some("Lee"), Locale::Ko)
                    .await
            };
            let Ok(OAuthSignIn::SignedIn(lee)) = oauth("g-lee", "lee@example.com").await else {
                panic!("a new email signs up");
            };
            for id in [&kim, &lee.id] {
                admin
                    .change(&root, id, MemberChange::Suspend, &reason())
                    .await
                    .unwrap();
            }

            let wrong = users
                .sign_in_local("kim@example.com", &testing::wrong_password())
                .await;
            assert!(matches!(wrong, Err(AppError::InvalidCredentials)));
            let right = users
                .sign_in_local("kim@example.com", &testing::PASSPHRASE)
                .await;
            assert!(matches!(right, Err(AppError::Suspended)), "{right:?}");
            let cases = [
                ("g-lee", "lee@example.com"),
                ("g-other", "lee@example.com"),
                ("g-kim", "kim@example.com"),
            ];
            for (case, (uid, email)) in cases.into_iter().enumerate() {
                let refused = oauth(uid, email).await;
                assert!(matches!(refused, Err(AppError::Suspended)), "case {case}");
            }
            let linked = user_identities::Entity::find().all(&t.db).await.unwrap();
            let linked: Vec<_> = linked
                .iter()
                .filter(|i| i.provider == "GOOGLE")
                .map(|i| i.provider_uid.as_str())
                .collect();
            assert_eq!(linked, ["g-lee"], "nothing was linked: {}", t.backend);

            let repo = SeaOrmUserRepository::new(t.db.clone());
            let hash = repo.find_active_password(&kim).await.unwrap();
            let hash = hash.unwrap().unwrap();
            let reset = repo.reset_password(&kim, &hash, "new".into()).await;
            assert!(reset.unwrap().is_none(), "{}", t.backend);

            users.withdraw(&kim).await.unwrap();
            let retention = Duration::from_secs(86_400);
            let restored = users.restore(&kim, retention).await;
            assert!(matches!(restored, Err(AppError::NotFound)));
            let email = Email::parse("kim@example.com").unwrap();
            let since = std::time::SystemTime::UNIX_EPOCH;
            let found = repo.find_withdrawn_since(&email, since).await.unwrap();
            assert_eq!(found, None, "{}", t.backend);

            admin
                .change(&root, &kim, MemberChange::Unsuspend, &reason())
                .await
                .unwrap();
            users.restore(&kim, retention).await.unwrap();
            users
                .sign_in_local("kim@example.com", &testing::PASSPHRASE)
                .await
                .unwrap();
            t.cleanup().await;
        }
    }

    #[tokio::test]
    async fn members_from_before_suspensions_are_kept() {
        use blueprint_db::testing::{Migrations, databases};
        use sea_orm::ConnectionTrait;
        let all = testing::MIGRATIONS;
        let older = Migrations {
            sqlite: &all.sqlite[..10],
            postgresql: &all.postgresql[..10],
            mysql: &all.mysql[..10],
        };
        for t in databases(&older).await {
            let sql = "INSERT INTO users (id, email, nickname, created_at, updated_at) VALUES \
                 ('old', 'old@example.com', 'old', '2026-01-01 00:00:00+00:00', '2026-01-01 00:00:00+00:00')";
            t.db.execute_unprepared(sql).await.unwrap();
            let newer = match t.backend {
                "sqlite" => all.sqlite,
                "mysql" => all.mysql,
                _ => all.postgresql,
            };
            blueprint_db::apply_migrations(&t.db, newer).await.unwrap();
            let kept = SeaOrmMemberAdmin::new(t.db.clone()).find("old").await;
            let kept = kept.unwrap().unwrap();
            assert_eq!(kept.status(), MemberStatus::Active, "{}", t.backend);
            t.cleanup().await;
        }
    }
}
