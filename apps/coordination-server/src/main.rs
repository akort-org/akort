#![forbid(unsafe_code)]

use std::io;
use std::sync::Arc;

use actix_web::{HttpServer, web};
use coordination_server::clock::SystemClock;
use coordination_server::config::Config;
use coordination_server::state::AppState;
use coordination_server::{build_app, push};
use tracing_subscriber::EnvFilter;

#[actix_web::main]
async fn main() -> io::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();
    let config = Config::from_env().map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    let bind = config.bind.clone();
    let sink = push::sink_for_config(&config);
    let state = web::Data::new(AppState::new(config, Arc::new(SystemClock), sink));
    tracing::info!(%bind, "coordination server listening");
    HttpServer::new(move || build_app(state.clone()))
        .bind(bind)?
        .run()
        .await
}
