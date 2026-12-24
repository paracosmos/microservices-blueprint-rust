//! Administrators at startup. There is no default admin account: an operator
//! promotes a member (scripts/db/grant-admin.sh) or sets the bootstrap pair.

use anyhow::{Context, bail};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use blueprint_core::config::Profile;
use blueprint_core::secret::Secret;
use blueprint_db::Target;
use serde::Deserialize;
use user_application::{PasswordHasher, UserRepository, UserService};
use user_domain::{Email, RawPassword};

/// Email of the local-profile seed admin (example.com is reserved, RFC 2606).
pub const LOCAL_SEED_EMAIL: &str = "admin@example.com";

/// `admin` settings. The bootstrap pair is secret: environment only.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct AdminConfig {
    pub bootstrap_email: String,
    pub bootstrap_password: Option<Secret<String>>,
    /// Local profile only: seed an admin with a random password, printed once, into an empty database.
    pub local_seed: bool,
    /// Bearer token of the internal operations API; unset turns that API off.
    pub job_token: Option<Secret<String>>,
}

/// What to do at startup.
#[derive(Debug)]
pub enum Plan {
    Nothing,
    Bootstrap {
        email: String,
        password: Secret<String>,
    },
    LocalSeed,
    /// The seed is on but the database is not on this machine.
    SeedSkipped,
}

impl AdminConfig {
    /// Validates the settings; a bad pair, or a seed outside the local profile, is an error.
    pub fn plan(&self, profile: Profile, db: &Target) -> anyhow::Result<Plan> {
        let email = self.bootstrap_email.trim();
        let password = self
            .bootstrap_password
            .as_ref()
            .map_or("", |p| p.expose().as_str());
        if self.local_seed && profile != Profile::Local {
            bail!("admin.local_seed is for the local profile only (profile {profile})");
        }
        match (email.is_empty(), password.is_empty()) {
            (true, true) if !self.local_seed => Ok(Plan::Nothing),
            (true, true) if is_on_this_machine(db) => Ok(Plan::LocalSeed),
            (true, true) => Ok(Plan::SeedSkipped),
            (false, false) => {
                Email::parse(email).context("APP__ADMIN__BOOTSTRAP_EMAIL")?;
                RawPassword::parse(password)
                    .context("APP__ADMIN__BOOTSTRAP_PASSWORD (15 to 128 characters)")?;
                Ok(Plan::Bootstrap {
                    email: email.to_string(),
                    password: Secret::new(password.to_string()),
                })
            }
            _ => bail!(
                "set both APP__ADMIN__BOOTSTRAP_EMAIL and APP__ADMIN__BOOTSTRAP_PASSWORD, or neither"
            ),
        }
    }
}

/// The SQLite fallback or a database on a loopback address.
fn is_on_this_machine(db: &Target) -> bool {
    let url = match db {
        Target::SqliteFallback(_) => return true,
        Target::Url(url) => url.expose().as_str(),
    };
    if url.starts_with("sqlite:") {
        return true;
    }
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let authority = rest.split(['/', '?']).next().unwrap_or_default();
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let host = if let Some(v6) = host_port.strip_prefix('[') {
        v6.split(']').next().unwrap_or_default()
    } else {
        host_port.split(':').next().unwrap_or_default()
    };
    matches!(host, "localhost" | "127.0.0.1" | "::1")
}

/// Runs the plan. Nothing happens once an admin exists, and an existing member is never changed.
pub async fn apply<R: UserRepository, H: PasswordHasher>(
    plan: Plan,
    users: &UserService<R, H>,
) -> anyhow::Result<()> {
    match plan {
        Plan::Nothing => {}
        Plan::SeedSkipped => tracing::warn!(
            "local profile: admin seed skipped, the database is not on this machine (scripts/db/grant-admin.sh)"
        ),
        Plan::Bootstrap { email, password } => {
            if users.has_admin().await.context("admin bootstrap")? {
                tracing::warn!(
                    "admin bootstrap: an admin already exists; remove APP__ADMIN__BOOTSTRAP_EMAIL and APP__ADMIN__BOOTSTRAP_PASSWORD"
                );
                return Ok(());
            }
            match users
                .create_admin(&email, password.expose())
                .await
                .context("admin bootstrap")?
            {
                Some(_) => tracing::warn!(
                    "admin bootstrap: created the admin; now remove APP__ADMIN__BOOTSTRAP_EMAIL and APP__ADMIN__BOOTSTRAP_PASSWORD"
                ),
                None => tracing::warn!(
                    "admin bootstrap: that email is already a member, left unchanged (scripts/db/grant-admin.sh)"
                ),
            }
        }
        Plan::LocalSeed => {
            // Only an empty database: a tunnel to a shared one also looks like localhost.
            if users.has_any_member().await.context("admin seed")? {
                return Ok(());
            }
            let password = random_password()?;
            match users
                .create_admin(LOCAL_SEED_EMAIL, &password)
                .await
                .context("admin seed")?
            {
                Some(_) => {
                    tracing::warn!(
                        email = LOCAL_SEED_EMAIL,
                        "local profile: created a seed admin; its password is on stderr once"
                    );
                    // Compromise for local development: printed once to stderr, kept out of the log pipeline.
                    eprintln!("seed admin {LOCAL_SEED_EMAIL} password: {password}");
                }
                None => tracing::warn!(
                    email = LOCAL_SEED_EMAIL,
                    "local profile: admin seed skipped, that email already exists (scripts/db/grant-admin.sh)"
                ),
            }
        }
    }
    Ok(())
}

