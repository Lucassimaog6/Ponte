//! Sessão cifrada sobre UDP: handshake Noise IK + pacotes com nonce explícito.
//!
//! Formato no fio:
//! - `[1][mensagem Noise 1]`: início do handshake (cliente → host)
//! - `[2][mensagem Noise 2]`: resposta (host → cliente)
//! - `[3][nonce u64 BE][cifrado(canal u8 ‖ corpo) + tag 16]`: dados
//!
//! As chaves estáticas do Noise são as chaves Ed25519 dos dispositivos
//! convertidas para X25519. O payload do handshake carrega a chave Ed25519 de
//! quem fala e uma [`ControlMsg`] (Hello do cliente, StartStream ou Bye do host).
//! Como o UDP perde e reordena, cada pacote leva o próprio nonce e o receptor
//! mantém uma janela anti-replay.

use std::{
    collections::VecDeque,
    io::ErrorKind,
    net::{SocketAddr, UdpSocket},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use ponte_crypto::{Keypair, x25519_public};
use ponte_protocol::{
    DevicePubKey,
    control::ControlMsg,
    media::{MAX_DATAGRAM, MediaHeader},
};
use serde::{Deserialize, Serialize};
use snow::{Builder, HandshakeState, StatelessTransportState};

use crate::TransportError;

const NOISE_PARAMS: &str = "Noise_IK_25519_ChaChaPoly_BLAKE2s";
const PROLOGUE: &[u8] = b"ponte/1";

const PACKET_INIT: u8 = 1;
const PACKET_RESPONSE: u8 = 2;
const PACKET_DATA: u8 = 3;
const CHANNEL_MEDIA: u8 = 0;
const CHANNEL_CONTROL: u8 = 1;
const TAG_LEN: usize = 16;
/// Bytes que a sessão acrescenta a cada pacote de dados.
pub const DATA_OVERHEAD: usize = 1 + 8 + TAG_LEN + 1;
/// Diferença máxima de relógio aceita no handshake (o carimbo limita replays).
const HANDSHAKE_MAX_SKEW: Duration = Duration::from_secs(120);
const SOCKET_BUFFER: usize = 8 << 20;

#[derive(Serialize, Deserialize)]
struct HandshakePayload {
    device: DevicePubKey,
    unix_ms: u64,
    msg: ControlMsg,
}

fn unix_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

fn noise_builder<'a>() -> Builder<'a> {
    Builder::new(NOISE_PARAMS.parse().expect("parâmetros Noise válidos")).prologue(PROLOGUE).expect("prólogo")
}

/// Cria o socket UDP com buffers grandes (keyframes são rajadas de centenas de pacotes).
pub fn bind_socket(addr: SocketAddr) -> Result<UdpSocket, TransportError> {
    let socket = socket2::Socket::new(socket2::Domain::for_address(addr), socket2::Type::DGRAM, None)?;
    for (what, set) in [
        (
            "recepção",
            socket2::Socket::set_recv_buffer_size as fn(&socket2::Socket, usize) -> std::io::Result<()>,
        ),
        ("envio", socket2::Socket::set_send_buffer_size),
    ] {
        if let Err(e) = set(&socket, SOCKET_BUFFER) {
            tracing::warn!(what, error = %e, "não deu para aumentar o buffer do socket");
        }
    }
    let rcv = socket.recv_buffer_size().unwrap_or(0);
    if rcv < SOCKET_BUFFER {
        tracing::info!(
            bytes = rcv,
            "buffer de recepção UDP limitado pelo kernel (net.core.rmem_max); rajadas grandes podem perder pacotes"
        );
    }
    socket.bind(&addr.into())?;
    Ok(socket.into())
}

/// Simulação de perda para testes (`PONTE_SIM_LOSS=0.02` descarta 2% dos pacotes enviados).
fn sim_loss_from_env() -> f64 {
    let loss = std::env::var("PONTE_SIM_LOSS").ok().and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.0);
    if loss > 0.0 {
        tracing::warn!(loss, "simulando perda de pacotes no envio");
    }
    loss.clamp(0.0, 1.0)
}

