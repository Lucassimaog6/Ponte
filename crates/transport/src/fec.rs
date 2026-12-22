//! Fragmentação de frames + paridade Reed-Solomon, e remontagem no receptor.
//!
//! Cada frame vira `n` shards de dados do mesmo tamanho (o último com
//! preenchimento) mais `k` shards de paridade. Com quaisquer `n` dos `n + k`
//! shards o receptor reconstrói o frame. O payload carrega um prefixo com o
//! tamanho real e os tempos de encode do host.
//!
//! O receptor entrega os frames **em ordem**. Um frame que não dá para
//! reconstruir é declarado perdido quando um frame posterior fica completo, ou
//! quando passa do prazo. Depois de uma perda nenhum frame é entregue até chegar
//! um keyframe, porque os P-frames seguintes dependem do que se perdeu.

use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

use ponte_protocol::media::{MediaHeader, MediaKind, flags};

use crate::{SHARD_BYTES, TransportError};

/// tamanho (u32) + encode_us (u32) + upload_us (u32)
const PREFIX: usize = 12;
/// Frames pendentes demais indicam lixo ou um fluxo quebrado: descarta os mais velhos.
const MAX_PENDING: usize = 256;

/// Frame codificado a enviar.
#[derive(Debug, Clone, Copy)]
pub struct OutgoingFrame<'a> {
    pub frame_id: u32,
    pub pts_us: u64,
    pub keyframe: bool,
    pub encode_us: u32,
    pub upload_us: u32,
    pub data: &'a [u8],
}

/// Quantos shards de paridade usar para `data_shards` shards de dados.
pub fn parity_count(data_shards: usize, fec_percent: u8) -> usize {
    if fec_percent == 0 {
        return 0;
    }
    // Frames pequenos (1–3 shards) recebem pelo menos 2 de paridade: são a maioria
    // dos frames numa tela parada e custam pouco.
    (data_shards * fec_percent as usize).div_ceil(100).max(2)
}

/// Divide um frame em shards (dados + paridade), prontos para cifrar e enviar.
pub fn shard_frame(
    frame: &OutgoingFrame,
    fec_percent: u8,
) -> Result<Vec<(MediaHeader, Vec<u8>)>, TransportError> {
    let total_len = PREFIX + frame.data.len();
    let n = total_len.div_ceil(SHARD_BYTES);
    // Shards iguais, do menor tamanho par que comporta tudo (o RS exige par).
    let shard_bytes = total_len.div_ceil(n).next_multiple_of(2);
    let k = parity_count(n, fec_percent);
    if n + k > u16::MAX as usize {
        return Err(TransportError::Fec(format!("frame grande demais: {} bytes", frame.data.len())));
    }

    let mut buf = Vec::with_capacity(n * shard_bytes);
    buf.extend_from_slice(&(frame.data.len() as u32).to_be_bytes());
    buf.extend_from_slice(&frame.encode_us.to_be_bytes());
    buf.extend_from_slice(&frame.upload_us.to_be_bytes());
    buf.extend_from_slice(frame.data);
    buf.resize(n * shard_bytes, 0);
    let originals: Vec<&[u8]> = buf.chunks_exact(shard_bytes).collect();

    let header = |index: usize, parity: bool| MediaHeader {
        kind: MediaKind::Video,
        flags: if frame.keyframe { flags::KEYFRAME } else { 0 } | if parity { flags::PARITY } else { 0 },
        frame_id: frame.frame_id,
        shard_index: index as u16,
        shard_total: (n + k) as u16,
        data_shards: n as u16,
        pts_us: frame.pts_us,
    };
    let mut out: Vec<_> = originals.iter().enumerate().map(|(i, s)| (header(i, false), s.to_vec())).collect();
    if k > 0 {
        let parity =
            reed_solomon_simd::encode(n, k, &originals).map_err(|e| TransportError::Fec(e.to_string()))?;
        out.extend(parity.into_iter().enumerate().map(|(i, s)| (header(n + i, true), s)));
    }
    Ok(out)
}

/// Frame remontado no receptor.
#[derive(Debug, Clone)]
pub struct ReceivedFrame {
    pub frame_id: u32,
    pub pts_us: u64,
    pub keyframe: bool,
    pub encode_us: u32,
    pub upload_us: u32,
    pub data: Vec<u8>,
    /// Precisou da paridade para reconstruir.
    pub recovered: bool,
}

