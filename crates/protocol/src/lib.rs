//! Tipos compartilhados entre app, daemon e servidor.
//!
//! - [`media`]: cabeçalho binário dos pacotes UDP de mídia (caminho quente, sem serde).
//! - [`control`]: mensagens de controle cliente ↔ host (postcard, dentro do canal cifrado).
//! - [`signaling`]: mensagens daemon/app ↔ servidor (JSON via WebSocket).
//! - [`ticket`]: ticket de sessão emitido e assinado pelo servidor.
//! - [`api`]: corpos JSON da API REST do servidor.

pub mod api;
pub mod control;
pub mod media;
pub mod signaling;
pub mod ticket;

/// Versão do protocolo de rede. Incrementar a cada mudança incompatível.
pub const PROTOCOL_VERSION: u16 = 1;

/// Chave pública Ed25519 de um dispositivo (32 bytes).
#[derive(Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct DevicePubKey(pub [u8; 32]);

impl std::fmt::Debug for DevicePubKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "DevicePubKey(")?;
        for b in &self.0[..6] {
            write!(f, "{b:02x}")?;
        }
        write!(f, "…)")
    }
}

impl std::fmt::Display for DevicePubKey {
    /// Hexadecimal, 64 caracteres.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.iter().try_for_each(|b| write!(f, "{b:02x}"))
    }
}

impl std::str::FromStr for DevicePubKey {
    type Err = ProtocolError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let s = s.trim();
        if s.len() != 64 || !s.is_ascii() {
            return Err(ProtocolError::Invalid("chave deve ter 64 dígitos hexadecimais"));
        }
        let mut out = [0u8; 32];
        for (i, b) in out.iter_mut().enumerate() {
            *b = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16)
                .map_err(|_| ProtocolError::Invalid("chave com dígito não hexadecimal"))?;
        }
        Ok(Self(out))
    }
}

/// Erros de (de)serialização do protocolo.
#[derive(Debug, thiserror::Error)]
pub enum ProtocolError {
    #[error("pacote curto demais: {0} bytes")]
    TooShort(usize),
    #[error("versão de protocolo incompatível: {0}")]
    BadVersion(u8),
    #[error("tipo de pacote desconhecido: {0}")]
    UnknownKind(u8),
    #[error("campo inválido: {0}")]
    Invalid(&'static str),
    #[error("postcard: {0}")]
    Postcard(#[from] postcard::Error),
}

#[cfg(test)]
mod tests {
    use super::DevicePubKey;

    #[test]
    fn pubkey_hex_round_trip() {
        let k = DevicePubKey(std::array::from_fn(|i| i as u8 * 7));
        let text = k.to_string();
        assert_eq!(text.len(), 64);
        assert_eq!(text.parse::<DevicePubKey>().unwrap(), k);
        assert!("zz".parse::<DevicePubKey>().is_err());
        assert!(text.replace('0', "g").parse::<DevicePubKey>().is_err());
    }
}