/// Janela anti-replay de 1024 nonces.
struct ReplayWindow {
    top: Option<u64>,
    bits: [u64; Self::WORDS],
}

impl ReplayWindow {
    const WORDS: usize = 16;
    const SIZE: u64 = (Self::WORDS * 64) as u64;

    fn new() -> Self {
        Self { top: None, bits: [0; Self::WORDS] }
    }

    fn bit(n: u64) -> (usize, u64) {
        let i = n % Self::SIZE;
        ((i / 64) as usize, 1 << (i % 64))
    }

    fn can_accept(&self, n: u64) -> bool {
        match self.top {
            None => true,
            Some(top) if n > top => true,
            Some(top) if top - n >= Self::SIZE => false,
            Some(_) => {
                let (w, b) = Self::bit(n);
                self.bits[w] & b == 0
            }
        }
    }

    /// Só depois de autenticar o pacote.
    fn mark(&mut self, n: u64) {
        match self.top {
            Some(top) if n <= top => {}
            Some(top) if n - top < Self::SIZE => {
                for m in top + 1..=n {
                    let (w, b) = Self::bit(m);
                    self.bits[w] &= !b;
                }
                self.top = Some(n);
            }
            _ => {
                self.bits = [0; Self::WORDS];
                self.top = Some(n);
            }
        }
        let (w, b) = Self::bit(n);
        self.bits[w] |= b;
    }
}

struct Inner {
    socket: Arc<UdpSocket>,
    peer: SocketAddr,
    peer_device: DevicePubKey,
    noise: StatelessTransportState,
    send_nonce: AtomicU64,
    replay: Mutex<ReplayWindow>,
    sim_loss: f64,
    /// Host: o início de handshake que criou esta sessão e a resposta enviada.
    /// Uma retransmissão idêntica do cliente recebe a mesma resposta.
    origin: Option<(Vec<u8>, Vec<u8>)>,
}

/// Sessão estabelecida. Clonável: envie de qualquer thread, receba de uma só.
#[derive(Clone)]
pub struct Session {
    inner: Arc<Inner>,
}

/// Buffers de recepção (reutilize entre chamadas a [`Session::recv`]).
pub struct RecvBuf {
    raw: Box<[u8; 2048]>,
    plain: Box<[u8; 2048]>,
}

impl Default for RecvBuf {
    fn default() -> Self {
        Self { raw: Box::new([0; 2048]), plain: Box::new([0; 2048]) }
    }
}

#[derive(Debug)]
pub enum Incoming<'a> {
    Media(MediaHeader, &'a [u8]),
    Control(ControlMsg),
    /// Início de handshake novo (o cliente reconectou ou outro cliente chegou).
    Handshake {
        packet: Vec<u8>,
        from: SocketAddr,
    },
}