#[derive(Debug)]
pub enum Output {
    Frame(ReceivedFrame),
    /// Frames declarados perdidos; daqui em diante só entra keyframe.
    Lost {
        frames: u32,
    },
}

/// Contadores acumulados desde a criação.
#[derive(Debug, Default, Clone, Copy)]
pub struct ReassemblyStats {
    pub frames: u32,
    pub lost: u32,
    pub recovered: u32,
    /// Frames completos descartados enquanto se esperava um keyframe.
    pub skipped: u32,
}

struct Partial {
    data_shards: usize,
    total: usize,
    shard_bytes: usize,
    keyframe: bool,
    pts_us: u64,
    shards: Vec<Option<Vec<u8>>>,
    received: usize,
    first_seen: Instant,
    done: Option<ReceivedFrame>,
}

impl Partial {
    fn new(h: &MediaHeader, shard_bytes: usize, now: Instant) -> Self {
        Self {
            data_shards: h.data_shards as usize,
            total: h.shard_total as usize,
            shard_bytes,
            keyframe: h.is_keyframe(),
            pts_us: h.pts_us,
            shards: vec![None; h.shard_total as usize],
            received: 0,
            first_seen: now,
            done: None,
        }
    }

    fn matches(&self, h: &MediaHeader, len: usize) -> bool {
        self.data_shards == h.data_shards as usize
            && self.total == h.shard_total as usize
            && self.shard_bytes == len
    }

    fn add(&mut self, frame_id: u32, index: usize, payload: &[u8]) {
        if self.done.is_some() || self.shards[index].is_some() {
            return;
        }
        self.shards[index] = Some(payload.to_vec());
        self.received += 1;
        if self.received >= self.data_shards {
            self.done = self.assemble(frame_id);
        }
    }

    fn assemble(&mut self, frame_id: u32) -> Option<ReceivedFrame> {
        let n = self.data_shards;
        let recovered = self.shards[..n].iter().any(Option::is_none);
        let mut buf = Vec::with_capacity(n * self.shard_bytes);
        if recovered {
            let originals =
                self.shards[..n].iter().enumerate().filter_map(|(i, s)| s.as_ref().map(|s| (i, s)));
            let parity = self.shards[n..].iter().enumerate().filter_map(|(i, s)| s.as_ref().map(|s| (i, s)));
            let mut restored = reed_solomon_simd::decode(n, self.total - n, originals, parity)
                .inspect_err(|e| tracing::warn!(frame_id, error = %e, "FEC falhou"))
                .ok()?;
            for (i, shard) in self.shards[..n].iter().enumerate() {
                match shard {
                    Some(s) => buf.extend_from_slice(s),
                    None => buf.extend_from_slice(&restored.remove(&i)?),
                }
            }
        } else {
            self.shards[..n].iter().flatten().for_each(|s| buf.extend_from_slice(s));
        }
        if buf.len() < PREFIX {
            return None;
        }
        let u32_at = |i: usize| u32::from_be_bytes(buf[i..i + 4].try_into().expect("4 bytes"));
        let (len, encode_us, upload_us) = (u32_at(0) as usize, u32_at(4), u32_at(8));
        if PREFIX + len > buf.len() {
            tracing::warn!(frame_id, len, "tamanho de frame inconsistente");
            return None;
        }
        buf.truncate(PREFIX + len);
        buf.drain(..PREFIX);
        self.shards.clear(); // libera a memória dos shards
        Some(ReceivedFrame {
            frame_id,
            pts_us: self.pts_us,
            keyframe: self.keyframe,
            encode_us,
            upload_us,
            data: buf,
            recovered,
        })
    }
}

/// Remonta frames a partir dos shards e decide o que entregar ao decoder.
pub struct Reassembler {
    pending: BTreeMap<u32, Partial>,
    /// Próximo frame a entregar.
    next: Option<u32>,
    need_keyframe: bool,
    timeout: Duration,
    stats: ReassemblyStats,
}

impl Reassembler {
    /// `timeout`: quanto esperar pelos shards de um frame incompleto antes de
    /// declará-lo perdido.
    pub fn new(timeout: Duration) -> Self {
        Self {
            pending: BTreeMap::new(),
            next: None,
            need_keyframe: true,
            timeout,
            stats: ReassemblyStats::default(),
        }
    }

    pub fn stats(&self) -> ReassemblyStats {
        self.stats
    }

