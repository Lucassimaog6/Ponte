//! Presença: os dispositivos conectados pelo WebSocket (`/v1/ws`).
//!
//! Fluxo: o dispositivo abre o WS com o token de acesso da conta; o servidor
//! manda um desafio; o dispositivo assina com a chave dele (prova que é aquele
//! dispositivo, não só alguém com o token) e informa seus endereços.

use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use axum::{
    extract::{
        State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    response::Response,
};
use futures_util::StreamExt;
use ponte_protocol::{
    DevicePubKey,
    api::ws_auth_message,
    signaling::{DeviceToServer, Endpoint, ServerToDevice},
};
use rand::RngCore;
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

use crate::{AppState, auth::AuthUser, devices::parse_signature, now};

#[derive(Debug, Clone)]
pub struct Presence {
    pub endpoints: Vec<Endpoint>,
    pub available: bool,
}

struct Conn {
    id: u64,
    user_id: Uuid,
    /// Usuários que veem a presença deste PC (o dono e os amigos).
    audience: HashSet<Uuid>,
    presence: Presence,
    tx: mpsc::UnboundedSender<Outgoing>,
}

enum Outgoing {
    Msg(ServerToDevice),
    Close,
}

/// Host que deve decidir e o canal da resposta.
type PendingDecision = (Uuid, oneshot::Sender<bool>);

#[derive(Clone, Default)]
pub struct Hub {
    conns: Arc<Mutex<HashMap<Uuid, Conn>>>,
    next_id: Arc<AtomicU64>,
    /// Pedidos de conexão esperando o dono do host decidir: id → (host, resposta).
    pending: Arc<Mutex<HashMap<Uuid, PendingDecision>>>,
}

impl Hub {
    pub fn presence(&self, device: Uuid) -> Option<Presence> {
        self.conns.lock().expect("hub").get(&device).map(|c| c.presence.clone())
    }

    /// Manda uma mensagem a um dispositivo online; `false` se ele não está.
    pub fn send(&self, device: Uuid, msg: ServerToDevice) -> bool {
        self.conns.lock().expect("hub").get(&device).is_some_and(|c| c.tx.send(Outgoing::Msg(msg)).is_ok())
    }

    /// Derruba a conexão (dispositivo removido da conta).
    pub fn kick(&self, device: Uuid) {
        if let Some(c) = self.conns.lock().expect("hub").remove(&device) {
            let _ = c.tx.send(Outgoing::Close);
        }
    }

    /// Pergunta ao host se aceita a conexão; a resposta chega pelo receptor.
    pub fn ask(&self, host: Uuid, request_id: Uuid, msg: ServerToDevice) -> Option<oneshot::Receiver<bool>> {
        let (tx, rx) = oneshot::channel();
        self.pending.lock().expect("hub").insert(request_id, (host, tx));
        if self.send(host, msg) {
            Some(rx)
        } else {
            self.pending.lock().expect("hub").remove(&request_id);
            None
        }
    }

    pub fn forget(&self, request_id: Uuid) {
        self.pending.lock().expect("hub").remove(&request_id);
    }

    fn decide(&self, host: Uuid, request_id: Uuid, accept: bool) {
        let mut pending = self.pending.lock().expect("hub");
        // Só o próprio host responde pelos pedidos dele.
        if pending.get(&request_id).is_some_and(|(h, _)| *h == host)
            && let Some((_, tx)) = pending.remove(&request_id)
        {
            let _ = tx.send(accept);
        }
    }

    /// `viewer` (novo amigo de `owner`) passa a ver os PCs online de `owner`.
    pub fn announce_all_to(&self, owner: Uuid, viewer: Uuid) {
        let mut conns = self.conns.lock().expect("hub");
        let mut msgs = Vec::new();
        for (&id, c) in conns.iter_mut().filter(|(_, c)| c.user_id == owner) {
            c.audience.insert(viewer);
            msgs.push(ServerToDevice::Presence {
                device_id: id,
                online: true,
                available: c.presence.available,
            });
        }
        for c in conns.values().filter(|c| c.user_id == viewer) {
            for m in &msgs {
                let _ = c.tx.send(Outgoing::Msg(m.clone()));
            }
        }
    }

    /// Avisa quem vê este PC (o dono e os amigos).
    fn broadcast(
        conns: &HashMap<Uuid, Conn>,
        audience: &HashSet<Uuid>,
        device: Uuid,
        online: bool,
        available: bool,
    ) {
        for (&id, c) in conns.iter() {
            if id != device && audience.contains(&c.user_id) {
                let _ = c.tx.send(Outgoing::Msg(ServerToDevice::Presence {
                    device_id: device,
                    online,
                    available,
                }));
            }
        }
    }

    fn insert(
        &self,
        device: Uuid,
        user_id: Uuid,
        audience: HashSet<Uuid>,
        presence: Presence,
        tx: mpsc::UnboundedSender<Outgoing>,
    ) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let available = presence.available;
        let mut conns = self.conns.lock().expect("hub");
        Self::broadcast(&conns, &audience, device, true, available);
        let old = conns.insert(device, Conn { id, user_id, audience, presence, tx });
        if let Some(old) = old {
            let _ = old.tx.send(Outgoing::Close); // a conexão nova substitui a antiga
        }
        id
    }

    fn update(&self, device: Uuid, conn_id: u64, presence: Presence) {
        let mut conns = self.conns.lock().expect("hub");
        let audience = match conns.get_mut(&device) {
            Some(c) if c.id == conn_id => {
                c.presence = presence.clone();
                c.audience.clone()
            }
            _ => return,
        };
        Self::broadcast(&conns, &audience, device, true, presence.available);
    }

    /// Remove se ainda for esta conexão (não a que a substituiu).
    fn remove(&self, device: Uuid, conn_id: u64) -> bool {
        let mut conns = self.conns.lock().expect("hub");
        match conns.get(&device) {
            Some(c) if c.id == conn_id => {
                let c = conns.remove(&device).expect("acabou de ver");
                Self::broadcast(&conns, &c.audience, device, false, false);
                true
            }
            _ => false,
        }
    }
}

