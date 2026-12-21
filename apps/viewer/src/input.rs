//! Captura de teclado e mouse na janela do stream.
//!
//! - Mouse **absoluto** (padrão, uso de desktop): posição normalizada dentro do
//!   vídeo. **Relativo** (jogos): ponteiro travado na janela, deslocamentos.
//! - Atalhos locais, que não vão para o host: Ctrl+Alt+Shift+M alterna o modo
//!   do mouse; Ctrl+Alt+Shift+Q fecha a janela.
//! - Ao perder o foco, solta tudo o que estava pressionado no host.

use std::collections::HashSet;

use ponte_input::hid_to_evdev;
use ponte_protocol::control::{InputEvent, MouseButton};
use sdl3::{
    event::{Event, WindowEvent},
    keyboard::{Mod, Scancode},
    mouse::MouseButton as SdlButton,
};

/// O que a janela deve fazer depois de um evento.
#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    None,
    Quit,
    ToggleRelative,
}

#[derive(Default)]
pub struct InputCapture {
    relative: bool,
    keys: HashSet<u16>,
    buttons: Vec<MouseButton>,
    /// Deslocamento relativo acumulado desde o último envio (com a fração).
    rel: (f32, f32),
    /// Última posição absoluta normalizada ainda não enviada.
    abs: Option<(f32, f32)>,
}

fn is_hotkey(keymod: Mod) -> bool {
    let has = |l: Mod, r: Mod| keymod.intersects(l | r);
    has(Mod::LCTRLMOD, Mod::RCTRLMOD)
        && has(Mod::LALTMOD, Mod::RALTMOD)
        && has(Mod::LSHIFTMOD, Mod::RSHIFTMOD)
}

fn button(b: SdlButton) -> Option<MouseButton> {
    Some(match b {
        SdlButton::Left => MouseButton::Left,
        SdlButton::Right => MouseButton::Right,
        SdlButton::Middle => MouseButton::Middle,
        SdlButton::X1 => MouseButton::Back,
        SdlButton::X2 => MouseButton::Forward,
        SdlButton::Unknown => return None,
    })
}

impl InputCapture {
    pub fn relative(&self) -> bool {
        self.relative
    }

    pub fn set_relative(&mut self, on: bool) {
        self.relative = on;
        self.rel = (0.0, 0.0);
        self.abs = None;
    }

    /// Trata um evento do SDL. `to_video` converte coordenadas da janela em
    /// posição normalizada no vídeo (`None` fora dele). Eventos discretos saem
    /// direto por `emit`; movimento fica acumulado até [`Self::flush_pointer`].
    pub fn handle(
        &mut self,
        event: &Event,
        to_video: impl Fn(f32, f32) -> Option<(f32, f32)>,
        emit: &mut dyn FnMut(InputEvent),
    ) -> Action {
        match *event {
            Event::KeyDown { scancode: Some(sc), keymod, repeat, .. } => {
                if is_hotkey(keymod) {
                    match sc {
                        Scancode::Q => return Action::Quit,
                        Scancode::M => return Action::ToggleRelative,
                        _ => {}
                    }
                }
                // O SO remoto faz a própria repetição de tecla.
                if !repeat
                    && let Some(code) = hid_to_evdev(sc as i32 as u32)
                    && self.keys.insert(code)
                {
                    emit(InputEvent::Key { code, pressed: true });
                }
            }
            Event::KeyUp { scancode: Some(sc), .. } => {
                if let Some(code) = hid_to_evdev(sc as i32 as u32)
                    && self.keys.remove(&code)
                {
                    emit(InputEvent::Key { code, pressed: false });
                }
            }
            Event::MouseMotion { x, y, xrel, yrel, .. } => {
                if self.relative {
                    self.rel.0 += xrel;
                    self.rel.1 += yrel;
                } else if let Some(pos) = to_video(x, y) {
                    self.abs = Some(pos);
                }
            }
            Event::MouseButtonDown { mouse_btn, x, y, .. } => {
                if let Some(b) = button(mouse_btn) {
                    // Garante que o clique cai onde o ponteiro está agora.
                    if !self.relative
                        && let Some(pos) = to_video(x, y)
                    {
                        self.abs = Some(pos);
                        self.flush_pointer(emit);
                    }
                    if !self.buttons.contains(&b) {
                        self.buttons.push(b);
                        emit(InputEvent::MouseButton { button: b, pressed: true });
                    }
                }
            }
            Event::MouseButtonUp { mouse_btn, .. } => {
                if let Some(b) = button(mouse_btn)
                    && let Some(i) = self.buttons.iter().position(|x| *x == b)
                {
                    self.buttons.remove(i);
                    emit(InputEvent::MouseButton { button: b, pressed: false });
                }
            }
            Event::MouseWheel { x, y, .. } => {
                // SDL: y > 0 = rolar para cima. Protocolo: positivo = para baixo.
                if x != 0.0 || y != 0.0 {
                    emit(InputEvent::Scroll { dx: x, dy: -y });
                }
            }
            Event::Window { win_event: WindowEvent::FocusLost, .. } => self.release_all(emit),
            _ => {}
        }
        Action::None
    }

