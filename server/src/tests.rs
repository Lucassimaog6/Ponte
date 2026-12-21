//! Testes de ponta a ponta do servidor com Postgres de verdade.
//! Precisam de `DATABASE_URL` (ex.: o container de deploy/compose.dev.yml);
//! sem ela, são pulados. Cada teste cria e apaga um banco próprio.

use std::net::SocketAddr;

use futures_util::{SinkExt, StreamExt};
use ponte_crypto::Keypair;
use ponte_protocol::{
    api::*,
    signaling::{DeviceToServer, Endpoint, EndpointKind, ServerToDevice},
};
use sqlx::{Connection, Executor, PgConnection};
use tokio_tungstenite::tungstenite::{self, client::IntoClientRequest};
use uuid::Uuid;

use super::*;

struct TestServer {
    addr: SocketAddr,
    http: reqwest::Client,
    server_key: Keypair,
    admin_url: String,
    db_name: String,
}

impl TestServer {
    async fn start() -> Option<Self> {
        let Ok(admin_url) = std::env::var("DATABASE_URL") else {
            eprintln!("DATABASE_URL não definida: teste pulado");
            return None;
        };
        let db_name = format!("ponte_test_{}", Uuid::new_v4().simple());
        let mut admin = PgConnection::connect(&admin_url).await.expect("conectar ao Postgres");
        admin.execute(sqlx::AssertSqlSafe(format!("CREATE DATABASE {db_name}"))).await.unwrap();
        let url = match admin_url.rfind('/') {
            Some(i) => format!("{}/{db_name}", &admin_url[..i]),
            None => panic!("DATABASE_URL sem nome de banco"),
        };
        let db = PgPool::connect(&url).await.unwrap();
        let server_key = Keypair::generate();
        let st = state(db, Keypair::from_secret(server_key.secret())).await.unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(axum::serve(listener, app(st)).into_future());
        Some(Self { addr, http: reqwest::Client::new(), server_key, admin_url, db_name })
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }

