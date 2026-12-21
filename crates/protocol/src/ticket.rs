//! Ticket de sessão: o servidor autoriza que `client` se conecte a `host`.
//! A assinatura e a verificação ficam em `ponte-crypto`; aqui só o conteúdo.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{DevicePubKey, ProtocolError};

/// Permissões concedidas na sessão (bitflags).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Permissions(pub u32);

impl Permissions {
    pub const VIEW: Self = Self(1 << 0);
    pub const CONTROL_INPUT: Self = Self(1 << 1);
    pub const AUDIO: Self = Self(1 << 2);
    pub const CLIPBOARD: Self = Self(1 << 3);

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionTicket {
    pub session_id: Uuid,
    pub client: DevicePubKey,
    pub host: DevicePubKey,
    pub permissions: Permissions,
    /// Emissão e validade, em segundos Unix.
    pub issued_at: u64,
    pub expires_at: u64,
}

impl SessionTicket {
    /// Bytes canônicos que são assinados pelo servidor.
    pub fn signing_bytes(&self) -> Result<Vec<u8>, ProtocolError> {
        let mut out = b"ponte-ticket-v1\0".to_vec();
        out.extend(postcard::to_stdvec(self)?);
        Ok(out)
    }

    pub fn is_valid_at(&self, now_unix: u64) -> bool {
        self.issued_at <= now_unix.saturating_add(30) && now_unix < self.expires_at
    }
}

/// Ticket + assinatura Ed25519 do servidor, como trafega na rede.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedTicket {
    pub ticket: SessionTicket,
    #[serde(with = "sig_bytes")]
    pub signature: [u8; 64],
}

mod sig_bytes {
    //! serde só implementa arrays até 32 elementos; serializa como sequência de bytes.
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    pub fn serialize<S: Serializer>(v: &[u8; 64], s: S) -> Result<S::Ok, S::Error> {
        s.collect_seq(v.iter())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<[u8; 64], D::Error> {
        let v = Vec::<u8>::deserialize(d)?;
        v.try_into().map_err(|_| D::Error::custom("assinatura precisa de 64 bytes"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permissions() {
        let p = Permissions::VIEW.union(Permissions::AUDIO);
        assert!(p.contains(Permissions::VIEW));
        assert!(!p.contains(Permissions::CONTROL_INPUT));
    }

    #[test]
    fn validity_window() {
        let t = SessionTicket {
            session_id: Uuid::nil(),
            client: DevicePubKey([1; 32]),
            host: DevicePubKey([2; 32]),
            permissions: Permissions::VIEW,
            issued_at: 1000,
            expires_at: 1060,
        };
        assert!(t.is_valid_at(1000));
        assert!(t.is_valid_at(1059));
        assert!(!t.is_valid_at(1060));
        assert!(t.is_valid_at(980), "tolera relógio do host 20 s atrasado");
        assert!(!t.is_valid_at(900));
    }
}
