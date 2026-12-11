//! Profile-based configuration, the Rust counterpart of Spring profiles.
//!
//! Sources are layered, later ones win:
//!
//! 1. `config/default.yaml` of the service
//! 2. `config/<profile>.yaml`, where the profile comes from `APP_PROFILE`
//! 3. environment variables `APP__<SECTION>__<KEY>` (for example `APP__LOG__FILTER`)
//!
//! The YAML files are embedded into the binary at compile time, the same way
//! Spring packs `application-*.yml` into the jar. They hold non-secret values
//! only. Secrets arrive as environment variables (fly secrets, Kubernetes
//! Secrets) and are never committed.
//!
//! `APP_PROFILE` has no default on purpose: a production machine that forgot
//! to set it must fail at startup instead of silently running with the local
//! profile. `.cargo/config.toml` sets it to `local` for `cargo run`.

use std::collections::HashMap;
use std::fmt;
use std::str::FromStr;

use config::{Config, Environment, File, FileFormat};
use serde::de::DeserializeOwned;

/// Name of the variable that selects the profile.
pub const PROFILE_ENV: &str = "APP_PROFILE";
/// Prefix of the variables that override config keys.
pub const ENV_PREFIX: &str = "APP";
/// Separator between the prefix, sections and keys: `APP__REDIS__HOST`.
pub const ENV_SEPARATOR: &str = "__";

/// Where a service runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Profile {
    /// `cargo run` or docker compose on a developer machine.
    Local,
    /// Local Kubernetes (minikube) deployed by Argo CD.
    K8s,
    /// fly.io.
    Fly,
}

impl Profile {
    pub const ALL: [Profile; 3] = [Profile::Local, Profile::K8s, Profile::Fly];

    pub fn as_str(self) -> &'static str {
        match self {
            Profile::Local => "local",
            Profile::K8s => "k8s",
            Profile::Fly => "fly",
        }
    }
}

impl fmt::Display for Profile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Profile {
    type Err = ConfigError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "local" => Ok(Profile::Local),
            "k8s" => Ok(Profile::K8s),
            "fly" => Ok(Profile::Fly),
            other => Err(ConfigError::UnknownProfile(other.to_string())),
        }
    }
}

/// The YAML files of one service, embedded with `include_str!`.
#[derive(Debug, Clone, Copy)]
pub struct EmbeddedProfiles {
    pub default: &'static str,
    pub local: &'static str,
    pub k8s: &'static str,
    pub fly: &'static str,
}

impl EmbeddedProfiles {
    fn for_profile(&self, profile: Profile) -> &'static str {
        match profile {
            Profile::Local => self.local,
            Profile::K8s => self.k8s,
            Profile::Fly => self.fly,
        }
    }
}

/// Embeds `config/{default,local,k8s,fly}.yaml` from the given directory,
/// relative to the calling crate's `Cargo.toml`.
///
/// ```ignore
/// const PROFILES: EmbeddedProfiles = blueprint_core::embed_profiles!("config");
/// ```
#[macro_export]
macro_rules! embed_profiles {
    ($dir:literal) => {
        $crate::config::EmbeddedProfiles {
            default: include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/",
                $dir,
                "/default.yaml"
            )),
            local: include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/",
                $dir,
                "/local.yaml"
            )),
            k8s: include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/", $dir, "/k8s.yaml")),
            fly: include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/", $dir, "/fly.yaml")),
        }
    };
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("{PROFILE_ENV} is not set; use one of: local, k8s, fly")]
    MissingProfile,
    #[error("unknown profile {0:?}; use one of: local, k8s, fly")]
    UnknownProfile(String),
    #[error("invalid configuration for profile {profile}: {source}")]
    Invalid {
        profile: Profile,
        #[source]
        source: config::ConfigError,
    },
}

/// Reads `APP_PROFILE` and the process environment, then builds `T`.
///
/// Fails if the profile is missing or unknown, or if a required key
/// (for example a secret that only comes from the environment) is absent.
pub fn load<T: DeserializeOwned>(profiles: &EmbeddedProfiles) -> Result<(Profile, T), ConfigError> {
    let profile = std::env::var(PROFILE_ENV)
        .map_err(|_| ConfigError::MissingProfile)?
        .parse()?;
    let settings = load_for(profiles, profile, None)?;
    Ok((profile, settings))
}

