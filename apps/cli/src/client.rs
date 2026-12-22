//! `ponte connect`: recebe o stream de um host e exibe na janela.

use std::{
    net::{IpAddr, SocketAddr, ToSocketAddrs},
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, bail};
use crossbeam_channel::Sender;
use ponte_codec::EncodedFrame;
use ponte_input::ReliableSender;
use ponte_protocol::{
    DevicePubKey,
    control::{Codec, ControlMsg, InputEvent, ReceiverStats, StreamConfig},
    media::MediaKind,
    ticket::SignedTicket,
};
use ponte_transport::{Incoming, Output, Reassembler, RecvBuf, Session};
use ponte_viewer::{Present, WindowOptions, run_window};

use ponte_client::Account;

use crate::keys;

const PING_EVERY: Duration = Duration::from_millis(200);
/// Quanto esperar pelos shards de um frame antes de dá-lo como perdido.
const FRAME_TIMEOUT: Duration = Duration::from_millis(40);
/// Intervalo mínimo entre pedidos de keyframe (somado ao RTT).
const KEYFRAME_RETRY: Duration = Duration::from_millis(30);
/// Sem pacotes do host por esse tempo, a conexão caiu.
const HOST_SILENT: Duration = Duration::from_secs(5);
/// Por quanto tempo tentar reconectar antes de desistir.
const RECONNECT_FOR: Duration = Duration::from_secs(60);

/// Faz uma conexão nova (ticket novo, se for pelo servidor, e handshake).
type Reconnect = Box<dyn FnMut() -> anyhow::Result<Session> + Send>;

#[derive(Clone, Copy, clap::ValueEnum)]
enum CodecArg {
    Hevc,
    H264,
}

#[derive(Clone, clap::Args)]
pub struct Args {
    /// Host: nome de um dispositivo da sua conta (com `ponte login`), ou IP /
    /// nome do Tailscale com porta opcional.
    host: String,
    /// Chave pública do host (`ponte key` lá).
    #[arg(long, value_name = "CHAVE")]
    host_key: Option<DevicePubKey>,
    #[arg(long, value_enum, default_value = "hevc")]
    codec: CodecArg,
    /// Bitrate em kbps (0 = automático pela resolução).
    #[arg(long, default_value_t = 0)]
    bitrate: u32,
    #[arg(long, default_value_t = 60)]
    fps: u32,
    /// Porcentagem de paridade FEC por frame.
    #[arg(long, default_value_t = 20)]
    fec: u8,
    #[arg(long, value_enum, default_value = "dmabuf")]
    present: Present,
    /// Encerra depois de N segundos e imprime o resumo.
    #[arg(long)]
    duration: Option<u64>,
    /// Não toca o áudio do host.
    #[arg(long)]
    no_audio: bool,
    /// Só assiste: não manda teclado nem mouse.
    #[arg(long)]
    view_only: bool,
}

fn resolve(host: &str) -> anyhow::Result<SocketAddr> {
    if let Ok(addr) = host.parse::<SocketAddr>() {
        return Ok(addr);
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(SocketAddr::new(ip, ponte_transport::DEFAULT_PORT));
    }
    // Nome (MagicDNS do Tailscale, por exemplo), com ou sem porta.
    let with_port = if host.contains(':') {
        host.to_owned()
    } else {
        format!("{host}:{}", ponte_transport::DEFAULT_PORT)
    };
    with_port.to_socket_addrs()?.next().with_context(|| format!("não resolvi {host}"))
}

/// Para onde conectar e como se autenticar.
struct Target {
    label: String,
    addrs: Vec<SocketAddr>,
    host_key: DevicePubKey,
    ticket: Option<SignedTicket>,
    /// Endereço direto sem --host-key (só funciona no próprio PC).
    direct_without_key: bool,
}

