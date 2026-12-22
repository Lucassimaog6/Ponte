//! Captura de tela via xdg-desktop-portal (ScreenCast) + PipeWire, e controle
//! remoto pelo portal RemoteDesktop.
//!
//! Com `remote_input`, a sessão é de RemoteDesktop com o screencast dentro dela
//! (um diálogo só no host) e os eventos de teclado/mouse são injetados pelas
//! chamadas `Notify*` do portal.
//!
//! Duas threads:
//! - `ponte-portal`: runtime tokio que abre a sessão no portal, a mantém viva
//!   (a sessão morre junto com a conexão D-Bus) e injeta o input;
//! - `ponte-pipewire`: main loop do PipeWire; publica cada buffer como dmabuf
//!   (emprestado até o encoder soltar) ou como cópia SHM.

use std::{
    io::{Seek, SeekFrom},
    os::fd::{BorrowedFd, OwnedFd},
    sync::mpsc,
};

use ashpd::desktop::{
    PersistMode, Session as PortalSession,
    remote_desktop::{Axis, DeviceType, KeyState, RemoteDesktop, SelectDevicesOptions},
    screencast::{CursorMode, OpenPipeWireRemoteOptions, Screencast, SelectSourcesOptions, SourceType},
};
use pipewire as pw;
use ponte_protocol::control::{InputEvent, MouseButton};
use pw::{properties::properties, spa};
use spa::param::video::{VideoFormat, VideoInfoRaw};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use crate::{
    Capture, CaptureError, CapturedFrame, DRM_FORMAT_MOD_INVALID, DRM_FORMAT_MOD_LINEAR, DmaBufFrame,
    FrameData, LatestSender, PixelFormat, Release,
};

#[derive(Debug, Clone, Default)]
pub struct PortalOptions {
    /// Token salvo de uma sessão anterior: evita o diálogo de seleção.
    pub restore_token: Option<String>,
    /// Desenhar o cursor dentro do vídeo.
    pub show_cursor: bool,
    /// Não negociar dmabuf (diagnóstico; também via `PONTE_FORCE_SHM=1`).
    pub force_shm: bool,
    /// Pedir também controle de teclado e mouse (portal RemoteDesktop).
    pub remote_input: bool,
}

struct Session {
    fd: OwnedFd,
    node_id: u32,
    restore_token: Option<String>,
    input: Option<RemoteInput>,
}

/// Injeta teclado/mouse na sessão do portal. Clonável; não bloqueia.
#[derive(Clone)]
pub struct RemoteInput {
    tx: UnboundedSender<InputEvent>,
}

impl RemoteInput {
    /// Enfileira o evento; `false` se a sessão do portal já acabou.
    pub fn send(&self, event: InputEvent) -> bool {
        self.tx.send(event).is_ok()
    }
}

pub(crate) fn start(opts: PortalOptions) -> Result<Capture, CaptureError> {
    let opts_force_shm = opts.force_shm || std::env::var_os("PONTE_FORCE_SHM").is_some();
    let (session_tx, session_rx) = mpsc::channel::<Result<Session, CaptureError>>();
    let (stop_portal_tx, stop_portal_rx) = tokio::sync::oneshot::channel::<()>();

    let portal_thread = std::thread::Builder::new()
        .name("ponte-portal".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(rt) => rt,
                Err(e) => {
                    let _ = session_tx.send(Err(CaptureError::PipeWire(format!("tokio: {e}"))));
                    return;
                }
            };
            rt.block_on(portal_session(opts, session_tx, stop_portal_rx));
        })
        .expect("spawn da thread do portal");

    let session = session_rx.recv().map_err(|_| CaptureError::ThreadDied)??;
    tracing::info!(node_id = session.node_id, "sessão do portal aberta");
    let restore_token = session.restore_token.clone();
    let input = session.input.clone();

    let force_shm = opts_force_shm;
    let (tx, rx) = LatestSender::new();
    let (quit_tx, quit_rx) = pw::channel::channel::<()>();
    let (ready_tx, ready_rx) = mpsc::channel::<Result<(), CaptureError>>();
    let pw_thread = std::thread::Builder::new()
        .name("ponte-pipewire".into())
        .spawn(move || {
            if let Err(e) = run_pipewire(session, force_shm, tx, quit_rx, &ready_tx) {
                let _ = ready_tx.send(Err(e));
            }
        })
        .expect("spawn da thread do pipewire");

    ready_rx.recv().map_err(|_| CaptureError::ThreadDied)??;

    Ok(Capture {
        rx,
        restore_token,
        input,
        stop: Some(Box::new(move || {
            let _ = quit_tx.send(());
            let _ = stop_portal_tx.send(());
        })),
        threads: vec![pw_thread, portal_thread],
    })
}

