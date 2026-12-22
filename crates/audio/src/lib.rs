//! Áudio do host para o cliente: PipeWire → Opus (frames de 5 ms) → rede →
//! Opus → PipeWire, com um jitter buffer curto no cliente.
//!
//! - Host ([`AudioCapture`]): grava o monitor da saída padrão (o que está
//!   tocando) em F32 48 kHz estéreo e codifica cada 5 ms num pacote Opus
//!   (modo CELT de baixo atraso; o FEC embutido do Opus é do SILK e não existe
//!   com frames de 5 ms).
//! - Cliente ([`AudioPlayer`]): decodifica, cobre pacote perdido com a
//!   ocultação de perda (PLC) do Opus e toca mantendo ~10–40 ms na fila. Se a
//!   fila cresce (relógios dos dois PCs não batem), descarta o excesso.

mod jitter;
mod opus;

use std::{
    sync::{Arc, Mutex},
    thread::JoinHandle,
};

use crossbeam_channel::{Receiver, Sender};
use pipewire as pw;
use pw::{properties::properties, spa};

pub use jitter::{JitterBuffer, JitterStats};

pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: usize = 2;
/// 5 ms por canal.
pub const FRAME_SAMPLES: usize = SAMPLE_RATE as usize / 200;
pub const FRAME_US: u32 = 5_000;
const BITRATE: i32 = 160_000;

#[derive(Debug, thiserror::Error)]
pub enum AudioError {
    #[error("pipewire: {0}")]
    PipeWire(String),
    #[error(transparent)]
    Opus(#[from] opus::OpusError),
    #[error("a thread de áudio terminou antes de iniciar")]
    ThreadDied,
}

/// Um pacote Opus de 5 ms.
#[derive(Debug, Clone)]
pub struct AudioPacket {
    pub seq: u32,
    pub pts_us: u64,
    pub data: Vec<u8>,
}

fn format_pod() -> Vec<u8> {
    let mut info = spa::param::audio::AudioInfoRaw::new();
    info.set_format(spa::param::audio::AudioFormat::F32LE);
    info.set_rate(SAMPLE_RATE);
    info.set_channels(CHANNELS as u32);
    let mut position = [0; spa::sys::SPA_AUDIO_MAX_CHANNELS as usize];
    position[0] = spa::sys::SPA_AUDIO_CHANNEL_FL;
    position[1] = spa::sys::SPA_AUDIO_CHANNEL_FR;
    info.set_position(position);
    let obj = spa::pod::Object {
        type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
        id: spa::param::ParamType::EnumFormat.as_raw(),
        properties: info.into(),
    };
    spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(obj),
    )
    .expect("serializar formato de áudio")
    .0
    .into_inner()
}

/// Thread com main loop do PipeWire; para ao dropar.
struct PwThread {
    quit: pw::channel::Sender<()>,
    thread: Option<JoinHandle<()>>,
}

impl PwThread {
    /// Roda `body` numa thread nova com uma conexão ao PipeWire. O `body` cria
    /// o stream e chama `run`, que avisa que está pronto e roda o main loop até
    /// o drop do `PwThread`.
    fn spawn(
        name: &str,
        body: impl FnOnce(&pw::core::CoreRc, &mut dyn FnMut()) -> Result<(), AudioError> + Send + 'static,
    ) -> Result<Self, AudioError> {
        let (quit_tx, quit_rx) = pw::channel::channel::<()>();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), AudioError>>();
        let thread = std::thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                let pw_err = |e: pw::Error| AudioError::PipeWire(e.to_string());
                let result = (|| -> Result<(), AudioError> {
                    pw::init();
                    let mainloop = pw::main_loop::MainLoopRc::new(None).map_err(pw_err)?;
                    // Sem module-rt: com o rtkit, o PipeWire põe uma thread nossa em tempo
                    // real, e o processo herda um RLIMIT_RTTIME que o kernel aplica com
                    // SIGKILL (visto no KDE/CachyOS com rtkit 0.14). Os buffers de 5 ms não
                    // precisam de prioridade de tempo real.
                    let context =
                        pw::context::ContextRc::new(&mainloop, Some(properties! { "module.rt" => "false" }))
                            .map_err(pw_err)?;
                    let core = context.connect_rc(None).map_err(pw_err)?;
                    let _quit = quit_rx.attach(mainloop.loop_(), {
                        let mainloop = mainloop.clone();
                        move |()| mainloop.quit()
                    });
                    let ready = ready_tx.clone();
                    body(&core, &mut || {
                        let _ = ready.send(Ok(()));
                        mainloop.run();
                    })
                })();
                if let Err(e) = result {
                    let _ = ready_tx.send(Err(e));
                }
            })
            .map_err(|e| AudioError::PipeWire(e.to_string()))?;
        ready_rx.recv().map_err(|_| AudioError::ThreadDied)??;
        Ok(Self { quit: quit_tx, thread: Some(thread) })
    }
}

