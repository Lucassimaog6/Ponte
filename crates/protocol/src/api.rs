//! Corpos JSON da API REST do servidor (`/v1/...`), compartilhados entre o
//! servidor e os clientes. Chaves públicas trafegam como hexadecimal.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{signaling::Endpoint, ticket::SignedTicket};

/// Login sem senha: só o nome. A conta é criada no primeiro login.
/// (O servidor só é alcançável pelo tailnet; quem protege é o Tailscale.)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoginRequest {
    pub username: String,
}

/// Par de tokens: o de acesso vale minutos, o de renovação dias (e troca a cada uso).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Tokens {
    pub user_id: Uuid,
    pub username: String,
    pub access_token: String,
    pub refresh_token: String,
    /// Validade do token de acesso, em segundos.
    pub expires_in: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RefreshRequest {
    pub refresh_token: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerKey {
    pub public_key: String,
}

/// Cadastro de dispositivo, com prova de posse da chave: `signature` assina
/// [`device_register_message`] com a chave do próprio dispositivo.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegisterDevice {
    pub name: String,
    pub public_key: String,
    pub timestamp: u64,
    pub signature: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceRegistered {
    pub device_id: Uuid,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceInfo {
    pub id: Uuid,
    pub name: String,
    /// Dono do PC (você ou um amigo).
    pub owner: String,
    pub mine: bool,
    pub public_key: String,
    pub online: bool,
    pub available: bool,
    /// Último contato com o servidor (segundos Unix).
    pub last_seen: Option<u64>,
    pub endpoints: Vec<Endpoint>,
}

/// O que o dono deixa um amigo fazer nos PCs dele.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FriendPermissions {
    /// Teclado, mouse e controles.
    pub control: bool,
    pub audio: bool,
    /// Conecta sem perguntar ao dono.
    pub auto_accept: bool,
}

impl Default for FriendPermissions {
    fn default() -> Self {
        Self { control: true, audio: true, auto_accept: false }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FriendStatus {
    Accepted,
    /// Pediram sua amizade; falta você aceitar.
    Incoming,
    /// Você pediu; falta o outro aceitar.
    Outgoing,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Friend {
    pub user_id: Uuid,
    pub username: String,
    pub status: FriendStatus,
    /// O que você deixa este amigo fazer nos seus PCs.
    pub permissions: FriendPermissions,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AddFriend {
    pub username: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionRequest {
    pub client_device: Uuid,
    pub host_device: Uuid,
}

/// Sessão autorizada: o cliente leva o ticket ao host pelos endpoints.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionGrant {
    pub session_id: Uuid,
    pub ticket: SignedTicket,
    pub host_endpoints: Vec<Endpoint>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiError {
    pub error: String,
    pub message: String,
}

/// O que o dispositivo assina ao se cadastrar numa conta.
pub fn device_register_message(user_id: Uuid, name: &str, public_key_hex: &str, timestamp: u64) -> Vec<u8> {
    format!("ponte-device-register:v1:{user_id}:{name}:{public_key_hex}:{timestamp}").into_bytes()
}

/// O que o dispositivo assina para autenticar o WebSocket de presença.
pub fn ws_auth_message(nonce: &str, device_id: Uuid) -> Vec<u8> {
    format!("ponte-ws-auth:v1:{nonce}:{device_id}").into_bytes()
}
