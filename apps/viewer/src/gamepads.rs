//! Controles conectados no cliente (Xbox, PlayStation, etc., todos no layout
//! de Xbox pelo SDL), repassados ao host, e vibração vinda do host.

use std::collections::HashMap;

use ponte_protocol::control::{GamepadAxes, GamepadButton, InputEvent};
use sdl3::{
    GamepadSubsystem,
    event::Event,
    gamepad::{Axis, Button, Gamepad},
    joystick::JoystickId,
};

/// Máximo de controles repassados (igual ao host).
const MAX_PADS: u8 = 4;

struct Pad {
    slot: u8,
    gamepad: Gamepad,
    axes: GamepadAxes,
    dirty: bool,
}

pub struct Gamepads {
    subsystem: GamepadSubsystem,
    pads: HashMap<JoystickId, Pad>,
}

fn button(b: Button) -> Option<GamepadButton> {
    use GamepadButton as G;
    // SDL3 nomeia pela posição; no Xbox: South = A, East = B, West = X, North = Y.
    Some(match b {
        Button::South => G::A,
        Button::East => G::B,
        Button::West => G::X,
        Button::North => G::Y,
        Button::Back => G::Back,
        Button::Guide => G::Guide,
        Button::Start => G::Start,
        Button::LeftStick => G::LeftStick,
        Button::RightStick => G::RightStick,
        Button::LeftShoulder => G::LeftShoulder,
        Button::RightShoulder => G::RightShoulder,
        Button::DPadUp => G::DpadUp,
        Button::DPadDown => G::DpadDown,
        Button::DPadLeft => G::DpadLeft,
        Button::DPadRight => G::DpadRight,
        _ => return None,
    })
}

fn axis_index(a: Axis) -> usize {
    match a {
        Axis::LeftX => 0,
        Axis::LeftY => 1,
        Axis::RightX => 2,
        Axis::RightY => 3,
        Axis::TriggerLeft => 4,
        Axis::TriggerRight => 5,
    }
}

impl Gamepads {
    pub fn new(subsystem: GamepadSubsystem) -> Self {
        Self { subsystem, pads: HashMap::new() }
    }

    /// Trata eventos de controle; `true` se o evento era de controle.
    pub fn handle(&mut self, event: &Event, emit: &mut dyn FnMut(InputEvent)) -> bool {
        match *event {
            Event::GamepadAdded { which, .. } => self.add(which, emit),
            Event::GamepadRemoved { which, .. } => {
                if let Some(p) = self.pads.remove(&which) {
                    tracing::info!(pad = p.slot, "controle desconectado");
                    emit(InputEvent::GamepadDisconnected { pad: p.slot });
                }
            }
            Event::GamepadButtonDown { which, button: b, .. }
            | Event::GamepadButtonUp { which, button: b, .. } => {
                let pressed = matches!(event, Event::GamepadButtonDown { .. });
                if let (Some(p), Some(button)) = (self.pads.get(&which), button(b)) {
                    emit(InputEvent::GamepadButton { pad: p.slot, button, pressed });
                }
            }
            Event::GamepadAxisMotion { which, axis, value, .. } => {
                if let Some(p) = self.pads.get_mut(&which) {
                    p.axes[axis_index(axis)] = value;
                    p.dirty = true;
                }
            }
            _ => return false,
        }
        true
    }

    /// Controle virtual criado por um host do Ponte neste mesmo PC?
    fn is_ponte_virtual(&self, which: JoystickId) -> bool {
        let Ok(path) = self.subsystem.path_for_id(which) else { return false };
        let Some(node) = path.rsplit('/').next() else { return false };
        std::fs::read_to_string(format!("/sys/class/input/{node}/device/name"))
            .is_ok_and(|name| name.trim() == ponte_input::gamepad::VIRTUAL_NAME)
    }

    fn add(&mut self, which: JoystickId, emit: &mut dyn FnMut(InputEvent)) {
        if self.pads.contains_key(&which) {
            return;
        }
        if self.is_ponte_virtual(which) {
            tracing::debug!("ignorando controle virtual do próprio Ponte");
            return;
        }
        let Some(slot) = (0..MAX_PADS).find(|s| !self.pads.values().any(|p| p.slot == *s)) else {
            tracing::warn!("mais de {MAX_PADS} controles; ignorando o novo");
            return;
        };
        match self.subsystem.open(which) {
            Ok(gamepad) => {
                tracing::info!(pad = slot, nome = ?gamepad.name(), "controle conectado");
                self.pads.insert(which, Pad { slot, gamepad, axes: [0; 6], dirty: false });
                emit(InputEvent::GamepadConnected { pad: slot });
            }
            Err(e) => tracing::warn!(error = %e, "não deu para abrir o controle"),
        }
    }

    /// Manda o estado dos analógicos que mudaram (uma vez por iteração do loop).
    pub fn flush(&mut self, emit: &mut dyn FnMut(InputEvent)) {
        for p in self.pads.values_mut().filter(|p| p.dirty) {
            p.dirty = false;
            emit(InputEvent::GamepadAxes { pad: p.slot, axes: p.axes });
        }
    }

    /// Vibração pedida pelo jogo no host.
    pub fn rumble(&mut self, slot: u8, low: u16, high: u16, duration_ms: u32) {
        if let Some(p) = self.pads.values_mut().find(|p| p.slot == slot)
            && let Err(e) = p.gamepad.set_rumble(low, high, duration_ms)
        {
            tracing::debug!(error = %e, "vibração não suportada neste controle");
        }
    }

    /// Avisa o host que todos os controles saíram (ao fechar a janela).
    pub fn disconnect_all(&mut self, emit: &mut dyn FnMut(InputEvent)) {
        for (_, p) in self.pads.drain() {
            emit(InputEvent::GamepadDisconnected { pad: p.slot });
        }
    }
}