pub async fn ws(State(state): State<AppState>, user: AuthUser, upgrade: WebSocketUpgrade) -> Response {
    upgrade.on_upgrade(move |socket| async move {
        if let Err(e) = run(state, user, socket).await {
            tracing::debug!(error = %e, "ws encerrado");
        }
    })
}

async fn send(socket: &mut WebSocket, msg: &ServerToDevice) -> anyhow::Result<()> {
    socket.send(Message::Text(serde_json::to_string(msg)?.into())).await?;
    Ok(())
}

async fn recv(socket: &mut WebSocket) -> anyhow::Result<Option<DeviceToServer>> {
    loop {
        match socket.next().await {
            None | Some(Ok(Message::Close(_))) => return Ok(None),
            Some(Ok(Message::Text(t))) => return Ok(Some(serde_json::from_str(&t)?)),
            Some(Ok(_)) => continue, // ping/pong/binário
            Some(Err(e)) => return Err(e.into()),
        }
    }
}

async fn run(state: AppState, user: AuthUser, mut socket: WebSocket) -> anyhow::Result<()> {
    let mut nonce = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut nonce);
    let nonce = hex::encode(nonce);
    send(&mut socket, &ServerToDevice::Challenge { nonce: nonce.clone() }).await?;

    let first = tokio::time::timeout(Duration::from_secs(10), recv(&mut socket)).await??;
    let Some(DeviceToServer::Auth { device_id, signature, endpoints, available }) = first else {
        send(&mut socket, &ServerToDevice::Error { message: "esperava auth".into() }).await?;
        return Ok(());
    };
    let key: Option<(Vec<u8>,)> =
        sqlx::query_as("SELECT public_key FROM devices WHERE id = $1 AND user_id = $2")
            .bind(device_id)
            .bind(user.id)
            .fetch_optional(&state.db)
            .await?;
    let verified = key.and_then(|(k,)| <[u8; 32]>::try_from(k).ok()).is_some_and(|k| {
        parse_signature(&signature).ok().is_some_and(|sig| {
            ponte_crypto::verify_signature(&DevicePubKey(k), &ws_auth_message(&nonce, device_id), &sig)
                .is_ok()
        })
    });
    if !verified {
        tracing::warn!(user = user.username, %device_id, "ws: dispositivo não confere");
        send(
            &mut socket,
            &ServerToDevice::Error { message: "dispositivo não cadastrado nesta conta".into() },
        )
        .await?;
        return Ok(());
    }

    let (tx, mut rx) = mpsc::unbounded_channel();
    let audience = crate::friends::audience(&state, user.id).await.map_err(|e| anyhow::anyhow!("{e}"))?;
    let conn_id = state.hub.insert(device_id, user.id, audience, Presence { endpoints, available }, tx);
    touch(&state, device_id).await;
    tracing::info!(user = user.username, %device_id, "dispositivo online");
    send(&mut socket, &ServerToDevice::Welcome { device_id, username: user.username.clone() }).await?;

    let result = serve(&state, &mut socket, &mut rx, device_id, conn_id).await;
    if state.hub.remove(device_id, conn_id) {
        tracing::info!(user = user.username, %device_id, "dispositivo offline");
    }
    touch(&state, device_id).await;
    result
}

