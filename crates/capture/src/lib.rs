//! Fontes de frames para o encoder.
//!
//! - [`Capture::portal`]: tela real via portal ScreenCast + PipeWire (Wayland/KDE).
//! - [`Capture::test_pattern`]: padrão sintético, para testes sem diálogo do portal.
//!
//! O portal tenta primeiro **dmabuf** (o frame continua na GPU, sem cópia) e
//! cai para buffers SHM (cópia na CPU) se o compositor não aceitar.

// Buffers do PipeWire são devolvidos manualmente (API raw) quando o encoder
// termina de ler o dmabuf; esse código fica em `portal`.
#![allow(unsafe_code)]

mod pattern;
mod portal;

use std::{os::fd::OwnedFd, thread::JoinHandle};

use crossbeam_channel::{Receiver, Sender, TrySendError};

pub use portal::{PortalOptions, RemoteInput};

/// Formatos empacotados de 4 bytes por pixel que pedimos ao PipeWire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    Bgrx,
    Bgra,
    Rgbx,
    Rgba,
}

#[derive(Debug)]
pub enum FrameData {
    /// Pixels em memória da CPU, `stride` bytes por linha.
    Cpu(Vec<u8>),
    /// Buffer na GPU compartilhado pelo compositor.
    DmaBuf(DmaBufFrame),
}

/// Um plano RGB de 32 bits em dmabuf. Enquanto este valor existir, o buffer
/// continua emprestado do PipeWire; ao ser dropado, volta para o compositor.
#[derive(Debug)]
pub struct DmaBufFrame {
    pub fd: OwnedFd,
    /// Tamanho total do objeto dmabuf em bytes.
    pub size: u64,
    pub offset: u32,
    /// Modifier DRM do layout (tiling/compressão); `DRM_FORMAT_MOD_INVALID` = implícito.
    pub modifier: u64,
    pub release: Release,
}

pub const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;
pub const DRM_FORMAT_MOD_LINEAR: u64 = 0;

/// Ação executada uma única vez quando dropado (devolver o buffer).
pub struct Release(Option<Box<dyn FnOnce() + Send>>);

impl Release {
    pub fn new(f: impl FnOnce() + Send + 'static) -> Self {
        Self(Some(Box::new(f)))
    }
}

impl Drop for Release {
    fn drop(&mut self) {
        if let Some(f) = self.0.take() {
            f();
        }
    }
}

impl std::fmt::Debug for Release {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Release")
    }
}

impl PixelFormat {
    /// Fourcc DRM equivalente (ordem de bytes little-endian do DRM).
    pub fn drm_fourcc(self) -> u32 {
        let code = match self {
            PixelFormat::Bgrx => b"XR24",
            PixelFormat::Bgra => b"AR24",
            PixelFormat::Rgbx => b"XB24",
            PixelFormat::Rgba => b"AB24",
        };
        u32::from_le_bytes(*code)
    }
}

