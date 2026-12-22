//! `ponte-gui`: janela GTK4/libadwaita do Ponte.
//!
//! É uma casca sobre a API do servidor (via ponte-client) e o binário `ponte`:
//! - "Compartilhar a tela" roda `ponte host` como processo filho;
//! - "Conectar" abre `ponte connect <pc>` (a janela do stream é outro processo).

mod processes;

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::{Arc, Mutex},
};

use adw::prelude::*;
use gtk::{gio, glib};
use ponte_client::Account;
use ponte_protocol::api::{DeviceInfo, Friend, FriendPermissions, FriendStatus};

use crate::processes::{ConnectEvent, HostEvent, HostProcess};

const APP_ID: &str = "io.github.lucassimaog6.Ponte";

fn main() -> glib::ExitCode {
    ponte_telemetry::init("ponte-gui");
    if std::env::args().any(|a| a == "--install-desktop") {
        return match processes::install_desktop_file() {
            Ok(path) => {
                println!("Atalho criado em {}", path.display());
                glib::ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("Erro: {e:#}");
                glib::ExitCode::FAILURE
            }
        };
    }
    let app = adw::Application::builder().application_id(APP_ID).build();
    app.connect_activate(|app| {
        // Uma janela só: ativar de novo (ex.: pelo menu) traz a existente.
        if let Some(w) = app.active_window() {
            w.present();
            return;
        }
        Ui::build(app);
    });
    app.run_with_args::<&str>(&[])
}

/// Linhas dinâmicas de um grupo, para trocar tudo de uma vez.
#[derive(Default)]
struct Rows(RefCell<Vec<gtk::Widget>>);

impl Rows {
    fn replace(&self, group: &adw::PreferencesGroup, rows: Vec<gtk::Widget>) {
        for old in self.0.borrow_mut().drain(..) {
            group.remove(&old);
        }
        for r in &rows {
            group.add(r);
        }
        *self.0.borrow_mut() = rows;
    }
}

struct Ui {
    window: adw::ApplicationWindow,
    toasts: adw::ToastOverlay,
    account: RefCell<Option<Arc<Mutex<Account>>>>,
    host: RefCell<Option<HostProcess>>,
    /// Muda a cada `ponte host` iniciado: eventos de um host antigo são ignorados.
    host_generation: Cell<u64>,
    share: adw::SwitchRow,
    devices_group: adw::PreferencesGroup,
    devices_rows: Rows,
    /// Última lista mostrada (evita redesenhar sem mudança).
    devices_shown: RefCell<Vec<(uuid::Uuid, bool, bool)>>,
    /// Última lista recebida, para redesenhar quando a sessão muda de estado.
    devices_list: RefCell<(Vec<DeviceInfo>, uuid::Uuid)>,
    /// Janela de stream aberta por aqui: (PC, estado para mostrar no botão).
    session: RefCell<Option<(uuid::Uuid, String)>>,
    requests_group: adw::PreferencesGroup,
    requests_rows: Rows,
    friends_group: adw::PreferencesGroup,
    friends_rows: Rows,
    /// Última lista de amigos mostrada (redesenhar fecharia as linhas abertas).
    friends_shown: RefCell<Option<Vec<(uuid::Uuid, FriendStatus, FriendPermissions)>>>,
    user_label: gtk::Label,
    /// Aviso de versão nova (no topo da tela principal).
    banner: RefCell<Option<adw::Banner>>,
    /// Versão nova encontrada, para o botão Atualizar.
    update: RefCell<Option<ponte_client::update::Release>>,
    /// Começar compartilhando (`--share`, usado ao reabrir depois de atualizar).
    resume_sharing: Cell<bool>,
}

