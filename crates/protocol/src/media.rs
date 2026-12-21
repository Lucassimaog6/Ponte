//! Cabeçalho dos pacotes de mídia (vídeo/áudio) enviados por UDP.
//!
//! Layout fixo, big-endian, [`MediaHeader::LEN`] bytes:
//!
//! ```text
//! 0      1      2        4         8        10       12       14       22
//! | ver  | kind | flags  | frame_id| shard  | total  | data   | pts_us |
//! | u8   | u8   | u16    | u32     | u16    | u16    | u16    | u64    |
//! ```
//!
//! Um frame codificado é dividido em `data_shards` fragmentos de payload e
//! `total - data_shards` fragmentos de paridade (FEC Reed-Solomon).

use crate::ProtocolError;

/// Datagrama UDP máximo, cifra incluída. MTU do Tailscale (1280) − IPv6 (40) − UDP (8) = 1232; 1200 deixa folga.
pub const MAX_DATAGRAM: usize = 1200;

/// Versão do layout do cabeçalho de mídia.
pub const MEDIA_HEADER_VERSION: u8 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum MediaKind {
    Video = 1,
    Audio = 2,
}

impl TryFrom<u8> for MediaKind {
    type Error = ProtocolError;
    fn try_from(v: u8) -> Result<Self, Self::Error> {
        match v {
            1 => Ok(Self::Video),
            2 => Ok(Self::Audio),
            other => Err(ProtocolError::UnknownKind(other)),
        }
    }
}

/// Flags do frame.
pub mod flags {
    /// O frame é um keyframe (IDR) — o decoder pode recomeçar daqui.
    pub const KEYFRAME: u16 = 1 << 0;
    /// Fragmento de paridade FEC (não contém payload original).
    pub const PARITY: u16 = 1 << 1;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MediaHeader {
    pub kind: MediaKind,
    pub flags: u16,
    /// Contador monotônico por stream (com wrap-around).
    pub frame_id: u32,
    /// Índice deste fragmento dentro do frame (0..total).
    pub shard_index: u16,
    /// Total de fragmentos (dados + paridade).
    pub shard_total: u16,
    /// Quantos dos fragmentos são de dados.
    pub data_shards: u16,
    /// Timestamp de captura no host, em microssegundos.
    pub pts_us: u64,
}

impl MediaHeader {
    pub const LEN: usize = 22;

    pub fn is_keyframe(&self) -> bool {
        self.flags & flags::KEYFRAME != 0
    }

    pub fn is_parity(&self) -> bool {
        self.flags & flags::PARITY != 0
    }

    fn validate(&self) -> Result<(), ProtocolError> {
        if self.shard_total == 0 || self.data_shards == 0 {
            return Err(ProtocolError::Invalid("frame sem fragmentos"));
        }
        if self.data_shards > self.shard_total {
            return Err(ProtocolError::Invalid("data_shards > shard_total"));
        }
        if self.shard_index >= self.shard_total {
            return Err(ProtocolError::Invalid("shard_index fora do intervalo"));
        }
        Ok(())
    }

    /// Escreve o cabeçalho em `out[..LEN]`.
    pub fn write(&self, out: &mut [u8]) -> Result<(), ProtocolError> {
        self.validate()?;
        if out.len() < Self::LEN {
            return Err(ProtocolError::TooShort(out.len()));
        }
        out[0] = MEDIA_HEADER_VERSION;
        out[1] = self.kind as u8;
        out[2..4].copy_from_slice(&self.flags.to_be_bytes());
        out[4..8].copy_from_slice(&self.frame_id.to_be_bytes());
        out[8..10].copy_from_slice(&self.shard_index.to_be_bytes());
        out[10..12].copy_from_slice(&self.shard_total.to_be_bytes());
        out[12..14].copy_from_slice(&self.data_shards.to_be_bytes());
        out[14..22].copy_from_slice(&self.pts_us.to_be_bytes());
        Ok(())
    }

    /// Lê um cabeçalho e devolve o resto do datagrama (payload).
    pub fn parse(buf: &[u8]) -> Result<(Self, &[u8]), ProtocolError> {
        if buf.len() < Self::LEN {
            return Err(ProtocolError::TooShort(buf.len()));
        }
        if buf[0] != MEDIA_HEADER_VERSION {
            return Err(ProtocolError::BadVersion(buf[0]));
        }
        let u16_at = |i: usize| u16::from_be_bytes([buf[i], buf[i + 1]]);
        let header = Self {
            kind: MediaKind::try_from(buf[1])?,
            flags: u16_at(2),
            frame_id: u32::from_be_bytes(buf[4..8].try_into().expect("4 bytes")),
            shard_index: u16_at(8),
            shard_total: u16_at(10),
            data_shards: u16_at(12),
            pts_us: u64::from_be_bytes(buf[14..22].try_into().expect("8 bytes")),
        };
        header.validate()?;
        Ok((header, &buf[Self::LEN..]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> MediaHeader {
        MediaHeader {
            kind: MediaKind::Video,
            flags: flags::KEYFRAME,
            frame_id: 0xDEAD_BEEF,
            shard_index: 3,
            shard_total: 12,
            data_shards: 10,
            pts_us: 1_234_567_890_123,
        }
    }

    #[test]
    fn round_trip() {
        let h = sample();
        let mut buf = [0u8; MAX_DATAGRAM];
        h.write(&mut buf).unwrap();
        buf[MediaHeader::LEN..MediaHeader::LEN + 3].copy_from_slice(b"abc");
        let (parsed, payload) = MediaHeader::parse(&buf[..MediaHeader::LEN + 3]).unwrap();
        assert_eq!(parsed, h);
        assert!(parsed.is_keyframe());
        assert!(!parsed.is_parity());
        assert_eq!(payload, b"abc");
    }

    #[test]
    fn rejects_short_and_bad_version() {
        assert!(matches!(MediaHeader::parse(&[1; 5]), Err(ProtocolError::TooShort(5))));
        let mut buf = [0u8; MediaHeader::LEN];
        sample().write(&mut buf).unwrap();
        buf[0] = 99;
        assert!(matches!(MediaHeader::parse(&buf), Err(ProtocolError::BadVersion(99))));
    }

    #[test]
    fn rejects_inconsistent_shards() {
        let mut buf = [0u8; MediaHeader::LEN];
        let bad = MediaHeader { shard_index: 12, ..sample() };
        assert!(bad.write(&mut buf).is_err());
        let bad = MediaHeader { data_shards: 13, ..sample() };
        assert!(bad.write(&mut buf).is_err());
    }

    #[test]
    fn fits_tailscale_mtu() {
        // 1280 (MTU tailscale0) − 40 IPv6 − 8 UDP = 1232 disponíveis.
        const { assert!(MAX_DATAGRAM <= 1232) };
    }
}
