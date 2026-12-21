//! Logs e relógio compartilhados por todos os binários.

use std::{path::PathBuf, sync::OnceLock, time::Instant};

use tracing_subscriber::{EnvFilter, fmt};

/// Configura `tracing` lendo `RUST_LOG` (padrão: `info` para crates `ponte*`).
pub fn init(binary: &str) {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn,ponte=info"));
    // Logs no stderr: o stdout fica para a saída dos comandos (ex.: `ponte key`).
    fmt().with_env_filter(filter).with_target(true).with_writer(std::io::stderr).init();
    now_us(); // fixa a origem do relógio
    tracing::info!(binary, version = env!("CARGO_PKG_VERSION"), "iniciando");
}

/// Microssegundos monotônicos desde o início do processo.
///
/// Serve para medir latência entre etapas no mesmo processo (loopback).
/// Entre máquinas diferentes, a Fase 2 sincroniza os relógios via Ping/Pong.
pub fn now_us() -> u64 {
    static BASE: OnceLock<Instant> = OnceLock::new();
    BASE.get_or_init(Instant::now).elapsed().as_micros() as u64
}

/// Pasta de configuração do Ponte (`$XDG_CONFIG_HOME/ponte` ou `~/.config/ponte`).
pub fn config_dir() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .unwrap_or_else(|| PathBuf::from("."))
        .join("ponte")
}

/// Grava um arquivo privado (modo 0600), criando a pasta se preciso.
pub fn write_private(path: &std::path::Path, contents: &[u8]) -> std::io::Result<()> {
    use std::{io::Write, os::unix::fs::OpenOptionsExt};
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(path)?;
    f.write_all(contents)
}
