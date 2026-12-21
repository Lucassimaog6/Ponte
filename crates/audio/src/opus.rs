//! FFI mínimo para a libopus do sistema (só o que o Ponte usa).

#![allow(unsafe_code)]

use std::ffi::{CStr, c_char, c_int, c_void};

/// Só CELT, sem atraso de SILK: permite frames de 5 ms (2,5 ms de lookahead).
const OPUS_APPLICATION_RESTRICTED_LOWDELAY: c_int = 2051;
const OPUS_SET_BITRATE_REQUEST: c_int = 4002;
const OPUS_SET_COMPLEXITY_REQUEST: c_int = 4010;

#[link(name = "opus")]
unsafe extern "C" {
    fn opus_encoder_create(fs: i32, channels: c_int, application: c_int, error: *mut c_int) -> *mut c_void;
    fn opus_encoder_destroy(st: *mut c_void);
    fn opus_encoder_ctl(st: *mut c_void, request: c_int, ...) -> c_int;
    fn opus_encode_float(
        st: *mut c_void,
        pcm: *const f32,
        frame_size: c_int,
        data: *mut u8,
        max_data_bytes: i32,
    ) -> i32;
    fn opus_decoder_create(fs: i32, channels: c_int, error: *mut c_int) -> *mut c_void;
    fn opus_decoder_destroy(st: *mut c_void);
    fn opus_decode_float(
        st: *mut c_void,
        data: *const u8,
        len: i32,
        pcm: *mut f32,
        frame_size: c_int,
        decode_fec: c_int,
    ) -> c_int;
    fn opus_strerror(error: c_int) -> *const c_char;
}

#[derive(Debug, thiserror::Error)]
#[error("opus: {0}")]
pub struct OpusError(String);

fn check(code: c_int) -> Result<c_int, OpusError> {
    if code < 0 {
        // SAFETY: opus_strerror devolve uma string estática.
        let msg = unsafe { CStr::from_ptr(opus_strerror(code)) };
        return Err(OpusError(msg.to_string_lossy().into_owned()));
    }
    Ok(code)
}

pub struct Encoder {
    st: *mut c_void,
    channels: usize,
}

// SAFETY: o estado do encoder só é usado por quem possui o `Encoder`.
unsafe impl Send for Encoder {}

impl Encoder {
    pub fn new(rate: u32, channels: usize, bitrate: i32) -> Result<Self, OpusError> {
        let mut err = 0;
        // SAFETY: parâmetros válidos; erro conferido abaixo.
        let st = unsafe {
            opus_encoder_create(
                rate as i32,
                channels as c_int,
                OPUS_APPLICATION_RESTRICTED_LOWDELAY,
                &mut err,
            )
        };
        check(err)?;
        let enc = Self { st, channels };
        // SAFETY: CTLs de inteiro sobre um encoder válido.
        unsafe {
            check(opus_encoder_ctl(enc.st, OPUS_SET_BITRATE_REQUEST, bitrate as c_int))?;
            check(opus_encoder_ctl(enc.st, OPUS_SET_COMPLEXITY_REQUEST, 8 as c_int))?;
        }
        Ok(enc)
    }

    /// Codifica um frame (PCM intercalado) e devolve os bytes escritos em `out`.
    pub fn encode(&mut self, pcm: &[f32], out: &mut [u8]) -> Result<usize, OpusError> {
        let frame = pcm.len() / self.channels;
        // SAFETY: ponteiros e tamanhos vêm de slices válidas.
        let n = unsafe {
            opus_encode_float(self.st, pcm.as_ptr(), frame as c_int, out.as_mut_ptr(), out.len() as i32)
        };
        Ok(check(n)? as usize)
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: criado por opus_encoder_create, destruído uma vez.
        unsafe { opus_encoder_destroy(self.st) }
    }
}

pub struct Decoder {
    st: *mut c_void,
    channels: usize,
}

// SAFETY: idem ao Encoder.
unsafe impl Send for Decoder {}

impl Decoder {
    pub fn new(rate: u32, channels: usize) -> Result<Self, OpusError> {
        let mut err = 0;
        // SAFETY: parâmetros válidos; erro conferido abaixo.
        let st = unsafe { opus_decoder_create(rate as i32, channels as c_int, &mut err) };
        check(err)?;
        Ok(Self { st, channels })
    }

    /// Decodifica `data` em `pcm` (intercalado). Com `data` vazio, gera
    /// ocultação de perda (PLC) do tamanho de `pcm`. Devolve amostras por canal.
    pub fn decode(&mut self, data: &[u8], pcm: &mut [f32]) -> Result<usize, OpusError> {
        let frame = pcm.len() / self.channels;
        let ptr = if data.is_empty() { std::ptr::null() } else { data.as_ptr() };
        // SAFETY: ponteiros e tamanhos vêm de slices válidas (nulo = PLC).
        let n = unsafe {
            opus_decode_float(self.st, ptr, data.len() as i32, pcm.as_mut_ptr(), frame as c_int, 0)
        };
        Ok(check(n)? as usize)
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // SAFETY: criado por opus_decoder_create, destruído uma vez.
        unsafe { opus_decoder_destroy(self.st) }
    }
}
