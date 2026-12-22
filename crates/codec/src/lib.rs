//! Encode/decode na GPU.
//!
//! Fase 1: VAAPI (AMD/Intel) via FFmpeg — upload do frame RGB para a GPU,
//! conversão para NV12 no hardware de vídeo (`scale_vaapi`) e encode sem
//! B-frames, com keyframe sob demanda.
//! Fase 4: NVENC/NVDEC atrás das mesmas traits.

// FFI com o FFmpeg: os blocos `unsafe` ficam confinados a `ffi` e `vaapi`.
#![allow(unsafe_code)]

mod decoder;
mod ffi;
mod nvenc;
mod vaapi;

use ponte_capture::CapturedFrame;
use ponte_protocol::control::{Codec, StreamConfig};

pub use decoder::{DecodeOutput, HwDecoder};
pub use nvenc::NvencEncoder;
pub use vaapi::VaapiEncoder;

/// Um frame codificado (Annex B, parâmetros in-band nos keyframes).
#[derive(Debug, Clone)]
pub struct EncodedFrame {
    pub data: Vec<u8>,
    pub keyframe: bool,
    pub pts_us: u64,
    /// Tempo total no host (upload + conversão + codificação), em µs.
    pub encode_us: u32,
    /// Parte de `encode_us` gasta subindo o frame e convertendo para NV12.
    pub upload_us: u32,
}

/// Frame decodificado em NV12: na CPU ou exportado como dmabuf (na GPU).
pub struct DecodedFrame {
    pub width: u32,
    pub height: u32,
    pub pts_us: u64,
    /// Tempo total (decode + download da GPU), em µs.
    pub decode_us: u32,
    /// Parte de `decode_us` gasta copiando para a CPU ou exportando o dmabuf.
    pub download_us: u32,
    data: DecodedData,
}

enum DecodedData {
    /// NV12 na memória da CPU.
    Cpu(ffi::Frame),
    /// Frame DRM PRIME mapeado da superfície VAAPI (mantém a superfície viva).
    DmaBuf(ffi::Frame),
}

/// Um plano NV12 exportado como dmabuf, pronto para `EGL_EXT_image_dma_buf_import`.
#[derive(Debug, Clone, Copy)]
pub struct DmaBufPlane {
    pub fd: i32,
    pub offset: u32,
    pub pitch: u32,
    pub modifier: u64,
    /// `R8` para Y, `GR88` para UV.
    pub fourcc: u32,
    pub width: u32,
    pub height: u32,
}

impl DecodedFrame {
    /// Plano Y (`0`) ou UV intercalado (`1`) e seu pitch em bytes — só na CPU.
    pub fn plane(&self, index: usize) -> Option<(&[u8], usize)> {
        match &self.data {
            DecodedData::Cpu(f) => Some(f.plane(index, self.height)),
            DecodedData::DmaBuf(_) => None,
        }
    }

    /// Planos Y e UV como dmabuf — só na saída [`DecodeOutput::DmaBuf`].
    /// Os fds valem enquanto este frame existir.
    pub fn dmabuf_planes(&self) -> Option<[DmaBufPlane; 2]> {
        let DecodedData::DmaBuf(f) = &self.data else { return None };
        // SAFETY: frame DRM PRIME: data[0] aponta para um AVDRMFrameDescriptor.
        let desc = unsafe { &*((*f.0).data[0] as *const ffi::sys::AVDRMFrameDescriptor) };
        let mut planes = Vec::with_capacity(2);
        for layer in &desc.layers[..desc.nb_layers as usize] {
            for p in &layer.planes[..layer.nb_planes as usize] {
                let obj = &desc.objects[p.object_index as usize];
                let first = planes.is_empty();
                planes.push(DmaBufPlane {
                    fd: obj.fd,
                    offset: p.offset as u32,
                    pitch: p.pitch as u32,
                    modifier: obj.format_modifier,
                    fourcc: u32::from_le_bytes(if first { *b"R8  " } else { *b"GR88" }),
                    width: if first { self.width } else { self.width.div_ceil(2) },
                    height: if first { self.height } else { self.height.div_ceil(2) },
                });
            }
        }
        <[DmaBufPlane; 2]>::try_from(planes).ok()
    }

