//! `ponte host`: captura a tela, codifica e envia para um cliente por vez.

use std::{
    collections::HashSet,
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, bail};
use crossbeam_channel::RecvTimeoutError;
use ponte_capture::{Capture, RemoteInput};
use ponte_codec::{Encoder, GpuBackend, low_latency_config, open_encoder};
use ponte_crypto::Keypair;
use ponte_input::{PressedState, ReliableReceiver, gamepad::VirtualPads};
use ponte_protocol::{
    DevicePubKey,
    control::{Codec, ControlMsg, InputEvent, StreamConfig},
    media::{MediaHeader, MediaKind},
    ticket::{Permissions, SignedTicket},
};
use ponte_transport::{
    Accepted, Incoming, Listener, OutgoingFrame, RateController, RecvBuf, Session, shard_frame,
};

use ponte_client::{self as account, Account};

use crate::{keys, presence};

/// Pedidos do loop de controle para a thread de encode.
struct EncoderSignals {
    /// O cliente perdeu frames: o próximo sai como keyframe.
    keyframe: AtomicBool,
    /// Fração do bitrate (bits de um f32), do controle de congestionamento.
    scale: AtomicU32,
}

impl EncoderSignals {
    fn new() -> Self {
        Self { keyframe: AtomicBool::new(false), scale: AtomicU32::new(1.0f32.to_bits()) }
    }

    fn scale(&self) -> f32 {
        f32::from_bits(self.scale.load(Ordering::Relaxed))
    }
}

/// Sem nenhum pacote do cliente por esse tempo, a sessão acaba.
const PEER_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(clap::Args)]
pub struct Args {
    /// Endereço UDP de escuta.
    #[arg(long, default_value_t = SocketAddr::from(([0, 0, 0, 0], ponte_transport::DEFAULT_PORT)))]
    bind: SocketAddr,
    /// Autoriza também esta chave de cliente (além do arquivo authorized_clients).
    #[arg(long = "allow", value_name = "CHAVE")]
    allow: Vec<DevicePubKey>,
    /// Aceita qualquer cliente que conheça a chave deste host. Só para testes.
    #[arg(long)]
    allow_any: bool,
    /// Transmite um padrão sintético em vez da tela.
    #[arg(long)]
    test_pattern: bool,
    /// Não transmite o áudio do PC.
    #[arg(long)]
    no_audio: bool,
    /// Só transmite a tela; ignora teclado e mouse do cliente.
    #[arg(long)]
    view_only: bool,
    /// Não fica online no servidor (só aceita os clientes autorizados localmente).
    #[arg(long)]
    offline: bool,
    /// Desenha o cursor no vídeo.
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    cursor: bool,
}