impl Session {
    fn new(
        socket: Arc<UdpSocket>,
        peer: SocketAddr,
        peer_device: DevicePubKey,
        noise: StatelessTransportState,
        origin: Option<(Vec<u8>, Vec<u8>)>,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                socket,
                peer,
                peer_device,
                noise,
                send_nonce: AtomicU64::new(0),
                replay: Mutex::new(ReplayWindow::new()),
                sim_loss: sim_loss_from_env(),
                origin,
            }),
        }
    }

    /// Cliente: faz o handshake com o host e devolve a sessão e a resposta dele.
    pub fn connect(
        peer: SocketAddr,
        keys: &Keypair,
        host_key: &DevicePubKey,
        hello: ControlMsg,
        timeout: Duration,
    ) -> Result<(Self, ControlMsg), TransportError> {
        let local: SocketAddr =
            if peer.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" }.parse().expect("endereço");
        let socket = Arc::new(bind_socket(local)?);
        let secret = keys.x25519_secret();
        let remote = x25519_public(host_key)?;
        let mut hs =
            noise_builder().local_private_key(&secret)?.remote_public_key(&remote)?.build_initiator()?;
        let payload =
            postcard::to_stdvec(&HandshakePayload { device: keys.public(), unix_ms: unix_ms(), msg: hello })?;
        let mut packet = vec![PACKET_INIT; 1 + 256 + payload.len()];
        let len = hs.write_message(&payload, &mut packet[1..])?;
        packet.truncate(1 + len);

        let deadline = Instant::now() + timeout;
        let mut buf = [0u8; 2048];
        let mut plain = [0u8; 2048];
        // Reenvia o mesmo pacote até a resposta chegar (o host reconhece a repetição).
        while Instant::now() < deadline {
            socket.send_to(&packet, peer)?;
            let retry_at = (Instant::now() + Duration::from_millis(250)).min(deadline);
            while let Some(wait) = retry_at.checked_duration_since(Instant::now()).filter(|d| !d.is_zero()) {
                socket.set_read_timeout(Some(wait))?;
                let (n, from) = match socket.recv_from(&mut buf) {
                    Ok(r) => r,
                    Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => break,
                    Err(e) => return Err(e.into()),
                };
                if from != peer || n < 2 || buf[0] != PACKET_RESPONSE {
                    continue;
                }
                let Ok(len) = hs.read_message(&buf[1..n], &mut plain) else {
                    tracing::debug!("resposta de handshake inválida");
                    continue;
                };
                return finish_initiator(hs, socket, peer, host_key, &plain[..len]);
            }
        }
        Err(TransportError::Timeout("o host não respondeu ao handshake"))
    }

    pub fn peer(&self) -> SocketAddr {
        self.inner.peer
    }

    pub fn peer_device(&self) -> DevicePubKey {
        self.inner.peer_device
    }

    pub fn send_control(&self, msg: &ControlMsg) -> Result<(), TransportError> {
        self.send(CHANNEL_CONTROL, &msg.encode()?, &[])
    }

    pub fn send_media(&self, header: &MediaHeader, payload: &[u8]) -> Result<(), TransportError> {
        let mut h = [0u8; MediaHeader::LEN];
        header.write(&mut h)?;
        self.send(CHANNEL_MEDIA, &h, payload)
    }

    fn send(&self, channel: u8, a: &[u8], b: &[u8]) -> Result<(), TransportError> {
        let len = 1 + a.len() + b.len();
        if len + DATA_OVERHEAD - 1 > MAX_DATAGRAM {
            return Err(TransportError::TooLarge(len));
        }
        let mut plain = [0u8; MAX_DATAGRAM];
        plain[0] = channel;
        plain[1..1 + a.len()].copy_from_slice(a);
        plain[1 + a.len()..len].copy_from_slice(b);
        let nonce = self.inner.send_nonce.fetch_add(1, Ordering::Relaxed);
        let mut packet = [0u8; MAX_DATAGRAM + 64];
        packet[0] = PACKET_DATA;
        packet[1..9].copy_from_slice(&nonce.to_be_bytes());
        let n = self.inner.noise.write_message(nonce, &plain[..len], &mut packet[9..])?;
        if self.inner.sim_loss > 0.0 && rand::random::<f64>() < self.inner.sim_loss {
            return Ok(());
        }
        self.inner.socket.send_to(&packet[..9 + n], self.inner.peer)?;
        Ok(())
    }

    /// Espera até `timeout` por um pacote. `Ok(None)` se nada válido chegou.
    pub fn recv<'b>(
        &self,
        buf: &'b mut RecvBuf,
        timeout: Duration,
    ) -> Result<Option<Incoming<'b>>, TransportError> {
        let inner = &self.inner;
        inner.socket.set_read_timeout(Some(timeout.max(Duration::from_micros(100))))?;
        let (n, from) = match inner.socket.recv_from(&mut buf.raw[..]) {
            Ok(r) => r,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => return Ok(None),
            // ICMP "port unreachable" de um envio anterior: o outro lado não está ouvindo.
            Err(e) if e.kind() == ErrorKind::ConnectionRefused => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let raw = &buf.raw[..n];
        match raw.first() {
            Some(&PACKET_INIT) => {
                if let Some((init, response)) = &inner.origin
                    && from == inner.peer
                    && raw == init.as_slice()
                {
                    inner.socket.send_to(response, from)?; // retransmissão: mesma resposta
                    return Ok(None);
                }
                Ok(Some(Incoming::Handshake { packet: raw.to_vec(), from }))
            }
            Some(&PACKET_DATA) if from == inner.peer && n > 9 + TAG_LEN => {
                let nonce = u64::from_be_bytes(raw[1..9].try_into().expect("8 bytes"));
                if !inner.replay.lock().expect("mutex").can_accept(nonce) {
                    return Ok(None);
                }
                let Ok(len) = inner.noise.read_message(nonce, &raw[9..], &mut buf.plain[..]) else {
                    return Ok(None); // não autenticou: lixo ou sessão antiga
                };
                inner.replay.lock().expect("mutex").mark(nonce);
                let plain = &buf.plain[..len];
                match plain.split_first() {
                    Some((&CHANNEL_MEDIA, rest)) => {
                        let (h, payload) = MediaHeader::parse(rest)?;
                        Ok(Some(Incoming::Media(h, payload)))
                    }
                    Some((&CHANNEL_CONTROL, rest)) => Ok(Some(Incoming::Control(ControlMsg::decode(rest)?))),
                    _ => Ok(None),
                }
            }
            _ => Ok(None),
        }
    }
}

