//! Conta no ponte-server: login, tokens e a API REST (síncrona), usada pela
//! CLI e pela GUI.
//!
//! Fica em `~/.config/ponte/account.json` (modo 0600): servidor, usuário,
//! tokens, o id deste dispositivo e a chave pública do servidor, guardada no
//! login (é ela que o host usa para validar os tickets).

pub mod update;

use std::{
    path::PathBuf,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::Context;
use ponte_crypto::Keypair;
use ponte_protocol::{
    DevicePubKey,
    api::{
        AddFriend, ApiError, DeviceInfo, DeviceRegistered, Friend, FriendPermissions, LoginRequest,
        RefreshRequest, RegisterDevice, ServerKey, SessionGrant, SessionRequest, Tokens,
        device_register_message,
    },
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Account {
    pub server: String,
    pub user_id: Uuid,
    pub username: String,
    pub device_id: Uuid,
    pub device_name: String,
    pub server_key: DevicePubKey,
    access_token: String,
    refresh_token: String,
    /// Quando o token de acesso vence (segundos Unix).
    access_expires: u64,
}

fn key_path() -> PathBuf {
    ponte_telemetry::config_dir().join("device.key")
}

/// Carrega a chave Ed25519 deste PC, criando-a na primeira execução.
pub fn device_keypair() -> anyhow::Result<Keypair> {
    let path = key_path();
    match std::fs::read_to_string(&path) {
        Ok(text) => {
            let secret: DevicePubKey =
                text.parse().with_context(|| format!("chave corrompida em {}", path.display()))?;
            Ok(Keypair::from_secret(secret.0))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let keys = Keypair::generate();
            // Mesmo formato hexadecimal das chaves públicas.
            let text = DevicePubKey(keys.secret()).to_string();
            ponte_telemetry::write_private(&path, text.as_bytes())?;
            Ok(keys)
        }
        Err(e) => Err(e).with_context(|| format!("ler {}", path.display())),
    }
}

/// Nome deste PC (padrão do nome na conta).
pub fn hostname() -> String {
    std::fs::read_to_string("/etc/hostname")
        .ok()
        .map(|h| h.trim().to_owned())
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "linux".into())
}

pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).expect("relógio").as_secs()
}

fn path() -> PathBuf {
    ponte_telemetry::config_dir().join("account.json")
}

fn agent_with(timeout: Duration) -> ureq::Agent {
    ureq::Agent::new_with_config(
        ureq::Agent::config_builder().http_status_as_error(false).timeout_global(Some(timeout)).build(),
    )
}

fn agent() -> ureq::Agent {
    agent_with(Duration::from_secs(15))
}

/// Erro HTTP com a mensagem do servidor.
#[derive(Debug, thiserror::Error)]
#[error("{message} (HTTP {status})")]
pub struct HttpError {
    pub status: u16,
    pub message: String,
}

fn decode<T: DeserializeOwned>(mut resp: ureq::http::Response<ureq::Body>) -> anyhow::Result<T> {
    let status = resp.status().as_u16();
    if status == 200 {
        return Ok(resp.body_mut().read_json()?);
    }
    let message = resp
        .body_mut()
        .read_json::<ApiError>()
        .map(|e| e.message)
        .unwrap_or_else(|_| "resposta inesperada do servidor".into());
    Err(HttpError { status, message }.into())
}

fn post<T: DeserializeOwned>(url: &str, token: Option<&str>, body: &impl Serialize) -> anyhow::Result<T> {
    post_with(agent(), url, token, body)
}

fn post_with<T: DeserializeOwned>(
    agent: ureq::Agent,
    url: &str,
    token: Option<&str>,
    body: &impl Serialize,
) -> anyhow::Result<T> {
    let mut req = agent.post(url);
    if let Some(t) = token {
        req = req.header("Authorization", &format!("Bearer {t}"));
    }
    decode(req.send_json(body).with_context(|| format!("falha ao falar com {url}"))?)
}

fn get<T: DeserializeOwned>(url: &str, token: &str) -> anyhow::Result<T> {
    let resp = agent()
        .get(url)
        .header("Authorization", &format!("Bearer {token}"))
        .call()
        .with_context(|| format!("falha ao falar com {url}"))?;
    decode(resp)
}