#[derive(Debug)]
pub struct CapturedFrame {
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub format: PixelFormat,
    pub data: FrameData,
    /// Momento da captura ([`ponte_telemetry::now_us`]).
    pub pts_us: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum CaptureError {
    #[error("portal: {0}")]
    Portal(#[from] ashpd::Error),
    #[error("o portal não devolveu nenhum stream (seleção cancelada?)")]
    NoStream,
    #[error("pipewire: {0}")]
    PipeWire(String),
    #[error("a thread de captura terminou antes de iniciar")]
    ThreadDied,
}

/// Fonte de frames em execução. Parar = dropar.
pub struct Capture {
    rx: Receiver<CapturedFrame>,
    /// Token para reabrir o mesmo monitor sem diálogo (portal com persistência).
    pub restore_token: Option<String>,
    /// Controle de teclado/mouse, quando pedido (portal RemoteDesktop).
    pub input: Option<RemoteInput>,
    stop: Option<Box<dyn FnOnce() + Send>>,
    threads: Vec<JoinHandle<()>>,
}

impl Capture {
    pub fn portal(opts: PortalOptions) -> Result<Self, CaptureError> {
        portal::start(opts)
    }

    /// Portal com o token salvo em `~/.config/ponte/screencast-token`: só a
    /// primeira vez mostra o diálogo de escolha do monitor. `force_shm` pede os
    /// pixels na CPU (para encoders que não importam dmabuf).
    /// Com `remote_input`, pede também o controle de teclado e mouse.
    pub fn portal_persistent(
        show_cursor: bool,
        force_shm: bool,
        remote_input: bool,
    ) -> Result<Self, CaptureError> {
        // Tokens separados: cada tipo de sessão só aceita o próprio.
        let file = if remote_input { "remote-desktop-token" } else { "screencast-token" };
        let path = ponte_telemetry::config_dir().join(file);
        let restore_token = std::fs::read_to_string(&path).ok().map(|s| s.trim().to_owned());
        let cap = Self::portal(PortalOptions { restore_token, show_cursor, force_shm, remote_input })?;
        if let Some(token) = &cap.restore_token
            && let Err(e) = ponte_telemetry::write_private(&path, token.as_bytes())
        {
            tracing::warn!(error = %e, "não deu para salvar o token do portal");
        }
        Ok(cap)
    }

    pub fn test_pattern(width: u32, height: u32, fps: u32) -> Self {
        pattern::start(width, height, fps)
    }

    /// Frames capturados. A fila guarda só o mais recente: se o consumidor
    /// atrasar, frames antigos são descartados (menor latência > completude).
    pub fn frames(&self) -> &Receiver<CapturedFrame> {
        &self.rx
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            stop();
        }
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

/// Canal de capacidade 1 que substitui o frame pendente pelo mais novo.
#[derive(Clone)]
struct LatestSender {
    tx: Sender<CapturedFrame>,
    drain: Receiver<CapturedFrame>,
}

impl LatestSender {
    fn new() -> (Self, Receiver<CapturedFrame>) {
        let (tx, rx) = crossbeam_channel::bounded(1);
        (Self { tx, drain: rx.clone() }, rx)
    }

    /// Envia; devolve `false` se o receptor foi fechado.
    fn send_latest(&self, mut frame: CapturedFrame) -> bool {
        loop {
            match self.tx.try_send(frame) {
                Ok(()) => return true,
                Err(TrySendError::Full(f)) => {
                    let _ = self.drain.try_recv();
                    frame = f;
                }
                Err(TrySendError::Disconnected(_)) => return false,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(pts: u64) -> CapturedFrame {
        CapturedFrame {
            width: 1,
            height: 1,
            stride: 4,
            format: PixelFormat::Bgrx,
            data: FrameData::Cpu(vec![0; 4]),
            pts_us: pts,
        }
    }

    #[test]
    fn release_runs_once_on_drop() {
        let (tx, rx) = std::sync::mpsc::channel();
        drop(Release::new(move || tx.send(()).unwrap()));
        assert!(rx.try_recv().is_ok());
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn drm_fourcc_matches_kernel() {
        assert_eq!(PixelFormat::Bgrx.drm_fourcc(), 0x3432_5258); // DRM_FORMAT_XRGB8888
    }

    #[test]
    fn latest_sender_keeps_newest() {
        let (tx, rx) = LatestSender::new();
        assert!(tx.send_latest(frame(1)));
        assert!(tx.send_latest(frame(2)));
        assert!(tx.send_latest(frame(3)));
        assert_eq!(rx.try_recv().unwrap().pts_us, 3);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn test_pattern_produces_frames() {
        let cap = Capture::test_pattern(64, 32, 120);
        let f = cap.frames().recv_timeout(std::time::Duration::from_secs(1)).unwrap();
        assert_eq!((f.width, f.height, f.stride), (64, 32, 256));
        let FrameData::Cpu(px) = &f.data else { panic!("padrão é sempre CPU") };
        assert_eq!(px.len(), 64 * 32 * 4);
    }
}
