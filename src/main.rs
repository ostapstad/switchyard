mod api;
mod basalt;
mod config;
mod controller;
mod remote;
mod strata;
mod wol;

use anyhow::{Context, Result};
use std::future::IntoFuture;
use std::path::PathBuf;
use tracing::info;

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,switchyard=info".into()),
        )
        .init();

    let path: PathBuf = std::env::var("CONFIG_PATH")
        .unwrap_or_else(|_| "config.toml".into())
        .into();
    let cfg = config::Config::load(&path)?;
    let listen = cfg.listen.clone();
    let ctl = controller::Controller::new(cfg)?;

    tokio::spawn(ctl.clone().monitor());

    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        shutdown().await;
        let _ = stop_tx.send(true);
    });
    let stopped = move || {
        let mut rx = stop_rx.clone();
        async move {
            let _ = rx.wait_for(|s| *s).await;
        }
    };

    let mut servers = tokio::task::JoinSet::new();

    // Main listener: Ollama API plus the /proxy/* control endpoints.
    let listener = tokio::net::TcpListener::bind(&listen)
        .await
        .with_context(|| format!("binding {listen}"))?;
    info!("Ollama API (Open WebUI \"Ollama API\" connection) on http://{listen}");
    let app = api::router(ctl.clone());
    servers.spawn(axum::serve(listener, app).with_graceful_shutdown(stopped()).into_future());

    if ctl.cfg.strata.enabled {
        let addr = ctl.cfg.strata.listen.clone();
        let listener = tokio::net::TcpListener::bind(&addr)
            .await
            .with_context(|| format!("binding {addr}"))?;
        info!("Strata OpenAI API (Open WebUI \"OpenAI API\" connection) on http://{addr}/v1");
        let app = strata::router(ctl.clone());
        servers.spawn(axum::serve(listener, app).with_graceful_shutdown(stopped()).into_future());
    }

    if ctl.cfg.basalt.enabled {
        let addr = ctl.cfg.basalt.listen.clone();
        let listener = tokio::net::TcpListener::bind(&addr)
            .await
            .with_context(|| format!("binding {addr}"))?;
        info!("Basalt OpenAI API (Open WebUI \"OpenAI API\" connection) on http://{addr}/v1");
        let app = basalt::router(ctl.clone());
        servers.spawn(axum::serve(listener, app).with_graceful_shutdown(stopped()).into_future());
    }

    while let Some(res) = servers.join_next().await {
        // One listener dying (e.g. its port was taken) must not take the other
        // one down with it: log it and keep serving until every server is gone.
        match res {
            Ok(Ok(())) => {}
            Ok(Err(e)) => tracing::error!("an HTTP server stopped: {e:#}"),
            Err(e) => tracing::error!("an HTTP server task failed: {e}"),
        }
    }
    Ok(())
}

async fn shutdown() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        if let Ok(mut s) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            s.recv().await;
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! { _ = ctrl_c => {}, _ = term => {} }
    info!("shutting down");
}