async fn portal_session(
    opts: PortalOptions,
    out: mpsc::Sender<Result<Session, CaptureError>>,
    stop: tokio::sync::oneshot::Receiver<()>,
) {
    if opts.remote_input {
        remote_desktop_session(opts, out, stop).await
    } else {
        screencast_session(opts, out, stop).await
    }
}

fn cursor_mode(show: bool) -> CursorMode {
    if show { CursorMode::EMBEDDED } else { CursorMode::HIDDEN }
}

async fn screencast_session(
    opts: PortalOptions,
    out: mpsc::Sender<Result<Session, CaptureError>>,
    stop: tokio::sync::oneshot::Receiver<()>,
) {
    let opened = async {
        let proxy = Screencast::new().await?;
        let session = proxy.create_session(Default::default()).await?;
        proxy
            .select_sources(
                &session,
                SelectSourcesOptions::default()
                    .set_cursor_mode(cursor_mode(opts.show_cursor))
                    .set_sources(SourceType::MONITOR)
                    .set_multiple(false)
                    .set_restore_token(opts.restore_token.as_deref())
                    .set_persist_mode(PersistMode::ExplicitlyRevoked),
            )
            .await?;
        let response = proxy.start(&session, None, Default::default()).await?.response()?;
        let stream = response.streams().first().ok_or(CaptureError::NoStream)?;
        tracing::info!(size = ?stream.size(), "monitor selecionado");
        let node_id = stream.pipe_wire_node_id();
        let restore_token = response.restore_token().map(str::to_owned);
        let fd = proxy.open_pipe_wire_remote(&session, OpenPipeWireRemoteOptions::default()).await?;
        Ok::<_, CaptureError>((session, Session { fd, node_id, restore_token, input: None }))
    }
    .await;

    match opened {
        Ok((session, info)) => {
            if out.send(Ok(info)).is_err() {
                return;
            }
            let _ = stop.await;
            close(session).await;
        }
        Err(e) => {
            let _ = out.send(Err(e));
        }
    }
}

async fn close<T: ashpd::desktop::SessionPortal>(session: PortalSession<T>) {
    if let Err(e) = session.close().await {
        tracing::debug!(error = %e, "fechando sessão do portal");
    }
}

async fn remote_desktop_session(
    opts: PortalOptions,
    out: mpsc::Sender<Result<Session, CaptureError>>,
    mut stop: tokio::sync::oneshot::Receiver<()>,
) {
    let opened = async {
        let remote = RemoteDesktop::new().await?;
        let screencast = Screencast::new().await?;
        let session = remote.create_session(Default::default()).await?;
        // Numa sessão RemoteDesktop a persistência vai no SelectDevices.
        remote
            .select_devices(
                &session,
                SelectDevicesOptions::default()
                    .set_devices(DeviceType::KEYBOARD | DeviceType::POINTER)
                    .set_restore_token(opts.restore_token.as_deref())
                    .set_persist_mode(PersistMode::ExplicitlyRevoked),
            )
            .await?;
        screencast
            .select_sources(
                &session,
                SelectSourcesOptions::default()
                    .set_cursor_mode(cursor_mode(opts.show_cursor))
                    .set_sources(SourceType::MONITOR)
                    .set_multiple(false),
            )
            .await?;
        let response = remote.start(&session, None, Default::default()).await?.response()?;
        let stream = response.streams().first().ok_or(CaptureError::NoStream)?;
        let size = stream.size().unwrap_or((0, 0));
        tracing::info!(?size, devices = ?response.devices(), "monitor e controle remoto liberados");
        let node_id = stream.pipe_wire_node_id();
        let restore_token = response.restore_token().map(str::to_owned);
        let fd = screencast.open_pipe_wire_remote(&session, OpenPipeWireRemoteOptions::default()).await?;
        Ok::<_, CaptureError>((remote, session, node_id, size, fd, restore_token))
    }
    .await;

    let (remote, session, node_id, size, fd, restore_token) = match opened {
        Ok(v) => v,
        Err(e) => {
            let _ = out.send(Err(e));
            return;
        }
    };
    let (tx, mut rx) = unbounded_channel();
    let info = Session { fd, node_id, restore_token, input: Some(RemoteInput { tx }) };
    if out.send(Ok(info)).is_err() {
        return;
    }
    let mut injector = Injector { remote: &remote, session: &session, node_id, size };
    loop {
        tokio::select! {
            _ = &mut stop => break,
            event = rx.recv() => match event {
                Some(event) => injector.inject(event, &mut rx).await,
                None => {
                    // Ninguém mais injeta; só mantém a sessão até o stop.
                    let _ = (&mut stop).await;
                    break;
                }
            },
        }
    }
    close(session).await;
}