fn finish_initiator(
    hs: HandshakeState,
    socket: Arc<UdpSocket>,
    peer: SocketAddr,
    host_key: &DevicePubKey,
    payload: &[u8],
) -> Result<(Session, ControlMsg), TransportError> {
    let payload: HandshakePayload = postcard::from_bytes(payload)?;
    if payload.device != *host_key {
        return Err(TransportError::Rejected("o host respondeu com outra chave".into()));
    }
    if let ControlMsg::Bye { reason } = payload.msg {
        return Err(TransportError::Rejected(reason));
    }
    let session = Session::new(socket, peer, payload.device, hs.into_stateless_transport_mode()?, None);
    Ok((session, payload.msg))
}

/// Lado do host: aceita handshakes num socket UDP.
pub struct Listener {
    socket: Arc<UdpSocket>,
    keys: Keypair,
    /// Inícios de handshake já processados (contra replay), com a resposta
    /// enviada (reenviada se o cliente repetir o pacote) e o horário.
    seen: Mutex<VecDeque<Seen>>,
}

struct Seen {
    packet: Vec<u8>,
    response: Option<Vec<u8>>,
    at: Instant,
}

/// Cliente aceito.
pub struct Accepted {
    pub session: Session,
    pub client: DevicePubKey,
    /// A mensagem que veio no handshake (normalmente `Hello`/`StartStream`).
    pub hello: ControlMsg,
}

impl Listener {
    pub fn bind(addr: SocketAddr, keys: Keypair) -> Result<Self, TransportError> {
        Ok(Self { socket: Arc::new(bind_socket(addr)?), keys, seen: Mutex::new(VecDeque::new()) })
    }

    pub fn local_addr(&self) -> Result<SocketAddr, TransportError> {
        Ok(self.socket.local_addr()?)
    }

