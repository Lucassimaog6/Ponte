//! Invólucros RAII mínimos sobre ponteiros do FFmpeg.

use std::{
    ffi::{CStr, CString, c_int},
    ptr,
    sync::Once,
};

pub use ffmpeg_next::ffi as sys;

use crate::CodecError;

pub fn init() {
    static ONCE: Once = Once::new();
    // PONTE_FFMPEG_LOG=1 liga os logs detalhados do FFmpeg (diagnóstico).
    let level =
        if std::env::var_os("PONTE_FFMPEG_LOG").is_some() { sys::AV_LOG_VERBOSE } else { sys::AV_LOG_ERROR };
    ONCE.call_once(|| unsafe { sys::av_log_set_level(level) });
}

pub fn check(ret: c_int, context: &'static str) -> Result<c_int, CodecError> {
    if ret >= 0 { Ok(ret) } else { Err(CodecError::Ffmpeg { context, message: err_string(ret) }) }
}

pub fn err_string(code: c_int) -> String {
    let mut buf = [0 as std::ffi::c_char; 128];
    unsafe {
        sys::av_strerror(code, buf.as_mut_ptr(), buf.len());
        CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned()
    }
}

pub const EAGAIN: c_int = -sys::EAGAIN;

pub fn cstr(s: &str) -> CString {
    CString::new(s).expect("string sem NUL")
}

pub fn null_err(context: &'static str) -> CodecError {
    CodecError::Ffmpeg { context, message: "alocação falhou".into() }
}

/// `AVBufferRef*` com unref no drop.
pub struct BufferRef(pub *mut sys::AVBufferRef);

impl BufferRef {
    pub fn new_ref(&self) -> *mut sys::AVBufferRef {
        unsafe { sys::av_buffer_ref(self.0) }
    }
}

impl Drop for BufferRef {
    fn drop(&mut self) {
        unsafe { sys::av_buffer_unref(&mut self.0) }
    }
}

// SAFETY: AVBufferRef é contado atomicamente; usamos de uma thread por vez.
unsafe impl Send for BufferRef {}

/// Abre o device VAAPI (render node).
pub fn vaapi_device(path: &str) -> Result<BufferRef, CodecError> {
    hw_device(sys::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI, path, "abrir device VAAPI")
}

/// Abre o primeiro device CUDA (NVIDIA). Falha rápido sem driver NVIDIA.
pub fn cuda_device() -> Result<BufferRef, CodecError> {
    hw_device(sys::AVHWDeviceType::AV_HWDEVICE_TYPE_CUDA, "", "abrir device CUDA")
}

/// Device DRM: só um "envelope" para frames dmabuf importados.
pub fn drm_device(path: &str) -> Result<BufferRef, CodecError> {
    hw_device(sys::AVHWDeviceType::AV_HWDEVICE_TYPE_DRM, path, "abrir device DRM")
}

fn hw_device(kind: sys::AVHWDeviceType, path: &str, context: &'static str) -> Result<BufferRef, CodecError> {
    init();
    let mut dev = ptr::null_mut();
    let path = cstr(path);
    let ret = unsafe { sys::av_hwdevice_ctx_create(&mut dev, kind, path.as_ptr(), ptr::null_mut(), 0) };
    check(ret, context)?;
    Ok(BufferRef(dev))
}

/// Contexto de frames DRM PRIME (`sw_format` = layout dos pixels no dmabuf).
pub fn drm_frames(
    device: &BufferRef,
    sw_format: sys::AVPixelFormat,
    width: u32,
    height: u32,
) -> Result<BufferRef, CodecError> {
    unsafe {
        let frames = sys::av_hwframe_ctx_alloc(device.0);
        if frames.is_null() {
            return Err(null_err("av_hwframe_ctx_alloc"));
        }
        let frames = BufferRef(frames);
        let ctx = &mut *((*frames.0).data as *mut sys::AVHWFramesContext);
        ctx.format = sys::AVPixelFormat::AV_PIX_FMT_DRM_PRIME;
        ctx.sw_format = sw_format;
        ctx.width = width as i32;
        ctx.height = height as i32;
        check(sys::av_hwframe_ctx_init(frames.0), "iniciar frames DRM")?;
        Ok(frames)
    }
}

/// `AVFrame*` com free no drop.
pub struct Frame(pub *mut sys::AVFrame);

impl Frame {
    pub fn alloc() -> Result<Self, CodecError> {
        let f = unsafe { sys::av_frame_alloc() };
        if f.is_null() { Err(null_err("av_frame_alloc")) } else { Ok(Self(f)) }
    }

    pub fn unref(&mut self) {
        unsafe { sys::av_frame_unref(self.0) }
    }

    /// Plano `index` de um frame NV12 em memória da CPU.
    pub fn plane(&self, index: usize, height: u32) -> (&[u8], usize) {
        unsafe {
            let f = &*self.0;
            let pitch = f.linesize[index] as usize;
            let rows = if index == 0 { height as usize } else { (height as usize).div_ceil(2) };
            (std::slice::from_raw_parts(f.data[index], pitch * rows), pitch)
        }
    }
}

impl Drop for Frame {
    fn drop(&mut self) {
        unsafe { sys::av_frame_free(&mut self.0) }
    }
}

// SAFETY: o frame só é acessado pela thread dona.
unsafe impl Send for Frame {}