fn pick_device(devices: Vec<DeviceInfo>, name: &str) -> Option<DeviceInfo> {
    let lower = name.to_lowercase();
    let (owner, name) = match lower.split_once('/') {
        Some((o, n)) => (Some(o.to_owned()), n.to_owned()),
        None => (None, lower),
    };
    let mut matches: Vec<DeviceInfo> = devices
        .into_iter()
        .filter(|d| {
            d.name.to_lowercase() == name && owner.as_ref().is_none_or(|o| d.owner.to_lowercase() == *o)
        })
        .collect();
    matches.sort_by_key(|d| !d.mine);
    matches.into_iter().next()
}

/// Resposta sem corpo útil: só confere o status.
fn empty(resp: Result<ureq::http::Response<ureq::Body>, ureq::Error>) -> anyhow::Result<()> {
    let mut resp = resp.context("falha ao falar com o servidor")?;
    if resp.status().as_u16() == 200 {
        return Ok(());
    }
    let status = resp.status().as_u16();
    let message =
        resp.body_mut().read_json::<ApiError>().map(|e| e.message).unwrap_or_else(|_| "erro".into());
    Err(HttpError { status, message }.into())
}

fn normalize_server(server: &str) -> String {
    let s = server.trim().trim_end_matches('/');
    if s.starts_with("http://") || s.starts_with("https://") { s.to_owned() } else { format!("https://{s}") }
}

/// Faz login (sem senha; a conta nasce no primeiro login), cadastra este
/// dispositivo na conta e salva tudo.
pub fn login(server: &str, username: &str, device_name: &str, keys: &Keypair) -> anyhow::Result<Account> {
    let server = normalize_server(server);
    let tokens: Tokens =
        post(&format!("{server}/v1/auth/login"), None, &LoginRequest { username: username.into() })?;
    let key: ServerKey = get(&format!("{server}/v1/server-key"), &tokens.access_token)?;
    let server_key: DevicePubKey = key.public_key.parse().context("chave do servidor malformada")?;

    let public_key = keys.public().to_string();
    let timestamp = now();
    let signature =
        hex::encode(keys.sign(&device_register_message(tokens.user_id, device_name, &public_key, timestamp)));
    let body = RegisterDevice { name: device_name.into(), public_key, timestamp, signature };
    let reg: DeviceRegistered = post(&format!("{server}/v1/devices"), Some(&tokens.access_token), &body)?;

    let account = Account {
        server,
        user_id: tokens.user_id,
        username: tokens.username,
        device_id: reg.device_id,
        device_name: device_name.into(),
        server_key,
        access_expires: now() + tokens.expires_in,
        access_token: tokens.access_token,
        refresh_token: tokens.refresh_token,
    };
    account.save()?;
    Ok(account)
}

