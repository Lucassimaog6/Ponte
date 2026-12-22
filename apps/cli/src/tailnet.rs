//! Por onde o Tailscale está levando os pacotes até o host: direto (P2P) ou por
//! um relay DERP (funciona, mas com mais latência e banda limitada).

use std::{
    net::IpAddr,
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Path {
    /// Direto, pelo endereço (IP:porta) que o Tailscale achou.
    Direct(String),
    /// Pelo relay DERP desta região (ex.: "sao").
    Relay(String),
}

impl std::fmt::Display for Path {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Path::Direct(addr) => write!(f, "direto ({addr})"),
            Path::Relay(region) => write!(f, "relay DERP \"{region}\" (mais latência)"),
        }
    }
}

/// Endereço do Tailscale (100.64.0.0/10 ou fd7a:115c:a1e0::/48)?
pub fn is_tailnet(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            a == 100 && (64..128).contains(&b)
        }
        IpAddr::V6(v6) => v6.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0],
    }
}

/// Caminho até `ip` segundo o JSON de `tailscale status --json`.
pub fn path_from_status(json: &serde_json::Value, ip: IpAddr) -> Option<Path> {
    let ip = ip.to_string();
    let peer = json.get("Peer")?.as_object()?.values().find(|p| {
        p.get("TailscaleIPs")
            .and_then(|v| v.as_array())
            .is_some_and(|ips| ips.iter().any(|i| i.as_str() == Some(ip.as_str())))
    })?;
    let field = |k: &str| peer.get(k).and_then(|v| v.as_str()).filter(|s| !s.is_empty());
    if let Some(addr) = field("CurAddr") {
        return Some(Path::Direct(addr.to_owned()));
    }
    // PeerRelay: relay de outro nó da tailnet; Relay: a região DERP.
    Some(Path::Relay(field("PeerRelay").or(field("Relay")).unwrap_or("?").to_owned()))
}

fn current_path(ip: IpAddr) -> Option<Path> {
    let out = Command::new("tailscale").args(["status", "--json"]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    path_from_status(&json, ip)
}

/// Avisa (stdout) o caminho até o host e cada vez que ele muda. O Tailscale
/// costuma começar pelo relay e passar para direto em alguns segundos.
pub fn watch(ip: IpAddr, stop: Arc<AtomicBool>) {
    if !is_tailnet(ip) {
        return;
    }
    let spawned = std::thread::Builder::new().name("ponte-tailnet".into()).spawn(move || {
        let mut last: Option<Path> = None;
        let started = Instant::now();
        while !stop.load(Ordering::Relaxed) {
            if let Some(path) = current_path(ip)
                && last.as_ref() != Some(&path)
            {
                println!("Caminho até o host: {path}");
                last = Some(path);
            }
            // Mais frequente no começo, quando o caminho direto costuma surgir.
            let every = if started.elapsed() < Duration::from_secs(20) { 2 } else { 10 };
            for _ in 0..every * 10 {
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    });
    if let Err(e) = spawned {
        tracing::debug!(error = %e, "sem thread do tailnet");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_direct_and_relay() {
        let json = serde_json::json!({
            "Peer": {
                "a": { "TailscaleIPs": ["100.64.1.2", "fd7a:115c:a1e0::1"], "CurAddr": "192.168.0.5:41641", "Relay": "sao" },
                "b": { "TailscaleIPs": ["100.64.1.3"], "CurAddr": "", "Relay": "sao", "PeerRelay": "" },
            }
        });
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        assert_eq!(path_from_status(&json, ip("100.64.1.2")), Some(Path::Direct("192.168.0.5:41641".into())));
        assert_eq!(path_from_status(&json, ip("100.64.1.3")), Some(Path::Relay("sao".into())));
        assert_eq!(path_from_status(&json, ip("100.64.1.9")), None);
        assert!(is_tailnet(ip("100.100.1.1")) && is_tailnet(ip("fd7a:115c:a1e0::1")));
        assert!(!is_tailnet(ip("192.168.0.5")) && !is_tailnet(ip("100.200.0.1")));
    }
}
