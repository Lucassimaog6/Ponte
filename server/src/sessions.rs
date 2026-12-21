//! Pedido de sessão: o servidor confere a permissão e emite o ticket assinado
//! que o host exige no handshake.

use axum::{Json, extract::State};
use ponte_protocol::{
    DevicePubKey,
    api::{SessionGrant, SessionRequest},
    signaling::ServerToDevice,
    ticket::{Permissions, SessionTicket},
};
use uuid::Uuid;

use crate::{
    AppState,
    auth::{AuthUser, audit},
    error::{Error, Result},
    now,
};

/// Validade do ticket: só precisa durar até o handshake.
pub const TICKET_TTL: u64 = 60;

async fn own_device(state: &AppState, user: Uuid, device: Uuid) -> Result<(String, DevicePubKey)> {
    let row: Option<(Uuid, String, Vec<u8>)> =
        sqlx::query_as("SELECT user_id, name, public_key FROM devices WHERE id = $1")
            .bind(device)
            .fetch_optional(&state.db)
            .await?;
    let (owner, name, key) = row.ok_or_else(|| Error::NotFound("dispositivo não encontrado".into()))?;
    if owner != user {
        // Fase 6: amigos com permissão.
        return Err(Error::Forbidden("sem permissão para este dispositivo".into()));
    }
    let key = <[u8; 32]>::try_from(key).map_err(|_| anyhow::anyhow!("chave corrompida no banco"))?;
    Ok((name, DevicePubKey(key)))
}

pub async fn create(
    State(state): State<AppState>,
    user: AuthUser,
    Json(r): Json<SessionRequest>,
) -> Result<Json<SessionGrant>> {
    if r.client_device == r.host_device {
        return Err(Error::BadRequest("o cliente e o host são o mesmo dispositivo".into()));
    }
    let (_, client_key) = own_device(&state, user.id, r.client_device).await?;
    let (host_name, host_key) = own_device(&state, user.id, r.host_device).await?;
    let presence = state
        .hub
        .presence(r.host_device)
        .ok_or_else(|| Error::Conflict(format!("{host_name} está offline")))?;
    if !presence.available {
        return Err(Error::Conflict(format!("{host_name} não está aceitando conexões agora")));
    }
    let t = now();
    let ticket = SessionTicket {
        session_id: Uuid::new_v4(),
        client: client_key,
        host: host_key,
        permissions: Permissions::VIEW.union(Permissions::CONTROL_INPUT).union(Permissions::AUDIO),
        issued_at: t,
        expires_at: t + TICKET_TTL,
    };
    let signed = state.server_key.sign_ticket(ticket).map_err(anyhow::Error::from)?;
    let id = signed.ticket.session_id;
    sqlx::query(
        "INSERT INTO sessions (id, user_id, client_device, host_device, permissions, created_at, expires_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(id)
    .bind(user.id)
    .bind(r.client_device)
    .bind(r.host_device)
    .bind(signed.ticket.permissions.0 as i32)
    .bind(t as i64)
    .bind(signed.ticket.expires_at as i64)
    .execute(&state.db)
    .await?;
    audit(&state, Some(user.id), "session.create", format!("{id} {} -> {}", r.client_device, r.host_device))
        .await;
    tracing::info!(%id, user = user.username, host = host_name, "sessão autorizada");
    // Avisa o host de quem esperar (informativo: ele valida o ticket de qualquer forma).
    state.hub.send(
        r.host_device,
        ServerToDevice::SessionReady { ticket: signed.clone(), host_endpoints: presence.endpoints.clone() },
    );
    Ok(Json(SessionGrant { session_id: id, ticket: signed, host_endpoints: presence.endpoints }))
}
