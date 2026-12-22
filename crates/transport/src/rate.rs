//! Controle de congestionamento do vídeo: decide que fração do bitrate o host
//! usa a partir das estatísticas que o cliente manda a cada segundo.
//!
//! AIMD: cai rápido (×0,7) quando há perda que o FEC não cobriu ou quando o RTT
//! sobe acima do mínimo recente (fila se formando no caminho); sobe devagar
//! (+8%) depois de alguns segundos limpos. Fica entre [`MIN_SCALE`] e 1.
//!
//! Perda sem fila (RTT estável) costuma ser do enlace (Wi-Fi), não de
//! congestionamento: baixar o bitrate não resolve e só piora a imagem, então
//! nesse caso não desce de [`LOSS_ONLY_FLOOR`].

use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

use ponte_protocol::control::ReceiverStats;

pub const MIN_SCALE: f32 = 0.15;
/// Até onde a perda sozinha (sem o RTT subir) derruba o bitrate.
pub const LOSS_ONLY_FLOOR: f32 = 0.4;
/// Perda (frames perdidos / recebidos+perdidos) a partir da qual o bitrate cai.
const LOSS_THRESHOLD: f32 = 0.02;
/// Shards recuperados pelo FEC por frame a partir dos quais não sobe mais.
const FEC_PRESSURE: f32 = 0.5;
/// RTT acima do mínimo recente que indica fila.
const QUEUE_DELAY: Duration = Duration::from_millis(25);
const DECREASE: f32 = 0.7;
const INCREASE: f32 = 1.08;
/// Relatórios limpos seguidos antes de subir.
const CLEAN_TO_INCREASE: u32 = 3;
const MIN_DECREASE_GAP: Duration = Duration::from_millis(900);
const MIN_INCREASE_GAP: Duration = Duration::from_secs(2);
/// Quantas amostras de RTT entram no mínimo de referência (~30 s).
const RTT_WINDOW: usize = 30;

pub struct RateController {
    scale: f32,
    rtts: VecDeque<u32>,
    clean: u32,
    last_change: Option<Instant>,
}

impl Default for RateController {
    fn default() -> Self {
        Self::new()
    }
}

impl RateController {
    pub fn new() -> Self {
        Self { scale: 1.0, rtts: VecDeque::new(), clean: 0, last_change: None }
    }

    pub fn scale(&self) -> f32 {
        self.scale
    }

    /// Processa um relatório do cliente; devolve a nova fração se ela mudou.
    pub fn on_stats(&mut self, s: &ReceiverStats, now: Instant) -> Option<f32> {
        let total = s.frames_received + s.frames_lost;
        if total == 0 {
            return None; // sem vídeo neste intervalo (ex.: esperando o portal)
        }
        let loss = s.frames_lost as f32 / total as f32;
        let fec = s.shards_recovered_by_fec as f32 / total as f32;

        let base_rtt = self.rtts.iter().copied().min();
        if s.rtt_us > 0 {
            self.rtts.push_back(s.rtt_us);
            if self.rtts.len() > RTT_WINDOW {
                self.rtts.pop_front();
            }
        }
        let queued = base_rtt.is_some_and(|base| {
            s.rtt_us > 0 && s.rtt_us.saturating_sub(base) > QUEUE_DELAY.as_micros() as u32
        });
        let since_change = self.last_change.map_or(Duration::MAX, |t| now.duration_since(t));

        let new = if loss > LOSS_THRESHOLD || queued {
            self.clean = 0;
            if since_change < MIN_DECREASE_GAP {
                return None;
            }
            let floor = if queued { MIN_SCALE } else { LOSS_ONLY_FLOOR.min(self.scale) };
            (self.scale * DECREASE).max(floor)
        } else if loss == 0.0 && fec < FEC_PRESSURE {
            self.clean += 1;
            if self.clean < CLEAN_TO_INCREASE || since_change < MIN_INCREASE_GAP {
                return None;
            }
            (self.scale * INCREASE).min(1.0)
        } else {
            self.clean = 0; // perda pequena ou FEC trabalhando: segura
            return None;
        };
        if (new - self.scale).abs() < 0.01 {
            return None;
        }
        self.scale = new;
        self.last_change = Some(now);
        self.clean = 0;
        Some(new)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stats(received: u32, lost: u32, rtt_ms: u32) -> ReceiverStats {
        ReceiverStats {
            frames_received: received,
            frames_lost: lost,
            shards_recovered_by_fec: 0,
            rtt_us: rtt_ms * 1000,
            decode_us_p50: 0,
        }
    }

    #[test]
    fn drops_on_loss_and_recovers_slowly() {
        let mut rc = RateController::new();
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        // Rede limpa: fica no máximo.
        for i in 0..5 {
            assert_eq!(rc.on_stats(&stats(60, 0, 10), at(i)), None);
        }
        // 5% de perda: cai para 70%, e de novo no segundo seguinte.
        assert_eq!(rc.on_stats(&stats(57, 3, 10), at(5)), Some(0.7));
        let s = rc.on_stats(&stats(57, 3, 10), at(6)).unwrap();
        assert!((s - 0.49).abs() < 1e-4);
        // Limpo de novo: só sobe depois de 3 relatórios e 2 s.
        assert_eq!(rc.on_stats(&stats(60, 0, 10), at(7)), None);
        assert_eq!(rc.on_stats(&stats(60, 0, 10), at(8)), None);
        let up = rc.on_stats(&stats(60, 0, 10), at(9)).unwrap();
        assert!(up > 0.49 && up < 0.55);
        // Nunca passa de 1 nem fica abaixo do mínimo.
        for i in 10..200 {
            rc.on_stats(&stats(60, 0, 10), at(i));
        }
        assert_eq!(rc.scale(), 1.0);
        // Perda sem fila: para em LOSS_ONLY_FLOOR.
        for i in 200..230 {
            rc.on_stats(&stats(30, 30, 10), at(i));
        }
        assert_eq!(rc.scale(), LOSS_ONLY_FLOOR);
        // Perda com o RTT subindo (congestionamento): vai até o mínimo.
        for i in 230..260 {
            rc.on_stats(&stats(30, 30, 80), at(i));
        }
        assert_eq!(rc.scale(), MIN_SCALE);
    }

    #[test]
    fn rising_rtt_means_queue() {
        let mut rc = RateController::new();
        let t0 = Instant::now();
        for i in 0..5 {
            rc.on_stats(&stats(60, 0, 12), t0 + Duration::from_secs(i));
        }
        // Sem perda, mas o RTT subiu 40 ms: fila no caminho, reduz.
        assert_eq!(rc.on_stats(&stats(60, 0, 52), t0 + Duration::from_secs(5)), Some(0.7));
    }

    #[test]
    fn small_loss_holds() {
        let mut rc = RateController::new();
        let t0 = Instant::now();
        rc.on_stats(&stats(60, 0, 10), t0);
        rc.scale = 0.5;
        // 1 frame em 100 (1%): não cai, mas também não sobe.
        for i in 1..10 {
            assert_eq!(rc.on_stats(&stats(99, 1, 10), t0 + Duration::from_secs(i)), None);
        }
        assert_eq!(rc.scale(), 0.5);
    }
}
