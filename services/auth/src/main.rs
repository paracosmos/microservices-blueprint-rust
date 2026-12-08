use anyhow::Context;
use blueprint_core::http::health_routes;
use blueprint_core::{config, shutdown, telemetry};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let (profile, settings): (_, auth::Settings) =
        config::load(&auth::PROFILES).context("loading configuration")?;
    let telemetry = telemetry::init("auth", &settings.telemetry)?;
    tracing::info!(%profile, "starting auth");

    let result = async {
        let app = auth::routes_from_config(&settings.auth)?
            .merge(health_routes())
            .layer(blueprint_core::http::trace_layer());
        blueprint_core::http::serve(settings.http.addr, app, shutdown::signal()).await?;
        anyhow::Ok(())
    }
    .await;
    telemetry.shutdown().await;
    result
}
