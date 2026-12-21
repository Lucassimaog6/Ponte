//! Dispositivos da conta: cadastro com prova de posse da chave, lista com
//! presença e remoção.

use axum::{
    Json,
    extract::{Path, State},
};
use ponte_protocol::{
    DevicePubKey,
    api::{DeviceInfo, DeviceRegistered, RegisterDevice, device_register_message},
};
use uuid::Uuid;

use crate::{
    AppState,
    auth::{AuthUser, audit},
    error::{Error, Result},
    now,
};

/// Folga aceita no relógio de quem assina o cadastro.
const MAX_SKEW: u64 = 300;

pub fn parse_signature(hex_sig: &str) -> Result<[u8; 64]> {
    hex::decode(hex_sig)
        .ok()
        .and_then(|b| <[u8; 64]>::try_from(b).ok())
        .ok_or_else(|| Error::BadRequest("assinatura malformada".into()))
}

pub async fn register(
    State(state): State<AppState>,
    user: AuthUser,
    Json(r): Json<RegisterDevice>,
) -> Result<Json<DeviceRegistered>> {
    let name = r.name.trim().to_owned();
    if name.is_empty() || name.chars().count() > 64 {
        return Err(Error::BadRequest("nome do dispositivo: 1 a 64 caracteres".into()));
    }
    let key: DevicePubKey =
        r.public_key.parse().map_err(|_| Error::BadRequest("chave pública malformada".into()))?;
    if now().abs_diff(r.timestamp) > MAX_SKEW {
        return Err(Error::BadRequest("relógio do dispositivo muito diferente do servidor".into()));
    }
    let msg = device_register_message(user.id, &r.name, &r.public_key, r.timestamp);
    ponte_crypto::verify_signature(&key, &msg, &parse_signature(&r.signature)?)
        .map_err(|_| Error::Forbidden("a assinatura não confere com a chave".into()))?;

    let existing: Option<(Uuid, Uuid)> =
        sqlx::query_as("SELECT id, user_id FROM devices WHERE public_key = $1")
            .bind(&key.0[..])
            .fetch_optional(&state.db)
            .await?;
    let device_id = match existing {
        Some((id, owner)) if owner == user.id => {
            sqlx::query("UPDATE devices SET name = $1 WHERE id = $2")
                .bind(&name)
                .bind(id)
                .execute(&state.db)
                .await?;
            id
        }
        Some(_) => return Err(Error::Conflict("esta chave já pertence a outra conta".into())),
        None => {
            let id = Uuid::new_v4();
            sqlx::query(
                "INSERT INTO devices (id, user_id, name, public_key, created_at) VALUES ($1, $2, $3, $4, $5)",
            )
            .bind(id)
            .bind(user.id)
            .bind(&name)
            .bind(&key.0[..])
            .bind(now() as i64)
            .execute(&state.db)
            .await?;
            audit(&state, Some(user.id), "device.register", format!("{id} {name}")).await;
            tracing::info!(%id, name, user = user.username, "dispositivo cadastrado");
            id
        }
    };
    Ok(Json(DeviceRegistered { device_id }))
}

/// Seus PCs e os dos amigos, com presença.
pub async fn list(State(state): State<AppState>, user: AuthUser) -> Result<Json<Vec<DeviceInfo>>> {
    let owners: Vec<Uuid> = crate::friends::audience(&state, user.id).await?.into_iter().collect();
    type Row = (Uuid, String, Vec<u8>, Option<i64>, Uuid, String);
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT d.id, d.name, d.public_key, d.last_seen, u.id, u.username FROM devices d
         JOIN users u ON u.id = d.user_id WHERE d.user_id = ANY($1) ORDER BY u.username, d.name",
    )
    .bind(&owners)
    .fetch_all(&state.db)
    .await?;
    let mut out: Vec<DeviceInfo> = rows
        .into_iter()
        .map(|(id, name, key, last_seen, owner_id, owner)| {
            let presence = state.hub.presence(id);
            DeviceInfo {
                id,
                name,
                owner,
                mine: owner_id == user.id,
                public_key: hex::encode(key),
                online: presence.is_some(),
                available: presence.as_ref().is_some_and(|p| p.available),
                last_seen: last_seen.map(|t| t as u64),
                endpoints: presence.map(|p| p.endpoints).unwrap_or_default(),
            }
        })
        .collect();
    // Os seus primeiro.
    out.sort_by_key(|d| !d.mine);
    Ok(Json(out))
}

pub async fn remove(State(state): State<AppState>, user: AuthUser, Path(id): Path<Uuid>) -> Result<()> {
    let r = sqlx::query("DELETE FROM devices WHERE id = $1 AND user_id = $2")
        .bind(id)
        .bind(user.id)
        .execute(&state.db)
        .await?;
    if r.rows_affected() == 0 {
        return Err(Error::NotFound("dispositivo não encontrado".into()));
    }
    state.hub.kick(id);
    audit(&state, Some(user.id), "device.remove", id.to_string()).await;
    Ok(())
}
