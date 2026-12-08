use anyhow::Context;
use axum::Router;
use blueprint_core::http::health_routes;
use blueprint_core::{config, shutdown, telemetry};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let (profile, settings): (_, gateway::Settings) =
        config::load(&gateway::PROFILES).context("loading configuration")?;
    let telemetry = telemetry::init("gateway", &settings.telemetry)?;
    tracing::info!(%profile, "starting gateway");

    let result = async {
        let app = gateway::app(&settings.gateway, Router::new())?
            .merge(health_routes())
            .layer(blueprint_core::http::trace_layer());
        blueprint_core::http::serve(settings.http.addr, app, shutdown::signal()).await?;
        anyhow::Ok(())
    }
    .await;
    telemetry.shutdown().await;
    result
}