    /// Espera um handshake válido. `pending` é um início que chegou durante a
    /// sessão anterior. `authorize` decide: `Ok(resposta)` aceita, `Err(motivo)`
    /// recusa (o cliente recebe o motivo) e continua esperando.
    pub fn accept(
        &self,
        mut pending: Option<(Vec<u8>, SocketAddr)>,
        mut authorize: impl FnMut(&DevicePubKey, &ControlMsg) -> Result<ControlMsg, String>,
    ) -> Result<Accepted, TransportError> {
        self.socket.set_read_timeout(None)?;
        let mut buf = [0u8; 2048];
        loop {
            let (packet, from) = match pending.take() {
                Some(p) => p,
                None => {
                    let (n, from) = match self.socket.recv_from(&mut buf) {
                        Ok(r) => r,
                        Err(e) if e.kind() == ErrorKind::ConnectionRefused => continue,
                        Err(e) => return Err(e.into()),
                    };
                    (buf[..n].to_vec(), from)
                }
            };
            if packet.first() != Some(&PACKET_INIT) {
                continue; // dados de uma sessão que já acabou
            }
            match self.respond(&packet, from, &mut authorize) {
                Ok(Some(accepted)) => return Ok(accepted),
                Ok(None) => {}
                Err(e) => tracing::info!(%from, error = %e, "handshake recusado"),
            }
        }
    }

