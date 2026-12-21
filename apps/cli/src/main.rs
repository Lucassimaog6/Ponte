//! `ponte` — linha de comando para testar o streaming entre dois PCs.
//!
//! ```text
//! ponte login --server http://meu-servidor:8095 --user ana    # entra (sem senha) e cadastra este PC
//! ponte host                                  # fica online e espera conexões (UDP 47900)
//! ponte devices                               # PCs da conta e quem está online
//! ponte connect <nome-do-pc>                  # pede um ticket ao servidor e conecta
//! ponte connect 100.x.y.z --host-key <chave>  # direto, sem servidor
//! ```

mod account;
mod client;
mod host;
mod keys;
mod presence;

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "ponte", about = "Streaming de tela de baixa latência entre PCs (Tailscale)")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Mostra a chave pública deste dispositivo (cria na primeira vez).
    Key,
    /// Compartilha a tela deste PC.
    Host(host::Args),
    /// Conecta a um host e abre a janela do stream.
    Connect(client::Args),
    /// Entra na conta do servidor (sem senha; cria no primeiro login) e cadastra este PC.
    Login(LoginArgs),
    /// Sai da conta neste PC.
    Logout,
    /// Lista os PCs da conta.
    Devices,
}

#[derive(clap::Args)]
struct LoginArgs {
    /// Endereço do ponte-server (https:// é o padrão).
    #[arg(long)]
    server: String,
    /// Nome de usuário.
    #[arg(long)]
    user: String,
    /// Nome deste PC na conta (padrão: o hostname).
    #[arg(long)]
    name: Option<String>,
}

fn hostname() -> String {
    std::fs::read_to_string("/etc/hostname")
        .ok()
        .map(|h| h.trim().to_owned())
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "linux".into())
}

fn login(args: LoginArgs) -> anyhow::Result<()> {
    let keys = keys::device_keypair()?;
    let name = args.name.unwrap_or_else(hostname);
    let a = account::login(&args.server, &args.user, &name, &keys)?;
    println!("Entrou como {} em {}. Este PC: {} ({}).", a.username, a.server, a.device_name, a.device_id);
    println!("Rode `ponte host` para ficar online e aceitar conexões.");
    Ok(())
}

fn devices() -> anyhow::Result<()> {
    let mut a = account::Account::require()?;
    let list = a.devices()?;
    if list.is_empty() {
        println!("Nenhum PC na conta.");
    }
    for d in list {
        let status = match (d.online, d.available) {
            (true, true) => "online".to_owned(),
            (true, false) => "online (em sessão)".to_owned(),
            (false, _) => match d.last_seen {
                Some(t) => format!("offline (visto há {})", ago(account::now().saturating_sub(t))),
                None => "offline".to_owned(),
            },
        };
        let me = if d.id == a.device_id { "  ← este PC" } else { "" };
        let addrs: Vec<String> = d.endpoints.iter().map(|e| e.addr.ip().to_string()).collect();
        let addrs = if addrs.is_empty() { String::new() } else { format!("  [{}]", addrs.join(", ")) };
        println!("{:<24} {status}{addrs}{me}", d.name);
    }
    Ok(())
}

fn ago(secs: u64) -> String {
    match secs {
        0..60 => format!("{secs} s"),
        60..3600 => format!("{} min", secs / 60),
        3600..86400 => format!("{} h", secs / 3600),
        _ => format!("{} dias", secs / 86400),
    }
}

fn main() -> anyhow::Result<()> {
    ponte_telemetry::init("ponte");
    match Cli::parse().command {
        Command::Key => {
            let keys = keys::device_keypair()?;
            println!("{}", keys.public());
            Ok(())
        }
        Command::Host(args) => host::run(args),
        Command::Connect(args) => client::run(args),
        Command::Login(args) => login(args),
        Command::Logout => {
            if account::logout()? {
                println!("Saiu da conta.");
            } else {
                println!("Não havia login.");
            }
            Ok(())
        }
        Command::Devices => devices(),
    }
}
