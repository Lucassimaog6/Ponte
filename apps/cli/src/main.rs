//! `ponte` — linha de comando para testar o streaming entre dois PCs.
//!
//! ```text
//! ponte login --server http://meu-servidor:8095 --user ana    # entra (sem senha) e cadastra este PC
//! ponte host                                  # fica online e espera conexões (UDP 47900)
//! ponte devices                               # PCs da conta e quem está online
//! ponte connect <nome-do-pc>                  # pede um ticket ao servidor e conecta
//! ponte connect 100.x.y.z --host-key <chave>  # direto, sem servidor
//! ```

mod client;
mod host;
mod keys;
mod presence;
mod tailnet;

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "ponte", version, about = "Streaming de tela de baixa latência entre PCs (Tailscale)")]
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
    /// Lista os seus PCs e os dos amigos.
    Devices,
    /// Atualiza o Ponte para o último release do GitHub.
    Update {
        /// Só verifica se há versão nova.
        #[arg(long)]
        check: bool,
        /// Reinstala o último release mesmo que já seja a versão atual.
        #[arg(long)]
        force: bool,
    },
    /// Amigos: lista, pede amizade, aceita, remove.
    Friends {
        #[command(subcommand)]
        action: Option<FriendAction>,
    },
}

#[derive(Subcommand)]
enum FriendAction {
    /// Pede amizade (ou aceita, se a pessoa já pediu).
    Add { user: String },
    /// Desfaz a amizade ou recusa o pedido.
    Remove { user: String },
    /// O que este amigo pode fazer nos seus PCs.
    Allow {
        user: String,
        /// Teclado, mouse e controles.
        #[arg(long, action = clap::ArgAction::Set)]
        control: Option<bool>,
        #[arg(long, action = clap::ArgAction::Set)]
        audio: Option<bool>,
        /// Conecta sem perguntar.
        #[arg(long, action = clap::ArgAction::Set)]
        auto_accept: Option<bool>,
    },
}

fn update(check_only: bool, force: bool) -> anyhow::Result<()> {
    use ponte_client::update;
    let latest = update::latest()?;
    if !force && !update::is_newer(&latest.version, update::CURRENT) {
        println!("O Ponte {} já é a versão mais nova.", update::CURRENT);
        return Ok(());
    }
    let release = latest;
    println!("Último release: {} (instalada: {}).", release.version, update::CURRENT);
    if check_only {
        return Ok(());
    }
    let dir = update::install_dir()?;
    println!("Baixando…");
    for path in update::install(&release, &dir)? {
        println!("Atualizado: {}", path.display());
    }
    update::restart_host_service();
    println!("Pronto. Feche e abra o Ponte para usar a versão {}.", release.version);
    Ok(())
}

fn friends(action: Option<FriendAction>) -> anyhow::Result<()> {
    use ponte_protocol::api::FriendStatus;
    let mut a = ponte_client::Account::require()?;
    let find = |a: &mut ponte_client::Account, user: &str| -> anyhow::Result<ponte_protocol::api::Friend> {
        let lower = user.to_lowercase();
        a.friends()?
            .into_iter()
            .find(|f| f.username == lower)
            .ok_or_else(|| anyhow::anyhow!("{user} não está nos seus amigos"))
    };
    match action {
        None => {
            let list = a.friends()?;
            if list.is_empty() {
                println!("Nenhum amigo. `ponte friends add <usuário>` pede amizade.");
            }
            for f in list {
                let status = match f.status {
                    FriendStatus::Accepted => {
                        let p = f.permissions;
                        let yes = |b: bool| if b { "sim" } else { "não" };
                        format!(
                            "amigo (controle: {}, áudio: {}, sem perguntar: {})",
                            yes(p.control),
                            yes(p.audio),
                            yes(p.auto_accept)
                        )
                    }
                    FriendStatus::Incoming => "pediu sua amizade (`ponte friends add` aceita)".into(),
                    FriendStatus::Outgoing => "pedido enviado".into(),
                };
                println!("{:<20} {status}", f.username);
            }
        }
        Some(FriendAction::Add { user }) => {
            let f = a.add_friend(&user)?;
            match f.status {
                FriendStatus::Accepted => println!("{} agora é seu amigo.", f.username),
                _ => println!("Pedido enviado a {}.", f.username),
            }
        }
        Some(FriendAction::Remove { user }) => {
            let f = find(&mut a, &user)?;
            a.remove_friend(f.user_id)?;
            println!("{} removido.", f.username);
        }
        Some(FriendAction::Allow { user, control, audio, auto_accept }) => {
            let f = find(&mut a, &user)?;
            let mut p = f.permissions;
            p.control = control.unwrap_or(p.control);
            p.audio = audio.unwrap_or(p.audio);
            p.auto_accept = auto_accept.unwrap_or(p.auto_accept);
            a.set_friend_permissions(f.user_id, p)?;
            println!("Permissões de {} atualizadas.", f.username);
        }
    }
    Ok(())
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

fn login(args: LoginArgs) -> anyhow::Result<()> {
    let keys = keys::device_keypair()?;
    let name = args.name.unwrap_or_else(ponte_client::hostname);
    let a = ponte_client::login(&args.server, &args.user, &name, &keys)?;
    println!("Entrou como {} em {}. Este PC: {} ({}).", a.username, a.server, a.device_name, a.device_id);
    println!("Rode `ponte host` para ficar online e aceitar conexões.");
    Ok(())
}

fn devices() -> anyhow::Result<()> {
    let mut a = ponte_client::Account::require()?;
    let list = a.devices()?;
    if list.is_empty() {
        println!("Nenhum PC na conta.");
    }
    for d in list {
        let status = match (d.online, d.available) {
            (true, true) => "online".to_owned(),
            (true, false) => "online (em sessão)".to_owned(),
            (false, _) => match d.last_seen {
                Some(t) => format!("offline (visto há {})", ago(ponte_client::now().saturating_sub(t))),
                None => "offline".to_owned(),
            },
        };
        let me = if d.id == a.device_id { "  ← este PC" } else { "" };
        let name = if d.mine { d.name.clone() } else { format!("{}/{}", d.owner, d.name) };
        let addrs: Vec<String> = d.endpoints.iter().map(|e| e.addr.ip().to_string()).collect();
        let addrs = if addrs.is_empty() { String::new() } else { format!("  [{}]", addrs.join(", ")) };
        println!("{name:<24} {status}{addrs}{me}");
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
            if ponte_client::logout()? {
                println!("Saiu da conta.");
            } else {
                println!("Não havia login.");
            }
            Ok(())
        }
        Command::Devices => devices(),
        Command::Update { check, force } => update(check, force),
        Command::Friends { action } => friends(action),
    }
}
