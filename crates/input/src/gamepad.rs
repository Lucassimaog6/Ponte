//! Controles virtuais de Xbox 360 no host, via uinput.
//!
//! Cada controle do cliente vira um "Microsoft X-Box 360 pad" (045e:028e) com
//! o mesmo layout do driver `xpad`: jogos, Steam e SDL o reconhecem sem
//! configuração. Vibração pedida pelos jogos (force feedback) volta para o
//! cliente como [`Rumble`].
//!
//! Precisa de escrita em `/dev/uinput` (normalmente liberada para o usuário
//! logado pela regra udev da Steam, `steam-devices`).

use std::{
    collections::{BTreeMap, HashMap},
    io,
    os::fd::AsRawFd,
};

use evdev::{
    AbsInfo, AbsoluteAxisCode, AttributeSet, BusType, EventSummary, EventType, FFEffectCode, FFEffectKind,
    InputEvent as EvEvent, InputId, KeyCode, UInputCode, UinputAbsSetup, uinput::VirtualDevice,
};
use ponte_protocol::control::{GamepadAxes, GamepadButton, InputEvent};

/// Nome dos controles virtuais. O "(Ponte)" no fim permite ao cliente ignorá-los
/// (evita loop quando host e cliente rodam no mesmo PC); jogos, SDL e Steam
/// reconhecem o controle pelo vendor/product (045e:028e), não pelo nome.
/// (O `phys` seria o lugar certo, mas o UI_SET_PHYS do evdev 0.13 está quebrado.)
pub const VIRTUAL_NAME: &str = "Microsoft X-Box 360 pad (Ponte)";

/// Máximo de controles simultâneos.
pub const MAX_PADS: u8 = 4;
const MAX_EFFECTS: u16 = 16;

/// Pedido de vibração vindo de um jogo no host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rumble {
    pub pad: u8,
    pub low: u16,
    pub high: u16,
    pub duration_ms: u32,
}

fn key_code(b: GamepadButton) -> Option<KeyCode> {
    use GamepadButton::*;
    Some(match b {
        A => KeyCode::BTN_SOUTH,
        B => KeyCode::BTN_EAST,
        // O xpad usa BTN_X/BTN_Y (= NORTH/WEST pelos códigos) para X/Y.
        X => KeyCode::BTN_NORTH,
        Y => KeyCode::BTN_WEST,
        Back => KeyCode::BTN_SELECT,
        Guide => KeyCode::BTN_MODE,
        Start => KeyCode::BTN_START,
        LeftStick => KeyCode::BTN_THUMBL,
        RightStick => KeyCode::BTN_THUMBR,
        LeftShoulder => KeyCode::BTN_TL,
        RightShoulder => KeyCode::BTN_TR,
        DpadUp | DpadDown | DpadLeft | DpadRight => return None, // vira hat
    })
}

/// Gatilho do SDL (0..=32767) para o do xpad (0..=255).
fn trigger(v: i16) -> i32 {
    (v.max(0) as i32 * 255 + 16_383) / 32_767
}

struct VirtualPad {
    device: VirtualDevice,
    /// Direcional pressionado: (esquerda, direita, cima, baixo).
    dpad: [bool; 4],
    /// Efeitos de vibração carregados pelo jogo: id → (forte, fraco, duração).
    effects: BTreeMap<i16, (u16, u16, u16)>,
}

