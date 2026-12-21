//! Entrada remota: mapeamento de teclas, entrega confiável de eventos
//! discretos e controle de teclas pressionadas.
//!
//! - O cliente traduz scancodes (USB HID, os mesmos do SDL) para códigos evdev,
//!   que é o que o portal RemoteDesktop/libei/uinput esperam.
//! - Teclas, botões e rolagem não podem se perder (uma tecla "presa" é pior que
//!   latência): vão por [`ReliableSender`] / [`ReliableReceiver`], com número de
//!   sequência, confirmação e reenvio. Movimento do mouse vai sem garantia.
//! - O host lembra o que está pressionado ([`PressedState`]) para soltar tudo
//!   quando a sessão acaba.
//! - Controles de Xbox viram controles virtuais no host ([`gamepad`]).

pub mod gamepad;

use std::{
    collections::{HashSet, VecDeque},
    time::{Duration, Instant},
};

use ponte_protocol::control::{ControlMsg, InputEvent, MouseButton};

/// Máximo de eventos não confirmados reenviados numa mensagem (cabe num datagrama).
const MAX_BATCH: usize = 64;

/// Converte um scancode USB HID (página de teclado; igual a `SDL_Scancode`) no
/// código evdev (`KEY_*`). Tabela equivalente à `hid_keyboard` do kernel.
pub fn hid_to_evdev(scancode: u32) -> Option<u16> {
    #[rustfmt::skip]
    const TABLE: [u16; 0x8c] = [
          0,   0,   0,   0,  30,  48,  46,  32,  18,  33,  34,  35,  23,  36,  37,  38, // 0x00 a..l
         50,  49,  24,  25,  16,  19,  31,  20,  22,  47,  17,  45,  21,  44,   2,   3, // 0x10 m..2
          4,   5,   6,   7,   8,   9,  10,  11,  28,   1,  14,  15,  57,  12,  13,  26, // 0x20 3..[
         27,  43,  43,  39,  40,  41,  51,  52,  53,  58,  59,  60,  61,  62,  63,  64, // 0x30 ]..F6
         65,  66,  67,  68,  87,  88,  99,  70, 119, 110, 102, 104, 111, 107, 109, 106, // 0x40 F7..Right
        105, 108, 103,  69,  98,  55,  74,  78,  96,  79,  80,  81,  75,  76,  77,  71, // 0x50 Left..KP7
         72,  73,  82,  83,  86, 127, 116, 117, 183, 184, 185, 186, 187, 188, 189, 190, // 0x60 KP8..F21
        191, 192, 193, 194, 134, 138, 130, 132, 128, 129, 131, 137, 133, 135, 136, 113, // 0x70 F22..Mute
        115, 114,   0,   0,   0, 121,   0,  89,  93, 124,  92,  94,                     // 0x80 Vol+..Intl5
    ];
    let code = match scancode {
        0..0x8c => TABLE[scancode as usize],
        0xe0 => 29,  // Ctrl esquerdo
        0xe1 => 42,  // Shift esquerdo
        0xe2 => 56,  // Alt esquerdo
        0xe3 => 125, // Super esquerdo
        0xe4 => 97,  // Ctrl direito
        0xe5 => 54,  // Shift direito
        0xe6 => 100, // AltGr
        0xe7 => 126, // Super direito
        _ => 0,
    };
    (code != 0).then_some(code)
}

/// Lado do cliente: numera eventos discretos e reenvia até o host confirmar.
#[derive(Debug, Default)]
pub struct ReliableSender {
    /// `seq` do próximo evento novo (começa em 1; 0 = nada confirmado).
    next_seq: u32,
    unacked: VecDeque<(u32, InputEvent)>,
    last_sent: Option<Instant>,
}

impl ReliableSender {
    pub fn new() -> Self {
        Self { next_seq: 1, ..Default::default() }
    }

    /// Enfileira um evento e devolve a mensagem a enviar agora.
    pub fn push(&mut self, event: InputEvent, now: Instant) -> ControlMsg {
        self.unacked.push_back((self.next_seq, event));
        self.next_seq = self.next_seq.wrapping_add(1);
        while self.unacked.len() > MAX_BATCH * 4 {
            // Host mudo há muito tempo: descarta o mais velho em vez de crescer sem fim.
            self.unacked.pop_front();
        }
        self.message(now).expect("acabou de enfileirar")
    }

    /// O host aplicou tudo até `seq` (inclusive).
    pub fn ack(&mut self, seq: u32) {
        while self.unacked.front().is_some_and(|&(s, _)| s <= seq) {
            self.unacked.pop_front();
        }
    }

    /// Mensagem de reenvio, se há algo pendente há mais de `rto`.
    pub fn retransmit(&mut self, now: Instant, rto: Duration) -> Option<ControlMsg> {
        if self.unacked.is_empty() || self.last_sent.is_some_and(|t| now.duration_since(t) < rto) {
            return None;
        }
        self.message(now)
    }

    pub fn pending(&self) -> usize {
        self.unacked.len()
    }

    fn message(&mut self, now: Instant) -> Option<ControlMsg> {
        let &(first_seq, _) = self.unacked.front()?;
        self.last_sent = Some(now);
        Some(ControlMsg::Input {
            first_seq,
            events: self.unacked.iter().take(MAX_BATCH).map(|&(_, e)| e).collect(),
        })
    }
}

/// Lado do host: aplica cada evento uma vez e em ordem.
#[derive(Debug)]
pub struct ReliableReceiver {
    /// Último `seq` aplicado.
    applied: u32,
}

impl Default for ReliableReceiver {
    fn default() -> Self {
        Self::new()
    }
}