struct Injector<'a> {
    remote: &'a RemoteDesktop,
    session: &'a PortalSession<RemoteDesktop>,
    node_id: u32,
    size: (i32, i32),
}

impl Injector<'_> {
    async fn inject(&mut self, event: InputEvent, rx: &mut UnboundedReceiver<InputEvent>) {
        let (remote, session) = (self.remote, self.session);
        let result = match event {
            InputEvent::MouseAbs { mut x, mut y } => {
                // Movimentos acumulados na fila: só o último importa.
                while let Ok(next) = rx.try_recv() {
                    match next {
                        InputEvent::MouseAbs { x: nx, y: ny } => (x, y) = (nx, ny),
                        other => {
                            self.abs(x, y).await;
                            return Box::pin(self.inject(other, rx)).await;
                        }
                    }
                }
                return self.abs(x, y).await;
            }
            InputEvent::MouseMove { dx, dy } => {
                remote.notify_pointer_motion(session, dx as f64, dy as f64, Default::default()).await
            }
            InputEvent::MouseButton { button, pressed } => {
                remote
                    .notify_pointer_button(
                        session,
                        button_code(button),
                        key_state(pressed),
                        Default::default(),
                    )
                    .await
            }
            InputEvent::Key { code, pressed } => {
                remote
                    .notify_keyboard_keycode(session, code as i32, key_state(pressed), Default::default())
                    .await
            }
            // Controles vão por uinput no host, não pelo portal.
            InputEvent::GamepadConnected { .. }
            | InputEvent::GamepadDisconnected { .. }
            | InputEvent::GamepadButton { .. }
            | InputEvent::GamepadAxes { .. } => return,
            InputEvent::Scroll { dx, dy } => {
                let mut r = Ok(());
                for (axis, v) in [(Axis::Vertical, dy), (Axis::Horizontal, dx)] {
                    let steps = v.round() as i32;
                    if steps != 0 && r.is_ok() {
                        r = remote
                            .notify_pointer_axis_discrete(session, axis, steps, Default::default())
                            .await;
                    }
                }
                r
            }
        };
        if let Err(e) = result {
            tracing::warn!(error = %e, ?event, "portal recusou o evento de input");
        }
    }

    async fn abs(&self, x: f32, y: f32) {
        let (w, h) = self.size;
        let (px, py) = (x.clamp(0.0, 1.0) as f64 * w as f64, y.clamp(0.0, 1.0) as f64 * h as f64);
        if let Err(e) = self
            .remote
            .notify_pointer_motion_absolute(self.session, self.node_id, px, py, Default::default())
            .await
        {
            tracing::warn!(error = %e, "portal recusou o movimento absoluto");
        }
    }
}

fn key_state(pressed: bool) -> KeyState {
    if pressed { KeyState::Pressed } else { KeyState::Released }
}