    /// Nova conexão com o host (a numeração dos frames recomeça): descarta o
    /// que estava pela metade e espera um keyframe. As estatísticas continuam.
    pub fn reset(&mut self) {
        self.pending.clear();
        self.next = None;
        self.need_keyframe = true;
    }

    /// Esperando keyframe (no início ou depois de perda): hora de pedir um ao host.
    pub fn needs_keyframe(&self) -> bool {
        self.need_keyframe
    }

    pub fn push(&mut self, h: &MediaHeader, payload: &[u8], now: Instant, out: &mut Vec<Output>) {
        if self.next.is_some_and(|next| h.frame_id < next)
            || payload.is_empty()
            || !payload.len().is_multiple_of(2)
        {
            return; // atrasado (já entregue ou dado como perdido) ou inválido
        }
        let partial = self.pending.entry(h.frame_id).or_insert_with(|| Partial::new(h, payload.len(), now));
        if !partial.matches(h, payload.len()) {
            tracing::debug!(frame_id = h.frame_id, "shard inconsistente com o frame; ignorado");
            return;
        }
        partial.add(h.frame_id, h.shard_index as usize, payload);
        while self.pending.len() > MAX_PENDING {
            self.pending.pop_first();
        }
        self.drain(now, out);
    }

    /// Declara perdas por prazo; chamar periodicamente mesmo sem pacotes.
    pub fn poll(&mut self, now: Instant, out: &mut Vec<Output>) {
        self.drain(now, out);
    }

    fn drain(&mut self, now: Instant, out: &mut Vec<Output>) {
        while let Some((&first_id, first)) = self.pending.first_key_value() {
            let next = *self.next.get_or_insert(first_id);
            if first_id == next && first.done.is_some() {
                let frame = self.pending.pop_first().expect("existe").1.done.expect("completo");
                self.next = Some(next.wrapping_add(1));
                self.deliver(frame, out);
                continue;
            }
            // `next` está faltando ou incompleto. Desiste dele se algo mais novo já
            // chegou inteiro ou se o mais antigo pendente passou do prazo.
            let newer_done = self.pending.range(next.saturating_add(1)..).any(|(_, p)| p.done.is_some());
            let expired = now.duration_since(first.first_seen) > self.timeout;
            if !(newer_done || expired) {
                break;
            }
            if first_id == next {
                self.pending.pop_first();
            }
            self.next = Some(next.wrapping_add(1));
            self.need_keyframe = true;
            self.stats.lost += 1;
            // Em ordem com as entregas: um keyframe logo depois encerra a perda.
            match out.last_mut() {
                Some(Output::Lost { frames }) => *frames += 1,
                _ => out.push(Output::Lost { frames: 1 }),
            }
        }
    }