impl VirtualPad {
    fn create(pad: u8) -> io::Result<Self> {
        let keys: AttributeSet<KeyCode> = [
            KeyCode::BTN_SOUTH,
            KeyCode::BTN_EAST,
            KeyCode::BTN_NORTH,
            KeyCode::BTN_WEST,
            KeyCode::BTN_TL,
            KeyCode::BTN_TR,
            KeyCode::BTN_SELECT,
            KeyCode::BTN_START,
            KeyCode::BTN_MODE,
            KeyCode::BTN_THUMBL,
            KeyCode::BTN_THUMBR,
        ]
        .into_iter()
        .collect();
        let stick = AbsInfo::new(0, -32768, 32767, 16, 128, 0);
        let trig = AbsInfo::new(0, 0, 255, 0, 0, 0);
        let hat = AbsInfo::new(0, -1, 1, 0, 0, 0);
        let mut builder = VirtualDevice::builder()?
            .name(VIRTUAL_NAME)
            .input_id(InputId::new(BusType::BUS_USB, 0x045e, 0x028e, 0x0110))
            .with_keys(&keys)?;
        for (code, info) in [
            (AbsoluteAxisCode::ABS_X, stick),
            (AbsoluteAxisCode::ABS_Y, stick),
            (AbsoluteAxisCode::ABS_RX, stick),
            (AbsoluteAxisCode::ABS_RY, stick),
            (AbsoluteAxisCode::ABS_Z, trig),
            (AbsoluteAxisCode::ABS_RZ, trig),
            (AbsoluteAxisCode::ABS_HAT0X, hat),
            (AbsoluteAxisCode::ABS_HAT0Y, hat),
        ] {
            builder = builder.with_absolute_axis(&UinputAbsSetup::new(code, info))?;
        }
        let mut device = builder
            .with_ff(&[FFEffectCode::FF_RUMBLE].into_iter().collect::<AttributeSet<_>>())?
            .with_ff_effects_max(MAX_EFFECTS as u32)
            .build()?;
        // Leitura da vibração sem bloquear o loop de controle.
        nix::fcntl::fcntl(device.as_raw_fd(), nix::fcntl::FcntlArg::F_SETFL(nix::fcntl::OFlag::O_NONBLOCK))
            .map_err(io::Error::from)?;
        let node = device.enumerate_dev_nodes_blocking().ok().and_then(|mut n| n.next()).and_then(Result::ok);
        tracing::info!(pad, node = ?node, "controle virtual de Xbox 360 criado");
        Ok(Self { device, dpad: [false; 4], effects: BTreeMap::new() })
    }

    fn button(&mut self, button: GamepadButton, pressed: bool) -> io::Result<()> {
        if let Some(code) = key_code(button) {
            return self.device.emit(&[EvEvent::new(EventType::KEY.0, code.0, pressed as i32)]);
        }
        let i = match button {
            GamepadButton::DpadLeft => 0,
            GamepadButton::DpadRight => 1,
            GamepadButton::DpadUp => 2,
            _ => 3,
        };
        self.dpad[i] = pressed;
        let [l, r, u, d] = self.dpad.map(i32::from);
        self.device.emit(&[
            EvEvent::new(EventType::ABSOLUTE.0, AbsoluteAxisCode::ABS_HAT0X.0, r - l),
            EvEvent::new(EventType::ABSOLUTE.0, AbsoluteAxisCode::ABS_HAT0Y.0, d - u),
        ])
    }

    fn axes(&mut self, a: GamepadAxes) -> io::Result<()> {
        let abs = |code: AbsoluteAxisCode, v: i32| EvEvent::new(EventType::ABSOLUTE.0, code.0, v);
        self.device.emit(&[
            abs(AbsoluteAxisCode::ABS_X, a[0] as i32),
            abs(AbsoluteAxisCode::ABS_Y, a[1] as i32),
            abs(AbsoluteAxisCode::ABS_RX, a[2] as i32),
            abs(AbsoluteAxisCode::ABS_RY, a[3] as i32),
            abs(AbsoluteAxisCode::ABS_Z, trigger(a[4])),
            abs(AbsoluteAxisCode::ABS_RZ, trigger(a[5])),
        ])
    }