pub fn run(args: Args) -> anyhow::Result<()> {
    let keypair = keys::device_keypair()?;
    let me = keypair.public();
    let mut allowed = keys::authorized_clients()?;
    allowed.extend(args.allow.iter().copied());
    allowed.insert(me); // o próprio PC (testes locais)

    // Testa o encode na GPU antes de aceitar alguém: falhar no meio da sessão
    // deixa o cliente esperando sem saber o motivo.
    // Para cada codec, o primeiro backend que funcionou (VAAPI ou NVENC).
    let mut encoders: Vec<(Codec, GpuBackend)> = Vec::new();
    for (backend, codec) in ponte_codec::probe_encoders() {
        if !encoders.iter().any(|(c, _)| *c == codec) {
            encoders.push((codec, backend));
        }
    }
    if encoders.is_empty() {
        bail!(
            "este PC não consegue codificar vídeo na GPU (nem VAAPI nem NVENC). \
             Rode com PONTE_FFMPEG_LOG=1 para ver o erro do FFmpeg."
        );
    }
    let codecs: Vec<Codec> = encoders.iter().map(|(c, _)| *c).collect();

    // Com login, o host fica online no servidor e aceita também quem chegar com
    // um ticket assinado por ele.
    let account = if args.offline { None } else { Account::load()? };
    let server_key = account.as_ref().map(|a| a.server_key);
    let available = Arc::new(AtomicBool::new(true));
    let presence_keys = Keypair::from_secret(keypair.secret());

    let listener = Listener::bind(args.bind, keypair).context("abrir socket UDP")?;
    println!("Host pronto em {} (UDP).", listener.local_addr()?);
    println!("Chave deste host: {me}");
    println!("Encoders: {encoders:?}");
    if args.allow_any {
        println!("Aceitando QUALQUER cliente (--allow-any).");
    } else {
        println!("Clientes autorizados: {} (arquivo {})", allowed.len(), keys::authorized_path().display());
    }
    match account {
        Some(account) => {
            println!("Aceitando também conexões autorizadas pelo servidor {}.", account.server);
            let endpoints = presence::local_endpoints(listener.local_addr()?);
            if endpoints.is_empty() {
                println!("Aviso: não achei o IP do Tailscale nem da rede local para anunciar.");
            }
            presence::spawn(account, presence_keys, endpoints, available.clone());
        }
        None if !args.offline => {
            println!("Sem login no servidor (`ponte login`): só clientes autorizados localmente.")
        }
        None => {}
    }

    let mut pending = None;
    loop {
        available.store(true, Ordering::Relaxed);
        let mut perms = SessionPerms::default();
        let accepted = listener.accept(pending.take(), |client, msg| {
            let (config, ticket) = match msg {
                ControlMsg::Connect { config, ticket } => (config, ticket.as_ref()),
                ControlMsg::StartStream(config) => (config, None),
                _ => return Err("esperava Connect".into()),
            };
            perms = authorize(client, ticket, &me, server_key.as_ref(), &allowed, args.allow_any)?;
            if !codecs.contains(&config.codec) {
                return Err(format!("o host não codifica {:?}; disponíveis: {codecs:?}", config.codec));
            }
            Ok(ControlMsg::StartStream(*config))
        })?;
        let (ControlMsg::StartStream(config) | ControlMsg::Connect { config, .. }) = accepted.hello else {
            unreachable!("autorizado acima")
        };
        available.store(false, Ordering::Relaxed);
        tracing::info!(peer = %accepted.session.peer(), client = %accepted.client, ?config, ?perms, "sessão iniciada");
        let backend =
            encoders.iter().find(|(c, _)| *c == config.codec).map(|(_, b)| *b).expect("autorizado acima");
        let perms =
            SessionPerms { input: perms.input && !args.view_only, audio: perms.audio && !args.no_audio };
        match stream(&args, accepted, config, backend, perms) {
            Ok(next) => pending = next,
            Err(e) => tracing::error!(error = format!("{e:#}"), "sessão terminou com erro"),
        }
    }
}

/// O que o cliente pode fazer nesta sessão.
#[derive(Debug, Clone, Copy)]
struct SessionPerms {
    input: bool,
    audio: bool,
}

impl Default for SessionPerms {
    fn default() -> Self {
        Self { input: true, audio: true }
    }
}

/// Autorizado localmente (arquivo/--allow) ou com ticket válido do servidor.
fn authorize(
    client: &DevicePubKey,
    ticket: Option<&SignedTicket>,
    me: &DevicePubKey,
    server_key: Option<&DevicePubKey>,
    allowed: &HashSet<DevicePubKey>,
    allow_any: bool,
) -> Result<SessionPerms, String> {
    if let (Some(ticket), Some(server_key)) = (ticket, server_key) {
        match ponte_crypto::verify_ticket(ticket, server_key, me, client, account::now()) {
            Ok(()) => {
                let p = ticket.ticket.permissions;
                tracing::info!(%client, session = %ticket.ticket.session_id, "ticket válido");
                return Ok(SessionPerms {
                    input: p.contains(Permissions::CONTROL_INPUT),
                    audio: p.contains(Permissions::AUDIO),
                });
            }
            Err(e) if !allowed.contains(client) && !allow_any => {
                tracing::warn!(%client, error = %e, "ticket recusado");
                return Err(format!("ticket recusado: {e}"));
            }
            Err(e) => tracing::debug!(error = %e, "ticket inválido, mas o cliente é autorizado localmente"),
        }
    }
    if allow_any || allowed.contains(client) {
        return Ok(SessionPerms::default());
    }
    tracing::warn!(%client, "cliente sem autorização; use --allow <chave>, o arquivo authorized_clients ou `ponte login`");
    Err(if ticket.is_some() {
        "este host não está logado no servidor; não dá para validar o ticket".into()
    } else {
        "este cliente não está autorizado neste host".into()
    })
}