impl Ui {
    fn build(app: &adw::Application) {
        let window = adw::ApplicationWindow::builder()
            .application(app)
            .title("Ponte")
            .default_width(520)
            .default_height(640)
            .build();
        let toasts = adw::ToastOverlay::new();
        window.set_content(Some(&toasts));

        let share = adw::SwitchRow::builder().title("Compartilhar a tela").subtitle("Desligado").build();
        let ui = Rc::new(Ui {
            window,
            toasts,
            account: RefCell::new(None),
            host: RefCell::new(None),
            host_generation: Cell::new(0),
            share,
            devices_group: adw::PreferencesGroup::builder().title("PCs").build(),
            devices_rows: Rows::default(),
            devices_shown: RefCell::new(Vec::new()),
            devices_list: RefCell::new((Vec::new(), uuid::Uuid::nil())),
            session: RefCell::new(None),
            requests_group: adw::PreferencesGroup::builder()
                .title("Pedidos de amizade")
                .visible(false)
                .build(),
            requests_rows: Rows::default(),
            friends_group: adw::PreferencesGroup::builder().title("Amigos").build(),
            friends_rows: Rows::default(),
            friends_shown: RefCell::new(None),
            user_label: gtk::Label::new(None),
            banner: RefCell::new(None),
            update: RefCell::new(None),
            resume_sharing: Cell::new(std::env::args().any(|a| a == "--share")),
        });

        let weak = Rc::downgrade(&ui);
        ui.window.connect_close_request(move |_| {
            if let Some(ui) = weak.upgrade() {
                ui.stop_host();
            }
            glib::Propagation::Proceed
        });

        match Account::load() {
            Ok(Some(account)) => ui.show_main(account),
            Ok(None) => ui.show_login(),
            Err(e) => {
                ui.show_login();
                ui.toast(&format!("{e:#}"));
            }
        }
        ui.window.present();
        // Os callbacks só guardam referências fracas; esta, forte, mantém a
        // interface viva enquanto a janela existir (some quando ela é destruída).
        let keep = ui.clone();
        ui.window.connect_destroy(move |_| {
            let _ = &keep;
        });

        // Presença e pedidos: atualiza periodicamente.
        let weak = Rc::downgrade(&ui);
        glib::timeout_add_seconds_local(5, move || {
            let Some(ui) = weak.upgrade() else { return glib::ControlFlow::Break };
            ui.refresh_devices();
            glib::ControlFlow::Continue
        });
        // Versão nova: ao abrir e a cada 6 h.
        ui.check_update();
        let weak = Rc::downgrade(&ui);
        glib::timeout_add_seconds_local(6 * 3600, move || {
            let Some(ui) = weak.upgrade() else { return glib::ControlFlow::Break };
            ui.check_update();
            glib::ControlFlow::Continue
        });
        let weak = Rc::downgrade(&ui);
        glib::timeout_add_seconds_local(20, move || {
            let Some(ui) = weak.upgrade() else { return glib::ControlFlow::Break };
            ui.refresh_friends();
            glib::ControlFlow::Continue
        });
    }

    fn toast(&self, text: &str) {
        self.toasts.add_toast(adw::Toast::builder().title(glib::markup_escape_text(text)).timeout(5).build());
    }

