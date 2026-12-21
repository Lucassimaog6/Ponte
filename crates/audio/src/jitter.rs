//! Fila de amostras entre a rede e a placa de som.
//!
//! - Começa a tocar com [`START_MS`] na fila (absorve variação de chegada).
//! - Se esvaziar no meio, toca silêncio e volta a esperar [`START_MS`].
//! - Se passar de [`MAX_MS`] (rajada da rede ou relógio do host mais rápido),
//!   descarta o mais antigo até [`TRIM_TO_MS`]: latência não pode acumular.

use std::collections::VecDeque;

use crate::{CHANNELS, SAMPLE_RATE};

pub const START_MS: usize = 10;
pub const MAX_MS: usize = 40;
pub const TRIM_TO_MS: usize = 15;

const fn samples(ms: usize) -> usize {
    SAMPLE_RATE as usize / 1000 * ms * CHANNELS
}

#[derive(Debug, Default, Clone, Copy)]
pub struct JitterStats {
    /// Vezes em que a fila esvaziou e tocou silêncio.
    pub underruns: u32,
    /// Milissegundos descartados por excesso de fila.
    pub dropped_ms: u32,
    /// Pacotes que não chegaram (recuperados por FEC/PLC ou não).
    pub lost: u32,
    /// Tamanho atual da fila em ms.
    pub queued_ms: f32,
}

#[derive(Debug, Default)]
pub struct JitterBuffer {
    queue: VecDeque<f32>,
    playing: bool,
    stats: JitterStats,
}

impl JitterBuffer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, interleaved: &[f32]) {
        self.queue.extend(interleaved);
        if self.queue.len() > samples(MAX_MS) {
            let excess = self.queue.len() - samples(TRIM_TO_MS);
            // Mantém o alinhamento dos canais.
            let excess = excess - excess % CHANNELS;
            self.queue.drain(..excess);
            self.stats.dropped_ms += (excess / samples(1)) as u32;
        }
    }

    pub fn count_lost(&mut self, n: u32) {
        self.stats.lost += n;
    }

    /// Preenche `out` (F32LE intercalado) com o que houver; o resto vira silêncio.
    pub fn pop_into(&mut self, out: &mut [u8]) {
        let wanted = out.len() / 4;
        if !self.playing && self.queue.len() >= samples(START_MS) {
            self.playing = true;
        }
        let mut written = 0;
        if self.playing {
            for (slot, sample) in
                out.as_chunks_mut::<4>().0.iter_mut().zip(self.queue.drain(..wanted.min(self.queue.len())))
            {
                slot.copy_from_slice(&sample.to_le_bytes());
                written += 1;
            }
            if written < wanted {
                self.playing = false;
                self.stats.underruns += 1;
            }
        }
        out[written * 4..].fill(0);
    }

    pub fn stats(&self) -> JitterStats {
        JitterStats { queued_ms: self.queue.len() as f32 / samples(1) as f32, ..self.stats }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pop(j: &mut JitterBuffer, ms: usize) -> Vec<f32> {
        let mut out = vec![0u8; samples(ms) * 4];
        j.pop_into(&mut out);
        out.as_chunks::<4>().0.iter().map(|c| f32::from_le_bytes(*c)).collect()
    }

    #[test]
    fn prebuffers_then_plays() {
        let mut j = JitterBuffer::new();
        j.push(&vec![1.0; samples(5)]);
        assert!(pop(&mut j, 5).iter().all(|&s| s == 0.0), "ainda enchendo");
        j.push(&vec![1.0; samples(5)]);
        assert!(pop(&mut j, 5).iter().all(|&s| s == 1.0));
    }

    #[test]
    fn underrun_plays_silence_and_counts() {
        let mut j = JitterBuffer::new();
        j.push(&vec![1.0; samples(10)]);
        let out = pop(&mut j, 15);
        assert!(out[..samples(10)].iter().all(|&s| s == 1.0));
        assert!(out[samples(10)..].iter().all(|&s| s == 0.0));
        assert_eq!(j.stats().underruns, 1);
    }

    #[test]
    fn trims_when_queue_grows() {
        let mut j = JitterBuffer::new();
        j.push(&vec![1.0; samples(50)]);
        let s = j.stats();
        assert_eq!(s.queued_ms, TRIM_TO_MS as f32);
        assert_eq!(s.dropped_ms, 35);
    }
}