async fn serve(
    state: &AppState,
    socket: &mut WebSocket,
    rx: &mut mpsc::UnboundedReceiver<Outgoing>,
    device_id: Uuid,
    conn_id: u64,
) -> anyhow::Result<()> {
    let mut ping = tokio::time::interval(Duration::from_secs(20));
    ping.tick().await;
    // Sem nada do dispositivo por este tempo (nem pong), considera offline.
    const IDLE: Duration = Duration::from_secs(60);
    let mut deadline = tokio::time::Instant::now() + IDLE;
    loop {
        tokio::select! {
            out = rx.recv() => match out {
                Some(Outgoing::Msg(m)) => send(socket, &m).await?,
                Some(Outgoing::Close) | None => {
                    let _ = socket.send(Message::Close(None)).await;
                    return Ok(());
                }
            },
            msg = socket.next() => {
                deadline = tokio::time::Instant::now() + IDLE;
                match msg {
                    None | Some(Ok(Message::Close(_))) => return Ok(()),
                    Some(Err(e)) => return Err(e.into()),
                    Some(Ok(Message::Text(t))) => match serde_json::from_str::<DeviceToServer>(&t) {
                        Ok(DeviceToServer::Announce { endpoints, available }) => {
                            state.hub.update(device_id, conn_id, Presence { endpoints, available });
                        }
                        Ok(DeviceToServer::Heartbeat) => touch(state, device_id).await,
                        Ok(DeviceToServer::ConnectDecision { request_id, accept }) => {
                            state.hub.decide(device_id, request_id, accept);
                        }
                        Ok(other) => tracing::debug!(?other, "ws: mensagem ignorada"),
                        Err(e) => tracing::debug!(error = %e, "ws: JSON inválido"),
                    },
                    Some(Ok(_)) => {}
                }
            }
            _ = ping.tick() => socket.send(Message::Ping(Vec::new().into())).await?,
            _ = tokio::time::sleep_until(deadline) => return Ok(()),
        }
    }
}

async fn touch(state: &AppState, device: Uuid) {
    let _ = sqlx::query("UPDATE devices SET last_seen = $1 WHERE id = $2")
        .bind(now() as i64)
        .bind(device)
        .execute(&state.db)
        .await;
}