fn resolve_target(args: &Args, keypair: &ponte_crypto::Keypair) -> anyhow::Result<Target> {
    let is_addr = args.host.parse::<SocketAddr>().is_ok() || args.host.parse::<IpAddr>().is_ok();
    if args.host_key.is_none()
        && !is_addr
        && let Some(mut account) = Account::load()?
        && let Some(device) = account.find_device(&args.host)?
    {
        if device.id == account.device_id {
            bail!("{} é este próprio PC", device.name);
        }
        if !device.online {
            bail!("{} está offline (o `ponte host` não está rodando lá)", device.name);
        }
        if !device.mine {
            println!("Pedindo para {} aceitar a conexão…", device.owner);
        }
        let grant = account.request_session(device.id)?;
        tracing::info!(session = %grant.session_id, "sessão autorizada pelo servidor");
        return Ok(Target {
            label: device.name,
            addrs: grant.host_endpoints.iter().map(|e| e.addr).collect(),
            host_key: device.public_key.parse().context("chave do host malformada")?,
            ticket: Some(grant.ticket),
            direct_without_key: false,
        });
    }
    Ok(Target {
        label: args.host.clone(),
        addrs: vec![resolve(&args.host)?],
        // Sem --host-key só dá para conectar no próprio PC (mesma chave).
        host_key: args.host_key.unwrap_or_else(|| keypair.public()),
        ticket: None,
        direct_without_key: args.host_key.is_none(),
    })
}

/// Handshake com o host, tentando cada endereço anunciado.
fn establish(
    target: &Target,
    keypair: &ponte_crypto::Keypair,
    config: StreamConfig,
) -> anyhow::Result<Session> {
    let hello = ControlMsg::Connect { config, ticket: target.ticket.clone() };
    let mut last_err = None;
    let mut connected = None;
    for addr in &target.addrs {
        println!("Conectando a {} ({addr})…", target.label);
        let timeout = Duration::from_secs(if target.addrs.len() > 1 { 3 } else { 5 });
        match Session::connect(*addr, keypair, &target.host_key, hello.clone(), timeout) {
            Ok(c) => {
                connected = Some(c);
                break;
            }
            Err(e) => {
                tracing::debug!(%addr, error = %e, "falhou");
                last_err = Some(e);
            }
        }
    }
    let (session, reply) = match (connected, last_err) {
        (Some(c), _) => c,
        (None, Some(e)) if target.direct_without_key => {
            bail!("{e} (passe --host-key com a chave mostrada por `ponte key` no host)")
        }
        (None, Some(e)) => return Err(e.into()),
        (None, None) => bail!("{} não anunciou nenhum endereço", target.label),
    };
    let ControlMsg::StartStream(accepted) = reply else { bail!("resposta inesperada do host: {reply:?}") };
    tracing::info!(?accepted, "stream aceito");
    Ok(session)
}

pub fn run(args: Args) -> anyhow::Result<()> {
    let keypair = keys::device_keypair()?;
    let target = resolve_target(&args, &keypair)?;
    let codec = match args.codec {
        CodecArg::Hevc => Codec::Hevc,
        CodecArg::H264 => Codec::H264,
    };
    let config = StreamConfig {
        codec,
        width: 0,
        height: 0,
        fps: args.fps,
        bitrate_kbps: args.bitrate,
        fec_percent: args.fec,
    };

    let session = establish(&target, &keypair, config)?;
    println!("Conectado. Esta máquina: {}", keypair.public());
    let stop = Arc::new(AtomicBool::new(false));
    crate::tailnet::watch(session.peer().ip(), stop.clone());
    let reconnect: Reconnect = {
        let (args, secret) = (args.clone(), keypair.secret());
        Box::new(move || {
            let keypair = ponte_crypto::Keypair::from_secret(secret);
            let target = resolve_target(&args, &keypair)?;
            establish(&target, &keypair, config)
        })
    };
    let session = Arc::new(RwLock::new(session));

    let (tx, rx) = crossbeam_channel::bounded::<EncodedFrame>(240);
    let reliable = Arc::new(Mutex::new(ReliableSender::new()));
    let (rumble_tx, rumble_rx) = crossbeam_channel::bounded::<(u8, u16, u16, u32)>(64);
    let net = {
        let (session, stop, reliable) = (session.clone(), stop.clone(), reliable.clone());
        let audio = !args.no_audio;
        std::thread::Builder::new()
            .name("ponte-net".into())
            .spawn(move || network_loop(session, tx, stop, reliable, audio, rumble_tx, reconnect))?
    };

    let opts = WindowOptions {
        title: format!("Ponte — {}", target.label),
        present: args.present,
        duration: args.duration,
        dump_frame: None,
    };
    // Input sai direto da thread da janela: esperar a thread de rede custaria latência.
    let mut send_input = |event: InputEvent| {
        let msg = match event {
            InputEvent::MouseMove { .. } | InputEvent::MouseAbs { .. } | InputEvent::GamepadAxes { .. } => {
                ControlMsg::Pointer(event)
            }
            _ => reliable.lock().expect("mutex").push(event, Instant::now()),
        };
        if let Err(e) = session.read().expect("sessão").send_control(&msg) {
            tracing::debug!(error = %e, "falha ao enviar input");
        }
    };
    if !args.view_only {
        println!(
            "Controle remoto ativo (teclado, mouse e controles). \
             Ctrl+Alt+Shift+M: mouse relativo (jogos). Ctrl+Alt+Shift+Q: sair."
        );
    }
    let on_input: Option<&mut dyn FnMut(InputEvent)> =
        if args.view_only { None } else { Some(&mut send_input) };
    let result = run_window(&opts, codec, rx, on_input, Some(rumble_rx));

    stop.store(true, Ordering::Relaxed);
    let _ =
        session.read().expect("sessão").send_control(&ControlMsg::Bye { reason: "janela fechada".into() });
    match net.join() {
        Ok(Ok(mut summary)) => summary.print(),
        Ok(Err(e)) => tracing::error!(error = format!("{e:#}"), "rede"),
        Err(_) => tracing::error!("thread de rede entrou em pânico"),
    }
    result
}

