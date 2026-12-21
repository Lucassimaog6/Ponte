//! Decoder na GPU: VAAPI (AMD/Intel, e NVIDIA via nvidia-vaapi-driver) ou
//! NVDEC/CUDA (NVIDIA). Os dois usam o decoder nativo do FFmpeg com hwaccel.

use std::{ptr, time::Instant};

use ponte_protocol::control::Codec;

use crate::{
    CodecError, DecodedData, DecodedFrame, Decoder, EncodedFrame, GpuBackend,
    ffi::{self, BufferRef, CodecCtx, EAGAIN, Frame, Packet, check, sys},
    vaapi::{TIME_BASE, device_path},
};

/// Para onde vai o frame decodificado.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeOutput {
    /// Copia NV12 para a CPU (compatível com qualquer renderizador).
    Cpu,
    /// Exporta a superfície como dmabuf para importar via EGL (sem cópia). Só VAAPI.
    DmaBuf,
}

pub struct HwDecoder {
    backend: GpuBackend,
    _device: BufferRef,
    output: DecodeOutput,
    ctx: CodecCtx,
    packet: Packet,
    hw_frame: Frame,
}

unsafe fn pick(mut fmts: *const sys::AVPixelFormat, want: sys::AVPixelFormat) -> sys::AVPixelFormat {
    unsafe {
        while *fmts != sys::AVPixelFormat::AV_PIX_FMT_NONE {
            if *fmts == want {
                return want;
            }
            fmts = fmts.add(1);
        }
    }
    tracing::error!(?want, "o decoder não ofereceu o formato de GPU");
    sys::AVPixelFormat::AV_PIX_FMT_NONE
}

unsafe extern "C" fn pick_vaapi(
    _ctx: *mut sys::AVCodecContext,
    fmts: *const sys::AVPixelFormat,
) -> sys::AVPixelFormat {
    unsafe { pick(fmts, sys::AVPixelFormat::AV_PIX_FMT_VAAPI) }
}

unsafe extern "C" fn pick_cuda(
    _ctx: *mut sys::AVCodecContext,
    fmts: *const sys::AVPixelFormat,
) -> sys::AVPixelFormat {
    unsafe { pick(fmts, sys::AVPixelFormat::AV_PIX_FMT_CUDA) }
}

impl HwDecoder {
    /// `output` é ignorado (vira `Cpu`) no backend NVIDIA.
    pub fn new(backend: GpuBackend, codec: Codec, output: DecodeOutput) -> Result<Self, CodecError> {
        let (device, get_format, output) = match backend {
            GpuBackend::Vaapi => (ffi::vaapi_device(&device_path())?, pick_vaapi as _, output),
            GpuBackend::Nvidia => (ffi::cuda_device()?, pick_cuda as _, DecodeOutput::Cpu),
        };
        let id = match codec {
            Codec::H264 => sys::AVCodecID::AV_CODEC_ID_H264,
            Codec::Hevc => sys::AVCodecID::AV_CODEC_ID_HEVC,
            Codec::Av1 => sys::AVCodecID::AV_CODEC_ID_AV1,
        };
        unsafe {
            let dec = sys::avcodec_find_decoder(id);
            if dec.is_null() {
                return Err(CodecError::Unsupported(codec));
            }
            let ctx = CodecCtx(sys::avcodec_alloc_context3(dec));
            if ctx.0.is_null() {
                return Err(ffi::null_err("avcodec_alloc_context3"));
            }
            let c = &mut *ctx.0;
            c.hw_device_ctx = device.new_ref();
            c.get_format = Some(get_format);
            c.pkt_timebase = TIME_BASE;
            c.flags |= sys::AV_CODEC_FLAG_LOW_DELAY as i32;
            c.thread_count = 1;
            check(sys::avcodec_open2(ctx.0, dec, ptr::null_mut()), "abrir decoder")?;
            tracing::info!(?backend, ?codec, ?output, "decoder pronto");
            Ok(Self {
                backend,
                _device: device,
                output,
                ctx,
                packet: Packet::alloc()?,
                hw_frame: Frame::alloc()?,
            })
        }
    }
}

impl Decoder for HwDecoder {
    fn decode(&mut self, frame: &EncodedFrame) -> Result<Option<DecodedFrame>, CodecError> {
        let started = Instant::now();
        unsafe {
            check(sys::av_new_packet(self.packet.0, frame.data.len() as i32), "alocar pacote")?;
            ptr::copy_nonoverlapping(frame.data.as_ptr(), (*self.packet.0).data, frame.data.len());
            (*self.packet.0).pts = frame.pts_us as i64;
            if frame.keyframe {
                (*self.packet.0).flags |= sys::AV_PKT_FLAG_KEY;
            }
            let ret = sys::avcodec_send_packet(self.ctx.0, self.packet.0);
            sys::av_packet_unref(self.packet.0);
            check(ret, "enviar pacote ao decoder")?;

            self.hw_frame.unref();
            let ret = sys::avcodec_receive_frame(self.ctx.0, self.hw_frame.0);
            if ret == EAGAIN {
                return Ok(None);
            }
            check(ret, "receber frame decodificado")?;

            let download_start = Instant::now();
            let out_frame = Frame::alloc()?;
            let data = match self.output {
                DecodeOutput::Cpu => {
                    check(
                        sys::av_hwframe_transfer_data(out_frame.0, self.hw_frame.0, 0),
                        "baixar frame da GPU",
                    )?;
                    DecodedData::Cpu(out_frame)
                }
                DecodeOutput::DmaBuf => {
                    // Exporta a superfície (vaExportSurfaceHandle, com sync); o frame
                    // mapeado segura uma referência à superfície até ser dropado.
                    (*out_frame.0).format = sys::AVPixelFormat::AV_PIX_FMT_DRM_PRIME as i32;
                    check(
                        sys::av_hwframe_map(out_frame.0, self.hw_frame.0, sys::AV_HWFRAME_MAP_READ as i32),
                        "exportar superfície como dmabuf",
                    )?;
                    DecodedData::DmaBuf(out_frame)
                }
            };
            let hw = &*self.hw_frame.0;
            let out = DecodedFrame {
                width: hw.width as u32,
                height: hw.height as u32,
                pts_us: hw.pts as u64,
                decode_us: started.elapsed().as_micros() as u32,
                download_us: download_start.elapsed().as_micros() as u32,
                data,
            };
            self.hw_frame.unref();
            Ok(Some(out))
        }
    }

    fn set_output(&mut self, output: DecodeOutput) {
        if self.backend == GpuBackend::Vaapi {
            self.output = output;
        }
    }

    fn output(&self) -> DecodeOutput {
        self.output
    }

    fn backend(&self) -> GpuBackend {
        self.backend
    }
}
