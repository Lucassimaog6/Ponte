//! Amizades e permissões por amigo.
//!
//! Amigos veem os PCs um do outro (com presença) e podem pedir conexão. O
//! dono decide, por amigo, se deixa controlar, ouvir o áudio e se conecta sem
//! perguntar.

use std::collections::HashSet;

use axum::{
    Json,
    extract::{Path, State},
};
use ponte_protocol::api::{AddFriend, Friend, FriendPermissions, FriendStatus};
use uuid::Uuid;

use crate::{
    AppState,
    auth::{AuthUser, audit},
    error::{Error, Result},
    now,
};

const PENDING: i16 = 0;
const ACCEPTED: i16 = 1;

/// Quem deve saber da presença dos PCs de `user`: ele e os amigos aceitos.
pub async fn audience(state: &AppState, user: Uuid) -> Result<HashSet<Uuid>> {
    let rows: Vec<(Uuid,)> = sqlx::query_as(
        "SELECT CASE WHEN requester = $1 THEN addressee ELSE requester END FROM friendships
         WHERE (requester = $1 OR addressee = $1) AND status = $2",
    )
    .bind(user)
    .bind(ACCEPTED)
    .fetch_all(&state.db)
    .await?;
    let mut set: HashSet<Uuid> = rows.into_iter().map(|(u,)| u).collect();
    set.insert(user);
    Ok(set)
}

pub async fn are_friends(state: &AppState, a: Uuid, b: Uuid) -> Result<bool> {
    let row: Option<(i16,)> = sqlx::query_as(
        "SELECT status FROM friendships WHERE (requester = $1 AND addressee = $2) OR (requester = $2 AND addressee = $1)",
    )
    .bind(a)
    .bind(b)
    .fetch_optional(&state.db)
    .await?;
    Ok(row.is_some_and(|(s,)| s == ACCEPTED))
}

/// O que `owner` deixa `friend` fazer (padrão se nunca mudou).
pub async fn permissions(state: &AppState, owner: Uuid, friend: Uuid) -> Result<FriendPermissions> {
    let row: Option<(bool, bool, bool)> = sqlx::query_as(
        "SELECT control, audio, auto_accept FROM friend_permissions WHERE owner_id = $1 AND friend_id = $2",
    )
    .bind(owner)
    .bind(friend)
    .fetch_optional(&state.db)
    .await?;
    Ok(row
        .map(|(control, audio, auto_accept)| FriendPermissions { control, audio, auto_accept })
        .unwrap_or_default())
}

pub async fn list(State(state): State<AppState>, user: AuthUser) -> Result<Json<Vec<Friend>>> {
    let rows: Vec<(Uuid, Uuid, i16, String)> = sqlx::query_as(
        "SELECT f.requester, f.addressee, f.status, u.username FROM friendships f
         JOIN users u ON u.id = CASE WHEN f.requester = $1 THEN f.addressee ELSE f.requester END
         WHERE f.requester = $1 OR f.addressee = $1 ORDER BY u.username",
    )
    .bind(user.id)
    .fetch_all(&state.db)
    .await?;
    let mut out = Vec::with_capacity(rows.len());
    for (requester, addressee, status, username) in rows {
        let other = if requester == user.id { addressee } else { requester };
        let status = match (status, requester == user.id) {
            (ACCEPTED, _) => FriendStatus::Accepted,
            (_, true) => FriendStatus::Outgoing,
            (_, false) => FriendStatus::Incoming,
        };
        out.push(Friend {
            user_id: other,
            username,
            status,
            permissions: permissions(&state, user.id, other).await?,
        });
    }
    Ok(Json(out))
}