/// Transmite até o cliente sair. Devolve um handshake que chegou no meio, se houver.
fn stream(
    args: &Args,
    accepted: Accepted,
    config: StreamConfig,
    backend: GpuBackend,
    perms: SessionPerms,
) -> anyhow::Result<Option<(Vec<u8>, SocketAddr)>> {
    let session = accepted.session;
    let mut enc_config = low_latency_config(config.codec, config.width, config.height, config.fps);
    enc_config.bitrate_kbps = config.bitrate_kbps;
    let encoder = match open_encoder(backend, enc_config) {
        Ok(e) => e,
        Err(e) => {
            let _ = session
                .send_control(&ControlMsg::Bye { reason: format!("falha ao abrir o encoder do host: {e}") });
            return Err(e.into());
        }
    };
    let running = Arc::new(AtomicBool::new(true));
    let signals = Arc::new(EncoderSignals::new());
    // A captura abre na thread de encode: na 1ª vez o portal espera alguém aceitar
    // o diálogo no host, e enquanto isso o loop de controle precisa responder.
    let (input_tx, input_rx) = crossbeam_channel::bounded::<Option<RemoteInput>>(1);
    let (done_tx, done_rx) = crossbeam_channel::bounded::<()>(1);
    let source = CaptureSource {
        test_pattern: args.test_pattern,
        fps: config.fps,
        cursor: args.cursor,
        remote_input: perms.input,
    };
    let encode = {
        let (session, running, signals) = (session.clone(), running.clone(), signals.clone());
        std::thread::Builder::new().name("ponte-encode".into()).spawn(move || {
            let result = capture_and_encode(source, encoder, config, &session, &running, &signals, input_tx);
            if let Err(e) = &result {
                // Avisa o cliente em vez de simplesmente parar de mandar vídeo.
                let _ = session.send_control(&ControlMsg::Bye { reason: format!("o host parou: {e:#}") });
            }
            running.store(false, Ordering::Relaxed);
            drop(done_tx);
            result
        })?
    };

    let audio = perms.audio.then(|| start_audio(session.clone(), running.clone())).flatten();
    let result = control_loop(&session, &running, &signals, input_rx, perms.input);
    running.store(false, Ordering::Relaxed);
    if let Some(audio) = audio {
        let _ = audio.join();
    }
    // Se a thread ainda espera o diálogo do portal, não dá para cancelar: segue
    // sem ela (quando o portal responder, ela vê `running = false` e termina).
    match done_rx.recv_timeout(Duration::from_secs(3)) {
        Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
            tracing::warn!("a captura ainda espera o portal; seguindo sem ela");
        }
        _ => match encode.join() {
            Ok(Err(e)) => tracing::error!(error = format!("{e:#}"), "encode"),
            Err(_) => tracing::error!("thread de encode entrou em pânico"),
            Ok(Ok(())) => {}
        },
    }
    result
}

#[derive(Clone, Copy)]
struct CaptureSource {
    test_pattern: bool,
    fps: u32,
    cursor: bool,
    remote_input: bool,
}

