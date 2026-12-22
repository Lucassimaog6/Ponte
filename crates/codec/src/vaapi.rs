//! Encoder VAAPI (AMD/Intel), com entrada dmabuf sem cópia.

use std::{ffi::c_void, ptr, time::Instant};

use ponte_capture::{CapturedFrame, DmaBufFrame, FrameData, PixelFormat};
use ponte_protocol::control::{Codec, StreamConfig};

use crate::{
    CodecError, EncodedFrame, Encoder, GpuBackend,
    ffi::{self, BufferRef, CodecCtx, EAGAIN, FilterGraph, Frame, Packet, check, cstr, sys},
};

/// Render node padrão; sobrescreva com `PONTE_VAAPI_DEVICE`.
pub(crate) fn device_path() -> String {
    std::env::var("PONTE_VAAPI_DEVICE").unwrap_or_else(|_| "/dev/dri/renderD128".into())
}

/// Microsegundos como base de tempo de todos os frames.
pub(crate) const TIME_BASE: sys::AVRational = sys::AVRational { num: 1, den: 1_000_000 };

pub(crate) fn av_pix_fmt(f: PixelFormat) -> sys::AVPixelFormat {
    use sys::AVPixelFormat::*;
    match f {
        PixelFormat::Bgrx => AV_PIX_FMT_BGR0,
        PixelFormat::Bgra => AV_PIX_FMT_BGRA,
        PixelFormat::Rgbx => AV_PIX_FMT_RGB0,
        PixelFormat::Rgba => AV_PIX_FMT_RGBA,
    }
}

// ───────────────────────────── Encoder ─────────────────────────────