/// Pede amizade (ou aceita, se o outro já tinha pedido).
pub async fn add(
    State(state): State<AppState>,
    user: AuthUser,
    Json(r): Json<AddFriend>,
) -> Result<Json<Friend>> {
    let name = r.username.trim().to_lowercase();
    let row: Option<(Uuid, String)> = sqlx::query_as("SELECT id, username FROM users WHERE username = $1")
        .bind(&name)
        .fetch_optional(&state.db)
        .await?;
    let (other, username) = row.ok_or_else(|| Error::NotFound(format!("não existe usuário {name}")))?;
    if other == user.id {
        return Err(Error::BadRequest("não dá para ser amigo de si mesmo".into()));
    }
    let reverse = sqlx::query("UPDATE friendships SET status = $3 WHERE requester = $1 AND addressee = $2")
        .bind(other)
        .bind(user.id)
        .bind(ACCEPTED)
        .execute(&state.db)
        .await?;
    let status = if reverse.rows_affected() > 0 {
        audit(&state, Some(user.id), "friend.accept", username.clone()).await;
        notify_presence(&state, user.id, other).await;
        FriendStatus::Accepted
    } else {
        let existing: Option<(i16,)> =
            sqlx::query_as("SELECT status FROM friendships WHERE requester = $1 AND addressee = $2")
                .bind(user.id)
                .bind(other)
                .fetch_optional(&state.db)
                .await?;
        match existing {
            Some((ACCEPTED,)) => FriendStatus::Accepted,
            Some(_) => FriendStatus::Outgoing,
            None => {
                sqlx::query("INSERT INTO friendships (requester, addressee, status, created_at) VALUES ($1, $2, $3, $4)")
                    .bind(user.id)
                    .bind(other)
                    .bind(PENDING)
                    .bind(now() as i64)
                    .execute(&state.db)
                    .await?;
                audit(&state, Some(user.id), "friend.request", username.clone()).await;
                FriendStatus::Outgoing
            }
        }
    };
    let permissions = permissions(&state, user.id, other).await?;
    Ok(Json(Friend { user_id: other, username, status, permissions }))
}

pub async fn accept(State(state): State<AppState>, user: AuthUser, Path(other): Path<Uuid>) -> Result<()> {
    let r = sqlx::query(
        "UPDATE friendships SET status = $3 WHERE requester = $1 AND addressee = $2 AND status = $4",
    )
    .bind(other)
    .bind(user.id)
    .bind(ACCEPTED)
    .bind(PENDING)
    .execute(&state.db)
    .await?;
    if r.rows_affected() == 0 {
        return Err(Error::NotFound("nenhum pedido de amizade dessa pessoa".into()));
    }
    audit(&state, Some(user.id), "friend.accept", other.to_string()).await;
    notify_presence(&state, user.id, other).await;
    Ok(())
}

/// Desfaz a amizade, recusa ou cancela um pedido.
pub async fn remove(State(state): State<AppState>, user: AuthUser, Path(other): Path<Uuid>) -> Result<()> {
    let r = sqlx::query(
        "DELETE FROM friendships WHERE (requester = $1 AND addressee = $2) OR (requester = $2 AND addressee = $1)",
    )
    .bind(user.id)
    .bind(other)
    .execute(&state.db)
    .await?;
    if r.rows_affected() == 0 {
        return Err(Error::NotFound("não são amigos".into()));
    }
    sqlx::query(
        "DELETE FROM friend_permissions WHERE (owner_id = $1 AND friend_id = $2) OR (owner_id = $2 AND friend_id = $1)",
    )
    .bind(user.id)
    .bind(other)
    .execute(&state.db)
    .await?;
    audit(&state, Some(user.id), "friend.remove", other.to_string()).await;
    Ok(())
}

pub async fn set_permissions(
    State(state): State<AppState>,
    user: AuthUser,
    Path(other): Path<Uuid>,
    Json(p): Json<FriendPermissions>,
) -> Result<Json<FriendPermissions>> {
    if !are_friends(&state, user.id, other).await? {
        return Err(Error::NotFound("não são amigos".into()));
    }
    sqlx::query(
        "INSERT INTO friend_permissions (owner_id, friend_id, control, audio, auto_accept) VALUES ($1, $2, $3, $4, $5)
         ON CONFLICT (owner_id, friend_id) DO UPDATE
         SET control = EXCLUDED.control, audio = EXCLUDED.audio, auto_accept = EXCLUDED.auto_accept",
    )
    .bind(user.id)
    .bind(other)
    .bind(p.control)
    .bind(p.audio)
    .bind(p.auto_accept)
    .execute(&state.db)
    .await?;
    audit(&state, Some(user.id), "friend.permissions", format!("{other} {p:?}")).await;
    Ok(Json(p))
}

/// Recém-amigos: cada um passa a ver os PCs online do outro.
async fn notify_presence(state: &AppState, a: Uuid, b: Uuid) {
    state.hub.announce_all_to(a, b);
    state.hub.announce_all_to(b, a);
}