fn capture_and_encode(
    source: CaptureSource,
    encoder: Box<dyn Encoder>,
    config: StreamConfig,
    session: &Session,
    running: &Arc<AtomicBool>,
    signals: &Arc<EncoderSignals>,
    input_tx: crossbeam_channel::Sender<Option<RemoteInput>>,
) -> anyhow::Result<()> {
    let capture = if source.test_pattern {
        Capture::test_pattern(1920, 1080, source.fps)
    } else {
        tracing::info!("abrindo a captura (na 1ª vez, aceite o diálogo de tela/controle neste PC)");
        Capture::portal_persistent(source.cursor, !encoder.accepts_dmabuf(), source.remote_input)
            .context("o host não conseguiu capturar a tela")?
    };
    if capture.input.is_none() {
        tracing::info!("sem controle remoto nesta sessão (padrão de teste ou --view-only)");
    }
    let _ = input_tx.send(capture.input.clone());
    let frames = capture.frames().clone();
    encode_loop(encoder, config, frames, session.clone(), running.clone(), signals.clone())
}

fn control_loop(
    session: &Session,
    running: &AtomicBool,
    signals: &EncoderSignals,
    input_rx: crossbeam_channel::Receiver<Option<RemoteInput>>,
    allow_gamepads: bool,
) -> anyhow::Result<Option<(Vec<u8>, SocketAddr)>> {
    let mut pressed = PressedState::default();
    let mut input = None;
    let result =
        control_loop_inner(session, running, signals, &input_rx, &mut input, &mut pressed, allow_gamepads);
    // Nada pode ficar pressionado depois que o cliente sai (ou cai).
    if let Some(input) = &input {
        for event in pressed.release_all() {
            input.send(event);
        }
    }
    result
}

fn control_loop_inner(
    session: &Session,
    running: &AtomicBool,
    signals: &EncoderSignals,
    input_rx: &crossbeam_channel::Receiver<Option<RemoteInput>>,
    input: &mut Option<RemoteInput>,
    pressed: &mut PressedState,
    allow_gamepads: bool,
) -> anyhow::Result<Option<(Vec<u8>, SocketAddr)>> {
    let mut reliable = ReliableReceiver::new();
    // Controles de Xbox do cliente viram controles virtuais aqui (uinput).
    // Funcionam mesmo sem o portal; somem quando a sessão acaba.
    let mut pads = VirtualPads::new();
    let mut buf = RecvBuf::default();
    let mut last_seen = Instant::now();
    let mut requests = 0u32;
    let mut window = Instant::now();
    let mut rate = RateController::new();
    while running.load(Ordering::Relaxed) {
        if last_seen.elapsed() > PEER_TIMEOUT {
            tracing::info!("cliente sumiu (sem pacotes há {PEER_TIMEOUT:?})");
            return Ok(None);
        }
        if window.elapsed() >= Duration::from_secs(1) {
            if requests > 0 {
                tracing::info!(requests, "pedidos de keyframe no último segundo");
            }
            requests = 0;
            window = Instant::now();
        }
        if input.is_none()
            && let Ok(handle) = input_rx.try_recv()
        {
            *input = handle;
        }
        for r in pads.poll_rumble() {
            session.send_control(&ControlMsg::Rumble {
                pad: r.pad,
                low: r.low,
                high: r.high,
                duration_ms: r.duration_ms,
            })?;
        }
        // Curto: a vibração dos jogos é lida neste mesmo loop.
        match session.recv(&mut buf, Duration::from_millis(5))? {
            None | Some(Incoming::Media(..)) => {}
            Some(Incoming::Handshake { packet, from }) => {
                tracing::info!(%from, "novo handshake; encerrando a sessão atual");
                return Ok(Some((packet, from)));
            }
            Some(Incoming::Control(msg)) => {
                last_seen = Instant::now();
                match msg {
                    ControlMsg::RequestKeyframe => {
                        signals.keyframe.store(true, Ordering::Relaxed);
                        requests += 1;
                    }
                    ControlMsg::Ping(t) => {
                        session.send_control(&ControlMsg::Pong {
                            ping_us: t,
                            peer_us: ponte_telemetry::now_us(),
                        })?;
                    }
                    ControlMsg::Input { first_seq, events } => {
                        let (fresh, ack) = reliable.receive(first_seq, &events);
                        for event in fresh {
                            if is_gamepad(&event) {
                                if allow_gamepads {
                                    pads.apply(&event);
                                }
                            } else if let Some(input) = input.as_ref() {
                                pressed.track(&event);
                                input.send(event);
                            }
                        }
                        session.send_control(&ControlMsg::InputAck(ack))?;
                    }
                    ControlMsg::Pointer(event) => {
                        if is_gamepad(&event) {
                            if allow_gamepads {
                                pads.apply(&event);
                            }
                        } else if let Some(input) = input.as_ref() {
                            input.send(event);
                        }
                    }
                    ControlMsg::Stats(stats) => {
                        if let Some(scale) = rate.on_stats(&stats, Instant::now()) {
                            tracing::info!(
                                bitrate = format!("{:.0}%", scale * 100.0),
                                perdidos = stats.frames_lost,
                                recebidos = stats.frames_received,
                                rtt_ms = format!("{:.1}", stats.rtt_us as f64 / 1000.0),
                                "ajuste de bitrate"
                            );
                            signals.scale.store(scale.to_bits(), Ordering::Relaxed);
                        }
                    }
                    ControlMsg::Bye { reason } => {
                        tracing::info!(reason, "cliente encerrou");
                        return Ok(None);
                    }
                    other => tracing::debug!(?other, "mensagem ignorada"),
                }
            }
        }
    }
    Ok(None) // o encode parou (erro já registrado)
}

