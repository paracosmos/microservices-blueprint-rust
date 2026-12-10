//! Administrators at startup. There is no default admin account: an operator
//! promotes a member (scripts/db/grant-admin.sh) or sets the bootstrap pair.

use anyhow::{Context, bail};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use blueprint_core::config::Profile;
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
    pub bootstrap_password: String,
    /// Local profile only: create an admin with a random password, logged once, when none exists.
    pub local_seed: bool,
}

/// What to do at startup.
#[derive(Debug, PartialEq, Eq)]
pub enum Plan {
    Nothing,
    Bootstrap { email: String, password: String },
    LocalSeed,
}

impl AdminConfig {
    /// Checks the settings before any connection opens; a bad pair or a seed outside local stops the service.
    pub fn plan(&self, profile: Profile) -> anyhow::Result<Plan> {
        let email = self.bootstrap_email.trim();
        let password = self.bootstrap_password.as_str();
        if self.local_seed && profile != Profile::Local {
            bail!("admin.local_seed is for the local profile only (profile {profile})");
        }
        match (email.is_empty(), password.is_empty()) {
            (true, true) if self.local_seed => Ok(Plan::LocalSeed),
            (true, true) => Ok(Plan::Nothing),
            (false, false) => {
                Email::parse(email).context("APP__ADMIN__BOOTSTRAP_EMAIL")?;
                RawPassword::parse(password)
                    .context("APP__ADMIN__BOOTSTRAP_PASSWORD (15 to 128 characters)")?;
                Ok(Plan::Bootstrap {
                    email: email.to_string(),
                    password: password.to_string(),
                })
            }
            _ => bail!(
                "set both APP__ADMIN__BOOTSTRAP_EMAIL and APP__ADMIN__BOOTSTRAP_PASSWORD, or neither"
            ),
        }
    }
}

/// Runs the plan. An existing member with the same email is never changed.
pub async fn apply<R: UserRepository, H: PasswordHasher>(
    plan: Plan,
    users: &UserService<R, H>,
) -> anyhow::Result<()> {
    match plan {
        Plan::Nothing => {}
        Plan::Bootstrap { email, password } => {
            match users
                .create_admin(&email, &password)
                .await
                .context("admin bootstrap")?
            {
                Some(_) => tracing::info!(%email, "admin bootstrap: created the admin"),
                None => {
                    tracing::info!(%email, "admin bootstrap: the email is already a member; left unchanged")
                }
            }
        }
        Plan::LocalSeed => {
            if users.has_admin().await.context("admin seed")? {
                return Ok(());
            }
            let password = random_password()?;
            match users
                .create_admin(LOCAL_SEED_EMAIL, &password)
                .await
                .context("admin seed")?
            {
                // Compromise for local development only: the password is in the log once.
                Some(_) => tracing::warn!(
                    email = LOCAL_SEED_EMAIL,
                    %password,
                    "local profile: created a seed admin; this password is shown only now"
                ),
                None => tracing::warn!(
                    email = LOCAL_SEED_EMAIL,
                    "local profile: seed skipped, the email is a member without the admin role (scripts/db/grant-admin.sh)"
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

    fn cfg(email: &str, password: &str, local_seed: bool) -> AdminConfig {
        AdminConfig {
            bootstrap_email: email.into(),
            bootstrap_password: password.into(),
            local_seed,
        }
    }

    #[test]
    fn nothing_unless_configured() {
        for profile in Profile::ALL {
            assert_eq!(cfg("", "", false).plan(profile).unwrap(), Plan::Nothing);
        }
    }

    #[test]
    fn bootstrap_needs_both_values_and_the_password_policy() {
        assert!(
            cfg("root@example.com", "", false)
                .plan(Profile::Fly)
                .is_err()
        );
        assert!(
            cfg("", "long-enough-passphrase", false)
                .plan(Profile::Fly)
                .is_err()
        );
        assert!(
            cfg("root@example.com", "short", false)
                .plan(Profile::Fly)
                .is_err()
        );
        assert!(
            cfg("not-an-email", "long-enough-passphrase", false)
                .plan(Profile::Fly)
                .is_err()
        );
        assert_eq!(
            cfg(" root@example.com ", "long-enough-passphrase", false)
                .plan(Profile::Fly)
                .unwrap(),
            Plan::Bootstrap {
                email: "root@example.com".into(),
                password: "long-enough-passphrase".into()
            }
        );
    }

    #[test]
    fn the_seed_runs_only_in_local_and_yields_to_the_bootstrap_pair() {
        assert_eq!(
            cfg("", "", true).plan(Profile::Local).unwrap(),
            Plan::LocalSeed
        );
        assert!(cfg("", "", true).plan(Profile::K8s).is_err());
        assert!(cfg("", "", true).plan(Profile::Fly).is_err());
        assert!(matches!(
            cfg("root@example.com", "long-enough-passphrase", true).plan(Profile::Local),
            Ok(Plan::Bootstrap { .. })
        ));
    }

    #[test]
    fn random_passwords_meet_the_policy_and_differ() {
        let a = random_password().unwrap();
        assert_eq!(a.len(), 32);
        assert!(RawPassword::parse(&a).is_ok());
        assert_ne!(a, random_password().unwrap());
    }
}