impl ReliableReceiver {
    pub fn new() -> Self {
        Self { applied: 0 }
    }

    /// Eventos novos a aplicar desta mensagem e o `seq` a confirmar.
    /// Lacunas (mensagem que começa depois do próximo esperado) são ignoradas:
    /// o cliente reenvia a partir do primeiro não confirmado.
    pub fn receive(&mut self, first_seq: u32, events: &[InputEvent]) -> (Vec<InputEvent>, u32) {
        let mut fresh = Vec::new();
        for (i, &event) in events.iter().enumerate() {
            let seq = first_seq.wrapping_add(i as u32);
            if seq == self.applied.wrapping_add(1) {
                fresh.push(event);
                self.applied = seq;
            }
        }
        (fresh, self.applied)
    }
}

/// Teclas e botões pressionados no host, para soltar tudo no fim da sessão.
#[derive(Debug, Default)]
pub struct PressedState {
    keys: HashSet<u16>,
    buttons: Vec<MouseButton>,
}

impl PressedState {
    pub fn track(&mut self, event: &InputEvent) {
        match *event {
            InputEvent::Key { code, pressed: true } => {
                self.keys.insert(code);
            }
            InputEvent::Key { code, pressed: false } => {
                self.keys.remove(&code);
            }
            InputEvent::MouseButton { button, pressed: true } if !self.buttons.contains(&button) => {
                self.buttons.push(button);
            }
            InputEvent::MouseButton { button, pressed: false } => self.buttons.retain(|b| *b != button),
            _ => {}
        }
    }

    /// Eventos que soltam tudo o que ainda está pressionado (e esvazia o estado).
    pub fn release_all(&mut self) -> Vec<InputEvent> {
        let keys = self.keys.drain().map(|code| InputEvent::Key { code, pressed: false });
        let buttons = self.buttons.drain(..).map(|button| InputEvent::MouseButton { button, pressed: false });
        keys.chain(buttons).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keymap_basics() {
        assert_eq!(hid_to_evdev(0x04), Some(30)); // A
        assert_eq!(hid_to_evdev(0x1d), Some(44)); // Z
        assert_eq!(hid_to_evdev(0x1e), Some(2)); // 1
        assert_eq!(hid_to_evdev(0x28), Some(28)); // Enter
        assert_eq!(hid_to_evdev(0x29), Some(1)); // Esc
        assert_eq!(hid_to_evdev(0x2c), Some(57)); // Espaço
        assert_eq!(hid_to_evdev(0x3a), Some(59)); // F1
        assert_eq!(hid_to_evdev(0x45), Some(88)); // F12
        assert_eq!(hid_to_evdev(0x4f), Some(106)); // Direita
        assert_eq!(hid_to_evdev(0x52), Some(103)); // Cima
        assert_eq!(hid_to_evdev(0x64), Some(86)); // \ extra (ABNT2/ISO)
        assert_eq!(hid_to_evdev(0x87), Some(89)); // /? do ABNT2 (KEY_RO)
        assert_eq!(hid_to_evdev(0x85), Some(121)); // ponto do teclado numérico ABNT2
        assert_eq!(hid_to_evdev(0xe0), Some(29)); // Ctrl
        assert_eq!(hid_to_evdev(0xe6), Some(100)); // AltGr
        assert_eq!(hid_to_evdev(0), None);
        assert_eq!(hid_to_evdev(0x1234), None);
    }

    fn key(code: u16) -> InputEvent {
        InputEvent::Key { code, pressed: true }
    }

    #[test]
    fn reliable_delivery_survives_loss_and_duplicates() {
        let t0 = Instant::now();
        let rto = Duration::from_millis(30);
        let (mut tx, mut rx) = (ReliableSender::new(), ReliableReceiver::new());
        let mut applied = Vec::new();
        let mut deliver = |msg: ControlMsg, rx: &mut ReliableReceiver, tx: &mut ReliableSender| {
            let ControlMsg::Input { first_seq, events } = msg else { panic!() };
            let (fresh, ack) = rx.receive(first_seq, &events);
            applied.extend(fresh);
            tx.ack(ack);
        };

        let m1 = tx.push(key(1), t0);
        let _lost = tx.push(key(2), t0); // perdido; o próximo leva os dois pendentes
        deliver(m1.clone(), &mut rx, &mut tx);
        assert_eq!(tx.pending(), 1);
        let m3 = tx.push(key(3), t0);
        deliver(m3, &mut rx, &mut tx);
        deliver(m1, &mut rx, &mut tx); // duplicado atrasado: ignorado
        assert_eq!(tx.pending(), 0);
        assert!(tx.retransmit(t0 + rto * 2, rto).is_none());

        let _lost = tx.push(key(4), t0);
        assert!(tx.retransmit(t0 + Duration::from_millis(5), rto).is_none(), "cedo demais");
        let again = tx.retransmit(t0 + rto * 2, rto).expect("reenvio");
        deliver(again, &mut rx, &mut tx);
        drop(deliver);
        assert_eq!(applied, [key(1), key(2), key(3), key(4)]);
    }

    #[test]
    fn pressed_state_releases_everything() {
        let mut s = PressedState::default();
        s.track(&key(30));
        s.track(&key(31));
        s.track(&InputEvent::Key { code: 31, pressed: false });
        s.track(&InputEvent::MouseButton { button: MouseButton::Left, pressed: true });
        let released = s.release_all();
        assert_eq!(released.len(), 2);
        assert!(released.contains(&InputEvent::Key { code: 30, pressed: false }));
        assert!(released.contains(&InputEvent::MouseButton { button: MouseButton::Left, pressed: false }));
        assert!(s.release_all().is_empty());
    }
}