/// 24 random bytes as 32 base64url characters.
fn random_password() -> anyhow::Result<String> {
    let mut bytes = [0u8; 24];
    getrandom::fill(&mut bytes).map_err(|e| anyhow::anyhow!("random password: {e}"))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_admin_role_is_the_value_the_edge_trusts() {
        assert_eq!(
            user_domain::Role::Admin.as_str(),
            blueprint_core::http::ADMIN_ROLE
        );
    }

    fn cfg(email: &str, password: &str, local_seed: bool) -> AdminConfig {
        AdminConfig {
            bootstrap_email: email.into(),
            bootstrap_password: Some(Secret::new(password.into())),
            local_seed,
            job_token: None,
        }
    }

    fn sqlite() -> Target {
        Target::SqliteFallback(".data/user.sqlite".into())
    }

    fn url(u: &str) -> Target {
        Target::Url(Secret::new(u.into()))
    }

    #[test]
    fn nothing_unless_configured() {
        for profile in Profile::ALL {
            assert!(matches!(
                cfg("", "", false).plan(profile, &sqlite()),
                Ok(Plan::Nothing)
            ));
            assert!(matches!(
                AdminConfig::default().plan(profile, &sqlite()),
                Ok(Plan::Nothing)
            ));
        }
    }

    #[test]
    fn bootstrap_needs_both_values() {
        assert!(
            cfg("root@example.com", "", false)
                .plan(Profile::Fly, &sqlite())
                .is_err()
        );
        assert!(
            cfg("", "long-enough-passphrase", false)
                .plan(Profile::Fly, &sqlite())
                .is_err()
        );
    }

    #[test]
    fn bootstrap_checks_the_email_and_password_policy() {
        assert!(
            cfg("root@example.com", "short", false)
                .plan(Profile::Fly, &sqlite())
                .is_err()
        );
        assert!(
            cfg("not-an-email", "long-enough-passphrase", false)
                .plan(Profile::Fly, &sqlite())
                .is_err()
        );
        let plan = cfg(" root@example.com ", "long-enough-passphrase", false)
            .plan(Profile::Fly, &sqlite());
        assert!(
            matches!(plan, Ok(Plan::Bootstrap { ref email, .. }) if email == "root@example.com")
        );
    }

    #[test]
    fn the_seed_is_refused_outside_the_local_profile() {
        assert!(matches!(
            cfg("", "", true).plan(Profile::Local, &sqlite()),
            Ok(Plan::LocalSeed)
        ));
        assert!(cfg("", "", true).plan(Profile::K8s, &sqlite()).is_err());
        assert!(cfg("", "", true).plan(Profile::Fly, &sqlite()).is_err());
    }

    #[test]
    fn the_bootstrap_pair_wins_over_the_seed() {
        assert!(matches!(
            cfg("root@example.com", "long-enough-passphrase", true).plan(Profile::Local, &sqlite()),
            Ok(Plan::Bootstrap { .. })
        ));
    }

    #[test]
    fn the_seed_runs_only_against_a_database_on_this_machine() {
        for local in [
            "postgres://user@localhost:5432/user",
            "mysql://u@127.0.0.1:3306/user",
            "postgres://u@[::1]:5432/user",
            "sqlite://.data/x.sqlite?mode=rwc",
        ] {
            assert!(
                matches!(
                    cfg("", "", true).plan(Profile::Local, &url(local)),
                    Ok(Plan::LocalSeed)
                ),
                "{local}"
            );
        }
        for remote in [
            "postgres://u@db.example.com:5432/user",
            "postgres://localhost@db.example.com/user",
            "mysql://u@10.0.0.5/user",
        ] {
            assert!(
                matches!(
                    cfg("", "", true).plan(Profile::Local, &url(remote)),
                    Ok(Plan::SeedSkipped)
                ),
                "{remote}"
            );
        }
    }

    #[test]
    fn the_bootstrap_password_is_hidden_from_debug_output() {
        let c = cfg("root@example.com", "long-enough-passphrase", false);
        assert!(!format!("{c:?}").contains("long-enough-passphrase"));
        let plan = c.plan(Profile::Fly, &sqlite()).unwrap();
        assert!(!format!("{plan:?}").contains("long-enough-passphrase"));
    }

    mod apply {
        use std::sync::Mutex;
        use std::time::SystemTime;

        use user_application::{
            Avatar, InfraError, Inserted, Linked, NewUser, Restorable, SignInMethods,
            SignUpConsents, StoredTotp, TotpState, Unlinked,
        };
        use user_domain::{Locale, OAuthProvider, Role, User};

        use super::*;

        /// Members by email; enough of the port for the startup paths.
        #[derive(Default)]
        struct Users(Mutex<Vec<User>>);

        impl UserRepository for Users {
            async fn insert(&self, u: NewUser) -> Result<Inserted, InfraError> {
                let mut rows = self.0.lock().unwrap();
                if rows.iter().any(|r| r.email == u.email) {
                    return Ok(Inserted::EmailTaken);
                }
                let user = User {
                    id: format!("u{}", rows.len()),
                    email: u.email,
                    nickname: u.nickname,
                    role: u.role,
                    suspended: false,
                    locale: u.locale,
                };
                rows.push(user.clone());
                Ok(Inserted::Created(user))
            }
            async fn find_active_by_id(&self, _: &str) -> Result<Option<User>, InfraError> {
                Ok(None)
            }
            async fn any_active_admin(&self) -> Result<bool, InfraError> {
                Ok(self
                    .0
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|u| u.role == Some(Role::Admin)))
            }
            async fn any_user(&self) -> Result<bool, InfraError> {
                Ok(!self.0.lock().unwrap().is_empty())
            }
            async fn find_active_credentials(
                &self,
                _: &Email,
            ) -> Result<Option<(User, Option<String>)>, InfraError> {
                Ok(None)
            }
            async fn find_active_by_identity(
                &self,
                _: OAuthProvider,
                _: &str,
            ) -> Result<Option<User>, InfraError> {
                Ok(None)
            }
            async fn find_active_password(
                &self,
                _: &str,
            ) -> Result<Option<Option<String>>, InfraError> {
                Ok(None)
            }
            async fn find_active_totp(
                &self,
                _: &str,
            ) -> Result<Option<(User, TotpState)>, InfraError> {
                Ok(None)
            }
            async fn enable_totp(
                &self,
                _: &str,
                _: StoredTotp,
                _: i64,
                _: Vec<String>,
            ) -> Result<bool, InfraError> {
                Ok(false)
            }
            async fn disable_totp(&self, _: &str) -> Result<bool, InfraError> {
                Ok(false)
            }
            async fn spend_totp_step(&self, _: &str, _: i64) -> Result<bool, InfraError> {
                Ok(false)
            }
            async fn spend_recovery_code(&self, _: &str, _: &str) -> Result<bool, InfraError> {
                Ok(false)
            }
            async fn replace_recovery_codes(
                &self,
                _: &str,
                _: Vec<String>,
            ) -> Result<bool, InfraError> {
                Ok(false)
            }
            async fn totp_sealed_with_other_keys(
                &self,
                _: i16,
                _: Option<&str>,
                _: u64,
            ) -> Result<Vec<(String, StoredTotp)>, InfraError> {
                Ok(Vec::new())
            }
            async fn reseal_totp(
                &self,
                _: &str,
                _: &StoredTotp,
                _: StoredTotp,
            ) -> Result<bool, InfraError> {
                Ok(false)
            }
            async fn sign_in_methods(&self, _: &str) -> Result<Option<SignInMethods>, InfraError> {
                Ok(None)
            }
            async fn avatar(&self, _: &str) -> Result<Option<Avatar>, InfraError> {
                Ok(None)
            }
            async fn keep_provider_photo(
                &self,
                _: &str,
                _: OAuthProvider,
                _: &str,
                _: Option<&str>,
            ) -> Result<(), InfraError> {
                Ok(())
            }
            async fn link_identity(
                &self,
                _: &str,
                _: OAuthProvider,
                _: &str,
                _: bool,
            ) -> Result<Linked, InfraError> {
                Ok(Linked::Linked)
            }
            async fn unlink_identity(
                &self,
                _: &str,
                _: OAuthProvider,
            ) -> Result<Unlinked, InfraError> {
                Ok(Unlinked::NotLinked)
            }
            async fn update_password(
                &self,
                _: &str,
                _: &str,
                _: String,
            ) -> Result<bool, InfraError> {
                Ok(false)
            }
            async fn reset_password(
                &self,
                _: &str,
                _: &str,
                _: String,
            ) -> Result<Option<user_application::PasswordReset>, InfraError> {
                Ok(None)
            }
            async fn link_password(
                &self,
                _: &str,
                _: String,
            ) -> Result<user_application::LocalLinked, InfraError> {
                Ok(user_application::LocalLinked::NotFound)
            }
            async fn verify_email(&self, _: &str) -> Result<bool, InfraError> {
                Ok(false)
            }
            async fn update_profile(
                &self,
                _: &str,
                _: Option<&user_domain::Nickname>,
                _: Option<Locale>,
            ) -> Result<Option<User>, InfraError> {
                Ok(None)
            }
            async fn republish_after(
                &self,
                _: Option<&str>,
                _: u64,
            ) -> Result<Option<String>, InfraError> {
                Ok(None)
            }
            async fn withdraw(&self, _: &str) -> Result<bool, InfraError> {
                Ok(false)
            }
            async fn restore(&self, _: &str, _: SystemTime) -> Result<bool, InfraError> {
                Ok(false)
            }
            async fn find_withdrawn_since(
                &self,
                _: &Email,
                _: SystemTime,
            ) -> Result<Option<Restorable>, InfraError> {
                Ok(None)
            }
            async fn purge_withdrawn_before(
                &self,
                _: SystemTime,
                _: u64,
            ) -> Result<u64, InfraError> {
                Ok(0)
            }
        }

        struct Plain;

        impl PasswordHasher for Plain {
            async fn hash(&self, p: RawPassword) -> Result<String, InfraError> {
                Ok(p.expose().to_string())
            }
            async fn verify(&self, p: RawPassword, h: String) -> Result<bool, InfraError> {
                Ok(p.expose() == h)
            }
        }

        fn service() -> UserService<Users, Plain> {
            UserService::new(Users::default(), Plain)
        }

        fn bootstrap(email: &str) -> Plan {
            Plan::Bootstrap {
                email: email.into(),
                password: Secret::new("long-enough-passphrase".into()),
            }
        }

        #[tokio::test]
        async fn the_seed_creates_one_admin_and_then_does_nothing() {
            let users = service();
            apply(Plan::LocalSeed, &users).await.unwrap();
            assert!(users.has_admin().await.unwrap());
            apply(Plan::LocalSeed, &users).await.unwrap();
            assert!(
                users
                    .create_admin(LOCAL_SEED_EMAIL, "long-enough-passphrase")
                    .await
                    .unwrap()
                    .is_none()
            );
        }

        #[tokio::test]
        async fn the_seed_needs_a_database_with_no_members() {
            let users = service();
            users
                .sign_up(
                    "kim@example.com",
                    "long-enough-passphrase",
                    "kim",
                    Locale::Ko,
                    SignUpConsents::unchecked(Vec::new()),
                )
                .await
                .unwrap();
            apply(Plan::LocalSeed, &users).await.unwrap();
            assert!(!users.has_admin().await.unwrap());
        }

        #[tokio::test]
        async fn the_bootstrap_does_nothing_once_an_admin_exists() {
            let users = service();
            apply(bootstrap("first@example.com"), &users).await.unwrap();
            apply(bootstrap("second@example.com"), &users)
                .await
                .unwrap();
            // The second email was never used: it can still sign up.
            assert!(
                users
                    .sign_up(
                        "second@example.com",
                        "long-enough-passphrase",
                        "s",
                        Locale::Ko,
                        SignUpConsents::unchecked(Vec::new())
                    )
                    .await
                    .is_ok()
            );
        }

        #[tokio::test]
        async fn the_bootstrap_leaves_an_existing_member_alone() {
            let users = service();
            users
                .sign_up(
                    "kim@example.com",
                    "long-enough-passphrase",
                    "kim",
                    Locale::Ko,
                    SignUpConsents::unchecked(Vec::new()),
                )
                .await
                .unwrap();
            apply(bootstrap("kim@example.com"), &users).await.unwrap();
            assert!(!users.has_admin().await.unwrap());
        }
    }

    #[test]
    fn random_passwords_meet_the_policy_and_differ() {
        let a = random_password().unwrap();
        assert_eq!(a.len(), 32);
        assert!(RawPassword::parse(&a).is_ok());
        assert_ne!(a, random_password().unwrap());
    }
}