/// Botões do mouse em códigos evdev (BTN_*).
fn button_code(b: MouseButton) -> i32 {
    match b {
        MouseButton::Left => 0x110,
        MouseButton::Right => 0x111,
        MouseButton::Middle => 0x112,
        MouseButton::Back => 0x113,
        MouseButton::Forward => 0x114,
    }
}

fn pixel_format(f: VideoFormat) -> Option<PixelFormat> {
    match f {
        VideoFormat::BGRx => Some(PixelFormat::Bgrx),
        VideoFormat::BGRA => Some(PixelFormat::Bgra),
        VideoFormat::RGBx => Some(PixelFormat::Rgbx),
        VideoFormat::RGBA => Some(PixelFormat::Rgba),
        _ => None,
    }
}

#[derive(Default)]
struct StreamState {
    info: VideoInfoRaw,
    format: Option<PixelFormat>,
    /// `Some(modifier)` quando o formato negociado é dmabuf.
    modifier: Option<u64>,
}

/// Ponteiro do `pw_buffer` que viaja até o encoder e volta para ser
/// devolvido ao stream na thread do PipeWire.
struct RawBuffer(*mut pw::sys::pw_buffer);
// SAFETY: o ponteiro só é desreferenciado na thread do PipeWire (no callback de devolução).
unsafe impl Send for RawBuffer {}

