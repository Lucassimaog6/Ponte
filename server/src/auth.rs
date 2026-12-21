//! Contas: login só com o nome (sem senha; a conta nasce no primeiro login),
//! tokens opacos de acesso (curtos) e de renovação (longos, trocados a cada uso).
//!
//! Sem senha, quem protege as contas é a rede: o servidor só escuta no
//! Tailscale. Os PCs continuam provando a posse das próprias chaves.

use axum::{
    Json,
    extract::{FromRequestParts, State},
    http::request::Parts,
};
use ponte_protocol::api::{LoginRequest, RefreshRequest, Tokens};
use rand::RngCore;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{
    AppState,
    error::{Error, Result},
    now,
};

pub const ACCESS_TTL: u64 = 15 * 60;
pub const REFRESH_TTL: u64 = 30 * 24 * 3600;
const KIND_ACCESS: i16 = 0;
const KIND_REFRESH: i16 = 1;

/// Usuário autenticado pelo header `Authorization: Bearer <token de acesso>`.
#[derive(Debug, Clone)]
pub struct AuthUser {
    pub id: Uuid,
    pub username: String,
}

impl FromRequestParts<AppState> for AuthUser {
    type Rejection = Error;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self> {
        let token = parts
            .headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .ok_or(Error::Unauthorized)?;
        let row: Option<(Uuid, String)> = sqlx::query_as(
            "SELECT u.id, u.username FROM auth_tokens t JOIN users u ON u.id = t.user_id
             WHERE t.hash = $1 AND t.kind = $2 AND t.expires_at > $3",
        )
        .bind(token_hash(token))
        .bind(KIND_ACCESS)
        .bind(now() as i64)
        .fetch_optional(&state.db)
        .await?;
        let (id, username) = row.ok_or(Error::Unauthorized)?;
        Ok(Self { id, username })
    }
}

fn token_hash(token: &str) -> Vec<u8> {
    Sha256::digest(token.as_bytes()).to_vec()
}

fn new_token() -> String {
    let mut b = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut b);
    hex::encode(b)
}

fn validate_username(name: &str) -> Result<String> {
    let name = name.trim().to_lowercase();
    let ok_len = (3..=32).contains(&name.len());
    let ok_chars = name.chars().all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c));
    if !ok_len || !ok_chars {
        return Err(Error::BadRequest("nome de usuário: 3 a 32 letras, números, '_', '.' ou '-'".into()));
    }
    Ok(name)
}

pub async fn audit(state: &AppState, user: Option<Uuid>, event: &str, detail: String) {
    let r = sqlx::query("INSERT INTO audit_log (user_id, event, detail, at) VALUES ($1, $2, $3, $4)")
        .bind(user)
        .bind(event)
        .bind(detail)
        .bind(now() as i64)
        .execute(&state.db)
        .await;
    if let Err(e) = r {
        tracing::warn!(error = %e, event, "auditoria");
    }
}

pub async fn login(State(state): State<AppState>, Json(r): Json<LoginRequest>) -> Result<Json<Tokens>> {
    let username = validate_username(&r.username)?;
    // Cria se não existir; devolve o id em qualquer caso.
    let (id, created): (Uuid, bool) = sqlx::query_as(
        "INSERT INTO users (id, username, created_at) VALUES ($1, $2, $3)
         ON CONFLICT (username) DO UPDATE SET username = EXCLUDED.username
         RETURNING id, (xmax = 0)",
    )
    .bind(Uuid::new_v4())
    .bind(&username)
    .bind(now() as i64)
    .fetch_one(&state.db)
    .await?;
    if created {
        audit(&state, Some(id), "user.register", username.clone()).await;
        tracing::info!(%id, username, "conta criada");
    }
    sqlx::query("DELETE FROM auth_tokens WHERE user_id = $1 AND expires_at <= $2")
        .bind(id)
        .bind(now() as i64)
        .execute(&state.db)
        .await?;
    audit(&state, Some(id), "user.login", String::new()).await;
    issue(&state, id, username).await.map(Json)
}

pub async fn refresh(State(state): State<AppState>, Json(r): Json<RefreshRequest>) -> Result<Json<Tokens>> {
    // Apaga o token usado na mesma operação: reusar um token de renovação falha.
    let row: Option<(Uuid,)> = sqlx::query_as(
        "DELETE FROM auth_tokens WHERE hash = $1 AND kind = $2 AND expires_at > $3 RETURNING user_id",
    )
    .bind(token_hash(&r.refresh_token))
    .bind(KIND_REFRESH)
    .bind(now() as i64)
    .fetch_optional(&state.db)
    .await?;
    let (id,) = row.ok_or(Error::Unauthorized)?;
    let (username,): (String,) =
        sqlx::query_as("SELECT username FROM users WHERE id = $1").bind(id).fetch_one(&state.db).await?;
    issue(&state, id, username).await.map(Json)
}

async fn issue(state: &AppState, user_id: Uuid, username: String) -> Result<Tokens> {
    let access = new_token();
    let refresh = new_token();
    let t = now();
    for (token, kind, ttl) in [(&access, KIND_ACCESS, ACCESS_TTL), (&refresh, KIND_REFRESH, REFRESH_TTL)] {
        sqlx::query("INSERT INTO auth_tokens (hash, user_id, kind, expires_at) VALUES ($1, $2, $3, $4)")
            .bind(token_hash(token))
            .bind(user_id)
            .bind(kind)
            .bind((t + ttl) as i64)
            .execute(&state.db)
            .await?;
    }
    Ok(Tokens { user_id, username, access_token: access, refresh_token: refresh, expires_in: ACCESS_TTL })
}