/// Estimativa da diferença de relógio host − cliente, pelo ping de menor RTT recente.
#[derive(Default)]
struct ClockSync {
    samples: Vec<(u64, i64)>, // (rtt_us, offset_us)
}

impl ClockSync {
    fn add(&mut self, ping_us: u64, peer_us: u64, now_us: u64) {
        let rtt = now_us.saturating_sub(ping_us);
        let offset = peer_us as i64 - (ping_us + now_us) as i64 / 2;
        self.samples.push((rtt, offset));
        if self.samples.len() > 32 {
            self.samples.remove(0);
        }
    }

    fn best(&self) -> Option<(u64, i64)> {
        self.samples.iter().copied().min_by_key(|&(rtt, _)| rtt)
    }

    fn last_rtt_us(&self) -> Option<u64> {
        self.samples.last().map(|&(rtt, _)| rtt)
    }

    /// Converte um carimbo do host para o relógio local (0 = ainda desconhecido).
    fn to_local(&self, host_us: u64) -> u64 {
        self.best().map_or(0, |(_, off)| (host_us as i64 - off).max(1) as u64)
    }
}

#[derive(Default)]
struct Summary {
    frames: u32,
    lost: u32,
    recovered: u32,
    keyframe_requests: u32,
    recovery_ms: Vec<f32>,
}

impl Summary {
    fn print(&mut self) {
        self.recovery_ms.sort_by(f32::total_cmp);
        let p = |q: f32| {
            self.recovery_ms
                .get(((self.recovery_ms.len() as f32 - 1.0) * q).round() as usize)
                .copied()
                .unwrap_or(0.0)
        };
        println!(
            "REDE frames={} perdidos={} recuperados_por_FEC={} pedidos_de_keyframe={} recuperações={} (p50 {:.0} ms, máx {:.0} ms)",
            self.frames,
            self.lost,
            self.recovered,
            self.keyframe_requests,
            self.recovery_ms.len(),
            p(0.5),
            p(1.0),
        );
    }
}