    fn deliver(&mut self, frame: ReceivedFrame, out: &mut Vec<Output>) {
        if self.need_keyframe && !frame.keyframe {
            self.stats.skipped += 1;
            return;
        }
        self.need_keyframe = false;
        self.stats.frames += 1;
        self.stats.recovered += frame.recovered as u32;
        out.push(Output::Frame(frame));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(id: u32, len: usize, keyframe: bool) -> (Vec<u8>, OutgoingFrame<'static>) {
        let data: Vec<u8> = (0..len).map(|i| (i * 31 + id as usize) as u8).collect();
        let leaked: &'static [u8] = Box::leak(data.clone().into_boxed_slice());
        (
            data,
            OutgoingFrame {
                frame_id: id,
                pts_us: id as u64 * 16_666,
                keyframe,
                encode_us: 3,
                upload_us: 1,
                data: leaked,
            },
        )
    }

    fn frames_of(out: &[Output]) -> Vec<u32> {
        out.iter()
            .filter_map(|o| match o {
                Output::Frame(f) => Some(f.frame_id),
                Output::Lost { .. } => None,
            })
            .collect()
    }

    #[test]
    fn sizes_and_parity() {
        let (_, f) = frame(0, 100, true);
        let shards = shard_frame(&f, 20).unwrap();
        assert_eq!(shards.len(), 1 + 2);
        assert!(shards.iter().all(|(_, s)| s.len() == 112)); // 100 + prefixo, par
        let (_, f) = frame(0, 100_000, true);
        let shards = shard_frame(&f, 20).unwrap();
        let n = (100_000 + PREFIX).div_ceil(SHARD_BYTES);
        assert_eq!(shards.len(), n + (n * 20).div_ceil(100));
        assert!(shards.iter().all(|(_, s)| s.len() <= SHARD_BYTES && s.len() % 2 == 0));
        assert_eq!(parity_count(10, 0), 0);
    }

    #[test]
    fn reassembles_with_losses_up_to_parity() {
        let (data, f) = frame(0, 50_000, true);
        let shards = shard_frame(&f, 20).unwrap();
        let n = shards[0].0.data_shards as usize;
        let k = shards.len() - n;
        let mut r = Reassembler::new(Duration::from_millis(50));
        let mut out = vec![];
        let now = Instant::now();
        // perde exatamente `k` shards, espalhados entre dados e paridade
        let stride = shards.len() / k;
        for (i, (h, s)) in shards.iter().enumerate() {
            if !(i % stride == 0 && i / stride < k) {
                r.push(h, s, now, &mut out);
            }
        }
        let [Output::Frame(got)] = out.as_slice() else { panic!("esperava 1 frame: {out:?}") };
        assert_eq!(got.data, data);
        assert!(got.recovered);
        assert_eq!((got.encode_us, got.upload_us), (3, 1));
    }

    #[test]
    fn loss_waits_for_keyframe() {
        let mut r = Reassembler::new(Duration::from_millis(50));
        let mut out = vec![];
        let now = Instant::now();
        let send = |r: &mut Reassembler, out: &mut Vec<Output>, id, key, drop_all: bool| {
            let (_, f) = frame(id, 3_000, key);
            for (h, s) in shard_frame(&f, 20).unwrap() {
                if !drop_all {
                    r.push(&h, &s, now, out);
                }
            }
        };
        send(&mut r, &mut out, 0, true, false);
        send(&mut r, &mut out, 1, false, false);
        send(&mut r, &mut out, 2, false, true); // perdido por inteiro
        send(&mut r, &mut out, 3, false, false); // completo, mas depende do 2
        assert!(r.needs_keyframe());
        send(&mut r, &mut out, 4, true, false);
        assert!(!r.needs_keyframe());
        send(&mut r, &mut out, 5, false, false);
        assert_eq!(frames_of(&out), [0, 1, 4, 5]);
        // a perda aparece antes do keyframe que a resolve
        let lost_at = out.iter().position(|o| matches!(o, Output::Lost { frames: 1 })).unwrap();
        let key_at = out.iter().position(|o| matches!(o, Output::Frame(f) if f.frame_id == 4)).unwrap();
        assert!(lost_at < key_at);
        let s = r.stats();
        assert_eq!((s.frames, s.lost, s.skipped), (4, 1, 1));
    }

    #[test]
    fn incomplete_frame_expires() {
        let mut r = Reassembler::new(Duration::from_millis(50));
        let mut out = vec![];
        let t0 = Instant::now();
        let (_, f) = frame(0, 20_000, true);
        let shards = shard_frame(&f, 0).unwrap();
        for (h, s) in &shards[1..] {
            r.push(h, s, t0, &mut out);
        }
        r.poll(t0 + Duration::from_millis(10), &mut out);
        assert!(out.is_empty());
        r.poll(t0 + Duration::from_millis(60), &mut out);
        assert!(matches!(out.as_slice(), [Output::Lost { frames: 1 }]));
        // shard atrasado do frame já descartado é ignorado
        r.push(&shards[0].0, &shards[0].1, t0 + Duration::from_millis(61), &mut out);
        assert_eq!(out.len(), 1);
    }

    #[test]
    fn random_two_percent_loss() {
        // 600 frames (~10 s a 60 fps) de 25 KB com 2% de perda: quase tudo se
        // recupera pela paridade, sem precisar de keyframe.
        let mut rng = 0x2545_f491_4f6c_dd1du64;
        let mut rand = move || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            (rng % 10_000) as f64 / 10_000.0
        };
        let mut r = Reassembler::new(Duration::from_millis(50));
        let mut out = vec![];
        let now = Instant::now();
        for id in 0..600 {
            let (_, f) = frame(id, 25_000, id == 0);
            for (h, s) in shard_frame(&f, 20).unwrap() {
                if rand() >= 0.02 {
                    r.push(&h, &s, now, &mut out);
                }
            }
        }
        let s = r.stats();
        assert!(s.lost <= 2, "{s:?}");
        assert!(s.recovered > 100, "{s:?}");
    }
}