    fn respond(
        &self,
        packet: &[u8],
        from: SocketAddr,
        authorize: &mut impl FnMut(&DevicePubKey, &ControlMsg) -> Result<ControlMsg, String>,
    ) -> Result<Option<Accepted>, TransportError> {
        {
            let mut seen = self.seen.lock().expect("mutex");
            seen.retain(|s| s.at.elapsed() < 2 * HANDSHAKE_MAX_SKEW);
            if let Some(s) = seen.iter().find(|s| s.packet == packet) {
                // Retransmissão (a resposta se perdeu) ou replay: repete a mesma
                // resposta, que só quem tem a chave do cliente consegue usar.
                if let Some(response) = &s.response {
                    self.socket.send_to(response, from)?;
                }
                return Ok(None);
            }
            seen.push_back(Seen { packet: packet.to_vec(), response: None, at: Instant::now() });
            if seen.len() > 1024 {
                seen.pop_front();
            }
        }
        let secret = self.keys.x25519_secret();
        let mut hs = noise_builder().local_private_key(&secret)?.build_responder()?;
        let mut plain = [0u8; 2048];
        let len = hs.read_message(&packet[1..], &mut plain)?;
        let payload: HandshakePayload = postcard::from_bytes(&plain[..len])?;
        // A chave Ed25519 declarada tem que ser a mesma que provou posse no Noise.
        let remote = hs.get_remote_static().ok_or(TransportError::Rejected("sem chave estática".into()))?;
        if x25519_public(&payload.device)?.as_slice() != remote {
            return Err(TransportError::Rejected("chave do dispositivo não confere".into()));
        }
        let skew = unix_ms().abs_diff(payload.unix_ms);
        if skew > HANDSHAKE_MAX_SKEW.as_millis() as u64 {
            return Err(TransportError::Rejected(format!("relógio fora de sincronia ({skew} ms)")));
        }

        let (reply, accepted) = match authorize(&payload.device, &payload.msg) {
            Ok(reply) => (reply, true),
            Err(reason) => (ControlMsg::Bye { reason }, false),
        };
        let body = postcard::to_stdvec(&HandshakePayload {
            device: self.keys.public(),
            unix_ms: unix_ms(),
            msg: reply,
        })?;
        let mut response = vec![PACKET_RESPONSE; 1 + 256 + body.len()];
        let n = hs.write_message(&body, &mut response[1..])?;
        response.truncate(1 + n);
        self.socket.send_to(&response, from)?;
        if let Some(s) = self.seen.lock().expect("mutex").iter_mut().find(|s| s.packet == packet) {
            s.response = Some(response.clone());
        }
        if !accepted {
            tracing::info!(%from, client = %payload.device, "cliente recusado");
            return Ok(None);
        }
        let session = Session::new(
            self.socket.clone(),
            from,
            payload.device,
            hs.into_stateless_transport_mode()?,
            Some((packet.to_vec(), response)),
        );
        Ok(Some(Accepted { session, client: payload.device, hello: payload.msg }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ponte_protocol::media::{MediaKind, flags};

    #[test]
    fn replay_window() {
        let mut w = ReplayWindow::new();
        for n in [5, 3, 9, 4] {
            assert!(w.can_accept(n));
            w.mark(n);
        }
        assert!(!w.can_accept(3) && !w.can_accept(9));
        assert!(w.can_accept(6));
        w.mark(5000);
        assert!(!w.can_accept(9)); // velho demais
        assert!(w.can_accept(4999));
    }

    fn handshake(authorize_ok: bool) -> Result<(Session, Accepted), TransportError> {
        let host_keys = Keypair::generate();
        let host_pub = host_keys.public();
        let client_keys = Keypair::generate();
        let listener = Listener::bind("127.0.0.1:0".parse().unwrap(), host_keys)?;
        let addr = listener.local_addr()?;
        let host = std::thread::spawn(move || {
            listener.accept(None, |_, msg| {
                assert_eq!(*msg, ControlMsg::Ping(7));
                if authorize_ok {
                    Ok(ControlMsg::Pong { ping_us: 7, peer_us: 1 })
                } else {
                    Err("não".into())
                }
            })
        });
        let result =
            Session::connect(addr, &client_keys, &host_pub, ControlMsg::Ping(7), Duration::from_secs(2));
        let (client, reply) = match result {
            Ok(r) => r,
            Err(e) => {
                drop(host); // o host continua esperando; a thread morre com o teste
                return Err(e);
            }
        };
        assert_eq!(reply, ControlMsg::Pong { ping_us: 7, peer_us: 1 });
        let accepted = host.join().unwrap()?;
        assert_eq!(accepted.client, client_keys.public());
        Ok((client, accepted))
    }

    #[test]
    fn handshake_and_data_both_ways() {
        let (client, accepted) = handshake(true).unwrap();
        let host = accepted.session;
        let header = MediaHeader {
            kind: MediaKind::Video,
            flags: flags::KEYFRAME,
            frame_id: 1,
            shard_index: 0,
            shard_total: 1,
            data_shards: 1,
            pts_us: 99,
        };
        host.send_media(&header, &[7u8; 1152]).unwrap();
        client.send_control(&ControlMsg::RequestKeyframe).unwrap();

        let mut buf = RecvBuf::default();
        match client.recv(&mut buf, Duration::from_secs(1)).unwrap() {
            Some(Incoming::Media(h, p)) => {
                assert_eq!(h, header);
                assert_eq!(p, &[7u8; 1152]);
            }
            other => panic!("esperava mídia: {other:?}"),
        }
        match host.recv(&mut buf, Duration::from_secs(1)).unwrap() {
            Some(Incoming::Control(ControlMsg::RequestKeyframe)) => {}
            other => panic!("esperava controle: {other:?}"),
        }
    }

    #[test]
    fn rejection_reaches_client() {
        match handshake(false) {
            Err(TransportError::Rejected(reason)) => assert_eq!(reason, "não"),
            Err(e) => panic!("erro inesperado: {e}"),
            Ok(_) => panic!("deveria recusar"),
        }
    }

    #[test]
    fn wrong_host_key_times_out() {
        let listener = Listener::bind("127.0.0.1:0".parse().unwrap(), Keypair::generate()).unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || listener.accept(None, |_, _| Ok(ControlMsg::RequestKeyframe)));
        let impostor = Keypair::generate().public();
        let r = Session::connect(
            addr,
            &Keypair::generate(),
            &impostor,
            ControlMsg::Ping(1),
            Duration::from_millis(600),
        );
        assert!(matches!(r, Err(TransportError::Timeout(_))), "o host não consegue decifrar o handshake");
    }
}