    /// Converte para RGB (BT.709, faixa limitada) e grava como PPM — diagnóstico.
    pub fn write_ppm(&self, path: &std::path::Path) -> std::io::Result<()> {
        let (w, h) = (self.width as usize, self.height as usize);
        let (Some((y, yp)), Some((uv, uvp))) = (self.plane(0), self.plane(1)) else {
            return Err(std::io::Error::other("write_ppm precisa de frame na CPU (--present cpu)"));
        };
        let mut out = format!("P6\n{w} {h}\n255\n").into_bytes();
        out.reserve(w * h * 3);
        for row in 0..h {
            for col in 0..w {
                let yy = (y[row * yp + col] as f32 - 16.0) * 1.164;
                let i = (row / 2) * uvp + (col / 2) * 2;
                let (u, v) = (uv[i] as f32 - 128.0, uv[i + 1] as f32 - 128.0);
                let px = [yy + 1.793 * v, yy - 0.213 * u - 0.533 * v, yy + 2.112 * u];
                out.extend(px.map(|c| c.clamp(0.0, 255.0) as u8));
            }
        }
        std::fs::write(path, out)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum CodecError {
    #[error("codec {0:?} não suportado por este backend")]
    Unsupported(Codec),
    #[error("entrada inválida: {0}")]
    Input(&'static str),
    #[error("nenhum backend de GPU conseguiu {0}")]
    NoBackend(&'static str),
    #[error("ffmpeg ({context}): {message}")]
    Ffmpeg { context: &'static str, message: String },
}

pub trait Encoder: Send {
    /// Codifica um frame. Sem B-frames, normalmente sai um pacote por frame.
    fn encode(&mut self, frame: CapturedFrame) -> Result<Option<EncodedFrame>, CodecError>;
    /// Força o próximo frame a ser keyframe (pedido do cliente após perda).
    fn request_keyframe(&mut self);
    /// Fração (`MIN_BITRATE_SCALE..=1`) do bitrate configurado, ajustada pelo
    /// controle de congestionamento. Vale a partir do próximo frame.
    fn set_bitrate_scale(&mut self, scale: f32);
    fn config(&self) -> &StreamConfig;
    fn backend(&self) -> GpuBackend;
    /// Aceita frames dmabuf; se não, a captura deve entregar na CPU (SHM).
    fn accepts_dmabuf(&self) -> bool;
}

pub trait Decoder: Send {
    fn decode(&mut self, frame: &EncodedFrame) -> Result<Option<DecodedFrame>, CodecError>;
    /// Troca para onde vão os próximos frames (ex.: dmabuf falhou no EGL → CPU).
    fn set_output(&mut self, output: DecodeOutput);
    fn output(&self) -> DecodeOutput;
    fn backend(&self) -> GpuBackend;
}

/// Família de GPU / API de vídeo.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GpuBackend {
    /// VAAPI (AMD, Intel).
    Vaapi,
    /// NVENC/NVDEC (CUDA).
    Nvidia,
}

/// Ordem de tentativa dos backends neste PC. `PONTE_GPU=vaapi|nvidia` força um.
/// Com driver NVIDIA carregado, NVIDIA vem primeiro: o VAAPI dela só decodifica.
pub fn backend_order() -> Vec<GpuBackend> {
    match std::env::var("PONTE_GPU").as_deref() {
        Ok("vaapi") => return vec![GpuBackend::Vaapi],
        Ok("nvidia") => return vec![GpuBackend::Nvidia],
        Ok(other) => tracing::warn!(other, "PONTE_GPU desconhecido (use vaapi ou nvidia); ignorando"),
        Err(_) => {}
    }
    if std::path::Path::new("/proc/driver/nvidia/version").exists() {
        vec![GpuBackend::Nvidia, GpuBackend::Vaapi]
    } else {
        vec![GpuBackend::Vaapi, GpuBackend::Nvidia]
    }
}

/// Cria um encoder do backend escolhido (sem testar; veja [`probe_encoders`]).
pub fn open_encoder(backend: GpuBackend, config: StreamConfig) -> Result<Box<dyn Encoder>, CodecError> {
    Ok(match backend {
        GpuBackend::Vaapi => Box::new(VaapiEncoder::new(config)?),
        GpuBackend::Nvidia => Box::new(NvencEncoder::new(config)?),
    })
}

/// Primeiro backend que de fato codifica `config.codec` neste PC.
pub fn open_best_encoder(config: StreamConfig) -> Result<Box<dyn Encoder>, CodecError> {
    for backend in backend_order() {
        match probe_encoder(backend, config.codec) {
            Ok(()) => return open_encoder(backend, config),
            Err(e) => tracing::debug!(?backend, error = %e, "encoder indisponível"),
        }
    }
    Err(CodecError::NoBackend("codificar"))
}

/// Decoder do primeiro backend que abrir. `want_dmabuf` só vale para VAAPI.
pub fn open_decoder(codec: Codec, want_dmabuf: bool) -> Result<Box<dyn Decoder>, CodecError> {
    let output = if want_dmabuf { DecodeOutput::DmaBuf } else { DecodeOutput::Cpu };
    for backend in backend_order() {
        match HwDecoder::new(backend, codec, output) {
            Ok(d) => return Ok(Box::new(d)),
            Err(e) => tracing::info!(?backend, error = %e, "decoder indisponível"),
        }
    }
    Err(CodecError::NoBackend("decodificar"))
}

/// Configuração padrão de baixa latência. `width/height = 0` usa a resolução
/// da fonte; nesse caso o bitrate fica em 0 (automático) e é calculado quando
/// o encoder descobre o tamanho do primeiro frame.
pub fn low_latency_config(codec: Codec, width: u32, height: u32, fps: u32) -> StreamConfig {
    let bitrate_kbps = if width == 0 || height == 0 { 0 } else { auto_bitrate_kbps(width, height, fps) };
    StreamConfig { codec, width, height, fps, bitrate_kbps, fec_percent: 20 }
}

/// Menor fração do bitrate que o controle de congestionamento usa.
pub const MIN_BITRATE_SCALE: f32 = 0.15;

/// Bitrate configurado (`kbps`) reduzido pela fração `scale`.
pub fn scaled_kbps(kbps: u32, scale: f32) -> u32 {
    ((kbps as f32 * scale.clamp(MIN_BITRATE_SCALE, 1.0)) as u32).max(1_000)
}

/// ~0,1 bit por pixel por frame: 1440p60 ≈ 22 Mbps, 1080p60 ≈ 12 Mbps.
pub fn auto_bitrate_kbps(width: u32, height: u32, fps: u32) -> u32 {
    (((width as u64 * height as u64 * fps as u64) / 10_000) as u32).max(4_000)
}

/// Testa se este PC consegue codificar `codec` com `backend`, codificando um
/// frame sintético pequeno. Leva de alguns ms (VAAPI) a ~200 ms (CUDA).
pub fn probe_encoder(backend: GpuBackend, codec: Codec) -> Result<(), CodecError> {
    let (w, h) = (256u32, 144u32);
    let frame = CapturedFrame {
        width: w,
        height: h,
        stride: w * 4,
        format: ponte_capture::PixelFormat::Bgrx,
        data: ponte_capture::FrameData::Cpu(vec![128; (w * h * 4) as usize]),
        pts_us: 1,
    };
    let mut enc = open_encoder(backend, low_latency_config(codec, 0, 0, 60))?;
    enc.encode(frame)?;
    Ok(())
}

/// Todas as combinações backend × codec que funcionam neste PC, na ordem de preferência.
pub fn probe_encoders() -> Vec<(GpuBackend, Codec)> {
    let mut found = Vec::new();
    for backend in backend_order() {
        for codec in [Codec::Hevc, Codec::H264] {
            match probe_encoder(backend, codec) {
                Ok(()) => found.push((backend, codec)),
                Err(e) => tracing::info!(?backend, ?codec, error = %e, "encode indisponível"),
            }
        }
    }
    found
}
