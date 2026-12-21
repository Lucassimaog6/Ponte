//! Chave do dispositivo e lista de clientes autorizados.

use std::{collections::HashSet, path::PathBuf};

use anyhow::Context;
use ponte_crypto::Keypair;
use ponte_protocol::DevicePubKey;

fn key_path() -> PathBuf {
    ponte_telemetry::config_dir().join("device.key")
}

/// Arquivo com as chaves autorizadas a conectar neste host, uma por linha.
pub fn authorized_path() -> PathBuf {
    ponte_telemetry::config_dir().join("authorized_clients")
}

/// Carrega a chave Ed25519 do dispositivo, criando-a na primeira execução.
pub fn device_keypair() -> anyhow::Result<Keypair> {
    let path = key_path();
    match std::fs::read_to_string(&path) {
        Ok(text) => {
            let secret: DevicePubKey =
                text.parse().with_context(|| format!("chave corrompida em {}", path.display()))?;
            Ok(Keypair::from_secret(secret.0))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let keys = Keypair::generate();
            // Mesmo formato hexadecimal das chaves públicas.
            let text = DevicePubKey(keys.secret()).to_string();
            ponte_telemetry::write_private(&path, text.as_bytes())?;
            tracing::info!(path = %path.display(), "chave do dispositivo criada");
            Ok(keys)
        }
        Err(e) => Err(e).with_context(|| format!("ler {}", path.display())),
    }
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
