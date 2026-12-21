//! Presença do host no servidor: mantém o WebSocket aberto (reconectando
//! sozinho), informa os endereços e a disponibilidade e recebe os avisos de
//! sessão autorizada.

use std::{
    net::{IpAddr, SocketAddr, TcpStream, UdpSocket},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, bail};
use ponte_crypto::Keypair;
use ponte_protocol::{
    api::ws_auth_message,
    signaling::{DeviceToServer, Endpoint, EndpointKind, ServerToDevice},
    ticket::Permissions,
};
use tungstenite::{Message, client::IntoClientRequest, stream::MaybeTlsStream};

use ponte_client::Account;

/// Endereço local usado para chegar em `probe` (sem mandar nada: UDP só
/// escolhe a rota). Assim descobrimos o IP do Tailscale e o da LAN.
fn local_ip_towards(probe: &str) -> Option<IpAddr> {
    let s = UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect(probe).ok()?;
    Some(s.local_addr().ok()?.ip())
}

fn is_tailscale(ip: IpAddr) -> bool {
    match ip {
        // 100.64.0.0/10 (CGNAT, usado pelo Tailscale)
        IpAddr::V4(v4) => v4.octets()[0] == 100 && (v4.octets()[1] & 0xc0) == 64,
        // fd7a:115c:a1e0::/48
        IpAddr::V6(v6) => v6.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0],
    }
}

/// Endereços onde este host aceita conexões, Tailscale primeiro.
pub fn local_endpoints(bind: SocketAddr) -> Vec<Endpoint> {
    let port = bind.port();
    if !bind.ip().is_unspecified() {
        let kind = if is_tailscale(bind.ip()) { EndpointKind::Tailscale } else { EndpointKind::Lan };
        return vec![Endpoint { addr: bind, kind }];
    }
    let mut out = Vec::new();
    // 100.100.100.100 é o DNS do Tailscale: a rota para ele sai pela interface do tailnet.
    if let Some(ip) = local_ip_towards("100.100.100.100:53").filter(|ip| is_tailscale(*ip)) {
        out.push(Endpoint { addr: SocketAddr::new(ip, port), kind: EndpointKind::Tailscale });
    }
    if let Some(ip) = local_ip_towards("192.0.2.1:9").filter(|ip| !is_tailscale(*ip) && !ip.is_loopback()) {
        out.push(Endpoint { addr: SocketAddr::new(ip, port), kind: EndpointKind::Lan });
    }
    out
}

/// Liga a presença numa thread própria. `available` = aceitando conexões agora.
pub fn spawn(account: Account, keys: Keypair, endpoints: Vec<Endpoint>, available: Arc<AtomicBool>) {
    let spawned = std::thread::Builder::new().name("ponte-presence".into()).spawn(move || {
        let mut account = account;
        let mut backoff = Duration::from_secs(1);
        loop {
            match run(&mut account, &keys, &endpoints, &available) {
                Ok(()) => backoff = Duration::from_secs(1),
                Err(e) => tracing::warn!(error = format!("{e:#}"), "servidor indisponível; tentando de novo"),
            }
            std::thread::sleep(backoff);
            backoff = (backoff * 2).min(Duration::from_secs(30));
        }
    });
    if let Err(e) = spawned {
        tracing::error!(error = %e, "não deu para iniciar a presença");
    }
}

type Ws = tungstenite::WebSocket<MaybeTlsStream<TcpStream>>;

fn set_read_timeout(ws: &Ws, t: Duration) -> std::io::Result<()> {
    match ws.get_ref() {
        MaybeTlsStream::Plain(s) => s.set_read_timeout(Some(t)),
        MaybeTlsStream::Rustls(s) => s.get_ref().set_read_timeout(Some(t)),
        _ => Ok(()),
    }
}

fn send(ws: &mut Ws, msg: &DeviceToServer) -> anyhow::Result<()> {
    ws.send(Message::Text(serde_json::to_string(msg)?.into()))?;
    Ok(())
}

/// Próxima mensagem do servidor; `None` em timeout de leitura.
fn recv(ws: &mut Ws) -> anyhow::Result<Option<ServerToDevice>> {
    match ws.read() {
        Ok(Message::Text(t)) => Ok(Some(serde_json::from_str(&t)?)),
        Ok(Message::Close(_)) => bail!("o servidor fechou a conexão"),
        Ok(_) => Ok(None),
        Err(tungstenite::Error::Io(e))
            if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) =>
        {
            Ok(None)
        }
        Err(e) => Err(e.into()),
    }
}