/// De onde vêm os pixels de entrada.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Input {
    /// Memória da CPU: `hwupload` copia para uma superfície VAAPI.
    Cpu,
    /// dmabuf do compositor: `hwmap` importa sem cópia (modifier DRM).
    DmaBuf(u64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PipelineKey {
    format: PixelFormat,
    width: u32,
    height: u32,
    input: Input,
}

struct Pipeline {
    key: PipelineKey,
    graph: FilterGraph,
    enc: CodecCtx,
    /// Contexto de frames DRM PRIME da entrada (só no caminho dmabuf).
    drm_frames: Option<BufferRef>,
}

pub struct VaapiEncoder {
    device: BufferRef,
    drm_device: Option<BufferRef>,
    config: StreamConfig,
    pipeline: Option<Pipeline>,
    hw_frame: Frame,
    packet: Packet,
    force_keyframe: bool,
    /// Fração do bitrate (controle de congestionamento).
    scale: f32,
    /// O bitrate mudou: o encoder é reaberto no próximo frame.
    rate_changed: bool,
}

impl VaapiEncoder {
    /// `config.width/height` é a resolução de saída; 0 = igual à fonte.
    pub fn new(config: StreamConfig) -> Result<Self, CodecError> {
        if encoder_name(config.codec).is_none() {
            return Err(CodecError::Unsupported(config.codec));
        }
        Ok(Self {
            device: ffi::vaapi_device(&device_path())?,
            drm_device: None,
            config,
            pipeline: None,
            hw_frame: Frame::alloc()?,
            packet: Packet::alloc()?,
            force_keyframe: true,
            scale: 1.0,
            rate_changed: false,
        })
    }

    fn build_pipeline(&mut self, key: PipelineKey) -> Result<Pipeline, CodecError> {
        let PipelineKey { format, width: w, height: h, input } = key;
        let (out_w, out_h) = match (self.config.width, self.config.height) {
            (0, _) | (_, 0) => (w, h),
            dims => dims,
        };
        let convert = format!("scale_vaapi=w={out_w}:h={out_h}:format=nv12");
        let (graph, drm_frames) = match input {
            Input::Cpu => {
                // Upload RGB → superfície VAAPI → conversão/escala para NV12 no VPP.
                let src_args = format!(
                    "video_size={w}x{h}:pix_fmt={}:time_base=1/1000000:pixel_aspect=1/1",
                    av_pix_fmt(format) as i32
                );
                (FilterGraph::new(&src_args, &format!("hwupload,{convert}"), &self.device, None)?, None)
            }
            Input::DmaBuf(_) => {
                // dmabuf → superfície VAAPI (mapeamento, sem cópia) → NV12 no VPP.
                if self.drm_device.is_none() {
                    self.drm_device = Some(ffi::drm_device(&device_path())?);
                }
                let drm = self.drm_device.as_ref().expect("criado acima");
                let frames = ffi::drm_frames(drm, av_pix_fmt(format), w, h)?;
                let src_args = format!(
                    "video_size={w}x{h}:pix_fmt={}:time_base=1/1000000:pixel_aspect=1/1",
                    sys::AVPixelFormat::AV_PIX_FMT_DRM_PRIME as i32
                );
                let spec = format!("hwmap=derive_device=vaapi:mode=read,{convert}");
                (FilterGraph::new(&src_args, &spec, &self.device, Some(&frames))?, Some(frames))
            }
        };
        let kbps = crate::scaled_kbps(
            match self.config.bitrate_kbps {
                0 => crate::auto_bitrate_kbps(out_w, out_h, self.config.fps),
                k => k,
            },
            self.scale,
        );
        let enc = unsafe { self.open_encoder(&graph, out_w, out_h, kbps)? };
        tracing::info!(
            ?format,
            ?input,
            src = format!("{w}x{h}"),
            out = format!("{out_w}x{out_h}"),
            codec = ?self.config.codec,
            kbps,
            "encoder VAAPI pronto"
        );
        Ok(Pipeline { key, graph, enc, drm_frames })
    }

    unsafe fn open_encoder(
        &self,
        graph: &FilterGraph,
        w: u32,
        h: u32,
        kbps: u32,
    ) -> Result<CodecCtx, CodecError> {
        let name = cstr(encoder_name(self.config.codec).expect("validado em new"));
        unsafe {
            let codec = sys::avcodec_find_encoder_by_name(name.as_ptr());
            if codec.is_null() {
                return Err(CodecError::Unsupported(self.config.codec));
            }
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
            c.pix_fmt = sys::AVPixelFormat::AV_PIX_FMT_VAAPI;
            c.hw_frames_ctx = sys::av_buffer_ref(sys::av_buffersink_get_hw_frames_ctx(graph.sink));
            c.bit_rate = bps;
            c.rc_max_rate = bps;
            // VBV de ~1 frame: nenhum frame pode "estourar" e atrasar os seguintes.
            c.rc_buffer_size = (bps / fps as i64) as i32;
            // GOP enorme; keyframes só quando o cliente pede (perda) ou no início.
            c.gop_size = fps * 3600;
            c.max_b_frames = 0;
            c.flags |= sys::AV_CODEC_FLAG_LOW_DELAY as i32;

            let mut opts = ptr::null_mut();
            for (k, v) in [("rc_mode", "CBR"), ("async_depth", "1"), ("aud", "0")] {
                let (k, v) = (cstr(k), cstr(v));
                sys::av_dict_set(&mut opts, k.as_ptr(), v.as_ptr(), 0);
            }
            let ret = sys::avcodec_open2(ctx.0, codec, &mut opts);
            sys::av_dict_free(&mut opts);
            check(ret, "abrir encoder")?;
            Ok(ctx)
        }
    }
}

fn encoder_name(codec: Codec) -> Option<&'static str> {
    Some(match codec {
        Codec::H264 => "h264_vaapi",
        Codec::Hevc => "hevc_vaapi",
        Codec::Av1 => "av1_vaapi",
    })
}

/// Recebe os pacotes prontos do encoder (normalmente um por frame).
pub(crate) unsafe fn drain_packets(
    enc: *mut sys::AVCodecContext,
    packet: *mut sys::AVPacket,
    upload_us: u32,
) -> Result<Option<EncodedFrame>, CodecError> {
    let mut out: Option<EncodedFrame> = None;
    unsafe {
        loop {
            let ret = sys::avcodec_receive_packet(enc, packet);
            if ret == EAGAIN || ret == sys::AVERROR_EOF {
                break;
            }
            check(ret, "receber pacote")?;
            let p = &*packet;
            let data = std::slice::from_raw_parts(p.data, p.size as usize);
            let keyframe = p.flags & sys::AV_PKT_FLAG_KEY != 0;
            match &mut out {
                // Sem B-frames não deve acontecer, mas não perdemos dados se acontecer.
                Some(o) => {
                    o.data.extend_from_slice(data);
                    o.keyframe |= keyframe;
                }
                None => {
                    out = Some(EncodedFrame {
                        data: data.to_vec(),
                        keyframe,
                        pts_us: p.pts as u64,
                        encode_us: 0,
                        upload_us,
                    })
                }
            }
            sys::av_packet_unref(packet);
        }
    }
    Ok(out)
}