fn is_gamepad(event: &InputEvent) -> bool {
    matches!(
        event,
        InputEvent::GamepadConnected { .. }
            | InputEvent::GamepadDisconnected { .. }
            | InputEvent::GamepadButton { .. }
            | InputEvent::GamepadAxes { .. }
    )
}

fn encode_loop(
    mut encoder: Box<dyn Encoder>,
    config: StreamConfig,
    frames: crossbeam_channel::Receiver<ponte_capture::CapturedFrame>,
    session: Session,
    running: Arc<AtomicBool>,
    signals: Arc<EncoderSignals>,
) -> anyhow::Result<()> {
    let result = (|| {
        let mut frame_id = 0u32;
        let mut applied_scale = 1.0f32;
        let (mut window, mut frames_out, mut bytes, mut enc_us, mut keyframes) =
            (Instant::now(), 0u32, 0u64, 0u64, 0u32);
        while running.load(Ordering::Relaxed) {
            let frame = match frames.recv_timeout(Duration::from_millis(100)) {
                Ok(f) => f,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => {
                    anyhow::bail!("a captura da tela terminou (a sessão do portal foi fechada?)")
                }
            };
            if signals.keyframe.swap(false, Ordering::Relaxed) {
                encoder.request_keyframe();
            }
            let scale = signals.scale();
            if scale != applied_scale {
                encoder.set_bitrate_scale(scale);
                applied_scale = scale;
            }
            let Some(pkt) = encoder.encode(frame)? else { continue };
            let out = OutgoingFrame {
                frame_id,
                pts_us: pkt.pts_us,
                keyframe: pkt.keyframe,
                encode_us: pkt.encode_us,
                upload_us: pkt.upload_us,
                data: &pkt.data,
            };
            for (header, shard) in shard_frame(&out, config.fec_percent)? {
                session.send_media(&header, &shard)?;
            }
            frame_id = frame_id.wrapping_add(1);
            frames_out += 1;
            bytes += pkt.data.len() as u64;
            enc_us += pkt.encode_us as u64;
            keyframes += pkt.keyframe as u32;
            if window.elapsed() >= Duration::from_secs(1) {
                let secs = window.elapsed().as_secs_f64();
                tracing::info!(
                    fps = format!("{:.0}", frames_out as f64 / secs),
                    enc_ms = format!("{:.1}", enc_us as f64 / frames_out.max(1) as f64 / 1000.0),
                    mbps = format!("{:.1}", bytes as f64 * 8.0 / secs / 1e6),
                    keyframes,
                    "envio"
                );
                (window, frames_out, bytes, enc_us, keyframes) = (Instant::now(), 0, 0, 0, 0);
            }
        }
        Ok(())
    })();
    running.store(false, Ordering::Relaxed);
    result
}