fn run(
    account: &mut Account,
    keys: &Keypair,
    endpoints: &[Endpoint],
    available: &AtomicBool,
) -> anyhow::Result<()> {
    let token = account.access_token()?;
    let mut req = account.ws_url().into_client_request()?;
    req.headers_mut().insert("authorization", format!("Bearer {token}").parse()?);
    let (mut ws, _) = tungstenite::connect(req).context("conectar ao servidor")?;
    set_read_timeout(&ws, Duration::from_secs(10))?;

    let Some(ServerToDevice::Challenge { nonce }) = recv(&mut ws)? else {
        bail!("o servidor não mandou o desafio")
    };
    let mut sent_available = available.load(Ordering::Relaxed);
    send(
        &mut ws,
        &DeviceToServer::Auth {
            device_id: account.device_id,
            signature: hex::encode(keys.sign(&ws_auth_message(&nonce, account.device_id))),
            endpoints: endpoints.to_vec(),
            available: sent_available,
        },
    )?;
    match recv(&mut ws)? {
        Some(ServerToDevice::Welcome { username, .. }) => {
            let addrs: Vec<String> = endpoints.iter().map(|e| e.addr.to_string()).collect();
            println!("Online no servidor como {username}/{} ({}).", account.device_name, addrs.join(", "));
        }
        Some(ServerToDevice::Error { message }) => bail!("o servidor recusou este dispositivo: {message}"),
        other => bail!("resposta inesperada do servidor: {other:?}"),
    }

    // Lê com timeout curto para notar mudanças de disponibilidade e decisões.
    set_read_timeout(&ws, Duration::from_millis(300))?;
    let mut since_heartbeat = std::time::Instant::now();
    let (decision_tx, decision_rx) = crossbeam_channel::unbounded::<(uuid::Uuid, bool)>();
    loop {
        for (request_id, accept) in decision_rx.try_iter() {
            send(&mut ws, &DeviceToServer::ConnectDecision { request_id, accept })?;
        }
        let now_available = available.load(Ordering::Relaxed);
        if now_available != sent_available {
            send(
                &mut ws,
                &DeviceToServer::Announce { endpoints: endpoints.to_vec(), available: now_available },
            )?;
            sent_available = now_available;
        }
        if since_heartbeat.elapsed() > Duration::from_secs(30) {
            send(&mut ws, &DeviceToServer::Heartbeat)?;
            since_heartbeat = std::time::Instant::now();
        }
        match recv(&mut ws)? {
            Some(ServerToDevice::SessionReady { ticket, .. }) => {
                tracing::info!(client = %ticket.ticket.client, session = %ticket.ticket.session_id, "sessão autorizada pelo servidor");
            }
            Some(ServerToDevice::ConnectRequest { request_id, from_user, from_device, permissions }) => {
                let control = permissions.contains(Permissions::CONTROL_INPUT);
                println!(
                    "{from_user} ({from_device}) quer conectar{}. Responda na notificação.",
                    if control { " e controlar" } else { " (só ver)" }
                );
                let tx = decision_tx.clone();
                std::thread::spawn(move || {
                    let accept = ask_user(&from_user, &from_device, control);
                    println!("Conexão de {from_user}: {}.", if accept { "aceita" } else { "recusada" });
                    let _ = tx.send((request_id, accept));
                });
            }
            Some(ServerToDevice::Error { message }) => bail!("servidor: {message}"),
            Some(other) => tracing::debug!(?other, "mensagem do servidor"),
            None => {}
        }
    }
}

/// Pergunta pela notificação do desktop. Sem resposta (fechou, expirou ou não
/// há servidor de notificações): recusa.
fn ask_user(from_user: &str, from_device: &str, control: bool) -> bool {
    let body = if control {
        format!("{from_user} ({from_device}) quer ver e controlar este PC.")
    } else {
        format!("{from_user} ({from_device}) quer ver a tela deste PC.")
    };
    let shown = notify_rust::Notification::new()
        .appname("Ponte")
        .summary("Pedido de conexão")
        .body(&body)
        .icon("preferences-desktop-remote-desktop")
        .action("accept", "Aceitar")
        .action("deny", "Recusar")
        .urgency(notify_rust::Urgency::Critical)
        // O servidor espera 45 s pela decisão.
        .timeout(notify_rust::Timeout::Milliseconds(40_000))
        .show();
    match shown {
        Ok(handle) => {
            let mut accept = false;
            handle.wait_for_action(|action| accept = action == "accept");
            accept
        }
        Err(e) => {
            tracing::warn!(error = %e, "sem notificações; recusando o pedido");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tailscale_ranges() {
        assert!(is_tailscale("100.101.1.2".parse().unwrap()));
        assert!(is_tailscale("100.127.0.1".parse().unwrap()));
        assert!(!is_tailscale("100.128.0.1".parse().unwrap()));
        assert!(!is_tailscale("192.168.0.2".parse().unwrap()));
        assert!(is_tailscale("fd7a:115c:a1e0::1".parse().unwrap()));
    }
}