/// Builds `T` for an explicit profile.
///
/// `env` replaces the process environment when it is `Some`. Tests use it to
/// stay independent of the machine they run on.
pub fn load_for<T: DeserializeOwned>(
    profiles: &EmbeddedProfiles,
    profile: Profile,
    env: Option<HashMap<String, String>>,
) -> Result<T, ConfigError> {
    let invalid = |source| ConfigError::Invalid { profile, source };

    Config::builder()
        .add_source(File::from_str(profiles.default, FileFormat::Yaml))
        .add_source(File::from_str(
            profiles.for_profile(profile),
            FileFormat::Yaml,
        ))
        .add_source(
            Environment::with_prefix(ENV_PREFIX)
                .separator(ENV_SEPARATOR)
                // Values stay strings until serde reads them: numeric parsing here would turn a
                // digits-only secret such as "0123..." into a number and change it.
                .try_parsing(false)
                .ignore_empty(true)
                .source(env),
        )
        .build()
        .map_err(invalid)?
        .try_deserialize()
        .map_err(invalid)
}

/// Placeholder values for every secret a profile may require. Services use
/// it in tests to check that each profile file loads.
pub fn placeholder_secrets() -> HashMap<String, String> {
    [
        ("APP__DATABASE__URL", "postgres://u:p@db:5432/app"),
        (
            "APP__TELEMETRY__LOG__OPENSEARCH__URL",
            "https://u:p@search.example.com",
        ),
        (
            "APP__EVENTS__AMQP__URL",
            "amqps://u:p@amqp.example.com/vhost",
        ),
        (
            "APP__EVENTS__REDIS__URL",
            "redis://default:p@redis.example.com:6379",
        ),
        (
            "APP__AUTH__JWT__PRIVATE_KEY_PEM",
            "-----BEGIN PRIVATE KEY-----",
        ),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect()
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;

    use super::*;
    use crate::secret::Secret;

    #[derive(Debug, Deserialize)]
    struct Settings {
        name: String,
        pool: u32,
        password: Secret<String>,
    }

    const PROFILES: EmbeddedProfiles = EmbeddedProfiles {
        default: "name: default\npool: 5\n",
        local: "pool: 2\npassword: local-only\n",
        k8s: "name: k8s\n",
        fly: "{}\n",
    };

    fn env(pairs: &[(&str, &str)]) -> Option<HashMap<String, String>> {
        Some(
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        )
    }

    #[test]
    fn profile_file_overrides_default() {
        let s: Settings = load_for(&PROFILES, Profile::Local, env(&[])).unwrap();
        assert_eq!(s.name, "default");
        assert_eq!(s.pool, 2);
    }

    #[test]
    fn environment_overrides_files() {
        let s: Settings = load_for(
            &PROFILES,
            Profile::K8s,
            env(&[("APP__POOL", "9"), ("APP__PASSWORD", "from-secret")]),
        )
        .unwrap();
        assert_eq!(s.name, "k8s");
        assert_eq!(s.pool, 9);
        assert_eq!(s.password.expose(), "from-secret");
    }

    #[test]
    fn a_digits_only_string_is_kept_as_written() {
        let s: Settings = load_for(
            &PROFILES,
            Profile::K8s,
            env(&[("APP__PASSWORD", "012345678901234567890123")]),
        )
        .unwrap();
        assert_eq!(s.password.expose(), "012345678901234567890123");
    }

    #[test]
    fn missing_secret_fails_fast() {
        let err = load_for::<Settings>(&PROFILES, Profile::Fly, env(&[])).unwrap_err();
        assert!(matches!(
            err,
            ConfigError::Invalid {
                profile: Profile::Fly,
                ..
            }
        ));
    }

    #[test]
    fn empty_variable_counts_as_missing() {
        let err = load_for::<Settings>(&PROFILES, Profile::Fly, env(&[("APP__PASSWORD", "")]))
            .unwrap_err();
        assert!(matches!(err, ConfigError::Invalid { .. }));
    }

    #[test]
    fn unknown_profile_is_rejected() {
        assert!(matches!(
            "prod".parse::<Profile>(),
            Err(ConfigError::UnknownProfile(_))
        ));
        for p in Profile::ALL {
            assert_eq!(p.as_str().parse::<Profile>().unwrap(), p);
        }
    }
}