    /// Chama a API fora da thread da interface e volta com o resultado.
    fn call<T: Send + 'static>(
        self: &Rc<Self>,
        work: impl FnOnce(&mut Account) -> anyhow::Result<T> + Send + 'static,
        done: impl FnOnce(&Rc<Self>, T) + 'static,
    ) {
        let Some(account) = self.account.borrow().clone() else { return };
        let ui = self.clone();
        glib::spawn_future_local(async move {
            let result = gio::spawn_blocking(move || {
                let mut a = account.lock().expect("conta");
                work(&mut a)
            })
            .await;
            match result {
                Ok(Ok(v)) => done(&ui, v),
                Ok(Err(e)) => {
                    tracing::warn!(error = format!("{e:#}"), "chamada ao servidor");
                    ui.toast(&format!("{e:#}"));
                }
                Err(_) => ui.toast("erro interno"),
            }
        });
    }

    // ---------- login ----------

    fn show_login(self: &Rc<Self>) {
        self.stop_host();
        *self.account.borrow_mut() = None;

        let server = adw::EntryRow::builder().title("Servidor").text("http://").build();
        let user = adw::EntryRow::builder().title("Usuário").build();
        let name = adw::EntryRow::builder().title("Nome deste PC").text(ponte_client::hostname()).build();
        let group = adw::PreferencesGroup::new();
        group.add(&server);
        group.add(&user);
        group.add(&name);

        let button = gtk::Button::builder().label("Entrar").halign(gtk::Align::Center).build();
        button.add_css_class("suggested-action");
        button.add_css_class("pill");

        let column = gtk::Box::new(gtk::Orientation::Vertical, 24);
        column.append(&group);
        column.append(&button);
        let clamp = adw::Clamp::builder().maximum_size(420).child(&column).build();
        let page = adw::StatusPage::builder()
            .icon_name(if gtk::IconTheme::for_display(&WidgetExt::display(&self.window)).has_icon(APP_ID) {
                APP_ID
            } else {
                "computer-symbolic"
            })
            .title("Ponte")
            .description(
                "Sem senha: o servidor só é acessível pelo Tailscale. A conta é criada no primeiro login.",
            )
            .child(&clamp)
            .build();

        let view = adw::ToolbarView::new();
        view.add_top_bar(&adw::HeaderBar::new());
        view.set_content(Some(&page));
        self.toasts.set_child(Some(&view));

        let ui = Rc::downgrade(self);
        button.connect_clicked(move |button| {
            let Some(ui) = ui.upgrade() else { return };
            let (server, user, name) =
                (server.text().to_string(), user.text().to_string(), name.text().to_string());
            if server.trim().len() < 8 || user.trim().is_empty() {
                ui.toast("preencha o servidor e o usuário");
                return;
            }
            button.set_sensitive(false);
            let button = button.clone();
            glib::spawn_future_local(async move {
                let result = gio::spawn_blocking(move || {
                    let keys = ponte_client::device_keypair()?;
                    ponte_client::login(&server, &user, &name, &keys)
                })
                .await;
                button.set_sensitive(true);
                match result {
                    Ok(Ok(account)) => ui.show_main(account),
                    Ok(Err(e)) => ui.toast(&format!("{e:#}")),
                    Err(_) => ui.toast("erro interno"),
                }
            });
        });
    }

    // ---------- tela principal ----------

    fn show_main(self: &Rc<Self>, account: Account) {
        self.user_label.set_label(&format!("{} · {}", account.username, account.device_name));
        *self.account.borrow_mut() = Some(Arc::new(Mutex::new(account)));
        self.devices_shown.borrow_mut().clear();
        self.friends_shown.borrow_mut().take();

        let stack = adw::ViewStack::new();
        stack.add_titled_with_icon(&self.pcs_page(), Some("pcs"), "PCs", "computer-symbolic");
        stack.add_titled_with_icon(&self.friends_page(), Some("friends"), "Amigos", "system-users-symbolic");

        let header = adw::HeaderBar::new();
        let switcher =
            adw::ViewSwitcher::builder().stack(&stack).policy(adw::ViewSwitcherPolicy::Wide).build();
        header.set_title_widget(Some(&switcher));

        let logout = gtk::Button::builder().label("Sair da conta").build();
        logout.add_css_class("flat");
        let ui = Rc::downgrade(self);
        logout.connect_clicked(move |_| {
            if let Some(ui) = ui.upgrade() {
                if let Err(e) = ponte_client::logout() {
                    ui.toast(&format!("{e:#}"));
                }
                ui.show_login();
            }
        });
        let menu_box = gtk::Box::new(gtk::Orientation::Vertical, 6);
        self.user_label.add_css_class("dim-label");
        menu_box.append(&self.user_label);
        menu_box.append(&logout);
        let popover = gtk::Popover::builder().child(&menu_box).build();
        let menu = gtk::MenuButton::builder().icon_name("open-menu-symbolic").popover(&popover).build();
        header.pack_end(&menu);

        let banner = adw::Banner::builder().button_label("Atualizar").build();
        let ui = Rc::downgrade(self);
        banner.connect_button_clicked(move |banner| {
            if let Some(ui) = ui.upgrade() {
                banner.set_button_label(None);
                banner.set_title("Atualizando…");
                ui.apply_update();
            }
        });
        if let Some(r) = self.update.borrow().as_ref() {
            banner.set_title(&format!("Versão {} disponível", r.version));
            banner.set_revealed(true);
        }
        *self.banner.borrow_mut() = Some(banner.clone());

        let view = adw::ToolbarView::new();
        view.add_top_bar(&header);
        view.add_top_bar(&banner);
        view.set_content(Some(&stack));
        self.toasts.set_child(Some(&view));

        self.refresh_devices();
        self.refresh_friends();
        // Reaberto pela atualização enquanto compartilhava: volta a compartilhar.
        if self.resume_sharing.take() {
            self.share.set_active(true);
        }
    }

    fn pcs_page(self: &Rc<Self>) -> adw::PreferencesPage {
        let page = adw::PreferencesPage::new();
        let this = adw::PreferencesGroup::builder()
            .title("Este PC")
            .description("Deixa seus PCs e seus amigos conectarem neste. Amigos precisam da sua aprovação, pela notificação.")
            .build();
        // O switch pode ter sido criado em outra conta: reaproveita.
        if let Some(parent) =
            self.share.parent().and_then(|p| p.ancestor(adw::PreferencesGroup::static_type()))
        {
            parent.downcast_ref::<adw::PreferencesGroup>().expect("grupo").remove(&self.share);
        } else {
            let ui = Rc::downgrade(self);
            self.share.connect_active_notify(move |row| {
                if let Some(ui) = ui.upgrade() {
                    if row.is_active() { ui.start_host() } else { ui.stop_host() }
                }
            });
        }
        this.add(&self.share);
        page.add(&this);
        if let Some(parent) =
            self.devices_group.parent().and_then(|p| p.ancestor(adw::PreferencesPage::static_type()))
        {
            parent.downcast_ref::<adw::PreferencesPage>().expect("página").remove(&self.devices_group);
        }
        page.add(&self.devices_group);
        page
    }

    fn friends_page(self: &Rc<Self>) -> adw::PreferencesPage {
        let page = adw::PreferencesPage::new();
        let add_group = adw::PreferencesGroup::builder().title("Adicionar amigo").build();
        let entry = adw::EntryRow::builder().title("Nome de usuário").show_apply_button(true).build();
        let ui = Rc::downgrade(self);
        entry.connect_apply(move |entry| {
            let Some(ui) = ui.upgrade() else { return };
            let name = entry.text().trim().to_owned();
            if name.is_empty() {
                return;
            }
            entry.set_text("");
            ui.call(
                move |a| a.add_friend(&name),
                |ui, f| {
                    ui.toast(&match f.status {
                        FriendStatus::Accepted => format!("{} agora é seu amigo", f.username),
                        _ => format!("pedido enviado a {}", f.username),
                    });
                    ui.refresh_friends();
                },
            );
        });
        add_group.add(&entry);
        page.add(&add_group);
        for g in [&self.requests_group, &self.friends_group] {
            if let Some(parent) = g.parent().and_then(|p| p.ancestor(adw::PreferencesPage::static_type())) {
                parent.downcast_ref::<adw::PreferencesPage>().expect("página").remove(g);
            }
            page.add(g);
        }
        page
    }

    // ---------- atualização ----------

    /// Procura versão nova; só avisa se der para atualizar por aqui
    /// (instalação do install.sh, não binário de desenvolvimento).
    fn check_update(self: &Rc<Self>) {
        let ui = self.clone();
        glib::spawn_future_local(async move {
            let found = gio::spawn_blocking(|| {
                ponte_client::update::install_dir().ok()?;
                ponte_client::update::check().ok().flatten()
            })
            .await
            .ok()
            .flatten();
            let Some(release) = found else { return };
            tracing::info!(versão = release.version, "versão nova disponível");
            if let Some(banner) = ui.banner.borrow().as_ref() {
                banner.set_title(&format!("Versão {} disponível", release.version));
                banner.set_button_label(Some("Atualizar"));
                banner.set_revealed(true);
            }
            *ui.update.borrow_mut() = Some(release);
        });
    }

    /// Baixa, troca os binários e reabre a janela já na versão nova.
    fn apply_update(self: &Rc<Self>) {
        let Some(release) = self.update.borrow().clone() else { return };
        let ui = self.clone();
        glib::spawn_future_local(async move {
            let result = gio::spawn_blocking(move || {
                let dir = ponte_client::update::install_dir()?;
                ponte_client::update::install(&release, &dir)?;
                ponte_client::update::restart_host_service();
                anyhow::Ok(dir)
            })
            .await;
            match result {
                Ok(Ok(dir)) => {
                    let sharing = ui.host.borrow().is_some();
                    ui.stop_host();
                    // Troca este processo pelo binário novo (mesmo app, mesma janela).
                    use std::os::unix::process::CommandExt;
                    let mut cmd = std::process::Command::new(dir.join("ponte-gui"));
                    if sharing {
                        cmd.arg("--share");
                    }
                    let err = cmd.exec();
                    ui.toast(&format!("atualizado, mas não deu para reabrir: {err}"));
                }
                Ok(Err(e)) => {
                    ui.toast(&format!("{e:#}"));
                    if let Some(b) = ui.banner.borrow().as_ref() {
                        b.set_title("Não deu para atualizar");
                        b.set_button_label(Some("Tentar de novo"));
                    }
                }
                Err(_) => ui.toast("erro interno"),
            }
        });
    }

    // ---------- PCs ----------

    fn refresh_devices(self: &Rc<Self>) {
        self.call(|a| Ok((a.devices()?, a.device_id)), |ui, (list, me)| ui.show_devices(list, me));
    }

    fn show_devices(self: &Rc<Self>, list: Vec<DeviceInfo>, me: uuid::Uuid) {
        let summary: Vec<_> = list.iter().map(|d| (d.id, d.online, d.available)).collect();
        if *self.devices_shown.borrow() == summary {
            return;
        }
        *self.devices_shown.borrow_mut() = summary;
        *self.devices_list.borrow_mut() = (list, me);
        self.render_devices();
    }

    fn render_devices(self: &Rc<Self>) {
        let (list, me) = self.devices_list.borrow().clone();
        let session = self.session.borrow().clone();
        let rows = list
            .into_iter()
            .map(|d| {
                let status = match (d.online, d.available) {
                    (true, true) => "online",
                    (true, false) => "em sessão",
                    (false, _) => "offline",
                };
                let who = if d.mine { "seu".to_owned() } else { format!("de {}", d.owner) };
                let row = adw::ActionRow::builder()
                    .title(glib::markup_escape_text(&d.name))
                    .subtitle(format!("{who} · {status}"))
                    .build();
                let icon = gtk::Image::from_icon_name(if d.online {
                    "computer-symbolic"
                } else {
                    "computer-fail-symbolic"
                });
                row.add_prefix(&icon);
                if d.id == me {
                    row.set_subtitle(&format!("este PC · {status}"));
                } else {
                    let button = gtk::Button::builder().valign(gtk::Align::Center).build();
                    match &session {
                        // Esta é a sessão aberta: o botão mostra o estado.
                        Some((id, state)) if *id == d.id => {
                            button.set_label(state);
                            button.set_sensitive(false);
                        }
                        // Uma janela de stream por vez.
                        Some(_) => {
                            button.set_label("Conectar");
                            button.set_sensitive(false);
                        }
                        None => {
                            button.set_label("Conectar");
                            button.set_sensitive(d.online && d.available);
                            button.add_css_class("suggested-action");
                        }
                    }
                    let target = if d.mine { d.name.clone() } else { format!("{}/{}", d.owner, d.name) };
                    let ui = Rc::downgrade(self);
                    let id = d.id;
                    button.connect_clicked(move |_| {
                        tracing::info!(target, "conectar");
                        if let Some(ui) = ui.upgrade() {
                            ui.connect(id, target.clone());
                        }
                    });
                    row.add_suffix(&button);
                }
                row.upcast::<gtk::Widget>()
            })
            .collect();
        self.devices_rows.replace(&self.devices_group, rows);
    }

    fn connect(self: &Rc<Self>, device: uuid::Uuid, target: String) {
        if self.session.borrow().is_some() {
            return;
        }
        // Token do Wayland para a janela do stream abrir na frente desta.
        let activation = WidgetExt::display(&self.window)
            .app_launch_context()
            .startup_notify_id(None::<&gio::AppInfo>, &[])
            .map(|t| t.to_string());
        let events = match processes::spawn_connect(&target, activation) {
            Ok(events) => events,
            Err(e) => {
                self.toast(&format!("{e:#}"));
                return;
            }
        };
        self.set_session(Some((device, "Abrindo…".into())));
        let ui = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            while let Ok(event) = events.recv().await {
                let Some(ui) = ui.upgrade() else { return };
                match event {
                    ConnectEvent::Line(line) => {
                        if line.starts_with("Caminho até o host: relay") {
                            ui.toast(
                                "A conexão está passando por um relay do Tailscale: mais latência. \
                                 Costuma virar direta em alguns segundos.",
                            );
                        }
                        let Some(state) = processes::connect_status(&line) else { continue };
                        // Durante a reconexão, as tentativas não trocam o "Reconectando…".
                        let reconnecting =
                            ui.session.borrow().as_ref().is_some_and(|(_, s)| s == processes::RECONNECTING);
                        if !(reconnecting && state == "Conectando…") {
                            ui.set_session(Some((device, state)));
                        }
                    }
                    ConnectEvent::Exited(result) => {
                        ui.set_session(None);
                        if let Err(e) = result {
                            ui.toast(&format!("{target}: {e}"));
                        }
                        ui.devices_shown.borrow_mut().clear();
                        ui.refresh_devices();
                    }
                }
            }
        });
    }

    fn set_session(self: &Rc<Self>, session: Option<(uuid::Uuid, String)>) {
        *self.session.borrow_mut() = session;
        self.render_devices();
    }

    // ---------- compartilhar ----------

    fn start_host(self: &Rc<Self>) {
        if self.host.borrow().is_some() {
            return;
        }
        let (process, events) = match HostProcess::spawn() {
            Ok(p) => p,
            Err(e) => {
                self.toast(&format!("{e:#}"));
                self.share.set_active(false);
                return;
            }
        };
        *self.host.borrow_mut() = Some(process);
        let generation = self.host_generation.get() + 1;
        self.host_generation.set(generation);
        self.share.set_subtitle("Iniciando…");
        let ui = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            while let Ok(event) = events.recv().await {
                let Some(ui) = ui.upgrade() else { return };
                if ui.host_generation.get() != generation {
                    return; // este host já foi desligado e outro iniciado
                }
                match event {
                    HostEvent::Line(line) => {
                        if line.contains("quer conectar") || line.starts_with("Conexão de") {
                            ui.toast(&line);
                        }
                        ui.share.set_subtitle(&glib::markup_escape_text(&processes::host_status(&line)));
                    }
                    HostEvent::Exited(error) => {
                        ui.host.borrow_mut().take();
                        ui.share.set_active(false);
                        match error {
                            Some(e) => {
                                ui.share.set_subtitle(&glib::markup_escape_text(&format!("Parou: {e}")));
                                ui.toast(&e);
                            }
                            None => ui.share.set_subtitle("Desligado"),
                        }
                    }
                }
            }
        });
    }

    fn stop_host(&self) {
        let host = self.host.borrow_mut().take();
        if let Some(mut host) = host {
            self.host_generation.set(self.host_generation.get() + 1);
            host.stop();
        }
        self.share.set_subtitle("Desligado");
        if self.share.is_active() {
            self.share.set_active(false);
        }
    }

    // ---------- amigos ----------

    fn refresh_friends(self: &Rc<Self>) {
        self.call(|a| a.friends(), |ui, list| ui.show_friends(list));
    }

    fn show_friends(self: &Rc<Self>, list: Vec<Friend>) {
        let summary: Vec<_> = list.iter().map(|f| (f.user_id, f.status, f.permissions)).collect();
        if self.friends_shown.borrow().as_ref() == Some(&summary) {
            return;
        }
        *self.friends_shown.borrow_mut() = Some(summary);
        let mut requests = Vec::new();
        let mut friends = Vec::new();
        for f in list {
            match f.status {
                FriendStatus::Incoming => {
                    let row = adw::ActionRow::builder()
                        .title(glib::markup_escape_text(&f.username))
                        .subtitle("quer ser seu amigo")
                        .build();
                    let accept = gtk::Button::builder().label("Aceitar").valign(gtk::Align::Center).build();
                    accept.add_css_class("suggested-action");
                    let deny = gtk::Button::builder().label("Recusar").valign(gtk::Align::Center).build();
                    let id = f.user_id;
                    let ui = Rc::downgrade(self);
                    accept.connect_clicked(move |_| {
                        tracing::info!(%id, "aceitar amizade");
                        if let Some(ui) = ui.upgrade() {
                            ui.call(move |a| a.accept_friend(id), |ui, ()| ui.after_friend_change());
                        }
                    });
                    let ui = Rc::downgrade(self);
                    deny.connect_clicked(move |_| {
                        if let Some(ui) = ui.upgrade() {
                            ui.call(move |a| a.remove_friend(id), |ui, ()| ui.after_friend_change());
                        }
                    });
                    row.add_suffix(&deny);
                    row.add_suffix(&accept);
                    requests.push(row.upcast::<gtk::Widget>());
                }
                FriendStatus::Outgoing => {
                    let row = adw::ActionRow::builder()
                        .title(glib::markup_escape_text(&f.username))
                        .subtitle("pedido enviado")
                        .build();
                    let cancel = gtk::Button::builder().label("Cancelar").valign(gtk::Align::Center).build();
                    cancel.add_css_class("flat");
                    let id = f.user_id;
                    let ui = Rc::downgrade(self);
                    cancel.connect_clicked(move |_| {
                        if let Some(ui) = ui.upgrade() {
                            ui.call(move |a| a.remove_friend(id), |ui, ()| ui.after_friend_change());
                        }
                    });
                    row.add_suffix(&cancel);
                    friends.push(row.upcast::<gtk::Widget>());
                }
                FriendStatus::Accepted => friends.push(self.friend_row(&f).upcast::<gtk::Widget>()),
            }
        }
        self.requests_group.set_visible(!requests.is_empty());
        self.requests_rows.replace(&self.requests_group, requests);
        if friends.is_empty() {
            let empty = adw::ActionRow::builder()
                .title("Nenhum amigo ainda")
                .subtitle("Peça amizade pelo nome de usuário acima.")
                .build();
            friends.push(empty.upcast());
        }
        self.friends_rows.replace(&self.friends_group, friends);
    }

    fn after_friend_change(self: &Rc<Self>) {
        self.friends_shown.borrow_mut().take();
        self.refresh_friends();
        self.devices_shown.borrow_mut().clear();
        self.refresh_devices();
    }

    /// Amigo aceito: o que ele pode fazer nos seus PCs, e remover.
    fn friend_row(self: &Rc<Self>, f: &Friend) -> adw::ExpanderRow {
        let row = adw::ExpanderRow::builder()
            .title(glib::markup_escape_text(&f.username))
            .subtitle("O que pode fazer nos seus PCs")
            .build();
        let p = f.permissions;
        let control = adw::SwitchRow::builder()
            .title("Controlar")
            .subtitle("Teclado, mouse e controles")
            .active(p.control)
            .build();
        let audio = adw::SwitchRow::builder().title("Ouvir o áudio").active(p.audio).build();
        let auto = adw::SwitchRow::builder()
            .title("Conectar sem perguntar")
            .subtitle("Sem a notificação de aprovação")
            .active(p.auto_accept)
            .build();
        let id = f.user_id;
        let switches = [control.clone(), audio.clone(), auto.clone()];
        for s in &switches {
            let ui = Rc::downgrade(self);
            let (control, audio, auto) = (control.clone(), audio.clone(), auto.clone());
            s.connect_active_notify(move |_| {
                let Some(ui) = ui.upgrade() else { return };
                let p = FriendPermissions {
                    control: control.is_active(),
                    audio: audio.is_active(),
                    auto_accept: auto.is_active(),
                };
                ui.call(
                    move |a| a.set_friend_permissions(id, p),
                    move |ui, p| {
                        if let Some(list) = ui.friends_shown.borrow_mut().as_mut()
                            && let Some(entry) = list.iter_mut().find(|e| e.0 == id)
                        {
                            entry.2 = p;
                        }
                    },
                );
            });
            row.add_row(s);
        }
        let remove = adw::ButtonRow::builder().title("Remover amigo").build();
        remove.add_css_class("destructive-action");
        let ui = Rc::downgrade(self);
        let name = f.username.clone();
        remove.connect_activated(move |_| {
            let Some(ui) = ui.upgrade() else { return };
            let dialog = adw::AlertDialog::builder()
                .heading(format!("Remover {name}?"))
                .body("Vocês deixam de ver os PCs um do outro.")
                .build();
            dialog.add_responses(&[("cancel", "Cancelar"), ("remove", "Remover")]);
            dialog.set_response_appearance("remove", adw::ResponseAppearance::Destructive);
            let ui2 = Rc::downgrade(&ui);
            dialog.connect_response(None, move |_, response| {
                if response == "remove"
                    && let Some(ui) = ui2.upgrade()
                {
                    ui.call(move |a| a.remove_friend(id), |ui, ()| ui.after_friend_change());
                }
            });
            dialog.present(Some(&ui.window));
        });
        row.add_row(&remove);
        row
    }
}
