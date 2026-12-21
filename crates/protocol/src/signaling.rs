//! Mensagens do WebSocket entre app/daemon e o servidor (JSON).

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::ticket::{Permissions, SignedTicket};

/// Endereço onde o host aceita conexões UDP (ex.: IP do Tailscale).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Endpoint {
    pub addr: std::net::SocketAddr,
    pub kind: EndpointKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EndpointKind {
    Tailscale,
    Lan,
    /// Candidatos ICE (Fase 8).
    Ice,
}

/// Dispositivo → servidor.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DeviceToServer {
    /// Resposta ao [`ServerToDevice::Challenge`]: prova a posse da chave do
    /// dispositivo assinando [`crate::api::ws_auth_message`] (hex).
    Auth {
        device_id: Uuid,
        signature: String,
        endpoints: Vec<Endpoint>,
        available: bool,
    },
    /// Atualiza endereços/disponibilidade depois de autenticado.
    Announce {
        endpoints: Vec<Endpoint>,
        available: bool,
    },
    /// Host responde a um pedido de conexão.
    ConnectDecision {
        request_id: Uuid,
        accept: bool,
    },
    Heartbeat,
}

/// Servidor → dispositivo.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerToDevice {
    /// Primeira mensagem do servidor: o dispositivo assina o `nonce`.
    Challenge {
        nonce: String,
    },
    /// Autenticado; presença registrada.
    Welcome {
        device_id: Uuid,
        username: String,
    },
    /// Erro fatal (o servidor fecha o WS em seguida).
    Error {
        message: String,
    },
    /// Alguém quer se conectar a este host; precisa de decisão do usuário.
    ConnectRequest {
        request_id: Uuid,
        from_user: String,
        from_device: String,
        permissions: Permissions,
    },
    /// Sessão autorizada: o cliente recebe o ticket e os endpoints do host;
    /// o host recebe o mesmo ticket para saber quem esperar.
    SessionReady {
        ticket: SignedTicket,
        host_endpoints: Vec<Endpoint>,
    },
    ConnectDenied {
        request_id: Uuid,
        reason: String,
    },
    /// Mudança de presença de um dispositivo visível para o usuário.
    Presence {
        device_id: Uuid,
        online: bool,
        available: bool,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_shape_is_tagged() {
        let msg = DeviceToServer::Auth {
            device_id: Uuid::nil(),
            signature: "00".into(),
            endpoints: vec![Endpoint {
                addr: "100.64.0.1:47900".parse().unwrap(),
                kind: EndpointKind::Tailscale,
            }],
            available: true,
        };
        let json = serde_json::to_value(&msg).unwrap();
        assert_eq!(json["type"], "auth");
        assert_eq!(json["endpoints"][0]["kind"], "tailscale");
        let back: DeviceToServer = serde_json::from_value(json).unwrap();
        assert_eq!(back, msg);
    }
}
