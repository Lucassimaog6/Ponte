//! ponte-server: contas, dispositivos, presença e tickets de sessão.
//!
//! Configuração por ambiente:
//! - `DATABASE_URL`: Postgres (migrations rodam ao iniciar).
//! - `PONTE_LISTEN`: endereço HTTP (padrão `0.0.0.0:8080`).
//! - `PONTE_SERVER_KEY_FILE`: chave Ed25519 que assina os tickets (criada se
//!   não existir; padrão `data/server.key`). Trocar a chave invalida a
//!   confiança dos hosts, que a guardam no primeiro contato.

mod auth;
mod devices;
mod error;
mod friends;
mod hub;
mod sessions;

use std::{net::SocketAddr, path::Path, sync::Arc};

use axum::{
    Json, Router,
    routing::{delete, get, post, put},
};
use ponte_crypto::Keypair;
use ponte_protocol::api::ServerKey;
use sqlx::PgPool;

#[derive(Clone)]
pub struct AppState {
    pub db: PgPool,
    pub server_key: Arc<Keypair>,
    pub hub: hub::Hub,
}

pub fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).expect("relógio").as_secs()
}

pub fn app(state: AppState) -> Router {
    Router::new()
        .route("/health", get(|| async { "ok" }))
        .route(
            "/version",
            get(|| async {
                Json(serde_json::json!({
                    "server": env!("CARGO_PKG_VERSION"),
                    "protocol": ponte_protocol::PROTOCOL_VERSION,
                }))
            }),
        )
        .route("/v1/server-key", get(server_key))
        .route("/v1/auth/login", post(auth::login))
        .route("/v1/auth/refresh", post(auth::refresh))
        .route("/v1/devices", get(devices::list).post(devices::register))
        .route("/v1/devices/{id}", delete(devices::remove))
        .route("/v1/friends", get(friends::list).post(friends::add))
        .route("/v1/friends/{id}", delete(friends::remove))
        .route("/v1/friends/{id}/accept", post(friends::accept))
        .route("/v1/friends/{id}/permissions", put(friends::set_permissions))
        .route("/v1/sessions", post(sessions::create))
        .route("/v1/ws", get(hub::ws))
        .with_state(state)
}

async fn server_key(axum::extract::State(state): axum::extract::State<AppState>) -> Json<ServerKey> {
    Json(ServerKey { public_key: state.server_key.public().to_string() })
}

pub async fn state(db: PgPool, server_key: Keypair) -> anyhow::Result<AppState> {
    sqlx::migrate!("./migrations").run(&db).await?;
    Ok(AppState { db, server_key: Arc::new(server_key), hub: hub::Hub::default() })
}

fn load_or_create_key(path: &Path) -> anyhow::Result<Keypair> {
    if let Ok(text) = std::fs::read_to_string(path) {
        let bytes = hex::decode(text.trim())?;
        let secret = <[u8; 32]>::try_from(bytes)
            .map_err(|_| anyhow::anyhow!("{}: chave malformada", path.display()))?;
        return Ok(Keypair::from_secret(secret));
    }
    let key = Keypair::generate();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    ponte_telemetry::write_private(path, hex::encode(key.secret()).as_bytes())?;
    tracing::info!(path = %path.display(), "chave do servidor criada");
    Ok(key)
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    ponte_telemetry::init("ponte-server");
    let addr: SocketAddr = std::env::var("PONTE_LISTEN").unwrap_or_else(|_| "0.0.0.0:8080".into()).parse()?;
    let db_url = std::env::var("DATABASE_URL").map_err(|_| anyhow::anyhow!("defina DATABASE_URL"))?;
    let key_path = std::env::var("PONTE_SERVER_KEY_FILE").unwrap_or_else(|_| "data/server.key".into());
    let key = load_or_create_key(Path::new(&key_path))?;
    let db = sqlx::postgres::PgPoolOptions::new().max_connections(16).connect(&db_url).await?;
    let state = state(db, key).await?;
    tracing::info!(server_key = %state.server_key.public(), "chave pública do servidor");
    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!(%addr, "escutando");
    axum::serve(listener, app(state)).with_graceful_shutdown(shutdown()).await?;
    Ok(())
}

async fn shutdown() {
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("sinal");
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term.recv() => {}
    }
}

#[cfg(test)]
mod tests;
