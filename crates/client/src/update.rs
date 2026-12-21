//! Atualização automática a partir dos releases do GitHub.
//!
//! Funciona para a instalação do `install.sh` (binários do release em
//! `~/.local/bin`): baixa `ponte-x86_64-linux.tar.gz`, confere o sha256 e troca
//! `ponte` e `ponte-gui` no lugar, de forma atômica (rename na mesma pasta).

use std::{
    io::Read,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, bail};
use sha2::{Digest, Sha256};

const REPO: &str = "https://github.com/Lucassimaog6/Ponte";
const ASSET: &str = "ponte-x86_64-linux.tar.gz";
const BINARIES: [&str; 2] = ["ponte", "ponte-gui"];

/// Versão deste binário.
pub const CURRENT: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    /// Sem o "v": "0.3.0".
    pub version: String,
}

fn parse(v: &str) -> Option<(u64, u64, u64)> {
    let mut it = v.trim_start_matches('v').split('.').map(|p| p.parse::<u64>().ok());
    Some((it.next()??, it.next()??, it.next()??))
}

/// `latest` é mais nova que `current`?
pub fn is_newer(latest: &str, current: &str) -> bool {
    matches!((parse(latest), parse(current)), (Some(l), Some(c)) if l > c)
}

fn agent(timeout: Duration) -> ureq::Agent {
    ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .timeout_global(Some(timeout))
            .max_redirects(0)
            .max_redirects_will_error(false)
            .user_agent(concat!("ponte/", env!("CARGO_PKG_VERSION")))
            .build(),
    )
}

/// O último release publicado (pelo redirecionamento de `/releases/latest`,
/// sem usar a API e o limite de requisições dela).
pub fn latest() -> anyhow::Result<Release> {
    let resp = agent(Duration::from_secs(10))
        .get(&format!("{REPO}/releases/latest"))
        .call()
        .context("não deu para consultar o GitHub")?;
    let location = resp
        .headers()
        .get("location")
        .and_then(|v| v.to_str().ok())
        .context("o GitHub não informou o último release")?;
    let tag = location.rsplit('/').next().unwrap_or_default();
    if parse(tag).is_none() {
        bail!("release com versão inesperada: {tag}");
    }
    Ok(Release { version: tag.trim_start_matches('v').to_owned() })
}

/// O release mais novo, se houver um mais novo que este binário.
pub fn check() -> anyhow::Result<Option<Release>> {
    let r = latest()?;
    Ok(is_newer(&r.version, CURRENT).then_some(r))
}

/// Pasta onde estão os binários instalados (a deste executável), se der para
/// atualizar por aqui.
pub fn install_dir() -> anyhow::Result<PathBuf> {
    let exe = std::env::current_exe()?;
    let dir = exe.parent().context("executável sem pasta")?.to_path_buf();
    // Binário de desenvolvimento: não sobrescrever o que o cargo compilou.
    if dir.components().any(|c| c.as_os_str() == "target") {
        bail!("este é um binário de desenvolvimento ({}); atualize com git pull", dir.display());
    }
    let probe = dir.join(".ponte-update-test");
    std::fs::write(&probe, b"").with_context(|| {
        format!("sem permissão para escrever em {} (instalado pelo sistema?)", dir.display())
    })?;
    let _ = std::fs::remove_file(probe);
    Ok(dir)
}

fn download(url: &str, limit: u64) -> anyhow::Result<Vec<u8>> {
    // Aqui os redirecionamentos são necessários (o asset fica em outro host).
    let agent = ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(300)))
            .user_agent(concat!("ponte/", env!("CARGO_PKG_VERSION")))
            .build(),
    );
    let mut resp = agent.get(url).call().with_context(|| format!("baixar {url}"))?;
    Ok(resp.body_mut().with_config().limit(limit).read_to_vec()?)
}

/// Baixa o release e troca os binários em `dir`. Devolve os caminhos trocados.
pub fn install(release: &Release, dir: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let base = format!("{REPO}/releases/download/v{}/{ASSET}", release.version);
    let tarball = download(&base, 200 << 20)?;
    let expected = String::from_utf8(download(&format!("{base}.sha256"), 4096)?)?;
    let expected = expected.split_whitespace().next().unwrap_or_default().to_lowercase();
    let actual = hex::encode(Sha256::digest(&tarball));
    if expected != actual {
        bail!("o arquivo baixado não confere com o sha256 do release");
    }

    // Extrai só os binários conhecidos para arquivos temporários na mesma pasta.
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(&tarball[..]));
    let mut staged = Vec::new();
    for entry in archive.entries()? {
        let mut entry = entry?;
        let path = entry.path()?.into_owned();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else { continue };
        if !BINARIES.contains(&name) || path.parent() != Some(Path::new("ponte")) {
            continue;
        }
        let mut data = Vec::new();
        entry.read_to_end(&mut data)?;
        let tmp = dir.join(format!(".{name}.novo"));
        std::fs::write(&tmp, &data)?;
        std::fs::set_permissions(&tmp, std::os::unix::fs::PermissionsExt::from_mode(0o755))?;
        staged.push((tmp, dir.join(name)));
    }
    if staged.len() != BINARIES.len() {
        for (tmp, _) in &staged {
            let _ = std::fs::remove_file(tmp);
        }
        bail!("o release não tem os binários esperados");
    }
    // rename é atômico: quem estiver rodando continua com o binário antigo.
    let mut done = Vec::new();
    for (tmp, dest) in staged {
        std::fs::rename(&tmp, &dest).with_context(|| format!("substituir {}", dest.display()))?;
        done.push(dest);
    }
    Ok(done)
}

/// Reinicia o serviço `ponte-host` (systemd --user), se estiver rodando, para
/// ele passar a usar o binário novo.
pub fn restart_host_service() {
    let _ = std::process::Command::new("systemctl")
        .args(["--user", "try-restart", "ponte-host.service"])
        .stderr(std::process::Stdio::null())
        .status();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        assert!(is_newer("0.3.0", "0.2.0"));
        assert!(is_newer("v0.10.0", "0.9.9"));
        assert!(is_newer("1.0.0", "0.99.0"));
        assert!(!is_newer("0.2.0", "0.2.0"));
        assert!(!is_newer("0.1.9", "0.2.0"));
        assert!(!is_newer("lixo", "0.2.0"));
    }

    /// Consulta o GitHub de verdade. `cargo test -p ponte-client -- --ignored`
    #[test]
    #[ignore = "acessa a internet"]
    fn finds_latest_release() {
        let r = latest().unwrap();
        assert!(parse(&r.version).is_some(), "{r:?}");
    }
}
