//! Encoder NVENC (NVIDIA).
//!
//! Recebe BGRx/RGBx da memória da CPU e deixa o próprio NVENC copiar para a GPU
//! e converter para YUV. A entrada dmabuf (sem cópia) exigiria interop
//! EGL/Vulkan→CUDA e fica para depois; o host pede captura em SHM quando usa
//! este encoder (veja [`Encoder::accepts_dmabuf`]).

use std::{ptr, time::Instant};

use ponte_capture::{CapturedFrame, FrameData, PixelFormat};
use ponte_protocol::control::{Codec, StreamConfig};

use crate::{
    CodecError, EncodedFrame, Encoder, GpuBackend,
    ffi::{self, CodecCtx, Frame, Packet, check, cstr, sys},
    vaapi::{TIME_BASE, av_pix_fmt, drain_packets, fill_cpu_frame},
};

fn encoder_name(codec: Codec) -> &'static str {
    match codec {
        Codec::H264 => "h264_nvenc",
        Codec::Hevc => "hevc_nvenc",
        Codec::Av1 => "av1_nvenc",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Key {
    format: PixelFormat,
    width: u32,
    height: u32,
}

pub struct NvencEncoder {
    config: StreamConfig,
    ctx: Option<(Key, CodecCtx)>,
    packet: Packet,
    force_keyframe: bool,
    warned_scale: bool,
    /// Fração do bitrate (controle de congestionamento).
    scale: f32,
    /// Bitrate cheio da sessão aberta (kbps), base de `scale`.
    full_kbps: u32,
}

impl NvencEncoder {
    /// Só a resolução da fonte por enquanto: `config.width/height` diferentes
    /// geram um aviso e são ignorados.
    pub fn new(config: StreamConfig) -> Result<Self, CodecError> {
        ffi::init();
        let name = cstr(encoder_name(config.codec));
        if unsafe { sys::avcodec_find_encoder_by_name(name.as_ptr()) }.is_null() {
            return Err(CodecError::Unsupported(config.codec));
        }
        Ok(Self {
            config,
            ctx: None,
            packet: Packet::alloc()?,
            force_keyframe: true,
            warned_scale: false,
            scale: 1.0,
            full_kbps: 0,
        })
    }

    fn open(&mut self, key: Key) -> Result<CodecCtx, CodecError> {
        let Key { format, width: w, height: h } = key;
        if !self.warned_scale && self.config.width != 0 && (self.config.width, self.config.height) != (w, h) {
            tracing::warn!("NVENC ainda não redimensiona; usando a resolução da fonte {w}x{h}");
            self.warned_scale = true;
        }
        self.full_kbps = match self.config.bitrate_kbps {
            0 => crate::auto_bitrate_kbps(w, h, self.config.fps),
            k => k,
        };
        let kbps = crate::scaled_kbps(self.full_kbps, self.scale);
        let name = cstr(encoder_name(self.config.codec));
        unsafe {
            let codec = sys::avcodec_find_encoder_by_name(name.as_ptr());
            let ctx = CodecCtx(sys::avcodec_alloc_context3(codec));
            if ctx.0.is_null() {
                return Err(ffi::null_err("avcodec_alloc_context3"));
            }
            let c = &mut *ctx.0;
            let fps = self.config.fps.max(1) as i32;
            let bps = kbps as i64 * 1000;
            c.width = w as i32;
            c.height = h as i32;
            c.time_base = TIME_BASE;
            c.framerate = sys::AVRational { num: fps, den: 1 };
            c.pix_fmt = av_pix_fmt(format);
            c.bit_rate = bps;
            c.rc_max_rate = bps;
            // VBV de ~1 frame, GOP enorme e sem B-frames: mesmo perfil do VAAPI.
            c.rc_buffer_size = (bps / fps as i64) as i32;
            c.gop_size = fps * 3600;
            c.max_b_frames = 0;
            c.flags |= sys::AV_CODEC_FLAG_LOW_DELAY as i32;
            // A conversão RGB→YUV do NVENC segue a matriz da VUI; o viewer usa BT.709.
            c.colorspace = sys::AVColorSpace::AVCOL_SPC_BT709;
            c.color_primaries = sys::AVColorPrimaries::AVCOL_PRI_BT709;
            c.color_trc = sys::AVColorTransferCharacteristic::AVCOL_TRC_BT709;
            c.color_range = sys::AVColorRange::AVCOL_RANGE_MPEG;

            let mut opts = ptr::null_mut();
            for (k, v) in [
                ("preset", "p1"),
                ("tune", "ull"),
                ("rc", "cbr"),
                ("zerolatency", "1"),
                ("delay", "0"),
                ("rc-lookahead", "0"),
                ("no-scenecut", "1"),
                ("forced-idr", "1"),
            ] {
                let (k, v) = (cstr(k), cstr(v));
                sys::av_dict_set(&mut opts, k.as_ptr(), v.as_ptr(), 0);
            }
            let ret = sys::avcodec_open2(ctx.0, codec, &mut opts);
            sys::av_dict_free(&mut opts);
            check(ret, "abrir encoder NVENC")?;
            tracing::info!(?format, size = format!("{w}x{h}"), codec = ?self.config.codec, kbps, "encoder NVENC pronto");
            Ok(ctx)
        }
    }
}

impl Encoder for NvencEncoder {
    fn encode(&mut self, frame: CapturedFrame) -> Result<Option<EncodedFrame>, CodecError> {
        let started = Instant::now();
        let FrameData::Cpu(pixels) = frame.data else {
            return Err(CodecError::Input("NVENC recebe só frames na CPU; capture em SHM"));
        };
        let key = Key { format: frame.format, width: frame.width, height: frame.height };
        if self.ctx.as_ref().is_none_or(|(k, _)| *k != key) {
            self.ctx = None;
            self.ctx = Some((key, self.open(key)?));
            self.force_keyframe = true;
        }
        let (_, ctx) = self.ctx.as_ref().expect("aberto acima");
        unsafe {
            let src = Frame::alloc()?;
            let f = &mut *src.0;
            f.width = frame.width as i32;
            f.height = frame.height as i32;
            f.format = av_pix_fmt(frame.format) as i32;
            f.pts = frame.pts_us as i64;
            fill_cpu_frame(f, pixels, frame.stride)?;
            if std::mem::take(&mut self.force_keyframe) {
                f.pict_type = sys::AVPictureType::AV_PICTURE_TYPE_I;
            }
            check(sys::avcodec_send_frame(ctx.0, src.0), "enviar frame ao NVENC")?;
            // O upload acontece dentro do NVENC; não dá para medir separado.
            let mut out = drain_packets(ctx.0, self.packet.0, 0)?;
            if let Some(o) = &mut out {
                o.encode_us = started.elapsed().as_micros() as u32;
            }
            Ok(out)
        }
    }

    fn request_keyframe(&mut self) {
        self.force_keyframe = true;
    }

    fn set_bitrate_scale(&mut self, scale: f32) {
        self.scale = scale.clamp(crate::MIN_BITRATE_SCALE, 1.0);
        // O NVENC aceita bitrate novo com o encoder aberto: o FFmpeg compara
        // estes campos a cada frame e reconfigura sem keyframe.
        if let Some((_, ctx)) = &self.ctx {
            let bps = crate::scaled_kbps(self.full_kbps, self.scale) as i64 * 1000;
            let fps = self.config.fps.max(1) as i64;
            unsafe {
                let c = &mut *ctx.0;
                c.bit_rate = bps;
                c.rc_max_rate = bps;
                c.rc_buffer_size = (bps / fps) as i32;
            }
        }
    }

    fn config(&self) -> &StreamConfig {
        &self.config
    }

    fn backend(&self) -> GpuBackend {
        GpuBackend::Nvidia
    }

    fn accepts_dmabuf(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DecodeOutput, Decoder, HwDecoder};
    use ponte_capture::Capture;
    use std::time::Duration;

    /// NVENC → NVDEC. Só roda com GPU NVIDIA; nos outros PCs é pulado.
    #[test]
    fn round_trip_on_nvidia() {
        if ffi::cuda_device().is_err() {
            eprintln!("sem CUDA; pulando");
            return;
        }
        let (w, h) = (640, 360);
        let mut enc = NvencEncoder::new(crate::low_latency_config(Codec::Hevc, 0, 0, 60)).unwrap();
        let mut dec = HwDecoder::new(GpuBackend::Nvidia, Codec::Hevc, DecodeOutput::Cpu).unwrap();
        let cap = Capture::test_pattern(w, h, 240);
        let mut decoded = 0;
        for i in 0..30 {
            let frame = cap.frames().recv_timeout(Duration::from_secs(1)).unwrap();
            let Some(packet) = enc.encode(frame).unwrap() else { continue };
            assert_eq!(packet.keyframe, i == 0, "keyframe só no primeiro frame (frame {i})");
            if let Some(out) = dec.decode(&packet).unwrap() {
                assert_eq!((out.width, out.height), (w, h));
                let (y, _) = out.plane(0).unwrap();
                assert!(y[..w as usize].iter().any(|&v| v > 200), "barra branca sumiu");
                decoded += 1;
            }
        }
        assert!(decoded >= 28, "decodificou só {decoded}/30");
        enc.request_keyframe();
        let frame = cap.frames().recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(enc.encode(frame).unwrap().unwrap().keyframe, "keyframe sob demanda");
    }
}
