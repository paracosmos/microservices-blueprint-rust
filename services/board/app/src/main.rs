//! board service.
//!
//! Serves REST through the gateway and publishes events to Redis Streams.
//! Dependencies are assembled here, in `main`, instead of a DI container.

use anyhow::Context;
use axum::Router;
use blueprint_core::config::EmbeddedProfiles;
use blueprint_core::http::{HttpConfig, health_routes};
use blueprint_core::telemetry::LogConfig;
use blueprint_core::{config, shutdown, telemetry};
use blueprint_db::DatabaseConfig;
use serde::Deserialize;
use tower_http::trace::TraceLayer;

const PROFILES: EmbeddedProfiles = blueprint_core::embed_profiles!("../config");

#[derive(Debug, Deserialize)]
struct Settings {
    http: HttpConfig,
    log: LogConfig,
    database: DatabaseConfig,
}

fn http_app() -> Router {
    health_routes().layer(TraceLayer::new_for_http())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let (profile, settings): (_, Settings) =
        config::load(&PROFILES).context("loading configuration")?;
    telemetry::init(&settings.log)?;
    tracing::info!(%profile, database = ?settings.database, "starting board");

    blueprint_core::http::serve(settings.http.addr, http_app(), shutdown::signal()).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use blueprint_core::config::{Profile, load_for};

    use super::*;

    #[test]
    fn every_profile_loads_when_secrets_are_set() {
        let secrets: HashMap<_, _> = [(
            "APP__DATABASE__URL".to_string(),
            "postgres://u:p@db:5432/board".to_string(),
        )]
        .into();
        for profile in Profile::ALL {
            load_for::<Settings>(&PROFILES, profile, Some(secrets.clone()))
                .unwrap_or_else(|e| panic!("{profile}: {e}"));
        }
    }

    #[test]
    fn production_profiles_require_the_database_secret() {
        for profile in [Profile::K8s, Profile::Fly] {
            assert!(load_for::<Settings>(&PROFILES, profile, Some(HashMap::new())).is_err());
        }
    }
}