fn run_pipewire(
    session: Session,
    force_shm: bool,
    tx: LatestSender,
    quit: pw::channel::Receiver<()>,
    ready: &mpsc::Sender<Result<(), CaptureError>>,
) -> Result<(), CaptureError> {
    let pw_err = |e: pw::Error| CaptureError::PipeWire(e.to_string());
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None).map_err(pw_err)?;
    // Sem module-rt: com o rtkit, o PipeWire põe uma thread nossa em tempo
    // real, e o processo herda um RLIMIT_RTTIME que o kernel aplica com
    // SIGKILL (visto no KDE/CachyOS com rtkit 0.14). Os buffers de 5 ms não
    // precisam de prioridade de tempo real.
    let context = pw::context::ContextRc::new(&mainloop, Some(properties! { "module.rt" => "false" }))
        .map_err(pw_err)?;
    let core = context.connect_fd_rc(session.fd, None).map_err(pw_err)?;

    let stream = pw::stream::StreamBox::new(
        &core,
        "ponte-capture",
        properties! {
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Screen",
        },
    )
    .map_err(pw_err)?;

    // Buffers dmabuf emprestados voltam por este canal quando o encoder solta.
    let (release_tx, release_rx) = pw::channel::channel::<RawBuffer>();

    let _listener = stream
        .add_local_listener_with_user_data(StreamState::default())
        .state_changed(|_, _, old, new| tracing::debug!(?old, ?new, "estado do stream"))
        .param_changed(|stream, state, id, param| {
            let Some(param) = param else { return };
            if id != spa::param::ParamType::Format.as_raw() {
                return;
            }
            if state.info.parse(param).is_err() {
                tracing::warn!("formato de vídeo não reconhecido");
                return;
            }
            state.format = pixel_format(state.info.format());
            // (A constante MODIFIER do libspa exige feature de versão; usamos o bit cru.)
            let has_modifier = state.info.flags().bits() & spa::sys::SPA_VIDEO_FLAG_MODIFIER != 0;
            state.modifier = has_modifier.then(|| state.info.modifier());
            let size = state.info.size();
            tracing::info!(
                format = ?state.info.format(),
                width = size.width,
                height = size.height,
                memoria = if state.modifier.is_some() { "dmabuf" } else { "shm" },
                modifier = state.modifier.map(|m| format!("{m:#x}")),
                "formato negociado"
            );
            let data_types = match state.modifier {
                Some(_) => 1 << spa::buffer::DataType::DmaBuf.as_raw(),
                None => {
                    (1 << spa::buffer::DataType::MemFd.as_raw())
                        | (1 << spa::buffer::DataType::MemPtr.as_raw())
                }
            };
            let pod = serialize(buffers_param(data_types));
            if let Err(e) = stream.update_params(&mut [spa::pod::Pod::from_bytes(&pod).expect("pod válido")])
            {
                tracing::error!(error = %e, "update_params(Buffers)");
            }
        })
        .process(move |stream, state| {
            let Some(format) = state.format else { return };
            // SAFETY: devolvemos todo buffer com queue_raw_buffer (aqui ou via release_rx).
            let raw = unsafe { stream.dequeue_raw_buffer() };
            if raw.is_null() {
                return;
            }
            let requeue = |raw| unsafe { stream.queue_raw_buffer(raw) };
            let pts_us = ponte_telemetry::now_us();
            let size_info = state.info.size();
            // SAFETY: buffer recém-retirado da fila, válido até ser devolvido.
            let data = unsafe {
                let buf = (*raw).buffer;
                if buf.is_null() || (*buf).n_datas == 0 {
                    return requeue(raw);
                }
                &*(*buf).datas
            };
            let chunk = unsafe { &*data.chunk };
            if chunk.size == 0 || chunk.flags & spa::sys::SPA_CHUNK_FLAG_CORRUPTED as i32 != 0 {
                return requeue(raw); // sem dano novo (só cursor) ou buffer inválido
            }
            let stride = match chunk.stride {
                s if s > 0 => s as u32,
                _ => size_info.width * 4,
            };

            let frame_data = if data.type_ == spa::sys::SPA_DATA_DmaBuf {
                // SAFETY: fd válido enquanto o buffer não for devolvido; duplicamos.
                let fd = match unsafe { BorrowedFd::borrow_raw(data.fd as i32) }.try_clone_to_owned() {
                    Ok(fd) => fd,
                    Err(e) => {
                        tracing::error!(error = %e, "dup do dmabuf");
                        return requeue(raw);
                    }
                };
                let size = dmabuf_size(&fd).unwrap_or(stride as u64 * size_info.height as u64);
                let back = release_tx.clone();
                let raw_buf = RawBuffer(raw);
                FrameData::DmaBuf(DmaBufFrame {
                    fd,
                    size,
                    offset: chunk.offset,
                    modifier: state.modifier.unwrap_or(DRM_FORMAT_MOD_INVALID),
                    release: Release::new(move || {
                        let _ = back.send(raw_buf);
                    }),
                })
            } else {
                if data.data.is_null() {
                    return requeue(raw);
                }
                let (offset, len) = (chunk.offset as usize, chunk.size as usize);
                // SAFETY: memória mapeada (MAP_BUFFERS) com `maxsize` bytes.
                let bytes =
                    unsafe { std::slice::from_raw_parts(data.data as *const u8, data.maxsize as usize) };
                let Some(pixels) = bytes.get(offset..offset + len) else { return requeue(raw) };
                let copy = pixels.to_vec();
                requeue(raw);
                FrameData::Cpu(copy)
            };

            tx.send_latest(CapturedFrame {
                width: size_info.width,
                height: size_info.height,
                stride,
                format,
                data: frame_data,
                pts_us,
            });
        })
        .register()
        .map_err(pw_err)?;

    let pods: Vec<Vec<u8>> = enum_formats(force_shm).into_iter().map(serialize).collect();
    let mut params: Vec<&spa::pod::Pod> =
        pods.iter().map(|p| spa::pod::Pod::from_bytes(p).expect("pod válido")).collect();
    stream
        .connect(
            spa::utils::Direction::Input,
            Some(session.node_id),
            pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
            &mut params,
        )
        .map_err(pw_err)?;

    let stream_ptr = stream.as_raw_ptr() as usize;
    // Declarado depois do stream ⇒ dropado antes dele: o ponteiro nunca fica pendurado.
    let _release = release_rx.attach(mainloop.loop_(), move |RawBuffer(raw)| {
        // SAFETY: estamos na thread do loop, com o stream vivo (ver ordem de drop acima).
        unsafe { pw::sys::pw_stream_queue_buffer(stream_ptr as *mut pw::sys::pw_stream, raw) };
    });
    let _quit = quit.attach(mainloop.loop_(), {
        let mainloop = mainloop.clone();
        move |()| mainloop.quit()
    });

    let _ = ready.send(Ok(()));
    mainloop.run();
    tracing::info!("captura encerrada");
    Ok(())
}