/// Tenta conectar de novo até conseguir, a janela fechar ou passar [`RECONNECT_FOR`].
fn reconnect_loop(reconnect: &mut Reconnect, stop: &AtomicBool) -> anyhow::Result<Option<Session>> {
    println!("Conexão perdida; reconectando…");
    let started = Instant::now();
    let mut last_err = None;
    while started.elapsed() < RECONNECT_FOR {
        if stop.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let attempt = Instant::now();
        match reconnect() {
            Ok(session) => {
                println!("Reconectado.");
                return Ok(Some(session));
            }
            Err(e) => {
                tracing::info!(error = format!("{e:#}"), "reconexão falhou");
                last_err = Some(e);
            }
        }
        // Uma tentativa por ~2 s (o handshake sozinho já espera alguns segundos).
        std::thread::sleep(Duration::from_secs(2).saturating_sub(attempt.elapsed()));
    }
    match last_err {
        Some(e) => Err(e.context("o host parou de responder e não deu para reconectar")),
        None => bail!("o host parou de responder"),
    }
}

fn network_loop(
    shared: Arc<RwLock<Session>>,
    tx: Sender<EncodedFrame>,
    stop: Arc<AtomicBool>,
    reliable: Arc<Mutex<ReliableSender>>,
    audio: bool,
    rumble: Sender<(u8, u16, u16, u32)>,
    mut reconnect: Reconnect,
) -> anyhow::Result<Summary> {
    let mut session = shared.read().expect("sessão").clone();
    let mut player = audio
        .then(|| {
            ponte_audio::AudioPlayer::start().inspect_err(|e| tracing::warn!(error = %e, "sem áudio")).ok()
        })
        .flatten();
    let mut buf = RecvBuf::default();
    let mut reassembler = Reassembler::new(FRAME_TIMEOUT);
    let mut clock = ClockSync::default();
    let mut out = Vec::new();
    let mut summary = Summary::default();
    let mut last_ping = Instant::now() - PING_EVERY;
    let mut last_request: Option<Instant> = None;
    let mut loss_started: Option<Instant> = None;
    let mut window = Instant::now();
    let mut window_lost = 0u32;
    let mut window_requests = 0u32;
    let mut last_seen = Instant::now();
    let started = Instant::now();
    let mut got_video = false;

    while !stop.load(Ordering::Relaxed) {
        if last_ping.elapsed() >= PING_EVERY {
            session.send_control(&ControlMsg::Ping(ponte_telemetry::now_us()))?;
            last_ping = Instant::now();
        }
        if last_seen.elapsed() > HOST_SILENT {
            // Caiu (rede, host reiniciado…): conexão nova, mesma janela.
            let Some(fresh) = reconnect_loop(&mut reconnect, &stop)? else { break };
            *shared.write().expect("sessão") = fresh.clone();
            session = fresh;
            // O host novo começa os inputs do zero.
            *reliable.lock().expect("mutex") = ReliableSender::new();
            reassembler.reset();
            clock = ClockSync::default(); // outro processo no host, outro relógio
            (last_seen, last_request, last_ping) = (Instant::now(), None, Instant::now() - PING_EVERY);
            continue;
        }
        if !got_video && started.elapsed() > Duration::from_secs(2) {
            println!(
                "Aguardando o vídeo do host… Na primeira vez, alguém precisa aceitar o diálogo de \
                 compartilhamento de tela/controle no PC host."
            );
            got_video = true; // avisa uma vez só
        }

        let now = Instant::now();
        match session.recv(&mut buf, Duration::from_millis(5))? {
            Some(Incoming::Media(h, payload)) => {
                last_seen = now;
                match h.kind {
                    MediaKind::Video => reassembler.push(&h, payload, now, &mut out),
                    MediaKind::Audio => {
                        if let Some(p) = &mut player {
                            p.push(h.frame_id, payload);
                        }
                    }
                }
            }
            Some(Incoming::Control(msg)) => {
                last_seen = now;
                match msg {
                    ControlMsg::Pong { ping_us, peer_us } => {
                        clock.add(ping_us, peer_us, ponte_telemetry::now_us())
                    }
                    ControlMsg::InputAck(seq) => reliable.lock().expect("mutex").ack(seq),
                    ControlMsg::Rumble { pad, low, high, duration_ms } => {
                        let _ = rumble.try_send((pad, low, high, duration_ms));
                    }
                    ControlMsg::Bye { reason } => {
                        println!("O host encerrou: {reason}");
                        break;
                    }
                    other => tracing::debug!(?other, "mensagem ignorada"),
                }
            }
            Some(Incoming::Handshake { .. }) | None => {}
        }
        reassembler.poll(Instant::now(), &mut out);

        for o in out.drain(..) {
            match o {
                Output::Lost { frames } => {
                    window_lost += frames;
                    loss_started.get_or_insert_with(Instant::now);
                }
                Output::Frame(f) => {
                    got_video = true;
                    if f.keyframe
                        && let Some(t) = loss_started.take()
                    {
                        summary.recovery_ms.push(t.elapsed().as_secs_f32() * 1000.0);
                    }
                    let frame = EncodedFrame {
                        data: f.data,
                        keyframe: f.keyframe,
                        pts_us: clock.to_local(f.pts_us),
                        encode_us: f.encode_us,
                        upload_us: f.upload_us,
                    };
                    if tx.send(frame).is_err() {
                        return Ok(summary); // a janela fechou
                    }
                }
            }
        }

        // Input não confirmado: reenvia depois de ~1,5 RTT.
        let rto =
            Duration::from_micros(clock.last_rtt_us().unwrap_or(20_000) * 3 / 2) + Duration::from_millis(5);
        let resend = reliable.lock().expect("mutex").retransmit(Instant::now(), rto);
        if let Some(msg) = resend {
            session.send_control(&msg)?;
        }

        // Pede keyframe enquanto estiver esperando um (no início e depois de perdas).
        if reassembler.needs_keyframe() {
            let retry = KEYFRAME_RETRY + Duration::from_micros(clock.last_rtt_us().unwrap_or(20_000));
            if last_request.is_none_or(|t| t.elapsed() >= retry) {
                session.send_control(&ControlMsg::RequestKeyframe)?;
                last_request = Some(Instant::now());
                summary.keyframe_requests += 1;
                window_requests += 1;
            }
        }

        if window.elapsed() >= Duration::from_secs(1) {
            let s = reassembler.stats();
            tracing::info!(
                rtt_ms = format!("{:.1}", clock.last_rtt_us().unwrap_or(0) as f64 / 1000.0),
                frames = s.frames - summary.frames,
                fec = s.recovered - summary.recovered,
                perdidos = window_lost,
                pedidos_keyframe = window_requests,
                "rede"
            );
            if let Some(p) = &player {
                let a = p.stats();
                tracing::info!(
                    fila_ms = format!("{:.0}", a.queued_ms),
                    perdidos = a.lost,
                    falhas = a.underruns,
                    descartado_ms = a.dropped_ms,
                    "áudio"
                );
            }
            // O host usa isto para ajustar o bitrate (controle de congestionamento).
            session.send_control(&ControlMsg::Stats(ReceiverStats {
                frames_received: s.frames - summary.frames,
                frames_lost: window_lost,
                shards_recovered_by_fec: s.recovered - summary.recovered,
                rtt_us: clock.last_rtt_us().unwrap_or(0).min(u32::MAX as u64) as u32,
                decode_us_p50: 0,
            }))?;
            (summary.frames, summary.lost, summary.recovered) = (s.frames, s.lost, s.recovered);
            (window, window_lost, window_requests) = (Instant::now(), 0, 0);
        }
    }
    let s = reassembler.stats();
    (summary.frames, summary.lost, summary.recovered) = (s.frames, s.lost, s.recovered);
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_adds_default_port() {
        assert_eq!(resolve("127.0.0.1").unwrap().port(), ponte_transport::DEFAULT_PORT);
        assert_eq!(resolve("127.0.0.1:9000").unwrap().port(), 9000);
        assert_eq!(resolve("::1").unwrap().port(), ponte_transport::DEFAULT_PORT);
        assert_eq!(resolve("[::1]:9000").unwrap().port(), 9000);
    }

    #[test]
    fn clock_offset_uses_lowest_rtt() {
        let mut c = ClockSync::default();
        // host adiantado 1 s; um ping lento e assimétrico e um rápido
        c.add(1_000, 1_000_000 + 9_000, 11_000);
        c.add(20_000, 1_000_000 + 20_500, 21_000);
        let (rtt, off) = c.best().unwrap();
        assert_eq!(rtt, 1_000);
        assert_eq!(off, 1_000_000);
        assert_eq!(c.to_local(1_050_000), 50_000);
    }
}