    async fn post<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        token: Option<&str>,
        body: &impl serde::Serialize,
    ) -> Result<T, (u16, String)> {
        let mut req = self.http.post(self.url(path)).json(body);
        if let Some(t) = token {
            req = req.bearer_auth(t);
        }
        let resp = req.send().await.unwrap();
        let status = resp.status().as_u16();
        if status != 200 {
            return Err((status, resp.text().await.unwrap()));
        }
        Ok(resp.json().await.unwrap())
    }

    async fn devices(&self, token: &str) -> Vec<DeviceInfo> {
        self.http.get(self.url("/v1/devices")).bearer_auth(token).send().await.unwrap().json().await.unwrap()
    }

    async fn account(&self, user: &str) -> Tokens {
        self.post("/v1/auth/login", None, &LoginRequest { username: user.into() }).await.unwrap()
    }

    async fn device(&self, tokens: &Tokens, name: &str, key: &Keypair) -> Result<Uuid, (u16, String)> {
        let public_key = key.public().to_string();
        let timestamp = now();
        let sig = key.sign(&device_register_message(tokens.user_id, name, &public_key, timestamp));
        let body = RegisterDevice { name: name.into(), public_key, timestamp, signature: hex::encode(sig) };
        self.post::<DeviceRegistered>("/v1/devices", Some(&tokens.access_token), &body)
            .await
            .map(|r| r.device_id)
    }

    /// Abre o WS de presença como o dispositivo `device`.
    async fn online(&self, token: &str, device: Uuid, key: &Keypair, port: u16) -> Ws {
        let mut req = format!("ws://{}/v1/ws", self.addr).into_client_request().unwrap();
        req.headers_mut().insert("authorization", format!("Bearer {token}").parse().unwrap());
        let (mut ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
        let ServerToDevice::Challenge { nonce } = next(&mut ws).await else { panic!("esperava desafio") };
        let auth = DeviceToServer::Auth {
            device_id: device,
            signature: hex::encode(key.sign(&ws_auth_message(&nonce, device))),
            endpoints: vec![Endpoint {
                addr: SocketAddr::from(([100, 64, 0, 1], port)),
                kind: EndpointKind::Tailscale,
            }],
            available: true,
        };
        ws.send(tungstenite::Message::Text(serde_json::to_string(&auth).unwrap().into())).await.unwrap();
        ws
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        // Apaga o banco do teste numa thread própria (Drop não é async).
        let (url, name) = (self.admin_url.clone(), self.db_name.clone());
        let _ = std::thread::spawn(move || {
            tokio::runtime::Runtime::new().unwrap().block_on(async {
                if let Ok(mut c) = PgConnection::connect(&url).await {
                    let _ = c
                        .execute(sqlx::AssertSqlSafe(format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)")))
                        .await;
                }
            })
        })
        .join();
    }
}

type Ws = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn next(ws: &mut Ws) -> ServerToDevice {
    loop {
        let msg = tokio::time::timeout(std::time::Duration::from_secs(5), ws.next())
            .await
            .expect("timeout")
            .unwrap();
        if let tungstenite::Message::Text(t) = msg.unwrap() {
            return serde_json::from_str(&t).unwrap();
        }
    }
}

#[tokio::test]
async fn accounts_and_tokens() {
    let Some(s) = TestServer::start().await else { return };
    let login = |u: &str| LoginRequest { username: u.into() };
    // Nome inválido.
    assert_eq!(s.post::<Tokens>("/v1/auth/login", None, &login("a b")).await.unwrap_err().0, 400);
    assert_eq!(s.post::<Tokens>("/v1/auth/login", None, &login("x")).await.unwrap_err().0, 400);
    // O primeiro login cria a conta; os seguintes (sem diferenciar maiúsculas) entram nela.
    let first: Tokens = s.post("/v1/auth/login", None, &login("Ana")).await.unwrap();
    let c = login("ana");
    let t: Tokens = s.post("/v1/auth/login", None, &c).await.unwrap();
    assert_eq!(t.username, "ana");
    assert_eq!(t.user_id, first.user_id);
    assert_ne!(t.user_id, s.account("bia").await.user_id);
    assert!(s.devices(&t.access_token).await.is_empty());
    let resp = s.http.get(s.url("/v1/devices")).bearer_auth("lixo").send().await.unwrap();
    assert_eq!(resp.status().as_u16(), 401);

    // Renovação troca o par; o token de renovação antigo deixa de valer.
    let r = RefreshRequest { refresh_token: t.refresh_token.clone() };
    let t2: Tokens = s.post("/v1/auth/refresh", None, &r).await.unwrap();
    assert_ne!(t2.access_token, t.access_token);
    assert_eq!(s.post::<Tokens>("/v1/auth/refresh", None, &r).await.unwrap_err().0, 401);
    assert!(s.devices(&t2.access_token).await.is_empty());
}

#[tokio::test]
async fn devices_need_proof_of_key() {
    let Some(s) = TestServer::start().await else { return };
    let a = s.account("ana").await;
    let b = s.account("bia").await;
    let key = Keypair::generate();
    let id = s.device(&a, "desktop", &key).await.unwrap();
    // Repetir o cadastro é idempotente (e pode renomear).
    assert_eq!(s.device(&a, "desktop-novo", &key).await.unwrap(), id);
    // A mesma chave não pode entrar em outra conta.
    assert_eq!(s.device(&b, "roubado", &key).await.unwrap_err().0, 409);
    // Assinatura com outra chave: recusado.
    let public_key = Keypair::generate().public().to_string();
    let timestamp = now();
    let sig = key.sign(&device_register_message(a.user_id, "x", &public_key, timestamp));
    let body = RegisterDevice { name: "x".into(), public_key, timestamp, signature: hex::encode(sig) };
    let err = s.post::<DeviceRegistered>("/v1/devices", Some(&a.access_token), &body).await.unwrap_err();
    assert_eq!(err.0, 403);

    let list = s.devices(&a.access_token).await;
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].name, "desktop-novo");
    assert!(!list[0].online);
    assert!(s.devices(&b.access_token).await.is_empty());
}