/// Libera o `Vec` que embrulhamos num `AVBufferRef` (evita uma cópia na entrada).
unsafe extern "C" fn free_vec(opaque: *mut c_void, _data: *mut u8) {
    drop(unsafe { Box::from_raw(opaque as *mut Vec<u8>) });
}

/// Descritor DRM + o frame dmabuf que o mantém válido (fd e devolução ao PipeWire).
struct DrmFrameOwner {
    desc: sys::AVDRMFrameDescriptor,
    _frame: DmaBufFrame,
}

unsafe extern "C" fn free_drm(opaque: *mut c_void, _data: *mut u8) {
    // Devolve o buffer ao compositor: o FFmpeg terminou de usar o dmabuf.
    drop(unsafe { Box::from_raw(opaque as *mut DrmFrameOwner) });
}

/// Preenche `f` com os pixels da CPU, sem copiar (o Vec vira o AVBuffer).
pub(crate) unsafe fn fill_cpu_frame(
    f: &mut sys::AVFrame,
    pixels: Vec<u8>,
    stride: u32,
) -> Result<(), CodecError> {
    unsafe {
        let len = pixels.len();
        let boxed = Box::into_raw(Box::new(pixels));
        let buf = sys::av_buffer_create((*boxed).as_mut_ptr(), len, Some(free_vec), boxed.cast(), 0);
        if buf.is_null() {
            drop(Box::from_raw(boxed));
            return Err(ffi::null_err("av_buffer_create"));
        }
        f.buf[0] = buf;
        f.data[0] = (*buf).data;
        f.linesize[0] = stride as i32;
        Ok(())
    }
}

/// Preenche `f` como frame DRM PRIME descrevendo o dmabuf (1 objeto, 1 plano).
unsafe fn fill_drm_frame(
    f: &mut sys::AVFrame,
    dmabuf: DmaBufFrame,
    format: PixelFormat,
    stride: u32,
    frames: &BufferRef,
) -> Result<(), CodecError> {
    use std::os::fd::AsRawFd;
    unsafe {
        let mut desc: sys::AVDRMFrameDescriptor = std::mem::zeroed();
        desc.nb_objects = 1;
        desc.objects[0].fd = dmabuf.fd.as_raw_fd();
        desc.objects[0].size = dmabuf.size as usize;
        desc.objects[0].format_modifier = dmabuf.modifier;
        desc.nb_layers = 1;
        desc.layers[0].format = format.drm_fourcc();
        desc.layers[0].nb_planes = 1;
        desc.layers[0].planes[0].object_index = 0;
        desc.layers[0].planes[0].offset = dmabuf.offset as isize;
        desc.layers[0].planes[0].pitch = stride as isize;
        let owner = Box::into_raw(Box::new(DrmFrameOwner { desc, _frame: dmabuf }));
        let desc_ptr = std::ptr::addr_of_mut!((*owner).desc) as *mut u8;
        let buf = sys::av_buffer_create(
            desc_ptr,
            std::mem::size_of::<sys::AVDRMFrameDescriptor>(),
            Some(free_drm),
            owner.cast(),
            0,
        );
        if buf.is_null() {
            drop(Box::from_raw(owner));
            return Err(ffi::null_err("av_buffer_create"));
        }
        f.buf[0] = buf;
        f.data[0] = desc_ptr;
        f.hw_frames_ctx = frames.new_ref();
        Ok(())
    }
}

