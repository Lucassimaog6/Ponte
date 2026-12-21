//! Padrão sintético: fundo em gradiente + barra vertical que anda 1 coluna
//! de 8 px por frame, para ver travadas e tearing a olho.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use crate::{Capture, CapturedFrame, FrameData, LatestSender, PixelFormat};

pub(crate) fn start(width: u32, height: u32, fps: u32) -> Capture {
    let (tx, rx) = LatestSender::new();
    let running = Arc::new(AtomicBool::new(true));
    let flag = running.clone();
    let thread = std::thread::Builder::new()
        .name("ponte-pattern".into())
        .spawn(move || run(tx, &flag, width, height, fps.max(1)))
        .expect("spawn da thread do padrão");
    Capture {
        rx,
        restore_token: None,
        input: None,
        stop: Some(Box::new(move || running.store(false, Ordering::Relaxed))),
        threads: vec![thread],
    }
}

fn run(tx: LatestSender, running: &AtomicBool, w: u32, h: u32, fps: u32) {
    let period = Duration::from_secs_f64(1.0 / fps as f64);
    let stride = w * 4;
    let mut base = vec![0u8; (stride * h) as usize];
    for y in 0..h {
        for x in 0..w {
            let i = (y * stride + x * 4) as usize;
            base[i] = (x * 255 / w.max(1)) as u8; // B
            base[i + 1] = (y * 255 / h.max(1)) as u8; // G
            base[i + 2] = 64; // R
        }
    }
    let start = Instant::now();
    let mut n: u64 = 0;
    while running.load(Ordering::Relaxed) {
        let mut px = base.clone();
        let bar_x = ((n * 8) % w.max(1) as u64) as u32;
        for y in 0..h {
            for x in bar_x..(bar_x + 8).min(w) {
                let i = (y * stride + x * 4) as usize;
                px[i..i + 3].fill(255);
            }
        }
        let frame = CapturedFrame {
            width: w,
            height: h,
            stride,
            format: PixelFormat::Bgrx,
            data: FrameData::Cpu(px),
            pts_us: ponte_telemetry::now_us(),
        };
        if !tx.send_latest(frame) {
            return;
        }
        n += 1;
        let next = start + period * n as u32;
        if let Some(wait) = next.checked_duration_since(Instant::now()) {
            std::thread::sleep(wait);
        }
    }
}
