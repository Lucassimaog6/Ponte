//! Lista de clientes autorizados localmente (a chave do PC fica em ponte-client).

pub use ponte_client::device_keypair;

use std::{collections::HashSet, path::PathBuf};

use anyhow::Context;
use ponte_protocol::DevicePubKey;

/// Arquivo com as chaves autorizadas a conectar neste host, uma por linha.
pub fn authorized_path() -> PathBuf {
    ponte_telemetry::config_dir().join("authorized_clients")
}

/// Chaves do arquivo de autorizados (linhas vazias e `#` comentários ignorados).
pub fn authorized_clients() -> anyhow::Result<HashSet<DevicePubKey>> {
    let path = authorized_path();
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(HashSet::new()),
        Err(e) => return Err(e).with_context(|| format!("ler {}", path.display())),
    };
    text.lines()
        .map(|l| l.split('#').next().unwrap_or("").trim())
        .filter(|l| !l.is_empty())
        .map(|l| l.parse().with_context(|| format!("chave inválida em {}: {l}", path.display())))
        .collect()
}