pub fn logout() -> anyhow::Result<bool> {
    match std::fs::remove_file(path()) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

impl Account {
    /// A conta salva, se houver login.
    pub fn load() -> anyhow::Result<Option<Self>> {
        match std::fs::read_to_string(path()) {
            Ok(text) => {
                Ok(Some(serde_json::from_str(&text).context("account.json corrompido; rode `ponte login`")?))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    pub fn require() -> anyhow::Result<Self> {
        Self::load()?.context("sem login; rode `ponte login --server <url>`")
    }

    fn save(&self) -> anyhow::Result<()> {
        ponte_telemetry::write_private(&path(), serde_json::to_string_pretty(self)?.as_bytes())?;
        Ok(())
    }

    pub fn ws_url(&self) -> String {
        let rest = self.server.strip_prefix("https://").map(|r| format!("wss://{r}"));
        rest.unwrap_or_else(|| self.server.replacen("http://", "ws://", 1)) + "/v1/ws"
    }

    /// Token de acesso válido, renovando se estiver perto de vencer.
    pub fn access_token(&mut self) -> anyhow::Result<String> {
        if now() + 30 >= self.access_expires {
            let body = RefreshRequest { refresh_token: self.refresh_token.clone() };
            let tokens: Tokens =
                post(&format!("{}/v1/auth/refresh", self.server), None, &body).map_err(|e| match e
                    .downcast_ref::<HttpError>()
                {
                    Some(h) if h.status == 401 => {
                        anyhow::anyhow!("o login expirou; rode `ponte login` de novo")
                    }
                    _ => e,
                })?;
            self.access_token = tokens.access_token;
            self.refresh_token = tokens.refresh_token;
            self.access_expires = now() + tokens.expires_in;
            // Salva já: o token de renovação antigo deixou de valer.
            self.save()?;
        }
        Ok(self.access_token.clone())
    }

    pub fn devices(&mut self) -> anyhow::Result<Vec<DeviceInfo>> {
        let token = self.access_token()?;
        get(&format!("{}/v1/devices", self.server), &token)
    }

    /// Acha um PC pelo nome (sem diferenciar maiúsculas): os seus primeiro;
    /// `dono/nome` escolhe o de um amigo específico.
    pub fn find_device(&mut self, name: &str) -> anyhow::Result<Option<DeviceInfo>> {
        Ok(pick_device(self.devices()?, name))
    }

    /// Pede uma sessão. Num PC de amigo, espera o dono aceitar (até ~45 s).
    pub fn request_session(&mut self, host: Uuid) -> anyhow::Result<SessionGrant> {
        let token = self.access_token()?;
        let body = SessionRequest { client_device: self.device_id, host_device: host };
        post_with(
            agent_with(Duration::from_secs(60)),
            &format!("{}/v1/sessions", self.server),
            Some(&token),
            &body,
        )
    }

    pub fn friends(&mut self) -> anyhow::Result<Vec<Friend>> {
        let token = self.access_token()?;
        get(&format!("{}/v1/friends", self.server), &token)
    }

    /// Pede amizade (ou aceita, se a pessoa já tinha pedido).
    pub fn add_friend(&mut self, username: &str) -> anyhow::Result<Friend> {
        let token = self.access_token()?;
        post(&format!("{}/v1/friends", self.server), Some(&token), &AddFriend { username: username.into() })
    }

    pub fn accept_friend(&mut self, user: Uuid) -> anyhow::Result<()> {
        let token = self.access_token()?;
        empty(
            agent()
                .post(&format!("{}/v1/friends/{user}/accept", self.server))
                .header("Authorization", &format!("Bearer {token}"))
                .send_empty(),
        )
    }

    /// Desfaz a amizade, recusa ou cancela o pedido.
    pub fn remove_friend(&mut self, user: Uuid) -> anyhow::Result<()> {
        let token = self.access_token()?;
        empty(
            agent()
                .delete(&format!("{}/v1/friends/{user}", self.server))
                .header("Authorization", &format!("Bearer {token}"))
                .call(),
        )
    }

    pub fn set_friend_permissions(
        &mut self,
        user: Uuid,
        p: FriendPermissions,
    ) -> anyhow::Result<FriendPermissions> {
        let token = self.access_token()?;
        let resp = agent()
            .put(&format!("{}/v1/friends/{user}/permissions", self.server))
            .header("Authorization", &format!("Bearer {token}"))
            .send_json(p)?;
        decode(resp)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dev(name: &str, owner: &str, mine: bool) -> DeviceInfo {
        DeviceInfo {
            id: Uuid::new_v4(),
            name: name.into(),
            owner: owner.into(),
            mine,
            public_key: String::new(),
            online: true,
            available: true,
            last_seen: None,
            endpoints: vec![],
        }
    }

    #[test]
    fn picks_own_device_first() {
        let list = vec![dev("Desktop", "bia", false), dev("desktop", "ana", true), dev("note", "bia", false)];
        assert_eq!(pick_device(list.clone(), "DESKTOP").unwrap().owner, "ana");
        assert_eq!(pick_device(list.clone(), "bia/desktop").unwrap().owner, "bia");
        assert_eq!(pick_device(list.clone(), "note").unwrap().owner, "bia");
        assert!(pick_device(list, "ana/note").is_none());
    }

    #[test]
    fn server_urls() {
        assert_eq!(normalize_server("ponte.exemplo.com/"), "https://ponte.exemplo.com");
        assert_eq!(normalize_server("http://127.0.0.1:8080"), "http://127.0.0.1:8080");
        let mut a: Account = serde_json::from_value(serde_json::json!({
            "server": "https://ponte.exemplo.com", "user_id": Uuid::nil(), "username": "x",
            "device_id": Uuid::nil(), "device_name": "pc", "server_key": DevicePubKey([0; 32]),
            "access_token": "", "refresh_token": "", "access_expires": 0
        }))
        .unwrap();
        assert_eq!(a.ws_url(), "wss://ponte.exemplo.com/v1/ws");
        a.server = "http://127.0.0.1:8080".into();
        assert_eq!(a.ws_url(), "ws://127.0.0.1:8080/v1/ws");
    }
}