/// Captura o áudio do PC e envia cada pacote Opus de 5 ms. `None` se não der
/// para capturar (a sessão segue só com vídeo).
fn start_audio(session: Session, running: Arc<AtomicBool>) -> Option<std::thread::JoinHandle<()>> {
    let capture = match ponte_audio::AudioCapture::start() {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(error = %e, "sem áudio nesta sessão");
            return None;
        }
    };
    let thread = std::thread::Builder::new().name("ponte-audio-tx".into()).spawn(move || {
        while running.load(Ordering::Relaxed) {
            let packet = match capture.packets().recv_timeout(Duration::from_millis(100)) {
                Ok(p) => p,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => break,
            };
            let header = MediaHeader {
                kind: MediaKind::Audio,
                flags: 0,
                frame_id: packet.seq,
                shard_index: 0,
                shard_total: 1,
                data_shards: 1,
                pts_us: packet.pts_us,
            };
            if let Err(e) = session.send_media(&header, &packet.data) {
                tracing::debug!(error = %e, "envio de áudio");
            }
        }
    });
    thread.inspect_err(|e| tracing::warn!(error = %e, "thread de áudio")).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ponte_protocol::ticket::SessionTicket;

    fn ticket(
        server: &Keypair,
        host: DevicePubKey,
        client: DevicePubKey,
        perms: Permissions,
        at: u64,
    ) -> SignedTicket {
        let t = SessionTicket {
            session_id: uuid::Uuid::new_v4(),
            client,
            host,
            permissions: perms,
            issued_at: at,
            expires_at: at + 60,
        };
        server.sign_ticket(t).unwrap()
    }

    #[test]
    fn authorize_needs_list_or_valid_ticket() {
        let (server, host, client) = (Keypair::generate(), Keypair::generate(), Keypair::generate());
        let (me, c, sk) = (host.public(), client.public(), server.public());
        let none = HashSet::new();
        let now = account::now();
        let full = Permissions::VIEW.union(Permissions::CONTROL_INPUT).union(Permissions::AUDIO);

        // Sem ticket e fora da lista: recusado.
        assert!(authorize(&c, None, &me, Some(&sk), &none, false).is_err());
        // Na lista: aceito sem ticket.
        assert!(authorize(&c, None, &me, None, &HashSet::from([c]), false).is_ok());
        // Ticket válido.
        let ok = ticket(&server, me, c, full, now);
        let p = authorize(&c, Some(&ok), &me, Some(&sk), &none, false).unwrap();
        assert!(p.input && p.audio);
        // Só ver: sem controle nem áudio.
        let view = ticket(&server, me, c, Permissions::VIEW, now);
        let p = authorize(&c, Some(&view), &me, Some(&sk), &none, false).unwrap();
        assert!(!p.input && !p.audio);
        // Assinado por outro servidor, para outro cliente, ou vencido: recusado.
        let forged = ticket(&Keypair::generate(), me, c, full, now);
        assert!(authorize(&c, Some(&forged), &me, Some(&sk), &none, false).is_err());
        let other = Keypair::generate().public();
        assert!(authorize(&other, Some(&ok), &me, Some(&sk), &none, false).is_err());
        let old = ticket(&server, me, c, full, now - 120);
        assert!(authorize(&c, Some(&old), &me, Some(&sk), &none, false).is_err());
        // Host sem login não valida ticket.
        assert!(authorize(&c, Some(&ok), &me, None, &none, false).is_err());
    }
}
