//! Estatísticas por janela de tempo (1 s) para o overlay e os logs.

use std::time::{Duration, Instant};

#[derive(Default)]
pub struct Window {
    latency_us: Vec<u32>,
    encode_us: Vec<u32>,
    upload_us: Vec<u32>,
    decode_us: Vec<u32>,
    download_us: Vec<u32>,
    bytes: u64,
    keyframes: u32,
    shown: u32,
}

/// Resumo de uma janela já fechada.
#[derive(Debug, Clone, Default)]
pub struct Summary {
    pub fps: f32,
    pub latency_p50_ms: f32,
    pub latency_p95_ms: f32,
    pub encode_ms: f32,
    pub upload_ms: f32,
    pub decode_ms: f32,
    pub download_ms: f32,
    pub mbps: f32,
    pub keyframes: u32,
}

impl Summary {
    pub fn lines(&self) -> [String; 3] {
        [
            format!("latência p50 {:.1} ms  p95 {:.1} ms", self.latency_p50_ms, self.latency_p95_ms),
            format!(
                "encode {:.1} ms (upload {:.1})  decode {:.1} ms (download {:.1})",
                self.encode_ms, self.upload_ms, self.decode_ms, self.download_ms
            ),
            format!("{:.0} fps  {:.1} Mbps  keyframes {}", self.fps, self.mbps, self.keyframes),
        ]
    }
}

pub struct Stats {
    window: Window,
    started: Instant,
    pub last: Summary,
    pub all_latency_us: Vec<u32>,
}

impl Default for Stats {
    fn default() -> Self {
        Self::new()
    }
}

impl Stats {
    pub fn new() -> Self {
        Self {
            window: Window::default(),
            started: Instant::now(),
            last: Summary::default(),
            all_latency_us: vec![],
        }
    }

    pub fn on_packet(&mut self, bytes: usize, keyframe: bool, encode_us: u32, upload_us: u32) {
        self.window.bytes += bytes as u64;
        self.window.keyframes += keyframe as u32;
        self.window.encode_us.push(encode_us);
        self.window.upload_us.push(upload_us);
    }

    pub fn on_decoded(&mut self, decode_us: u32, download_us: u32) {
        self.window.decode_us.push(decode_us);
        self.window.download_us.push(download_us);
    }

    pub fn on_presented(&mut self, latency_us: u32) {
        self.window.latency_us.push(latency_us);
        self.all_latency_us.push(latency_us);
        self.window.shown += 1;
    }

    /// Frame exibido sem carimbo de tempo utilizável (relógio do host ainda desconhecido).
    pub fn on_shown(&mut self) {
        self.window.shown += 1;
    }

    /// Fecha a janela se passou 1 s; devolve o resumo novo.
    pub fn tick(&mut self) -> Option<&Summary> {
        let elapsed = self.started.elapsed();
        if elapsed < Duration::from_secs(1) {
            return None;
        }
        let w = std::mem::take(&mut self.window);
        let secs = elapsed.as_secs_f32();
        let mut lat = w.latency_us;
        self.last = Summary {
            fps: w.shown as f32 / secs,
            latency_p50_ms: percentile(&mut lat, 0.50),
            latency_p95_ms: percentile(&mut lat, 0.95),
            encode_ms: mean_ms(&w.encode_us),
            upload_ms: mean_ms(&w.upload_us),
            decode_ms: mean_ms(&w.decode_us),
            download_ms: mean_ms(&w.download_us),
            mbps: w.bytes as f32 * 8.0 / secs / 1e6,
            keyframes: w.keyframes,
        };
        self.started = Instant::now();
        Some(&self.last)
    }
}

pub fn percentile(values: &mut [u32], p: f32) -> f32 {
    if values.is_empty() {
        return 0.0;
    }
    values.sort_unstable();
    let idx = ((values.len() - 1) as f32 * p).round() as usize;
    values[idx] as f32 / 1000.0
}

fn mean_ms(values: &[u32]) -> f32 {
    if values.is_empty() {
        return 0.0;
    }
    values.iter().map(|&v| v as f64).sum::<f64>() as f32 / values.len() as f32 / 1000.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentiles() {
        let mut v: Vec<u32> = (1..=100).map(|x| x * 1000).collect();
        assert_eq!(percentile(&mut v, 0.5), 51.0);
        assert_eq!(percentile(&mut v, 0.95), 95.0);
        assert_eq!(percentile(&mut [], 0.5), 0.0);
    }
}
