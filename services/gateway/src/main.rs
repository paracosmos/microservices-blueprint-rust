use anyhow::Context;
use blueprint_core::{config, shutdown, telemetry};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let (profile, settings): (_, gateway::Settings) =
        config::load(&gateway::PROFILES).context("loading configuration")?;
    let telemetry = telemetry::init("gateway", &settings.telemetry)?;
    tracing::info!(%profile, "starting gateway");

    let result =
        blueprint_core::http::serve(settings.http.addr, gateway::app(), shutdown::signal()).await;
    telemetry.shutdown().await;
    Ok(result?)
}
