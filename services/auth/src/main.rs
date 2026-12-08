use anyhow::Context;
use blueprint_core::{config, shutdown, telemetry};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let (profile, settings): (_, auth::Settings) =
        config::load(&auth::PROFILES).context("loading configuration")?;
    telemetry::init(&settings.log)?;
    tracing::info!(%profile, "starting auth");

    blueprint_core::http::serve(settings.http.addr, auth::app(), shutdown::signal()).await?;
    Ok(())
}
