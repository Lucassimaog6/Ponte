//! Pedido de sessão: o servidor confere a permissão e emite o ticket assinado
//! que o host exige no handshake.

use std::time::Duration;

use axum::{Json, extract::State};
use ponte_protocol::{
    DevicePubKey,
    api::{FriendPermissions, SessionGrant, SessionRequest},
    signaling::ServerToDevice,
    ticket::{Permissions, SessionTicket},
};
use uuid::Uuid;

use crate::{
    AppState,
    auth::{AuthUser, audit},
    error::{Error, Result},
    friends, now,
};

/// Validade do ticket: só precisa durar até o handshake.
pub const TICKET_TTL: u64 = 60;

/// Uma sessão aprovada vale para reconexões do mesmo cliente nesse prazo (s):
/// a rede cai, o cliente volta sem pedir aprovação de novo.
pub const RECONNECT_GRACE: i64 = 10 * 60;

/// Validade do pedido ao dono do host (ele decide pela notificação).
pub const DECISION_TIMEOUT: Duration = Duration::from_secs(45);

struct Device {
    owner: Uuid,
    name: String,
    key: DevicePubKey,
}

async fn device(state: &AppState, device: Uuid) -> Result<Device> {
    let row: Option<(Uuid, String, Vec<u8>)> =
        sqlx::query_as("SELECT user_id, name, public_key FROM devices WHERE id = $1")
            .bind(device)
            .fetch_optional(&state.db)
            .await?;
    let (owner, name, key) = row.ok_or_else(|| Error::NotFound("dispositivo não encontrado".into()))?;
    let key = <[u8; 32]>::try_from(key).map_err(|_| anyhow::anyhow!("chave corrompida no banco"))?;
    Ok(Device { owner, name, key: DevicePubKey(key) })
}

pub async fn create(
    State(state): State<AppState>,
    user: AuthUser,
    Json(r): Json<SessionRequest>,
) -> Result<Json<SessionGrant>> {
    if r.client_device == r.host_device {
        return Err(Error::BadRequest("o cliente e o host são o mesmo dispositivo".into()));
    }
    let client = device(&state, r.client_device).await?;
    if client.owner != user.id {
        return Err(Error::Forbidden("o dispositivo cliente não é seu".into()));
    }
    let host = device(&state, r.host_device).await?;
    // Nos seus PCs, tudo liberado. Nos de um amigo, o que ele permitiu.
    let perms = if host.owner == user.id {
        FriendPermissions { control: true, audio: true, auto_accept: true }
    } else if friends::are_friends(&state, user.id, host.owner).await? {
        friends::permissions(&state, host.owner, user.id).await?
    } else {
        return Err(Error::Forbidden("sem permissão para este dispositivo".into()));
    };
    let presence = state
        .hub
        .presence(r.host_device)
        .ok_or_else(|| Error::Conflict(format!("{} está offline", host.name)))?;
    // O mesmo cliente voltando logo depois (reconexão): sem perguntar de novo, e
    // mesmo com o host "ocupado" — ocupado talvez com a conexão que caiu.
    let reconnecting: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM sessions
           WHERE client_device = $1 AND host_device = $2 AND created_at > $3)",
    )
    .bind(r.client_device)
    .bind(r.host_device)
    .bind(now() as i64 - RECONNECT_GRACE)
    .fetch_one(&state.db)
    .await?;
    if !presence.available && !reconnecting {
        return Err(Error::Conflict(format!("{} não está aceitando conexões agora", host.name)));
    }
    let mut permissions = Permissions::VIEW;
    if perms.control {
        permissions = permissions.union(Permissions::CONTROL_INPUT);
    }
    if perms.audio {
        permissions = permissions.union(Permissions::AUDIO);
    }

    let session_id = Uuid::new_v4();
    if !perms.auto_accept && !reconnecting {
        let ask = ServerToDevice::ConnectRequest {
            request_id: session_id,
            from_user: user.username.clone(),
            from_device: client.name.clone(),
            permissions,
        };
        let rx = state
            .hub
            .ask(r.host_device, session_id, ask)
            .ok_or_else(|| Error::Conflict(format!("{} está offline", host.name)))?;
        tracing::info!(%session_id, user = user.username, host = host.name, "esperando o dono do host decidir");
        let decision = tokio::time::timeout(DECISION_TIMEOUT, rx).await;
        state.hub.forget(session_id);
        match decision {
            Ok(Ok(true)) => {}
            Ok(Ok(false)) => {
                audit(&state, Some(user.id), "session.denied", format!("{session_id} {}", r.host_device))
                    .await;
                return Err(Error::Forbidden(format!("o dono de {} recusou a conexão", host.name)));
            }
            Ok(Err(_)) | Err(_) => {
                return Err(Error::Conflict(format!("o dono de {} não respondeu", host.name)));
            }
        }
    }

    let t = now();
    let ticket = SessionTicket {
        session_id,
        client: client.key,
        host: host.key,
        permissions,
        issued_at: t,
        expires_at: t + TICKET_TTL,
    };
    let signed = state.server_key.sign_ticket(ticket).map_err(anyhow::Error::from)?;
    sqlx::query(
        "INSERT INTO sessions (id, user_id, client_device, host_device, permissions, created_at, expires_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(session_id)
    .bind(user.id)
    .bind(r.client_device)
    .bind(r.host_device)
    .bind(permissions.0 as i32)
    .bind(t as i64)
    .bind(signed.ticket.expires_at as i64)
    .execute(&state.db)
    .await?;
    audit(
        &state,
        Some(user.id),
        "session.create",
        format!("{session_id} {} -> {}", r.client_device, r.host_device),
    )
    .await;
    tracing::info!(%session_id, user = user.username, host = host.name, "sessão autorizada");
    // Avisa o host de quem esperar (informativo: ele valida o ticket de qualquer forma).
    state.hub.send(
        r.host_device,
        ServerToDevice::SessionReady { ticket: signed.clone(), host_endpoints: presence.endpoints.clone() },
    );
    Ok(Json(SessionGrant { session_id, ticket: signed, host_endpoints: presence.endpoints }))
}