    /// Envia o movimento acumulado (uma mensagem por iteração do loop).
    pub fn flush_pointer(&mut self, emit: &mut dyn FnMut(InputEvent)) {
        if let Some((x, y)) = self.abs.take() {
            emit(InputEvent::MouseAbs { x, y });
        }
        let (dx, dy) = (self.rel.0.trunc(), self.rel.1.trunc());
        if dx != 0.0 || dy != 0.0 {
            self.rel.0 -= dx;
            self.rel.1 -= dy;
            emit(InputEvent::MouseMove { dx: dx as i32, dy: dy as i32 });
        }
    }

    /// Solta todas as teclas e botões pressionados.
    pub fn release_all(&mut self, emit: &mut dyn FnMut(InputEvent)) {
        for code in self.keys.drain() {
            emit(InputEvent::Key { code, pressed: false });
        }
        for button in self.buttons.drain(..) {
            emit(InputEvent::MouseButton { button, pressed: false });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sdl3::{keyboard::Keycode, mouse::MouseState};

    fn key(sc: Scancode, down: bool, keymod: Mod, repeat: bool) -> Event {
        if down {
            Event::KeyDown {
                timestamp: 0,
                window_id: 0,
                keycode: None::<Keycode>,
                scancode: Some(sc),
                keymod,
                repeat,
                which: 0,
                raw: 0,
            }
        } else {
            Event::KeyUp {
                timestamp: 0,
                window_id: 0,
                keycode: None,
                scancode: Some(sc),
                keymod,
                repeat,
                which: 0,
                raw: 0,
            }
        }
    }

    fn run(cap: &mut InputCapture, events: &[Event]) -> (Vec<InputEvent>, Vec<Action>) {
        let mut out = Vec::new();
        let mut actions = Vec::new();
        for e in events {
            actions.push(cap.handle(e, |x, y| Some((x / 100.0, y / 100.0)), &mut |ev| out.push(ev)));
        }
        cap.flush_pointer(&mut |ev| out.push(ev));
        (out, actions)
    }

    #[test]
    fn keys_skip_repeats_and_release_on_focus_loss() {
        let mut cap = InputCapture::default();
        let (out, _) = run(
            &mut cap,
            &[
                key(Scancode::A, true, Mod::NOMOD, false),
                key(Scancode::A, true, Mod::NOMOD, true),
                key(Scancode::LShift, true, Mod::NOMOD, false),
                Event::Window { timestamp: 0, window_id: 0, win_event: WindowEvent::FocusLost },
                key(Scancode::A, false, Mod::NOMOD, false), // já foi solto: não repete
            ],
        );
        assert_eq!(out.len(), 4, "{out:?}");
        assert_eq!(out[0], InputEvent::Key { code: 30, pressed: true });
        assert!(out[2..].contains(&InputEvent::Key { code: 30, pressed: false }));
        assert!(out[2..].contains(&InputEvent::Key { code: 42, pressed: false }));
    }

    #[test]
    fn hotkeys_are_local() {
        let mut cap = InputCapture::default();
        let all = Mod::LCTRLMOD | Mod::LALTMOD | Mod::RSHIFTMOD;
        let (out, actions) =
            run(&mut cap, &[key(Scancode::M, true, all, false), key(Scancode::Q, true, all, false)]);
        assert!(out.is_empty());
        assert_eq!(actions, [Action::ToggleRelative, Action::Quit]);
    }

    #[test]
    fn pointer_is_coalesced() {
        let motion = |x, y, xrel, yrel| Event::MouseMotion {
            timestamp: 0,
            window_id: 0,
            which: 0,
            mousestate: MouseState::from_sdl_state(0),
            x,
            y,
            xrel,
            yrel,
        };
        let mut cap = InputCapture::default();
        let (out, _) = run(&mut cap, &[motion(10.0, 10.0, 0.0, 0.0), motion(50.0, 25.0, 0.0, 0.0)]);
        assert_eq!(out, [InputEvent::MouseAbs { x: 0.5, y: 0.25 }]);

        cap.set_relative(true);
        let (out, _) = run(&mut cap, &[motion(0.0, 0.0, 1.5, -0.4), motion(0.0, 0.0, 1.0, -0.8)]);
        assert_eq!(out, [InputEvent::MouseMove { dx: 2, dy: -1 }]);
        let (out, _) = run(&mut cap, &[motion(0.0, 0.0, 0.6, 0.0)]);
        assert_eq!(out, [InputEvent::MouseMove { dx: 1, dy: 0 }], "a fração acumulada não se perde");
    }
}