impl Encoder for VaapiEncoder {
    fn encode(&mut self, frame: CapturedFrame) -> Result<Option<EncodedFrame>, CodecError> {
        let started = Instant::now();
        let input = match &frame.data {
            FrameData::Cpu(_) => Input::Cpu,
            FrameData::DmaBuf(d) => Input::DmaBuf(d.modifier),
        };
        let key = PipelineKey { format: frame.format, width: frame.width, height: frame.height, input };
        // O VAAPI do FFmpeg não muda o bitrate com o encoder aberto: remonta
        // (alguns ms, e o próximo frame sai como keyframe).
        if std::mem::take(&mut self.rate_changed) || self.pipeline.as_ref().is_none_or(|p| p.key != key) {
            self.pipeline = None; // libera o pipeline antigo antes de montar o novo
            self.pipeline = Some(self.build_pipeline(key)?);
            self.force_keyframe = true;
        }
        let pipe = self.pipeline.as_mut().expect("montado acima");

        unsafe {
            let src = Frame::alloc()?;
            let f = &mut *src.0;
            f.width = frame.width as i32;
            f.height = frame.height as i32;
            f.pts = frame.pts_us as i64;
            match frame.data {
                FrameData::Cpu(pixels) => {
                    f.format = av_pix_fmt(frame.format) as i32;
                    fill_cpu_frame(f, pixels, frame.stride)?;
                }
                FrameData::DmaBuf(dmabuf) => {
                    f.format = sys::AVPixelFormat::AV_PIX_FMT_DRM_PRIME as i32;
                    let frames = pipe.drm_frames.as_ref().expect("pipeline dmabuf tem frames DRM");
                    fill_drm_frame(f, dmabuf, frame.format, frame.stride, frames)?;
                }
            }
            check(sys::av_buffersrc_add_frame_flags(pipe.graph.src, src.0, 0), "enviar frame aos filtros")?;

            self.hw_frame.unref();
            check(sys::av_buffersink_get_frame(pipe.graph.sink, self.hw_frame.0), "receber frame NV12")?;
            let upload_us = started.elapsed().as_micros() as u32;
            if std::mem::take(&mut self.force_keyframe) {
                (*self.hw_frame.0).pict_type = sys::AVPictureType::AV_PICTURE_TYPE_I;
            }
            (*self.hw_frame.0).pts = frame.pts_us as i64;
            let ret = sys::avcodec_send_frame(pipe.enc.0, self.hw_frame.0);
            self.hw_frame.unref();
            check(ret, "enviar frame ao encoder")?;

            let mut out = drain_packets(pipe.enc.0, self.packet.0, upload_us)?;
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
        let scale = scale.clamp(crate::MIN_BITRATE_SCALE, 1.0);
        if scale != self.scale {
            self.scale = scale;
            self.rate_changed = self.pipeline.is_some();
        }
    }

    fn config(&self) -> &StreamConfig {
        &self.config
    }

    fn backend(&self) -> GpuBackend {
        GpuBackend::Vaapi
    }

    fn accepts_dmabuf(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DecodeOutput, Decoder, HwDecoder};
    use ponte_capture::Capture;
    use std::time::Duration;

    fn vaapi_available() -> bool {
        std::path::Path::new(&device_path()).exists()
    }

    /// Ida e volta na GPU: padrão sintético → encode → decode, conferindo
    /// tamanho, keyframe inicial e que a barra branca sobrevive ao codec.
    #[test]
    fn round_trip_on_gpu() {
        if !vaapi_available() {
            eprintln!("sem VAAPI; pulando");
            return;
        }
        let (w, h) = (640, 360);
        let cfg = crate::low_latency_config(Codec::Hevc, 0, 0, 60);
        let mut enc = VaapiEncoder::new(cfg).unwrap();
        let mut dec = HwDecoder::new(GpuBackend::Vaapi, Codec::Hevc, DecodeOutput::Cpu).unwrap();
        let mut dec_gpu = HwDecoder::new(GpuBackend::Vaapi, Codec::Hevc, DecodeOutput::DmaBuf).unwrap();
        let cap = Capture::test_pattern(w, h, 240);

        let mut decoded = 0;
        for i in 0..30 {
            let frame = cap.frames().recv_timeout(Duration::from_secs(1)).unwrap();
            let pts = frame.pts_us;
            let Some(packet) = enc.encode(frame).unwrap() else { continue };
            assert_eq!(packet.pts_us, pts, "pts preservado no encode");
            if i == 0 {
                assert!(packet.keyframe, "primeiro frame precisa ser keyframe");
            } else {
                assert!(!packet.keyframe, "frame {i} não deveria ser keyframe");
            }
            if let Some(out) = dec.decode(&packet).unwrap() {
                assert_eq!((out.width, out.height), (w, h));
                let (y, pitch) = out.plane(0).unwrap();
                assert!(pitch >= w as usize);
                // Algum pixel quase branco (a barra) na primeira linha.
                assert!(y[..w as usize].iter().any(|&v| v > 200), "barra branca sumiu");
                decoded += 1;
            }
            if let Some(out) = dec_gpu.decode(&packet).unwrap() {
                let [y, uv] = out.dmabuf_planes().expect("dois planos exportados");
                assert!(y.fd >= 0 && uv.fd >= 0);
                assert!(y.pitch >= w && uv.pitch >= w);
                assert_eq!((uv.width, uv.height), (w / 2, h / 2));
            }
        }
        assert!(decoded >= 28, "decodificou só {decoded}/30");

        enc.request_keyframe();
        let frame = cap.frames().recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(enc.encode(frame).unwrap().unwrap().keyframe, "keyframe sob demanda");
    }
}
