//! Os processos que a GUI comanda: `ponte host` e `ponte connect`.

use std::{
    io::{BufRead, BufReader},
    path::PathBuf,
    process::{Child, Command, Stdio},
};

use anyhow::{Context, bail};

/// O binário `ponte`: ao lado do `ponte-gui` (mesma instalação) ou no PATH.
fn ponte_bin() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|d| d.join("ponte")))
        .filter(|p| p.exists())
        .unwrap_or_else(|| PathBuf::from("ponte"))
}

/// Última linha `Error: …` que o `ponte` imprimiu (o anyhow do main).
fn error_line(lines: &[String]) -> Option<String> {
    lines.iter().rev().find_map(|l| l.strip_prefix("Error: ").map(str::to_owned))
}

/// Abre a janela do stream e espera ela fechar.
pub fn run_connect(target: &str) -> anyhow::Result<()> {
    let mut child = Command::new(ponte_bin())
        .args(["connect", target])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .env("NO_COLOR", "1")
        .spawn()
        .context("não achei o comando `ponte` (instale o ponte-cli)")?;
    // Guarda só o fim do log: a sessão pode durar horas.
    let mut tail: Vec<String> = Vec::new();
    if let Some(err) = child.stderr.take() {
        for line in BufReader::new(err).lines().map_while(Result::ok) {
            tail.push(line);
            if tail.len() > 20 {
                tail.remove(0);
            }
        }
    }
    let status = child.wait()?;
    if !status.success() {
        bail!("{}", error_line(&tail).unwrap_or_else(|| format!("terminou com {status}")));
    }
    Ok(())
}

pub enum HostEvent {
    /// Linha de status do `ponte host` (stdout).
    Line(String),
    /// Terminou; com a mensagem de erro, se foi erro.
    Exited(Option<String>),
}

pub struct HostProcess {
    child: Child,
}

impl HostProcess {
    pub fn spawn() -> anyhow::Result<(Self, async_channel::Receiver<HostEvent>)> {
        let mut child = Command::new(ponte_bin())
            .arg("host")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env("NO_COLOR", "1")
            .spawn()
            .context("não achei o comando `ponte` (instale o ponte-cli)")?;
        let (tx, rx) = async_channel::unbounded();
        let stdout = child.stdout.take().expect("stdout");
        let stderr = child.stderr.take().expect("stderr");
        let out_tx = tx.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                let _ = out_tx.send_blocking(HostEvent::Line(line));
            }
        });
        // stderr: logs; repassa para o nosso stderr e guarda o erro final.
        std::thread::spawn(move || {
            let mut tail = Vec::new();
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                eprintln!("[ponte host] {line}");
                tail.push(line);
                if tail.len() > 20 {
                    tail.remove(0);
                }
            }
            // stderr fecha quando o processo sai.
            let _ = tx.send_blocking(HostEvent::Exited(error_line(&tail)));
        });
        Ok((Self { child }, rx))
    }

    pub fn stop(&mut self) {
        // SIGTERM: o host solta teclas e encerra a sessão do portal.
        let _ = Command::new("kill").arg(self.child.id().to_string()).status();
        let _ = self.child.wait();
    }
}

impl Drop for HostProcess {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            self.stop();
        }
    }
}

/// Resume uma linha do `ponte host` para o subtítulo do switch.
pub fn host_status(line: &str) -> String {
    if line.starts_with("Online no servidor") {
        "Online, aceitando conexões".into()
    } else if line.contains("quer conectar") {
        "Pedido de conexão: responda na notificação".into()
    } else if line.starts_with("Conexão de") {
        line.into()
    } else if line.starts_with("Host pronto") {
        "Conectando ao servidor…".into()
    } else {
        line.into()
    }
}

const ICON: &[u8] = include_bytes!("../data/io.github.lucassimaog6.Ponte.svg");

/// Cria o atalho no menu de aplicativos (~/.local/share/applications).
pub fn install_desktop_file() -> anyhow::Result<PathBuf> {
    let exe = std::env::current_exe()?;
    let dir = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
        .context("sem HOME")?
        .join("applications");
    std::fs::create_dir_all(&dir)?;
    // Ícone no tema hicolor (vale para KDE e GNOME).
    let icons = dir.parent().expect("pasta de dados").join("icons/hicolor/scalable/apps");
    std::fs::create_dir_all(&icons)?;
    std::fs::write(icons.join(format!("{}.svg", crate::APP_ID)), ICON)?;
    let path = dir.join(format!("{}.desktop", crate::APP_ID));
    std::fs::write(
        &path,
        format!(
            "[Desktop Entry]\nType=Application\nName=Ponte\nComment=Compartilhar e acessar a tela de outros PCs\n\
             Exec={}\nIcon={}\nCategories=Network;RemoteAccess;\n\
             StartupWMClass={}\n",
            exe.display(),
            crate::APP_ID,
            crate::APP_ID
        ),
    )?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_error_line() {
        let lines = vec!["log".to_owned(), "Error: pc-x está offline".to_owned()];
        assert_eq!(error_line(&lines).as_deref(), Some("pc-x está offline"));
        assert_eq!(error_line(&["ok".to_owned()]), None);
        assert_eq!(host_status("Online no servidor como a/b (x)."), "Online, aceitando conexões");
    }
}
