//! `social-bot-serve`: run the operator UI and the schedulers.

use std::sync::Arc;

use anyhow::Context as _;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let root = match std::env::var("SOCIAL_BOT_HOME") {
        Ok(home) => std::path::PathBuf::from(home),
        Err(_) => std::env::current_dir().context("resolving the working directory")?,
    };
    let paths = social_bot_store::Paths::new(root);
    let config = social_bot_store::config::load(&paths, None).context("loading config")?;
    let pipeline = Arc::new(social_bot_pipeline::Pipeline::new(paths, config.clone()));
    let app = social_bot_api::build(pipeline);
    let state = app.state.clone();
    let schedulers = social_bot_api::schedule::spawn(&state);
    let bind = std::env::var("SOCIAL_BOT_BIND").unwrap_or_else(|_| "127.0.0.1:8083".into());
    let listener = tokio::net::TcpListener::bind(&bind)
        .await
        .context("binding")?;
    tracing::info!(%bind, "social-bot operator UI");
    axum::serve(listener, app.router)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .context("serving")?;
    social_bot_api::schedule::shutdown(&state, schedulers).await;
    Ok(())
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        // PID 1 in a container receives SIGTERM from `docker stop`; with no
        // handler the kernel ignores it for PID 1, so the stop waits out the
        // whole grace period. Handle both SIGINT and SIGTERM.
        let mut terminate =
            match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                Ok(signal) => signal,
                Err(error) => {
                    tracing::error!(%error, "cannot listen for SIGTERM");
                    if let Err(error) = tokio::signal::ctrl_c().await {
                        tracing::error!(%error, "cannot listen for shutdown");
                    }
                    return;
                }
            };
        tokio::select! {
            result = tokio::signal::ctrl_c() => {
                if let Err(error) = result {
                    tracing::error!(%error, "cannot listen for shutdown");
                }
            }
            _ = terminate.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        if let Err(error) = tokio::signal::ctrl_c().await {
            tracing::error!(%error, "cannot listen for shutdown");
        }
    }
}
