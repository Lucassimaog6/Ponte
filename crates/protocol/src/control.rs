//! Mensagens de controle trocadas entre cliente e host dentro do canal cifrado.
//! Serializadas com postcard (compacto, sem alocação de nomes de campo).

use serde::{Deserialize, Serialize};

use crate::ProtocolError;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Codec {
    H264,
    Hevc,
    Av1,
}

/// Capacidades anunciadas por cada ponta no handshake.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capabilities {
    /// Codecs que a ponta consegue codificar (host) ou decodificar (cliente).
    pub codecs: Vec<Codec>,
    pub max_width: u32,
    pub max_height: u32,
    pub max_fps: u32,
    pub audio: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamConfig {
    pub codec: Codec,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    /// Percentual de fragmentos de paridade FEC por frame (ex.: 20).
    pub fec_percent: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

/// Eventos de entrada enviados do cliente para o host.
/// Botões no layout de Xbox (A embaixo, B à direita, X à esquerda, Y em cima).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum GamepadButton {
    A,
    B,
    X,
    Y,
    Back,
    Guide,
    Start,
    LeftStick,
    RightStick,
    LeftShoulder,
    RightShoulder,
    DpadUp,
    DpadDown,
    DpadLeft,
    DpadRight,
}

/// Analógicos de um controle: `[lx, ly, rx, ry, lt, rt]`. Sticks em
/// -32768..=32767 (y positivo = para baixo), gatilhos em 0..=32767.
pub type GamepadAxes = [i16; 6];

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum InputEvent {
    /// Movimento relativo (jogos, pointer lock).
    MouseMove {
        dx: i32,
        dy: i32,
    },
    /// Posição absoluta normalizada em 0.0..=1.0 (uso de desktop).
    MouseAbs {
        x: f32,
        y: f32,
    },
    MouseButton {
        button: MouseButton,
        pressed: bool,
    },
    /// Rolagem em "cliques" de roda; positivo = para baixo / para a direita.
    Scroll {
        dx: f32,
        dy: f32,
    },
    /// Controle `pad` (0..=3) conectado no cliente: o host cria um controle virtual.
    GamepadConnected {
        pad: u8,
    },
    GamepadDisconnected {
        pad: u8,
    },
    GamepadButton {
        pad: u8,
        button: GamepadButton,
        pressed: bool,
    },
    /// Estado completo dos analógicos (vai sem garantia: o próximo corrige).
    GamepadAxes {
        pad: u8,
        axes: GamepadAxes,
    },
    /// Código de tecla evdev (linux/input-event-codes.h).
    Key {
        code: u16,
        pressed: bool,
    },
}

/// Estatísticas do receptor, usadas pelo host para ajustar bitrate e FEC.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ReceiverStats {
    pub frames_received: u32,
    pub frames_lost: u32,
    pub shards_recovered_by_fec: u32,
    pub rtt_us: u32,
    pub decode_us_p50: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ControlMsg {
    Hello {
        protocol_version: u16,
        caps: Capabilities,
    },
    /// Host → cliente: configuração escolhida.
    StartStream(StreamConfig),
    /// Primeira mensagem do cliente (vai no handshake): o que quer receber e,
    /// quando a conexão foi autorizada pelo servidor, o ticket assinado.
    Connect {
        config: StreamConfig,
        ticket: Option<crate::ticket::SignedTicket>,
    },
    /// Cliente → host: perdeu frames que o FEC não recuperou.
    RequestKeyframe,
    /// Eventos discretos (teclas, botões, rolagem) com entrega garantida: o
    /// cliente reenvia até receber [`ControlMsg::InputAck`]. `first_seq` é o
    /// número do primeiro evento; os seguintes são consecutivos.
    Input {
        first_seq: u32,
        events: Vec<InputEvent>,
    },
    /// Maior `seq` de input já aplicado pelo host.
    InputAck(u32),
    /// Eventos contínuos sem garantia (ponteiro, analógicos): o próximo
    /// substitui o perdido.
    Pointer(InputEvent),
    /// Host → cliente: vibrar o controle `pad` (motores 0..=65535) por `duration_ms`.
    Rumble {
        pad: u8,
        low: u16,
        high: u16,
        duration_ms: u32,
    },
    Stats(ReceiverStats),
    /// Carimbo do relógio de quem pergunta (µs).
    Ping(u64),
    /// Resposta: o carimbo do ping e o relógio de quem responde, para estimar RTT e
    /// a diferença entre os relógios (estilo NTP).
    Pong {
        ping_us: u64,
        peer_us: u64,
    },
    Bye {
        reason: String,
    },
}

impl ControlMsg {
    pub fn encode(&self) -> Result<Vec<u8>, ProtocolError> {
        Ok(postcard::to_stdvec(self)?)
    }

    pub fn decode(buf: &[u8]) -> Result<Self, ProtocolError> {
        Ok(postcard::from_bytes(buf)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_all_variants() {
        let msgs = [
            ControlMsg::Hello {
                protocol_version: crate::PROTOCOL_VERSION,
                caps: Capabilities {
                    codecs: vec![Codec::Hevc, Codec::H264],
                    max_width: 2560,
                    max_height: 1440,
                    max_fps: 144,
                    audio: true,
                },
            },
            ControlMsg::StartStream(StreamConfig {
                codec: Codec::Hevc,
                width: 2560,
                height: 1440,
                fps: 60,
                bitrate_kbps: 40_000,
                fec_percent: 20,
            }),
            ControlMsg::RequestKeyframe,
            ControlMsg::Pointer(InputEvent::MouseMove { dx: -3, dy: 7 }),
            ControlMsg::Input {
                first_seq: 7,
                events: vec![
                    InputEvent::Key { code: 30, pressed: true },
                    InputEvent::MouseButton { button: MouseButton::Left, pressed: false },
                ],
            },
            ControlMsg::InputAck(8),
            ControlMsg::Pointer(InputEvent::GamepadAxes { pad: 1, axes: [-32768, 32767, 0, 5, 0, 32767] }),
            ControlMsg::Input {
                first_seq: 9,
                events: vec![
                    InputEvent::GamepadConnected { pad: 0 },
                    InputEvent::GamepadButton { pad: 0, button: GamepadButton::A, pressed: true },
                ],
            },
            ControlMsg::Rumble { pad: 0, low: 65535, high: 1000, duration_ms: 200 },
            ControlMsg::Stats(ReceiverStats {
                frames_received: 600,
                frames_lost: 1,
                shards_recovered_by_fec: 9,
                rtt_us: 3_100,
                decode_us_p50: 1_400,
            }),
            ControlMsg::Ping(42),
            ControlMsg::Pong { ping_us: 42, peer_us: 9_000 },
            ControlMsg::Bye { reason: "tchau".into() },
        ];
        for m in msgs {
            let bytes = m.encode().unwrap();
            assert_eq!(ControlMsg::decode(&bytes).unwrap(), m);
        }
    }

    #[test]
    fn input_events_are_small() {
        let bytes = ControlMsg::Pointer(InputEvent::MouseMove { dx: 1, dy: 1 }).encode().unwrap();
        assert!(bytes.len() <= 8, "MouseMove ocupou {} bytes", bytes.len());
    }

    #[test]
    fn garbage_is_rejected() {
        assert!(ControlMsg::decode(&[0xff, 0xff, 0xff]).is_err());
    }
}
