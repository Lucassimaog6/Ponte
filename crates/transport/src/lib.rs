//! Transporte de mídia e controle entre host e cliente: UDP direto (Tailscale),
//! cifrado com Noise IK, com fragmentação + FEC Reed-Solomon por frame e
//! recuperação de perdas por keyframe sob demanda.

pub mod fec;
pub mod rate;
pub mod session;

use std::net::SocketAddr;

use ponte_protocol::media::{MAX_DATAGRAM, MediaHeader};

pub use fec::{OutgoingFrame, Output, Reassembler, ReassemblyStats, ReceivedFrame, shard_frame};
pub use rate::RateController;
pub use session::{Accepted, Incoming, Listener, RecvBuf, Session};

/// Bytes de frame por shard: o que sobra do datagrama depois da cifra e do cabeçalho.
pub const SHARD_BYTES: usize = MAX_DATAGRAM - session::DATA_OVERHEAD - MediaHeader::LEN;
const _: () = assert!(SHARD_BYTES.is_multiple_of(2), "o Reed-Solomon exige shards de tamanho par");

/// Porta UDP padrão do host.
pub const DEFAULT_PORT: u16 = 47900;

#[derive(Debug, thiserror::Error)]
pub enum TransportError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("noise: {0}")]
    Noise(#[from] snow::Error),
    #[error(transparent)]
    Protocol(#[from] ponte_protocol::ProtocolError),
    #[error(transparent)]
    Crypto(#[from] ponte_crypto::CryptoError),
    #[error("postcard: {0}")]
    Postcard(#[from] postcard::Error),
    #[error("FEC: {0}")]
    Fec(String),
    #[error("pacote grande demais: {0} bytes")]
    TooLarge(usize),
    #[error("tempo esgotado: {0}")]
    Timeout(&'static str),
    #[error("recusado: {0}")]
    Rejected(String),
}

/// Fonte de endereços do outro lado. Hoje só o IP direto (Tailscale); na Fase 8,
/// candidatos ICE.
pub trait PathProvider: Send {
    fn remote_candidates(&self) -> Vec<SocketAddr>;
}

pub struct DirectPath(pub SocketAddr);

impl PathProvider for DirectPath {
    fn remote_candidates(&self) -> Vec<SocketAddr> {
        vec![self.0]
    }
}
