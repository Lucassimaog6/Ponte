//! Os processos que a GUI comanda: `ponte host` e `ponte connect`.

use std::{
    io::{BufRead, BufReader},
    path::PathBuf,
    process::{Child, Command, Stdio},
};

use anyhow::Context;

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

/// Onde fica o log do último `ponte connect` aberto pela janela.
pub fn connect_log_path() -> PathBuf {
    std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
        .unwrap_or_else(std::env::temp_dir)
        .join("ponte/connect.log")
}

pub enum ConnectEvent {
    /// Linha de status do `ponte connect` (stdout).
    Line(String),
    /// Janela fechada; com a mensagem de erro, se foi erro.
    Exited(Result<(), String>),
}

/// Abre a janela do stream. `activation` é o token xdg-activation do Wayland:
/// sem ele o KWin abre a janela nova atrás da do Ponte (e parece que nada aconteceu).
pub fn spawn_connect(
    target: &str,
    activation: Option<String>,
) -> anyhow::Result<async_channel::Receiver<ConnectEvent>> {
    let log_path = connect_log_path();
    if let Some(dir) = log_path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let mut log = std::fs::File::create(&log_path).ok();
    let mut cmd = Command::new(ponte_bin());
    cmd.args(["connect", target])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("NO_COLOR", "1");
    if let Some(token) = activation {
        cmd.env("XDG_ACTIVATION_TOKEN", token);
    }
    let mut child = cmd.spawn().context("não achei o comando `ponte` (instale o ponte-cli)")?;
    tracing::info!(target, pid = child.id(), log = %log_path.display(), "ponte connect");
    let (tx, rx) = async_channel::unbounded();
    let stdout = child.stdout.take().expect("stdout");
    let stderr = child.stderr.take().expect("stderr");
    let out_tx = tx.clone();
    let out = std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            let _ = out_tx.send_blocking(ConnectEvent::Line(line));
        }
    });
    std::thread::spawn(move || {
        use std::io::Write;
        // Guarda só o fim na memória (a sessão pode durar horas); o log inteiro vai para o arquivo.
        let mut tail: Vec<String> = Vec::new();
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if let Some(f) = log.as_mut() {
                let _ = writeln!(f, "{line}");
            }
            eprintln!("[ponte connect] {line}");
            tail.push(line);
            if tail.len() > 20 {
                tail.remove(0);
            }
        }
        let _ = out.join();
        let result = match child.wait() {
            Ok(status) if status.success() => Ok(()),
            Ok(status) => Err(error_line(&tail).unwrap_or_else(|| format!("terminou com {status}"))),
            Err(e) => Err(e.to_string()),
        };
        let _ = tx.send_blocking(ConnectEvent::Exited(result));
    });
    Ok(rx)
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

/// Estado para o botão do PC, a partir de uma linha do `ponte connect`.
pub const RECONNECTING: &str = "Reconectando…";

pub fn connect_status(line: &str) -> Option<String> {
    if line.starts_with("Pedindo para") {
        Some("Aguardando aprovação…".into())
    } else if line.starts_with("Conectando a") {
        Some("Conectando…".into())
    } else if line.starts_with("Conectado") || line.starts_with("Reconectado") {
        Some("Conectado".into())
    } else if let Some(path) = line.strip_prefix("Caminho até o host: ") {
        Some(if path.starts_with("direto") { "Conectado · direto" } else { "Conectado · relay" }.into())
    } else if line.starts_with("Conexão perdida") {
        Some(RECONNECTING.into())
    } else {
        None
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
        assert_eq!(
            connect_status("Pedindo para ana aceitar a conexão…").as_deref(),
            Some("Aguardando aprovação…")
        );
        assert_eq!(connect_status("Conectado. Esta máquina: x").as_deref(), Some("Conectado"));
        assert_eq!(connect_status("outra coisa"), None);
        assert_eq!(connect_status("Conexão perdida; reconectando…").as_deref(), Some(RECONNECTING));
        assert_eq!(connect_status("Reconectado.").as_deref(), Some("Conectado"));
        assert_eq!(
            connect_status("Caminho até o host: relay DERP \"sao\" (mais latência)").as_deref(),
            Some("Conectado · relay")
        );
        assert_eq!(host_status("Online no servidor como a/b (x)."), "Online, aceitando conexões");
    }
}
