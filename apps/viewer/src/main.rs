//! ponte-viewer — janela do stream.
//!
//! Modo `--loopback`, que captura, codifica, decodifica e exibe no
//! mesmo PC, medindo a latência de cada etapa. Pela rede: `ponte connect`.

use std::path::PathBuf;

use anyhow::{Context, bail};
use clap::{Parser, ValueEnum};
use ponte_capture::Capture;
use ponte_codec::{EncodedFrame, low_latency_config, open_best_encoder};
use ponte_protocol::control::Codec;
use ponte_viewer::{Present, WindowOptions, run_window};

#[derive(Clone, Copy, ValueEnum)]
enum Source {
    /// Tela real via portal ScreenCast (abre o diálogo de seleção na 1ª vez).
    Portal,
    /// Padrão sintético (sem diálogo).
    Test,
}

#[derive(Clone, Copy, ValueEnum)]
enum CodecArg {
    Hevc,
    H264,
}

#[derive(Parser)]
#[command(about = "Janela de stream do Ponte (Fase 1: loopback local)")]
struct Args {
    /// Captura → encode → decode → tela no mesmo processo.
    #[arg(long)]
    loopback: bool,
    #[arg(long, value_enum, default_value = "portal")]
    source: Source,
    #[arg(long, value_enum, default_value = "hevc")]
    codec: CodecArg,
    /// Bitrate em kbps (padrão: ~0,1 bit/pixel/frame).
    #[arg(long)]
    bitrate: Option<u32>,
    /// Resolução de saída do encoder (0 = da fonte); também o tamanho do padrão de teste.
    #[arg(long, default_value_t = 0)]
    width: u32,
    #[arg(long, default_value_t = 0)]
    height: u32,
    #[arg(long, default_value_t = 60)]
    fps: u32,
    /// Encerra sozinho depois de N segundos e imprime o resumo.
    #[arg(long)]
    duration: Option<u64>,
    /// Desenhar o cursor no vídeo (portal).
    #[arg(long)]
    cursor: bool,
    /// Como o frame decodificado chega à tela.
    #[arg(long, value_enum, default_value = "dmabuf")]
    present: Present,
    /// Salva o 30º frame decodificado como PPM (requer `--present cpu`).
    #[arg(long)]
    dump_frame: Option<PathBuf>,
}

fn open_capture(args: &Args, force_shm: bool) -> anyhow::Result<Capture> {
    Ok(match args.source {
        Source::Test => {
            let (w, h) = match (args.width, args.height) {
                (0, _) | (_, 0) => (1920, 1080),
                d => d,
            };
            Capture::test_pattern(w, h, args.fps)
        }
        Source::Portal => {
            Capture::portal_persistent(args.cursor, force_shm, false).context("abrir captura pelo portal")?
        }
    })
}

fn main() -> anyhow::Result<()> {
    ponte_telemetry::init("ponte-viewer");
    let args = Args::parse();
    if !args.loopback {
        bail!("use --loopback; para conectar a outro PC, `ponte connect`");
    }
    let codec = match args.codec {
        CodecArg::Hevc => Codec::Hevc,
        CodecArg::H264 => Codec::H264,
    };

    let mut config = low_latency_config(codec, args.width, args.height, args.fps);
    if let Some(kbps) = args.bitrate {
        config.bitrate_kbps = kbps;
    }
    // O encoder decide se a captura pode entregar dmabuf (VAAPI) ou precisa de SHM (NVENC).
    let mut enc = open_best_encoder(config)?;
    tracing::info!(backend = ?enc.backend(), "encoder escolhido");
    let capture = open_capture(&args, !enc.accepts_dmabuf())?;
    let frames = capture.frames().clone();

    // Thread de encode: captura → GPU → pacotes.
    let (pkt_tx, pkt_rx) = crossbeam_channel::unbounded::<EncodedFrame>();
    let encode_thread = std::thread::Builder::new().name("ponte-encode".into()).spawn(move || {
        while let Ok(frame) = frames.recv() {
            match enc.encode(frame) {
                Ok(Some(pkt)) => {
                    if pkt_tx.send(pkt).is_err() {
                        return;
                    }
                }
                Ok(None) => {}
                Err(e) => return tracing::error!(error = %e, "encode"),
            }
        }
    })?;

    let opts = WindowOptions {
        title: "Ponte — loopback".into(),
        present: args.present,
        duration: args.duration,
        dump_frame: args.dump_frame.clone(),
    };
    run_window(&opts, codec, pkt_rx, None, None)?;

    drop(capture); // fecha captura → a thread de encode termina
    let _ = encode_thread.join();
    Ok(())
}