impl Drop for PwThread {
    fn drop(&mut self) {
        let _ = self.quit.send(());
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Captura do áudio do sistema (monitor da saída padrão) já em pacotes Opus.
pub struct AudioCapture {
    rx: Receiver<AudioPacket>,
    _thread: PwThread,
}

impl AudioCapture {
    pub fn start() -> Result<Self, AudioError> {
        let (tx, rx) = crossbeam_channel::bounded::<AudioPacket>(256);
        let thread = PwThread::spawn("ponte-audio-in", move |core, run| capture_stream(core, tx, run))?;
        Ok(Self { rx, _thread: thread })
    }

    pub fn packets(&self) -> &Receiver<AudioPacket> {
        &self.rx
    }
}

struct Encoding {
    encoder: opus::Encoder,
    pending: Vec<f32>,
    seq: u32,
    out: [u8; 1500],
}

fn capture_stream(
    core: &pw::core::CoreRc,
    tx: Sender<AudioPacket>,
    run: &mut dyn FnMut(),
) -> Result<(), AudioError> {
    let pw_err = |e: pw::Error| AudioError::PipeWire(e.to_string());
    let encoder = opus::Encoder::new(SAMPLE_RATE, CHANNELS, BITRATE)?;

    let stream = pw::stream::StreamBox::new(
        core,
        "ponte-audio-capture",
        properties! {
            *pw::keys::MEDIA_TYPE => "Audio",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Music",
            // Grava o que está tocando (monitor da saída padrão), não o microfone.
            *pw::keys::STREAM_CAPTURE_SINK => "true",
            *pw::keys::NODE_LATENCY => "240/48000",
            *pw::keys::NODE_NAME => "ponte-audio-capture",
        },
    )
    .map_err(pw_err)?;
    let state = Encoding { encoder, pending: Vec::with_capacity(4096), seq: 0, out: [0; 1500] };
    let listener = stream
        .add_local_listener_with_user_data(state)
        .process(move |stream, st| {
            let Some(mut buffer) = stream.dequeue_buffer() else { return };
            let data = &mut buffer.datas_mut()[0];
            let (offset, size) = (data.chunk().offset() as usize, data.chunk().size() as usize);
            let Some(bytes) = data.data().and_then(|b| b.get(offset..offset + size)) else { return };
            st.pending.extend(bytes.as_chunks::<4>().0.iter().map(|c| f32::from_le_bytes(*c)));
            let frame = FRAME_SAMPLES * CHANNELS;
            let now = ponte_telemetry::now_us();
            while st.pending.len() >= frame {
                // Carimbo aproximado do início deste frame.
                let queued_us = (st.pending.len() / CHANNELS) as u64 * 1_000_000 / SAMPLE_RATE as u64;
                let pts_us = now.saturating_sub(queued_us);
                match st.encoder.encode(&st.pending[..frame], &mut st.out) {
                    Ok(n) => {
                        let packet = AudioPacket { seq: st.seq, pts_us, data: st.out[..n].to_vec() };
                        if tx.try_send(packet).is_err() {
                            tracing::debug!("fila de áudio cheia; pacote descartado");
                        }
                    }
                    Err(e) => tracing::warn!(error = %e, "opus encode"),
                }
                st.seq = st.seq.wrapping_add(1);
                st.pending.drain(..frame);
            }
        })
        .register()
        .map_err(pw_err)?;

    let pod = format_pod();
    let mut params = [spa::pod::Pod::from_bytes(&pod).expect("pod válido")];
    stream
        .connect(
            spa::utils::Direction::Input,
            None,
            pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
            &mut params,
        )
        .map_err(pw_err)?;
    tracing::info!("captura de áudio iniciada (monitor da saída padrão)");
    run();
    drop(listener);
    Ok(())
}

/// Decodifica pacotes Opus e toca na saída padrão.
pub struct AudioPlayer {
    decoder: opus::Decoder,
    jitter: Arc<Mutex<JitterBuffer>>,
    last_seq: Option<u32>,
    scratch: Vec<f32>,
    _thread: PwThread,
}

impl AudioPlayer {
    pub fn start() -> Result<Self, AudioError> {
        let jitter = Arc::new(Mutex::new(JitterBuffer::new()));
        let thread = PwThread::spawn("ponte-audio-out", {
            let jitter = jitter.clone();
            move |core, run| playback_stream(core, jitter, run)
        })?;
        Ok(Self {
            decoder: opus::Decoder::new(SAMPLE_RATE, CHANNELS)?,
            jitter,
            last_seq: None,
            scratch: vec![0.0; FRAME_SAMPLES * CHANNELS * 24], // até 120 ms por pacote
            _thread: thread,
        })
    }

    /// Recebe um pacote da rede (pode chegar fora de ordem ou faltar).
    pub fn push(&mut self, seq: u32, data: &[u8]) {
        let gap = match self.last_seq {
            Some(last) => seq.wrapping_sub(last) as i32,
            None => 1,
        };
        if gap <= 0 {
            return; // atrasado ou repetido: o buraco já foi coberto pelo PLC
        }
        let mut samples = Vec::new();
        if gap > 1 {
            let lost = (gap - 1) as u32;
            self.jitter.lock().expect("mutex").count_lost(lost);
            // Até 20 ms faltando: o PLC do Opus disfarça. Mais que isso, só retoma.
            if lost <= 4 {
                for _ in 0..lost {
                    samples.extend(self.decode(&[]));
                }
            }
        }
        samples.extend(self.decode(data));
        self.last_seq = Some(seq);
        self.jitter.lock().expect("mutex").push(&samples);
    }

    fn decode(&mut self, data: &[u8]) -> Vec<f32> {
        // No PLC, o tamanho pedido define quanto áudio é gerado: 5 ms.
        let want = if data.is_empty() { FRAME_SAMPLES * CHANNELS } else { self.scratch.len() };
        match self.decoder.decode(data, &mut self.scratch[..want]) {
            Ok(n) => self.scratch[..n * CHANNELS].to_vec(),
            Err(e) => {
                tracing::debug!(error = %e, "opus decode");
                Vec::new()
            }
        }
    }

    pub fn stats(&self) -> JitterStats {
        self.jitter.lock().expect("mutex").stats()
    }
}

fn playback_stream(
    core: &pw::core::CoreRc,
    jitter: Arc<Mutex<JitterBuffer>>,
    run: &mut dyn FnMut(),
) -> Result<(), AudioError> {
    let pw_err = |e: pw::Error| AudioError::PipeWire(e.to_string());
    let stream = pw::stream::StreamBox::new(
        core,
        "ponte-audio",
        properties! {
            *pw::keys::MEDIA_TYPE => "Audio",
            *pw::keys::MEDIA_CATEGORY => "Playback",
            *pw::keys::MEDIA_ROLE => "Game",
            *pw::keys::NODE_LATENCY => "240/48000",
            *pw::keys::NODE_NAME => "ponte-audio",
            *pw::keys::APP_NAME => "Ponte",
        },
    )
    .map_err(pw_err)?;
    let listener = stream
        .add_local_listener_with_user_data(())
        .process(move |stream, _| {
            let Some(mut buffer) = stream.dequeue_buffer() else { return };
            let requested = buffer.requested() as usize;
            let data = &mut buffer.datas_mut()[0];
            let stride = CHANNELS * 4;
            let Some(bytes) = data.data() else { return };
            let max_frames = bytes.len() / stride;
            let frames =
                if requested > 0 { requested.min(max_frames) } else { FRAME_SAMPLES.min(max_frames) };
            let out = &mut bytes[..frames * stride];
            jitter.lock().expect("mutex").pop_into(out);
            let chunk = data.chunk_mut();
            *chunk.offset_mut() = 0;
            *chunk.stride_mut() = stride as i32;
            *chunk.size_mut() = (frames * stride) as u32;
        })
        .register()
        .map_err(pw_err)?;

    let pod = format_pod();
    let mut params = [spa::pod::Pod::from_bytes(&pod).expect("pod válido")];
    stream
        .connect(
            spa::utils::Direction::Output,
            None,
            pw::stream::StreamFlags::AUTOCONNECT
                | pw::stream::StreamFlags::MAP_BUFFERS
                | pw::stream::StreamFlags::RT_PROCESS,
            &mut params,
        )
        .map_err(pw_err)?;
    tracing::info!("reprodução de áudio iniciada");
    run();
    drop(listener);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opus_round_trip_and_plc() {
        let mut enc = opus::Encoder::new(SAMPLE_RATE, CHANNELS, BITRATE).unwrap();
        let mut dec = opus::Decoder::new(SAMPLE_RATE, CHANNELS).unwrap();
        let tone = |i: usize| ((i as f32) * 440.0 * std::f32::consts::TAU / SAMPLE_RATE as f32).sin() * 0.5;
        let mut packets = Vec::new();
        for f in 0..20 {
            let pcm: Vec<f32> = (0..FRAME_SAMPLES).flat_map(|i| [tone(f * FRAME_SAMPLES + i); 2]).collect();
            let mut out = [0u8; 1500];
            let n = enc.encode(&pcm, &mut out).unwrap();
            assert!(n > 0 && n < 400, "pacote de {n} bytes");
            packets.push(out[..n].to_vec());
        }
        let energy = |pcm: &[f32]| pcm.iter().map(|s| s * s).sum::<f32>() / pcm.len() as f32;
        let mut pcm = vec![0f32; FRAME_SAMPLES * CHANNELS];
        for p in &packets[..10] {
            assert_eq!(dec.decode(p, &mut pcm).unwrap(), FRAME_SAMPLES);
        }
        assert!(energy(&pcm) > 0.05, "o tom sumiu ({})", energy(&pcm));
        // pacote 10 perdido: o PLC continua o tom em vez de silêncio
        assert_eq!(dec.decode(&[], &mut pcm).unwrap(), FRAME_SAMPLES);
        assert!(energy(&pcm) > 0.01, "PLC gerou silêncio ({})", energy(&pcm));
        assert_eq!(dec.decode(&packets[11], &mut pcm).unwrap(), FRAME_SAMPLES);
    }

    /// PipeWire de verdade: captura 1 s do monitor e toca 0,5 s de silêncio.
    /// `cargo test -p ponte-audio -- --ignored`
    #[test]
    #[ignore = "precisa de PipeWire rodando"]
    fn pipewire_capture_and_silent_playback() {
        let cap = AudioCapture::start().unwrap();
        let t0 = std::time::Instant::now();
        let mut n = 0;
        while t0.elapsed() < std::time::Duration::from_secs(1) {
            if cap.packets().recv_timeout(std::time::Duration::from_millis(50)).is_ok() {
                n += 1;
            }
        }
        eprintln!("pacotes capturados em 1 s: {n} (esperado ~200 se algo estiver tocando)");

        let mut player = AudioPlayer::start().unwrap();
        let mut enc = opus::Encoder::new(SAMPLE_RATE, CHANNELS, BITRATE).unwrap();
        let silence = vec![0f32; FRAME_SAMPLES * CHANNELS];
        let mut buf = [0u8; 1500];
        for seq in 0..100u32 {
            if seq == 50 {
                continue; // um perdido, coberto pelo PLC
            }
            let len = enc.encode(&silence, &mut buf).unwrap();
            player.push(seq, &buf[..len]);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let s = player.stats();
        eprintln!("reprodução: {s:?}");
        assert_eq!(s.lost, 1);
        assert!(s.queued_ms <= crate::jitter::MAX_MS as f32);
    }
}
