//! Janela de stream do Ponte: decode VAAPI + apresentação OpenGL ES (dmabuf → EGL).
//!
//! Usada pelo `ponte-viewer --loopback` e pelo `ponte connect`.

pub mod gamepads;
pub mod gl;
pub mod input;
pub mod stats;

use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

use crossbeam_channel::RecvTimeoutError;
use ponte_codec::{DecodeOutput, EncodedFrame, open_decoder};
use ponte_protocol::control::{Codec, InputEvent};
use sdl3::{
    event::Event,
    keyboard::Keycode,
    video::{GLProfile, SwapInterval},
};

/// Como o frame decodificado chega à tela.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, clap::ValueEnum)]
pub enum Present {
    /// Importa a superfície decodificada via EGL, sem cópia.
    #[default]
    Dmabuf,
    /// Copia NV12 para a CPU e sobe para a GPU (compatibilidade/diagnóstico).
    Cpu,
}

#[derive(Debug, Clone, Default)]
pub struct WindowOptions {
    pub title: String,
    pub present: Present,
    /// Fecha sozinho depois de N segundos.
    pub duration: Option<u64>,
    /// Salva o 30º frame como PPM (só com [`Present::Cpu`]).
    pub dump_frame: Option<PathBuf>,
}

/// Abre a janela e exibe os frames que chegarem por `packets` até o usuário fechar,
/// o tempo acabar ou o canal ser fechado. `pts_us == 0` = latência desconhecida.
/// Com `on_input`, teclado, mouse e controles da janela são capturados e
/// entregues a ele. Pedidos de vibração chegam por `rumble`
/// (controle, motor grave, motor agudo, duração em ms).
pub fn run_window(
    args: &WindowOptions,
    codec: Codec,
    packets: crossbeam_channel::Receiver<EncodedFrame>,
    mut on_input: Option<&mut dyn FnMut(InputEvent)>,
    rumble: Option<crossbeam_channel::Receiver<(u8, u16, u16, u32)>>,
) -> anyhow::Result<()> {
    let sdl = sdl3::init()?;
    let video = sdl.video()?;
    {
        let attr = video.gl_attr();
        attr.set_context_profile(GLProfile::GLES);
        attr.set_context_version(3, 0);
        attr.set_double_buffer(true);
    }
    let mut window =
        video.window(&args.title, 1280, 720).resizable().high_pixel_density().opengl().build()?;
    let _gl_context = window.gl_create_context()?;
    // Sem vsync: apresenta assim que o frame chega (o compositor ainda sincroniza).
    if let Err(e) = video.gl_set_swap_interval(SwapInterval::Immediate) {
        tracing::warn!(error = %e, "não deu para desligar o vsync");
    }
    let mut renderer = gl::Renderer::new(&video, matches!(args.present, Present::Dmabuf))?;
    let mut decoder = open_decoder(codec, renderer.uses_dmabuf())?;
    tracing::info!(backend = ?decoder.backend(), output = ?decoder.output(), "apresentação");

    let mut events = sdl.event_pump()?;
    let mut stats = stats::Stats::new();
    let mut frames_shown = 0u32;
    let deadline = args.duration.map(|s| Instant::now() + Duration::from_secs(s));

    let mut capture = input::InputCapture::default();
    let mut pads = if on_input.is_some() {
        sdl.gamepad()
            .inspect_err(|e| tracing::warn!(error = %e, "sem suporte a controles"))
            .ok()
            .map(gamepads::Gamepads::new)
    } else {
        None
    };
    // Tamanho do último frame, para mapear o mouse para dentro do vídeo.
    let mut video_size = (0u32, 0u32);
    // Com controle remoto, acordar mais vezes: cada ms aqui é latência de input.
    let poll = Duration::from_millis(if on_input.is_some() { 1 } else { 4 });

    'main: loop {
        for event in events.poll_iter() {
            if let Event::Quit { .. } = event {
                break 'main;
            }
            let Some(emit) = on_input.as_deref_mut() else {
                if let Event::KeyDown { keycode: Some(Keycode::Escape), .. } = event {
                    break 'main;
                }
                continue;
            };
            let to_video = |x: f32, y: f32| {
                let (lw, _) = window.size();
                let (pw, ph) = window.size_in_pixels();
                let scale = pw as f32 / lw.max(1) as f32;
                let (rx, ry, rw, rh) = gl::letterbox(video_size.0.max(1), video_size.1.max(1), pw, ph);
                let nx = (x * scale - rx as f32) / rw.max(1) as f32;
                let ny = (y * scale - ry as f32) / rh.max(1) as f32;
                ((0.0..=1.0).contains(&nx) && (0.0..=1.0).contains(&ny)).then_some((nx, ny))
            };
            if let Some(p) = &mut pads
                && p.handle(&event, emit)
            {
                continue;
            }
            match capture.handle(&event, to_video, emit) {
                input::Action::None => {}
                input::Action::Quit => break 'main,
                input::Action::ToggleRelative => {
                    let on = !capture.relative();
                    capture.set_relative(on);
                    sdl.mouse().set_relative_mouse_mode(&window, on);
                    window.set_keyboard_grab(on);
                    tracing::info!(relativo = on, "modo do mouse");
                }
            }
        }
        if let Some(emit) = on_input.as_deref_mut() {
            capture.flush_pointer(emit);
            if let Some(p) = &mut pads {
                p.flush(emit);
            }
        }
        if let (Some(p), Some(rx)) = (&mut pads, &rumble) {
            for (pad, low, high, ms) in rx.try_iter() {
                p.rumble(pad, low, high, ms);
            }
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            break;
        }

        // Espera um pacote (até 4 ms para continuar tratando eventos) e drena o resto:
        // todos precisam ser decodificados, mas só o último é exibido.
        let first = match packets.recv_timeout(poll) {
            Ok(p) => p,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        let mut latest = None;
        for pkt in std::iter::once(first).chain(packets.try_iter()) {
            stats.on_packet(pkt.data.len(), pkt.keyframe, pkt.encode_us, pkt.upload_us);
            if let Some(frame) = decoder.decode(&pkt)? {
                stats.on_decoded(frame.decode_us, frame.download_us);
                latest = Some(frame);
            }
        }
        let Some(frame) = latest else { continue };
        video_size = (frame.width, frame.height);
        frames_shown += 1;
        if frames_shown == 30
            && let Some(path) = &args.dump_frame
        {
            frame.write_ppm(path)?;
            tracing::info!(path = %path.display(), "frame salvo");
        }

        let (ow, oh) = window.size_in_pixels();
        if let Err(e) = renderer.draw(&frame, ow, oh) {
            if decoder.output() != DecodeOutput::DmaBuf {
                return Err(e);
            }
            // Driver que exporta mas não importa (ex.: NVIDIA via VAAPI): cai para a CPU.
            tracing::warn!(error = format!("{e:#}"), "importação dmabuf falhou; passando a copiar pela CPU");
            decoder.set_output(DecodeOutput::Cpu);
            continue;
        }
        window.gl_swap_window();
        if frame.pts_us != 0 {
            stats.on_presented(ponte_telemetry::now_us().saturating_sub(frame.pts_us) as u32);
        } else {
            stats.on_shown();
        }
        drop(frame); // devolve a superfície ao decoder

        if let Some(s) = stats.tick() {
            let [l1, l2, l3] = s.lines();
            let _ = window.set_title(&format!("{} — {l1} | {l2} | {l3}", args.title));
            tracing::info!(
                fps = format!("{:.0}", s.fps),
                lat_p50_ms = format!("{:.1}", s.latency_p50_ms),
                lat_p95_ms = format!("{:.1}", s.latency_p95_ms),
                enc_ms = format!("{:.1}", s.encode_ms),
                upload_ms = format!("{:.1}", s.upload_ms),
                dec_ms = format!("{:.1}", s.decode_ms),
                download_ms = format!("{:.1}", s.download_ms),
                mbps = format!("{:.1}", s.mbps),
                "stats"
            );
        }
    }

    if let Some(emit) = on_input {
        capture.release_all(emit);
        if let Some(p) = &mut pads {
            p.disconnect_all(emit);
        }
    }
    let mut all = std::mem::take(&mut stats.all_latency_us);
    println!(
        "RESUMO frames={} latência captura→tela: p50 {:.1} ms, p95 {:.1} ms, p99 {:.1} ms",
        all.len(),
        stats::percentile(&mut all, 0.50),
        stats::percentile(&mut all, 0.95),
        stats::percentile(&mut all, 0.99),
    );
    Ok(())
}