    /// Trata uploads/erases de efeitos e devolve as vibrações iniciadas/paradas.
    fn poll_rumble(&mut self, pad: u8, out: &mut Vec<Rumble>) -> io::Result<()> {
        let events: Vec<EvEvent> = match self.device.fetch_events() {
            Ok(e) => e.collect(),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
            Err(e) => return Err(e),
        };
        for event in events {
            match event.destructure() {
                EventSummary::UInput(ev, UInputCode::UI_FF_UPLOAD, ..) => {
                    let mut upload = self.device.process_ff_upload(ev)?;
                    let effect = upload.effect();
                    let id = match upload.effect_id() {
                        // id -1 = efeito novo: escolhe o primeiro livre.
                        -1 => (0..MAX_EFFECTS as i16).find(|i| !self.effects.contains_key(i)),
                        id => Some(id),
                    };
                    match (id, effect.kind) {
                        (Some(id), FFEffectKind::Rumble { strong_magnitude, weak_magnitude }) => {
                            self.effects.insert(id, (strong_magnitude, weak_magnitude, effect.replay.length));
                            upload.set_effect_id(id);
                            upload.set_retval(0);
                        }
                        _ => upload.set_retval(-1),
                    }
                }
                EventSummary::UInput(ev, UInputCode::UI_FF_ERASE, ..) => {
                    let erase = self.device.process_ff_erase(ev)?;
                    self.effects.remove(&(erase.effect_id() as i16));
                }
                EventSummary::ForceFeedback(_, code, value) => {
                    if let Some(&(strong, weak, length)) = self.effects.get(&(code.0 as i16)) {
                        let on = value > 0;
                        out.push(Rumble {
                            pad,
                            low: if on { strong } else { 0 },
                            high: if on { weak } else { 0 },
                            // Duração 0 = "até mandar parar": limita para não vibrar
                            // para sempre se o "parar" se perder na rede.
                            duration_ms: if !on {
                                0
                            } else if length == 0 {
                                5_000
                            } else {
                                length as u32
                            },
                        });
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }
}

/// Os controles virtuais de uma sessão. Dropar remove todos.
#[derive(Default)]
pub struct VirtualPads {
    pads: HashMap<u8, VirtualPad>,
    /// Já avisou que o uinput falhou (não repetir a cada evento).
    failed: bool,
}

impl VirtualPads {
    pub fn new() -> Self {
        Self::default()
    }

    /// Aplica um evento de controle; ignora os demais.
    pub fn apply(&mut self, event: &InputEvent) {
        let result = match *event {
            InputEvent::GamepadConnected { pad } => self.pad(pad).map(|_| ()),
            InputEvent::GamepadDisconnected { pad } => {
                if self.pads.remove(&pad).is_some() {
                    tracing::info!(pad, "controle virtual removido");
                }
                Ok(())
            }
            InputEvent::GamepadButton { pad, button, pressed } => {
                self.pad(pad).and_then(|p| p.map_or(Ok(()), |p| p.button(button, pressed)))
            }
            InputEvent::GamepadAxes { pad, axes } => {
                self.pad(pad).and_then(|p| p.map_or(Ok(()), |p| p.axes(axes)))
            }
            _ => Ok(()),
        };
        if let Err(e) = result {
            tracing::warn!(error = %e, ?event, "controle virtual");
        }
    }

    /// Vibrações pedidas pelos jogos desde a última chamada.
    pub fn poll_rumble(&mut self) -> Vec<Rumble> {
        let mut out = Vec::new();
        for (&pad, p) in &mut self.pads {
            if let Err(e) = p.poll_rumble(pad, &mut out) {
                tracing::debug!(pad, error = %e, "leitura de vibração");
            }
        }
        out
    }

    /// Controle `pad`, criado na hora se preciso (o evento de conexão pode ter
    /// chegado antes desta sessão). `None` se o uinput não estiver disponível.
    fn pad(&mut self, pad: u8) -> io::Result<Option<&mut VirtualPad>> {
        if pad >= MAX_PADS || self.failed {
            return Ok(None);
        }
        match self.pads.entry(pad) {
            std::collections::hash_map::Entry::Occupied(e) => Ok(Some(e.into_mut())),
            std::collections::hash_map::Entry::Vacant(e) => match VirtualPad::create(pad) {
                Ok(p) => Ok(Some(e.insert(p))),
                Err(err) => {
                    self.failed = true;
                    tracing::warn!(
                        error = %err,
                        "não deu para criar o controle virtual: falta permissão em /dev/uinput? \
                         (instale steam-devices ou adicione uma regra udev)"
                    );
                    Ok(None)
                }
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trigger_scale() {
        assert_eq!(trigger(0), 0);
        assert_eq!(trigger(32767), 255);
        assert_eq!(trigger(16384), 128);
        assert_eq!(trigger(-5), 0);
    }

    /// Cria um controle de verdade no /dev/uinput e confere que o kernel o vê
    /// como Xbox 360. `cargo test -p ponte-input -- --ignored`
    #[test]
    #[ignore = "precisa de permissão em /dev/uinput"]
    fn creates_xbox_pad() {
        let mut pads = VirtualPads::new();
        pads.apply(&InputEvent::GamepadConnected { pad: 0 });
        assert_eq!(pads.pads.len(), 1, "uinput indisponível?");
        pads.apply(&InputEvent::GamepadButton { pad: 0, button: GamepadButton::A, pressed: true });
        pads.apply(&InputEvent::GamepadButton { pad: 0, button: GamepadButton::DpadUp, pressed: true });
        pads.apply(&InputEvent::GamepadAxes { pad: 0, axes: [1000, -1000, 0, 0, 32767, 0] });
        let path = pads.pads.get_mut(&0).unwrap().device.get_syspath().unwrap();
        let read = |f: &str| std::fs::read_to_string(path.join(f)).unwrap().trim().to_owned();
        assert_eq!((read("id/vendor"), read("id/product")), ("045e".into(), "028e".into()));
        assert_eq!(read("name"), VIRTUAL_NAME);

        // Um "jogo" abre o controle, carrega uma vibração e a dispara.
        let node = pads.pads.get_mut(&0).unwrap().device.enumerate_dev_nodes_blocking().unwrap();
        let node = node.filter_map(Result::ok).find(|p| p.to_string_lossy().contains("event")).unwrap();
        let game = std::thread::spawn(move || {
            // O udev leva alguns ms para dar permissão (uaccess) ao nó novo.
            let t0 = std::time::Instant::now();
            let mut dev = loop {
                match evdev::Device::open(&node) {
                    Ok(d) => break d,
                    Err(e) if t0.elapsed() > std::time::Duration::from_secs(2) => {
                        panic!("abrir {node:?}: {e}")
                    }
                    Err(_) => std::thread::sleep(std::time::Duration::from_millis(20)),
                }
            };
            let effect = evdev::FFEffectData {
                direction: 0,
                trigger: Default::default(),
                replay: evdev::FFReplay { length: 300, delay: 0 },
                kind: FFEffectKind::Rumble { strong_magnitude: 40_000, weak_magnitude: 10_000 },
            };
            let mut uploaded = dev.upload_ff_effect(effect).unwrap(); // bloqueia até o host aceitar
            uploaded.play(1).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(200));
        });
        let mut got = Vec::new();
        let t0 = std::time::Instant::now();
        // Continua atendendo o dispositivo até o "jogo" fechar: o kernel espera o
        // host processar o apagamento do efeito no fechamento.
        while !game.is_finished() && t0.elapsed() < std::time::Duration::from_secs(5) {
            got.extend(pads.poll_rumble());
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        game.join().unwrap();
        assert_eq!(got.first(), Some(&Rumble { pad: 0, low: 40_000, high: 10_000, duration_ms: 300 }));
        pads.apply(&InputEvent::GamepadDisconnected { pad: 0 });
        assert!(pads.pads.is_empty());
    }
}