pub struct Packet(pub *mut sys::AVPacket);

impl Packet {
    pub fn alloc() -> Result<Self, CodecError> {
        let p = unsafe { sys::av_packet_alloc() };
        if p.is_null() { Err(null_err("av_packet_alloc")) } else { Ok(Self(p)) }
    }
}

impl Drop for Packet {
    fn drop(&mut self) {
        unsafe { sys::av_packet_free(&mut self.0) }
    }
}

unsafe impl Send for Packet {}

pub struct CodecCtx(pub *mut sys::AVCodecContext);

impl Drop for CodecCtx {
    fn drop(&mut self) {
        unsafe { sys::avcodec_free_context(&mut self.0) }
    }
}

unsafe impl Send for CodecCtx {}

pub struct FilterGraph {
    pub graph: *mut sys::AVFilterGraph,
    pub src: *mut sys::AVFilterContext,
    pub sink: *mut sys::AVFilterContext,
}

impl Drop for FilterGraph {
    fn drop(&mut self) {
        unsafe { sys::avfilter_graph_free(&mut self.graph) }
    }
}

unsafe impl Send for FilterGraph {}

impl FilterGraph {
    /// Monta `buffer(src_args) → spec → buffersink`, com o device de hardware
    /// atribuído a todos os filtros (necessário para `hwupload`/`scale_vaapi`).
    ///
    /// `src_frames`: contexto de frames de hardware da entrada (ex.: DRM PRIME).
    pub fn new(
        src_args: &str,
        spec: &str,
        device: &BufferRef,
        src_frames: Option<&BufferRef>,
    ) -> Result<Self, CodecError> {
        unsafe {
            let graph = sys::avfilter_graph_alloc();
            if graph.is_null() {
                return Err(null_err("avfilter_graph_alloc"));
            }
            let mut fg = Self { graph, src: ptr::null_mut(), sink: ptr::null_mut() };
            // O buffer de entrada é criado em duas etapas para receber o
            // contexto de frames de hardware antes do init.
            fg.src = sys::avfilter_graph_alloc_filter(
                graph,
                sys::avfilter_get_by_name(c"buffer".as_ptr()),
                c"in".as_ptr(),
            );
            if fg.src.is_null() {
                return Err(null_err("alocar filtro buffer"));
            }
            if let Some(frames) = src_frames {
                let par = sys::av_buffersrc_parameters_alloc();
                if par.is_null() {
                    return Err(null_err("av_buffersrc_parameters_alloc"));
                }
                (*par).format = sys::AVPixelFormat::AV_PIX_FMT_DRM_PRIME as i32;
                (*par).hw_frames_ctx = frames.0; // parameters_set faz o próprio ref
                let ret = sys::av_buffersrc_parameters_set(fg.src, par);
                sys::av_free(par.cast());
                check(ret, "parâmetros do buffer")?;
            }
            let args = cstr(src_args);
            check(sys::avfilter_init_str(fg.src, args.as_ptr()), "filtro buffer")?;
            check(
                sys::avfilter_graph_create_filter(
                    &mut fg.sink,
                    sys::avfilter_get_by_name(c"buffersink".as_ptr()),
                    c"out".as_ptr(),
                    ptr::null(),
                    ptr::null_mut(),
                    graph,
                ),
                "filtro buffersink",
            )?;

            // API de segmentos: os filtros são criados, recebem o device de
            // hardware e só então são inicializados (hwupload exige o device no init).
            // Os pads livres do segmento voltam em `inputs`/`outputs` e são ligados
            // ao buffer de entrada e ao buffersink.
            let spec_c = cstr(spec);
            let mut seg = ptr::null_mut();
            let mut inputs: *mut sys::AVFilterInOut = ptr::null_mut();
            let mut outputs: *mut sys::AVFilterInOut = ptr::null_mut();
            let mut ret = sys::avfilter_graph_segment_parse(graph, spec_c.as_ptr(), 0, &mut seg);
            if ret >= 0 {
                ret = sys::avfilter_graph_segment_create_filters(seg, 0);
            }
            if ret >= 0 {
                for i in 0..(*graph).nb_filters as usize {
                    let f = *(*graph).filters.add(i);
                    if (*f).hw_device_ctx.is_null() {
                        (*f).hw_device_ctx = device.new_ref();
                    }
                }
                ret = sys::avfilter_graph_segment_apply(seg, 0, &mut inputs, &mut outputs);
            }
            if ret >= 0 {
                ret = match (inputs.as_ref(), outputs.as_ref()) {
                    (Some(i), Some(o)) if i.next.is_null() && o.next.is_null() => {
                        let r = sys::avfilter_link(fg.src, 0, i.filter_ctx, i.pad_idx as u32);
                        if r < 0 { r } else { sys::avfilter_link(o.filter_ctx, o.pad_idx as u32, fg.sink, 0) }
                    }
                    _ => sys::AVERROR(sys::EINVAL),
                };
            }
            sys::avfilter_graph_segment_free(&mut seg);
            sys::avfilter_inout_free(&mut inputs);
            sys::avfilter_inout_free(&mut outputs);
            check(ret, "montar filtros")?;

            check(sys::avfilter_graph_config(graph, ptr::null_mut()), "configurar filtros")?;
            Ok(fg)
        }
    }
}