/// Tamanho de um dmabuf (o kernel responde a `lseek(SEEK_END)`).
fn dmabuf_size(fd: &OwnedFd) -> Option<u64> {
    let mut file = std::fs::File::from(fd.try_clone().ok()?);
    file.seek(SeekFrom::End(0)).ok()
}

fn serialize(obj: spa::pod::Object) -> Vec<u8> {
    spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(obj),
    )
    .expect("serializar pod")
    .0
    .into_inner()
}

fn prop(key: u32, value: spa::pod::Value) -> spa::pod::Property {
    spa::pod::Property { key, flags: spa::pod::PropertyFlags::empty(), value }
}

/// Formatos aceitos, em ordem de preferência: dmabuf com modifier implícito,
/// dmabuf linear e, por fim, SHM. Cada variante dmabuf leva um único modifier
/// fixo (MANDATORY), então não há etapa de fixação.
fn enum_formats(force_shm: bool) -> Vec<spa::pod::Object> {
    use spa::{
        param::format::{FormatProperties, MediaSubtype, MediaType},
        pod::{ChoiceValue, Value},
        utils::{Choice, ChoiceEnum, ChoiceFlags, Fraction, Id, Rectangle},
    };
    let base = |modifier: Option<u64>| {
        let mut props = vec![
            prop(FormatProperties::MediaType.as_raw(), Value::Id(Id(MediaType::Video.as_raw()))),
            prop(FormatProperties::MediaSubtype.as_raw(), Value::Id(Id(MediaSubtype::Raw.as_raw()))),
            prop(
                FormatProperties::VideoFormat.as_raw(),
                Value::Choice(ChoiceValue::Id(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Enum {
                        default: Id(VideoFormat::BGRx.as_raw()),
                        alternatives: [
                            VideoFormat::BGRx,
                            VideoFormat::BGRA,
                            VideoFormat::RGBx,
                            VideoFormat::RGBA,
                        ]
                        .iter()
                        .map(|f| Id(f.as_raw()))
                        .collect(),
                    },
                ))),
            ),
            prop(
                FormatProperties::VideoSize.as_raw(),
                Value::Choice(ChoiceValue::Rectangle(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Range {
                        default: Rectangle { width: 1920, height: 1080 },
                        min: Rectangle { width: 1, height: 1 },
                        max: Rectangle { width: 8192, height: 8192 },
                    },
                ))),
            ),
            prop(
                FormatProperties::VideoFramerate.as_raw(),
                Value::Choice(ChoiceValue::Fraction(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Range {
                        default: Fraction { num: 60, denom: 1 },
                        min: Fraction { num: 0, denom: 1 },
                        max: Fraction { num: 240, denom: 1 },
                    },
                ))),
            ),
        ];
        if let Some(m) = modifier {
            props.push(spa::pod::Property {
                key: FormatProperties::VideoModifier.as_raw(),
                flags: spa::pod::PropertyFlags::MANDATORY,
                value: Value::Long(m as i64),
            });
        }
        spa::pod::Object {
            type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
            id: spa::param::ParamType::EnumFormat.as_raw(),
            properties: props,
        }
    };
    let mut formats = Vec::new();
    if !force_shm {
        formats.push(base(Some(DRM_FORMAT_MOD_INVALID)));
        formats.push(base(Some(DRM_FORMAT_MOD_LINEAR)));
    }
    formats.push(base(None));
    formats
}

/// `SPA_PARAM_Buffers` restringindo o tipo de memória aceito.
fn buffers_param(data_types: i32) -> spa::pod::Object {
    use spa::{
        pod::{ChoiceValue, Value},
        utils::{Choice, ChoiceEnum, ChoiceFlags},
    };
    spa::pod::Object {
        type_: spa::utils::SpaTypes::ObjectParamBuffers.as_raw(),
        id: spa::param::ParamType::Buffers.as_raw(),
        properties: vec![prop(
            spa::sys::SPA_PARAM_BUFFERS_dataType,
            Value::Choice(ChoiceValue::Int(Choice(
                ChoiceFlags::empty(),
                ChoiceEnum::Flags { default: data_types, flags: vec![] },
            ))),
        )],
    }
}