#[tokio::test]
async fn presence_and_tickets() {
    let Some(s) = TestServer::start().await else { return };
    let a = s.account("ana").await;
    let (host_key, client_key) = (Keypair::generate(), Keypair::generate());
    let host = s.device(&a, "pc-nvidia", &host_key).await.unwrap();
    let client = s.device(&a, "notebook", &client_key).await.unwrap();

    // Host offline: sem ticket.
    let req = SessionRequest { client_device: client, host_device: host };
    assert_eq!(s.post::<SessionGrant>("/v1/sessions", Some(&a.access_token), &req).await.unwrap_err().0, 409);

    // O cliente fica online primeiro e vê o host entrar.
    let mut client_ws = s.online(&a.access_token, client, &client_key, 1).await;
    assert!(matches!(next(&mut client_ws).await, ServerToDevice::Welcome { .. }));
    let mut host_ws = s.online(&a.access_token, host, &host_key, 47900).await;
    assert!(matches!(next(&mut host_ws).await, ServerToDevice::Welcome { .. }));
    assert_eq!(
        next(&mut client_ws).await,
        ServerToDevice::Presence { device_id: host, online: true, available: true }
    );
    let list = s.devices(&a.access_token).await;
    let h = list.iter().find(|d| d.id == host).unwrap();
    assert!(h.online && h.available);
    assert_eq!(h.endpoints[0].addr.port(), 47900);

    // Ticket assinado, válido só para este par de dispositivos.
    let grant: SessionGrant = s.post("/v1/sessions", Some(&a.access_token), &req).await.unwrap();
    assert_eq!(grant.host_endpoints[0].addr.port(), 47900);
    let t = now();
    ponte_crypto::verify_ticket(
        &grant.ticket,
        &s.server_key.public(),
        &host_key.public(),
        &client_key.public(),
        t,
    )
    .unwrap();
    assert!(
        ponte_crypto::verify_ticket(
            &grant.ticket,
            &s.server_key.public(),
            &host_key.public(),
            &Keypair::generate().public(),
            t
        )
        .is_err()
    );
    assert!(
        ponte_crypto::verify_ticket(
            &grant.ticket,
            &s.server_key.public(),
            &host_key.public(),
            &client_key.public(),
            t + 120
        )
        .is_err()
    );
    // O host recebe o mesmo ticket pelo WS.
    let ServerToDevice::SessionReady { ticket, .. } = next(&mut host_ws).await else {
        panic!("esperava SessionReady")
    };
    assert_eq!(ticket, grant.ticket);

    // Outra conta não consegue ticket para o host de ana.
    let b = s.account("bia").await;
    let bkey = Keypair::generate();
    let bdev = s.device(&b, "intruso", &bkey).await.unwrap();
    let req_b = SessionRequest { client_device: bdev, host_device: host };
    assert_eq!(
        s.post::<SessionGrant>("/v1/sessions", Some(&b.access_token), &req_b).await.unwrap_err().0,
        403
    );

    // WS com dispositivo de outra conta: recusado.
    let mut bad = s.online(&b.access_token, host, &host_key, 1).await;
    assert!(matches!(next(&mut bad).await, ServerToDevice::Error { .. }));
    // Assinatura errada: recusado.
    let mut bad = s.online(&a.access_token, host, &client_key, 1).await;
    assert!(matches!(next(&mut bad).await, ServerToDevice::Error { .. }));

    // Host sai: o cliente é avisado e não há mais ticket.
    host_ws.close(None).await.unwrap();
    assert_eq!(
        next(&mut client_ws).await,
        ServerToDevice::Presence { device_id: host, online: false, available: false }
    );
    assert_eq!(s.post::<SessionGrant>("/v1/sessions", Some(&a.access_token), &req).await.unwrap_err().0, 409);
    let h = s.devices(&a.access_token).await.into_iter().find(|d| d.id == host).unwrap();
    assert!(!h.online && h.last_seen.is_some());
}
