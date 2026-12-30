//! Window layout and dialogs. Mirrors the Android app: a "This device" card, a pairing menu
//! (QR / nearby / code), and one card per paired device with Ping and Settings; unpairing
//! lives inside Settings to avoid accidental clicks.

use crate::APP_ID;
use crate::client::{self, WatchMsg};
use adw::prelude::*;
use anybridge_linux::ipc::Request;
use gtk::{gdk, gio, glib};
use serde::Deserialize;
use serde_json::Value;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

#[derive(Deserialize, Clone, Debug)]
pub struct Peer {
    pub peer_id: String,
    pub name: String,
    pub connected: bool,
    pub transport: Option<String>,
    #[allow(dead_code)]
    pub address: Option<String>,
    pub paired_at: u64,
    #[serde(default)]
    pub features: Vec<String>,
}

#[derive(Deserialize, Clone, Debug)]
struct NearbyDevice {
    id: String,
    name: String,
    address: String,
}

#[derive(Deserialize, Clone, Debug)]
struct PluginSetting {
    id: String,
    enabled: bool,
}

struct NearbyUi {
    dialog: adw::Dialog,
    list: gtk::ListBox,
    empty: gtk::Label,
    /// Set once the window closed by itself (expired / paired) so closing doesn't re-cancel.
    ended: Rc<Cell<bool>>,
}

#[derive(Deserialize, Clone, Debug)]
struct Transfer {
    id: u64,
    peer_name: String,
    incoming: bool,
    file_name: String,
    size: u64,
    transferred: u64,
    bytes_per_sec: u64,
    state: String,
    location: Option<String>,
    error: Option<String>,
}

struct TransferRow {
    row: gtk::ListBoxRow,
    subtitle: gtk::Label,
    progress: gtk::ProgressBar,
    cancel: gtk::Button,
    open: gtk::Button,
    folder: gtk::Button,
    location: Rc<RefCell<Option<String>>>,
}

struct SettingsUi {
    peer_id: String,
    dialog: adw::PreferencesDialog,
}

pub struct Ui {
    window: adw::ApplicationWindow,
    toasts: adw::ToastOverlay,
    banner: adw::Banner,
    local_name: gtk::Label,
    local_id: gtk::Label,
    wifi: gtk::Button,
    bluetooth: gtk::Button,
    devices: gtk::Box,
    no_devices: gtk::Label,
    pair_button: gtk::MenuButton,
    transfers_section: gtk::Box,
    transfers_list: gtk::ListBox,
    transfer_rows: RefCell<HashMap<u64, TransferRow>>,
    peers: RefCell<Vec<Peer>>,
    qr: RefCell<Option<(adw::Dialog, Rc<Cell<bool>>)>>,
    nearby: RefCell<Option<NearbyUi>>,
    sas: RefCell<HashMap<u64, adw::AlertDialog>>,
    settings: RefCell<Option<SettingsUi>>,
}

type U = Rc<Ui>;

const CSS: &str = "
.device-id { font-family: monospace; }
.big-code { font-size: 28pt; font-weight: 700; letter-spacing: 4px; }
.qr-frame { background: white; border-radius: 12px; padding: 8px; }
.radio-on { color: @success_color; }
.radio-off { color: @error_color; }
";

pub fn activate(app: &adw::Application) {
    if let Some(w) = app.active_window() {
        w.present();
        return;
    }
    let provider = gtk::CssProvider::new();
    provider.load_from_string(CSS);
    if let Some(display) = gdk::Display::default() {
        gtk::style_context_add_provider_for_display(&display, &provider, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);
    }

    let ui = build(app);
    install_actions(&ui);

    let (tx, rx) = async_channel::unbounded();
    client::spawn_watch(tx);
    let u = ui.clone();
    glib::spawn_future_local(async move {
        while let Ok(msg) = rx.recv().await {
            match msg {
                WatchMsg::Up => {
                    u.banner.set_revealed(false);
                    refresh(&u);
                    load_transfers(&u);
                    load_radios(&u);
                }
                WatchMsg::Down => {
                    u.banner.set_title("anybridged is not running");
                    u.banner.set_button_label(Some("Start"));
                    u.banner.set_revealed(true);
                    u.pair_button.set_sensitive(false);
                    u.wifi.set_visible(false);
                    u.bluetooth.set_visible(false);
                }
                WatchMsg::Event(ev) => on_event(&u, ev),
            }
        }
    });
    ui.window.present();
    debug_open(&ui);
}

/// Development aid for screenshots: ANYBRIDGE_GUI_OPEN=qr|nearby|code|settings:<name>.
fn debug_open(ui: &U) {
    let Ok(what) = std::env::var("ANYBRIDGE_GUI_OPEN") else { return };
    let u = ui.clone();
    glib::timeout_add_seconds_local_once(1, move || match what.as_str() {
        "qr" => show_qr(&u),
        "nearby" => show_nearby(&u),
        "code" => show_join(&u),
        "prefs" => show_preferences(&u),
        s if s.starts_with("settings:") => {
            let q = s["settings:".len()..].to_lowercase();
            let id = u.peers.borrow().iter().find(|p| p.name.to_lowercase().starts_with(&q)).map(|p| p.peer_id.clone());
            if let Some(id) = id {
                show_settings(&u, &id);
            }
        }
        _ => {}
    });
}

fn build(app: &adw::Application) -> U {
    let window = adw::ApplicationWindow::builder()
        .application(app)
        .title("anybridge")
        .icon_name(APP_ID)
        .default_width(480)
        .default_height(720)
        .build();

    let header = adw::HeaderBar::new();
    let app_menu = gio::Menu::new();
    app_menu.append(Some("Preferences"), Some("win.preferences"));
    app_menu.append(Some("Open received files"), Some("win.open-downloads"));
    let menu_button = gtk::MenuButton::builder().icon_name("open-menu-symbolic").menu_model(&app_menu).tooltip_text("Menu").build();
    header.pack_end(&menu_button);
    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&header);

    let banner = adw::Banner::new("");

    let content = gtk::Box::new(gtk::Orientation::Vertical, 12);
    content.set_margin_top(12);
    content.set_margin_bottom(24);
    content.set_margin_start(16);
    content.set_margin_end(16);

    // "This device" card.
    let local_card = gtk::Box::new(gtk::Orientation::Vertical, 2);
    local_card.add_css_class("card");
    let inner = padded_box(gtk::Orientation::Vertical, 2);
    let caption = label("This device", &["caption", "dim-label"]);
    let local_name = label("Starting…", &["title-2"]);
    let local_id = label("", &["device-id", "caption", "dim-label"]);
    inner.append(&caption);
    inner.append(&local_name);
    inner.append(&local_id);
    // Radio indicators: they can switch a radio on, never off.
    let radios = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    radios.set_margin_top(8);
    let wifi = gtk::Button::new();
    let bluetooth = gtk::Button::new();
    for b in [&wifi, &bluetooth] {
        b.set_visible(false);
        radios.append(b);
    }
    inner.append(&radios);
    local_card.append(&inner);
    content.append(&local_card);

    // Pairing menu.
    let menu = gio::Menu::new();
    menu.append(Some("Show QR code"), Some("win.pair-qr"));
    menu.append(Some("Nearby pairing"), Some("win.pair-nearby"));
    menu.append(Some("Enter pairing code"), Some("win.pair-code"));
    let pair_button = gtk::MenuButton::builder()
        .label("Pair new device")
        .menu_model(&menu)
        .halign(gtk::Align::Start)
        .always_show_arrow(false)
        .build();
    pair_button.add_css_class("suggested-action");
    pair_button.add_css_class("pill");
    pair_button.set_sensitive(false);
    content.append(&pair_button);

    let heading = label("Paired devices", &["title-4"]);
    heading.set_margin_top(8);
    content.append(&heading);
    let devices = gtk::Box::new(gtk::Orientation::Vertical, 12);
    content.append(&devices);
    let no_devices = label("No paired devices yet. Use “Pair new device” to connect your phone.", &["dim-label"]);
    no_devices.set_wrap(true);
    content.append(&no_devices);

    let transfers_section = gtk::Box::new(gtk::Orientation::Vertical, 8);
    transfers_section.set_margin_top(8);
    let theader = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let tlabel = label("Transfers", &["title-4"]);
    tlabel.set_hexpand(true);
    theader.append(&tlabel);
    let clear = gtk::Button::with_label("Clear finished");
    clear.add_css_class("flat");
    clear.set_action_name(Some("win.clear-transfers"));
    theader.append(&clear);
    transfers_section.append(&theader);
    let transfers_list = gtk::ListBox::new();
    transfers_list.add_css_class("boxed-list");
    transfers_list.set_selection_mode(gtk::SelectionMode::None);
    transfers_section.append(&transfers_list);
    transfers_section.set_visible(false);
    content.append(&transfers_section);

    let clamp = adw::Clamp::builder().maximum_size(640).child(&content).build();
    let scroller = gtk::ScrolledWindow::builder().hscrollbar_policy(gtk::PolicyType::Never).vexpand(true).child(&clamp).build();
    let column = gtk::Box::new(gtk::Orientation::Vertical, 0);
    column.append(&banner);
    column.append(&scroller);
    let toasts = adw::ToastOverlay::new();
    toasts.set_child(Some(&column));
    toolbar.set_content(Some(&toasts));
    window.set_content(Some(&toolbar));

    Rc::new(Ui {
        window,
        toasts,
        banner,
        local_name,
        local_id,
        wifi,
        bluetooth,
        devices,
        no_devices,
        pair_button,
        transfers_section,
        transfers_list,
        transfer_rows: RefCell::new(HashMap::new()),
        peers: RefCell::new(Vec::new()),
        qr: RefCell::new(None),
        nearby: RefCell::new(None),
        sas: RefCell::new(HashMap::new()),
        settings: RefCell::new(None),
    })
}

fn install_actions(ui: &U) {
    let u = ui.clone();
    ui.banner.connect_button_clicked(move |b| {
        b.set_sensitive(false);
        let (u, b) = (u.clone(), b.clone());
        glib::spawn_future_local(async move {
            let r = gio::spawn_blocking(start_daemon).await.unwrap_or_else(|_| Err("internal error".into()));
            b.set_sensitive(true);
            // On success the watch connection hides the banner by itself.
            if let Err(e) = r {
                toast(&u, &format!("Could not start anybridged: {e}"));
            }
        });
    });
    for (btn, radio) in [(&ui.wifi, "wifi"), (&ui.bluetooth, "bluetooth")] {
        let u = ui.clone();
        btn.connect_clicked(move |b| {
            b.set_sensitive(false);
            let (u, b) = (u.clone(), b.clone());
            glib::spawn_future_local(async move {
                let r = client::call(Request::EnableRadio { radio: radio.into() }).await;
                b.set_sensitive(true);
                match r {
                    // The daemon's "radios" event updates the indicator.
                    Ok(_) => load_radios(&u),
                    Err(e) => toast(&u, &format!("Could not switch {} on: {e}", radio_name(radio))),
                }
            });
        });
    }
    let add = |name: &str, f: fn(&U)| {
        let a = gio::SimpleAction::new(name, None);
        let u = ui.clone();
        a.connect_activate(move |_, _| f(&u));
        ui.window.add_action(&a);
    };
    add("pair-qr", show_qr);
    add("pair-nearby", show_nearby);
    add("pair-code", show_join);
    add("preferences", show_preferences);
    add("open-downloads", |u| {
        let u = u.clone();
        glib::spawn_future_local(async move {
            if let Ok(v) = client::call(Request::GetConfig).await
                && let Some(d) = v["download_dir"].as_str()
            {
                let _ = std::fs::create_dir_all(d);
                gtk::FileLauncher::new(Some(&gio::File::for_path(d))).launch(Some(&u.window), gio::Cancellable::NONE, |_| {});
            }
        });
    });
    add("clear-transfers", |u| {
        let u = u.clone();
        glib::spawn_future_local(async move {
            let _ = client::call(Request::ClearTransfers).await;
            load_transfers(&u);
        });
    });
}

// ---------------------------------------------------------------------------- helpers

/// Start the background services. From an AppImage, let it (re)create them first: it may have
/// been moved or updated since they were set up, or never set up at all.
fn start_daemon() -> Result<(), String> {
    let mut cmd = match std::env::var_os("APPIMAGE") {
        Some(appimage) => {
            let mut c = std::process::Command::new(appimage);
            c.arg("--start-services");
            c
        }
        None => {
            let mut c = std::process::Command::new("systemctl");
            c.args(["--user", "start", "anybridged.service", "anybridge-audio.service"]);
            c
        }
    };
    let out = cmd.stdin(std::process::Stdio::null()).output().map_err(|e| e.to_string())?;
    if out.status.success() {
        return Ok(());
    }
    let err = String::from_utf8_lossy(&out.stderr);
    let last = err.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("unknown error").trim().to_string();
    if last.contains("not found") || last.contains("does not exist") {
        return Err("its service isn't installed. Run install.sh again (or reinstall the package).".into());
    }
    Err(last)
}

fn label(text: &str, classes: &[&str]) -> gtk::Label {
    let l = gtk::Label::new(Some(text));
    l.set_xalign(0.0);
    for c in classes {
        l.add_css_class(c);
    }
    l
}

fn padded_box(o: gtk::Orientation, spacing: i32) -> gtk::Box {
    let b = gtk::Box::new(o, spacing);
    b.set_margin_top(14);
    b.set_margin_bottom(14);
    b.set_margin_start(16);
    b.set_margin_end(16);
    b
}

pub fn toast(ui: &Ui, text: &str) {
    let t = adw::Toast::new(text);
    t.set_timeout(4);
    ui.toasts.add_toast(t);
}

fn format_id(id: &str, groups: usize) -> String {
    id.as_bytes().chunks(4).take(groups).map(|c| String::from_utf8_lossy(c).into_owned()).collect::<Vec<_>>().join(" ")
}


// ---------------------------------------------------------------------------- state

fn refresh(ui: &U) {
    let u = ui.clone();
    glib::spawn_future_local(async move {
        match client::call(Request::Status).await {
            Ok(v) => {
                u.pair_button.set_sensitive(true);
                if let Some(local) = v.get("local") {
                    u.local_name.set_text(local["name"].as_str().unwrap_or("?"));
                    u.local_id.set_text(&format_id(local["device_id"].as_str().unwrap_or(""), 4));
                }
                let peers: Vec<Peer> = serde_json::from_value(v["peers"].clone()).unwrap_or_default();
                *u.peers.borrow_mut() = peers;
                render_devices(&u);
            }
            Err(e) => {
                u.banner.set_title(&e);
                u.banner.set_button_label(None);
                u.banner.set_revealed(true);
            }
        }
    });
}

fn radio_name(radio: &str) -> &'static str {
    if radio == "wifi" { "Wi-Fi" } else { "Bluetooth" }
}

/// Show one radio's state. Only "off" is clickable (to switch it on).
fn show_radio(btn: &gtk::Button, radio: &str, state: &str) {
    let name = radio_name(radio);
    let wifi = radio == "wifi";
    let (icon, text, class, tip, clickable) = match state {
        "on" => (
            if wifi { "network-wireless-symbolic" } else { "bluetooth-active-symbolic" },
            format!("{name} on"),
            "radio-on",
            format!("{name} is on"),
            false,
        ),
        "off" => (
            if wifi { "network-wireless-disabled-symbolic" } else { "bluetooth-disabled-symbolic" },
            format!("{name} off · Turn on"),
            "radio-off",
            format!("{name} is off, so devices can't connect over it. Click to switch it on."),
            true,
        ),
        "blocked" => (
            if wifi { "network-wireless-hardware-disabled-symbolic" } else { "bluetooth-disabled-symbolic" },
            format!("{name} off (hardware switch)"),
            "radio-off",
            format!("{name} is switched off by a hardware switch, key or BIOS setting"),
            false,
        ),
        _ => {
            btn.set_visible(false);
            return;
        }
    };
    btn.set_child(Some(&adw::ButtonContent::builder().icon_name(icon).label(&text).build()));
    for c in ["radio-on", "radio-off", "flat", "pill"] {
        btn.remove_css_class(c);
    }
    btn.add_css_class(class);
    // Indicators that do nothing look like labels; the "turn on" one looks like a button.
    btn.add_css_class(if clickable { "pill" } else { "flat" });
    btn.set_can_target(clickable);
    btn.set_focusable(clickable);
    btn.set_tooltip_text(Some(&tip));
    btn.set_visible(true);
}

fn apply_radios(ui: &U, v: &Value) {
    show_radio(&ui.wifi, "wifi", v["wifi"].as_str().unwrap_or(""));
    show_radio(&ui.bluetooth, "bluetooth", v["bluetooth"].as_str().unwrap_or(""));
}

fn load_radios(ui: &U) {
    let u = ui.clone();
    glib::spawn_future_local(async move {
        // An older daemon doesn't know this request: the indicators just stay hidden.
        if let Ok(v) = client::call(Request::Radios).await {
            apply_radios(&u, &v);
        }
    });
}

fn on_event(ui: &U, ev: Value) {
    let s = |k: &str| ev[k].as_str().unwrap_or("").to_string();
    match ev["event"].as_str().unwrap_or("") {
        "radios" => apply_radios(ui, &ev),
        "peer_connected" | "peer_disconnected" | "peer_updated" => refresh(ui),
        "pairing_succeeded" => {
            refresh(ui);
            toast(ui, &format!("Paired with {}", s("name")));
            if let Some((d, done)) = ui.qr.borrow_mut().take() {
                done.set(true);
                d.close();
            }
            if let Some(n) = ui.nearby.borrow_mut().take() {
                n.ended.set(true);
                n.dialog.close();
            }
        }
        "pairing_failed" => toast(ui, &format!("Pairing failed: {}", s("reason"))),
        "pairing_expired" => {
            if let Some((d, done)) = ui.qr.borrow_mut().take() {
                done.set(true);
                d.close();
                toast(ui, "Pairing code expired");
            }
        }
        "unpaired" => {
            refresh(ui);
            let id = s("peer_id");
            let close = ui.settings.borrow().as_ref().is_some_and(|st| st.peer_id == id);
            if close && let Some(st) = ui.settings.borrow_mut().take() {
                st.dialog.close();
            }
            if ev["by_remote"].as_bool() == Some(true) {
                toast(ui, &format!("{} unpaired this computer", s("name")));
            }
        }
        "transfer" => {
            if let Ok(t) = serde_json::from_value::<Transfer>(ev["transfer"].clone()) {
                upsert_transfer(ui, &t);
            }
        }
        "nearby_changed" => refresh_nearby(ui),
        "nearby_ended" => {
            if let Some(n) = ui.nearby.borrow_mut().take() {
                n.ended.set(true);
                n.dialog.close();
            }
        }
        "sas_confirm_request" => {
            if let Some(id) = ev["request_id"].as_u64() {
                show_sas(ui, id, &s("name"), &s("code"));
            }
        }
        "sas_dismissed" => {
            if let Some(id) = ev["request_id"].as_u64()
                && let Some(d) = ui.sas.borrow_mut().remove(&id)
            {
                d.force_close();
            }
        }
        _ => {}
    }
}

// ---------------------------------------------------------------------------- device list

fn render_devices(ui: &U) {
    while let Some(c) = ui.devices.first_child() {
        ui.devices.remove(&c);
    }
    let peers = ui.peers.borrow().clone();
    ui.no_devices.set_visible(peers.is_empty());
    for p in &peers {
        ui.devices.append(&device_card(ui, p));
    }
}

fn device_card(ui: &U, p: &Peer) -> gtk::Widget {
    let card = gtk::Box::new(gtk::Orientation::Vertical, 0);
    card.add_css_class("card");
    let row = padded_box(gtk::Orientation::Horizontal, 12);

    let text = gtk::Box::new(gtk::Orientation::Vertical, 2);
    text.set_hexpand(true);
    text.set_valign(gtk::Align::Center);
    let name = label(&p.name, &["heading"]);
    name.set_ellipsize(gtk::pango::EllipsizeMode::End);
    let status = if p.connected {
        format!("Connected via {}", p.transport.as_deref().unwrap_or("?"))
    } else {
        "Offline".into()
    };
    let status = label(&status, &["caption", if p.connected { "success" } else { "dim-label" }]);
    text.append(&name);
    text.append(&status);
    row.append(&text);

    let ping = gtk::Button::with_label("Ping");
    ping.set_valign(gtk::Align::Center);
    ping.set_sensitive(p.connected);
    {
        let (u, id, name) = (ui.clone(), p.peer_id.clone(), p.name.clone());
        ping.connect_clicked(move |_| {
            let (u, id, name) = (u.clone(), id.clone(), name.clone());
            glib::spawn_future_local(async move {
                match client::call(Request::Ping { peer: id, message: None }).await {
                    Ok(_) => toast(&u, &format!("Pinged {name}")),
                    Err(e) => toast(&u, &format!("Ping failed: {e}")),
                }
            });
        });
    }
    row.append(&ping);

    if p.features.iter().any(|f| f == "core.files") {
        let send = gtk::Button::from_icon_name("document-send-symbolic");
        send.set_tooltip_text(Some("Send files (or drop files on this card)"));
        send.set_valign(gtk::Align::Center);
        send.set_sensitive(p.connected);
        let (u, id, name) = (ui.clone(), p.peer_id.clone(), p.name.clone());
        send.connect_clicked(move |_| pick_and_send(&u, &id, &name));
        row.append(&send);

        let drop = gtk::DropTarget::new(gdk::FileList::static_type(), gdk::DragAction::COPY);
        let (u, id, name, connected) = (ui.clone(), p.peer_id.clone(), p.name.clone(), p.connected);
        drop.connect_drop(move |_, value, _, _| {
            let Ok(list) = value.get::<gdk::FileList>() else { return false };
            if !connected {
                toast(&u, &format!("{name} is offline"));
                return false;
            }
            let paths: Vec<String> = list.files().iter().filter_map(|f| f.path()).map(|p| p.to_string_lossy().into_owned()).collect();
            send_paths(&u, &id, &name, paths);
            true
        });
        card.add_controller(drop);
    }

    let settings = gtk::Button::with_label("Settings");
    settings.set_valign(gtk::Align::Center);
    {
        let (u, id) = (ui.clone(), p.peer_id.clone());
        settings.connect_clicked(move |_| show_settings(&u, &id));
    }
    row.append(&settings);

    card.append(&row);
    card.upcast()
}

// ---------------------------------------------------------------------------- device settings

struct FeatureText {
    title: &'static str,
    detail: fn(&str) -> String,
}

fn feature_text(id: &str) -> Option<FeatureText> {
    Some(match id {
        "core.audio" => FeatureText {
            title: "Audio output",
            detail: |n| {
                format!(
                    "Adds an “anybridge: {n}” sound output on this computer. Sound sent to it plays on {n} \
                     (audio must also be enabled in the app on {n})."
                )
            },
        },
        "core.ping" => FeatureText { title: "Pings", detail: |n| format!("Exchange pings with {n}; incoming pings show as notifications.") },
        "core.files" => FeatureText { title: "File transfer", detail: |n| format!("Send files to {n} and receive files from it.") },
        _ => return None,
    })
}

fn show_settings(ui: &U, peer_id: &str) {
    let Some(peer) = ui.peers.borrow().iter().find(|p| p.peer_id == peer_id).cloned() else { return };
    let dialog = adw::PreferencesDialog::new();
    dialog.set_title(&peer.name);
    dialog.set_search_enabled(false);
    let page = adw::PreferencesPage::new();

    let features = adw::PreferencesGroup::builder().title("Features").build();
    page.add(&features);

    let info = adw::PreferencesGroup::builder().title("Device").build();
    let status = adw::ActionRow::builder()
        .title("Status")
        .subtitle(if peer.connected {
            format!("Connected via {}", peer.transport.as_deref().unwrap_or("?"))
        } else {
            "Offline".into()
        })
        .build();
    status.add_css_class("property");
    info.add(&status);
    let idrow = adw::ActionRow::builder().title("Device ID").subtitle(format_id(&peer.peer_id, 8)).subtitle_selectable(true).build();
    idrow.add_css_class("property");
    info.add(&idrow);
    let when = glib::DateTime::from_unix_local(peer.paired_at as i64)
        .ok()
        .and_then(|d| d.format("%x").ok())
        .map(|s| s.to_string())
        .unwrap_or_default();
    let paired = adw::ActionRow::builder().title("Paired").subtitle(when).build();
    paired.add_css_class("property");
    info.add(&paired);
    page.add(&info);

    let danger = adw::PreferencesGroup::new();
    let unpair = gtk::Button::with_label("Unpair device");
    unpair.add_css_class("destructive-action");
    unpair.add_css_class("pill");
    unpair.set_halign(gtk::Align::Center);
    {
        let (u, peer) = (ui.clone(), peer.clone());
        unpair.connect_clicked(move |_| confirm_unpair(&u, &peer));
    }
    danger.add(&unpair);
    page.add(&danger);
    dialog.add(&page);

    // Fill the switches asynchronously.
    {
        let (u, id, name) = (ui.clone(), peer.peer_id.clone(), peer.name.clone());
        glib::spawn_future_local(async move {
            match client::call(Request::Features { peer: id.clone() }).await {
                Ok(v) => {
                    let list: Vec<PluginSetting> = serde_json::from_value(v).unwrap_or_default();
                    for s in list {
                        features.add(&feature_row(&u, &id, &name, s));
                    }
                }
                Err(e) => toast(&u, &format!("Could not load settings: {e}")),
            }
        });
    }

    {
        let u = ui.clone();
        dialog.connect_closed(move |_| {
            u.settings.borrow_mut().take();
        });
    }
    *ui.settings.borrow_mut() = Some(SettingsUi { peer_id: peer.peer_id.clone(), dialog: dialog.clone() });
    dialog.present(Some(&ui.window));
}

fn feature_row(ui: &U, peer_id: &str, name: &str, s: PluginSetting) -> adw::SwitchRow {
    let text = feature_text(&s.id);
    let row = adw::SwitchRow::builder()
        .title(text.as_ref().map(|t| t.title.to_string()).unwrap_or_else(|| s.id.clone()))
        .active(s.enabled)
        .build();
    if let Some(t) = &text {
        row.set_subtitle(&(t.detail)(name));
    }
    let reverting = Rc::new(Cell::new(false));
    let (u, id, feature) = (ui.clone(), peer_id.to_string(), s.id.clone());
    row.connect_active_notify(move |row| {
        if reverting.get() {
            return;
        }
        let on = row.is_active();
        let (u, id, feature, row, reverting) = (u.clone(), id.clone(), feature.clone(), row.clone(), reverting.clone());
        glib::spawn_future_local(async move {
            if let Err(e) = client::call(Request::SetFeature { peer: id, feature, enabled: on }).await {
                toast(&u, &format!("Could not change setting: {e}"));
                reverting.set(true);
                row.set_active(!on);
                reverting.set(false);
            }
        });
    });
    row
}

fn confirm_unpair(ui: &U, peer: &Peer) {
    let d = adw::AlertDialog::new(
        Some(&format!("Unpair {}?", peer.name)),
        Some("Both devices will forget each other. You'll need to pair again to reconnect."),
    );
    d.add_response("cancel", "Cancel");
    d.add_response("unpair", "Unpair");
    d.set_response_appearance("unpair", adw::ResponseAppearance::Destructive);
    d.set_default_response(Some("cancel"));
    d.set_close_response("cancel");
    let (u, id, name) = (ui.clone(), peer.peer_id.clone(), peer.name.clone());
    d.connect_response(None, move |_, resp| {
        if resp != "unpair" {
            return;
        }
        let (u, id, name) = (u.clone(), id.clone(), name.clone());
        glib::spawn_future_local(async move {
            match client::call(Request::Unpair { peer: id }).await {
                Ok(_) => {
                    toast(&u, &format!("Unpaired {name}"));
                    if let Some(st) = u.settings.borrow_mut().take() {
                        st.dialog.close();
                    }
                    refresh(&u);
                }
                Err(e) => toast(&u, &format!("Unpair failed: {e}")),
            }
        });
    });
    let parent: gtk::Widget = match ui.settings.borrow().as_ref() {
        Some(st) => st.dialog.clone().upcast(),
        None => ui.window.clone().upcast(),
    };
    d.present(Some(&parent));
}

// ---------------------------------------------------------------------------- pairing: QR

fn qr_texture(data: &str) -> Option<gdk::Texture> {
    let code = qrcode::QrCode::new(data.as_bytes()).ok()?;
    let w = code.width();
    const SCALE: usize = 8;
    const QUIET: usize = 2;
    let size = (w + 2 * QUIET) * SCALE;
    let colors = code.to_colors();
    let mut px = vec![255u8; size * size];
    for y in 0..w {
        for x in 0..w {
            if colors[y * w + x] == qrcode::Color::Dark {
                for dy in 0..SCALE {
                    let row = ((y + QUIET) * SCALE + dy) * size;
                    let start = row + (x + QUIET) * SCALE;
                    px[start..start + SCALE].fill(0);
                }
            }
        }
    }
    let bytes = glib::Bytes::from_owned(px);
    Some(gdk::MemoryTexture::new(size as i32, size as i32, gdk::MemoryFormat::G8, &bytes, size).upcast())
}

fn dialog_shell(title: &str, body: &impl IsA<gtk::Widget>) -> adw::Dialog {
    let d = adw::Dialog::builder().title(title).content_width(420).build();
    let tv = adw::ToolbarView::new();
    tv.add_top_bar(&adw::HeaderBar::new());
    tv.set_content(Some(body));
    d.set_child(Some(&tv));
    d
}

fn show_qr(ui: &U) {
    let u = ui.clone();
    glib::spawn_future_local(async move {
        let offer = match client::call(Request::PairStart).await {
            Ok(v) => v,
            Err(e) => return toast(&u, &format!("Could not start pairing: {e}")),
        };
        let uri = offer["uri"].as_str().unwrap_or("").to_string();
        let expires = offer["expires_in_secs"].as_u64().unwrap_or(120);

        let body = padded_box(gtk::Orientation::Vertical, 12);
        let explain = label("On your phone, open anybridge → Pair new device → Scan QR code.", &[]);
        explain.set_wrap(true);
        explain.set_justify(gtk::Justification::Center);
        explain.set_xalign(0.5);
        body.append(&explain);
        if let Some(tex) = qr_texture(&uri) {
            let pic = gtk::Picture::for_paintable(&tex);
            pic.set_can_shrink(true);
            pic.set_content_fit(gtk::ContentFit::Contain);
            pic.set_size_request(300, 300);
            pic.add_css_class("qr-frame");
            pic.set_halign(gtk::Align::Center);
            body.append(&pic);
        }
        let countdown = label("", &["dim-label", "caption"]);
        countdown.set_xalign(0.5);
        body.append(&countdown);
        let copy = gtk::Button::with_label("Copy pairing code");
        copy.set_halign(gtk::Align::Center);
        copy.add_css_class("pill");
        {
            let (u2, uri) = (u.clone(), uri.clone());
            copy.connect_clicked(move |b| {
                b.clipboard().set_text(&uri);
                toast(&u2, "Pairing code copied — paste it into “Enter pairing code” on the other device");
            });
        }
        body.append(&copy);

        let dialog = dialog_shell("Pair with QR code", &body);
        let done = Rc::new(Cell::new(false));
        {
            let done = done.clone();
            let u2 = u.clone();
            dialog.connect_closed(move |_| {
                u2.qr.borrow_mut().take();
                if !done.get() {
                    glib::spawn_future_local(async {
                        let _ = client::call(Request::PairCancel).await;
                    });
                }
            });
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(expires);
        let weak = countdown.downgrade();
        let tick = move || {
            let left = deadline.saturating_duration_since(std::time::Instant::now()).as_secs();
            if let Some(l) = weak.upgrade() {
                l.set_text(&format!("Code expires in {}:{:02}", left / 60, left % 60));
                glib::ControlFlow::Continue
            } else {
                glib::ControlFlow::Break
            }
        };
        tick();
        glib::timeout_add_seconds_local(1, tick);
        *u.qr.borrow_mut() = Some((dialog.clone(), done));
        dialog.present(Some(&u.window));
    });
}

// ---------------------------------------------------------------------------- pairing: code

fn show_join(ui: &U) {
    let d = adw::AlertDialog::new(
        Some("Enter pairing code"),
        Some("On the other device choose “Show QR code”, copy its pairing code, and paste it here."),
    );
    let entry = gtk::Entry::builder().placeholder_text("anybridge://pair?…").activates_default(true).build();
    d.set_extra_child(Some(&entry));
    d.add_response("cancel", "Cancel");
    d.add_response("pair", "Pair");
    d.set_response_appearance("pair", adw::ResponseAppearance::Suggested);
    d.set_default_response(Some("pair"));
    d.set_close_response("cancel");
    let u = ui.clone();
    d.connect_response(None, move |_, resp| {
        if resp != "pair" {
            return;
        }
        let uri = entry.text().trim().to_string();
        let u = u.clone();
        if !uri.starts_with("anybridge://pair?") {
            return toast(&u, "That is not an anybridge pairing code");
        }
        toast(&u, "Pairing…");
        glib::spawn_future_local(async move {
            match client::call(Request::PairJoin { uri }).await {
                Ok(v) => {
                    toast(&u, &format!("Paired with {}", v["name"].as_str().unwrap_or("device")));
                    refresh(&u);
                }
                Err(e) => toast(&u, &format!("Pairing failed: {e}")),
            }
        });
    });
    d.present(Some(&ui.window));
}

// ---------------------------------------------------------------------------- pairing: nearby

fn show_nearby(ui: &U) {
    let u = ui.clone();
    glib::spawn_future_local(async move {
        if let Err(e) = client::call(Request::NearbyStart).await {
            return toast(&u, &format!("Could not start nearby pairing: {e}"));
        }
        let body = padded_box(gtk::Orientation::Vertical, 12);
        let explain = label(
            "Open nearby pairing on the other device too, then pick it below. You'll compare a 6-digit code on both screens.",
            &[],
        );
        explain.set_wrap(true);
        body.append(&explain);
        let searching = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let spinner = gtk::Spinner::new();
        spinner.start();
        searching.append(&spinner);
        searching.append(&label("Looking for nearby devices…", &["dim-label"]));
        body.append(&searching);
        let list = gtk::ListBox::new();
        list.add_css_class("boxed-list");
        list.set_selection_mode(gtk::SelectionMode::None);
        body.append(&list);
        let empty = label("No devices found yet.", &["dim-label", "caption"]);
        body.append(&empty);

        let dialog = dialog_shell("Nearby pairing", &body);
        dialog.set_content_height(420);
        let ended = Rc::new(Cell::new(false));
        {
            let (u2, ended) = (u.clone(), ended.clone());
            dialog.connect_closed(move |_| {
                u2.nearby.borrow_mut().take();
                if !ended.get() {
                    glib::spawn_future_local(async {
                        let _ = client::call(Request::NearbyStop).await;
                    });
                }
            });
        }
        *u.nearby.borrow_mut() = Some(NearbyUi { dialog: dialog.clone(), list, empty, ended });
        dialog.present(Some(&u.window));
        refresh_nearby(&u);
    });
}

fn refresh_nearby(ui: &U) {
    if ui.nearby.borrow().is_none() {
        return;
    }
    let u = ui.clone();
    glib::spawn_future_local(async move {
        let Ok(v) = client::call(Request::NearbyList).await else { return };
        let devs: Vec<NearbyDevice> = serde_json::from_value(v).unwrap_or_default();
        let nb = u.nearby.borrow();
        let Some(n) = nb.as_ref() else { return };
        n.list.remove_all();
        n.empty.set_visible(devs.is_empty());
        n.list.set_visible(!devs.is_empty());
        for d in devs {
            let row = adw::ActionRow::builder().title(&d.name).subtitle(&d.address).activatable(true).build();
            row.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
            let (u2, id, name) = (u.clone(), d.id.clone(), d.name.clone());
            row.connect_activated(move |row| {
                row.set_subtitle("Pairing… compare the code on both screens");
                row.set_sensitive(false);
                let (u3, id, name, row) = (u2.clone(), id.clone(), name.clone(), row.clone());
                glib::spawn_future_local(async move {
                    match client::call(Request::PairNearby { device: id }).await {
                        Ok(_) => {} // pairing_succeeded closes the dialog
                        Err(e) => {
                            toast(&u3, &format!("Pairing with {name} failed: {e}"));
                            row.set_sensitive(true);
                            row.set_subtitle("Tap to try again");
                        }
                    }
                });
            });
            n.list.append(&row);
        }
    });
}

fn show_sas(ui: &U, request_id: u64, name: &str, code: &str) {
    let pretty = if code.len() == 6 { format!("{} {}", &code[..3], &code[3..]) } else { code.to_string() };
    let d = adw::AlertDialog::new(
        Some(&format!("Pair with {name}?")),
        Some(&format!("Check that {name} shows the same code. Only pair if they match.")),
    );
    let code_label = label(&pretty, &["big-code"]);
    code_label.set_xalign(0.5);
    d.set_extra_child(Some(&code_label));
    d.add_response("reject", "Codes differ");
    d.add_response("accept", "They match");
    d.set_response_appearance("accept", adw::ResponseAppearance::Suggested);
    d.set_response_appearance("reject", adw::ResponseAppearance::Destructive);
    d.set_close_response("reject");
    let u = ui.clone();
    d.connect_response(None, move |_, resp| {
        u.sas.borrow_mut().remove(&request_id);
        let accept = resp == "accept";
        let u = u.clone();
        glib::spawn_future_local(async move {
            if let Err(e) = client::call(Request::SasConfirm { request_id, accept }).await {
                toast(&u, &format!("Pairing: {e}"));
            }
        });
    });
    ui.sas.borrow_mut().insert(request_id, d.clone());
    let parent: gtk::Widget = match ui.nearby.borrow().as_ref() {
        Some(n) => n.dialog.clone().upcast(),
        None => ui.window.clone().upcast(),
    };
    d.present(Some(&parent));
}

// ---------------------------------------------------------------------------- files

pub fn human(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1000.0 && u < UNITS.len() - 1 {
        v /= 1000.0;
        u += 1;
    }
    if u == 0 { format!("{n} B") } else { format!("{v:.1} {}", UNITS[u]) }
}

fn pick_and_send(ui: &U, peer_id: &str, name: &str) {
    let dialog = gtk::FileDialog::builder().title(format!("Send files to {name}")).modal(true).build();
    let (u, id, name) = (ui.clone(), peer_id.to_string(), name.to_string());
    dialog.open_multiple(Some(&ui.window), gio::Cancellable::NONE, move |res| {
        let Ok(model) = res else { return };
        let paths: Vec<String> = (0..model.n_items())
            .filter_map(|i| model.item(i).and_downcast::<gio::File>())
            .filter_map(|f| f.path())
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        send_paths(&u, &id, &name, paths);
    });
}

fn send_paths(ui: &U, peer_id: &str, name: &str, paths: Vec<String>) {
    if paths.is_empty() {
        return;
    }
    let n = paths.len();
    let (u, id, name) = (ui.clone(), peer_id.to_string(), name.to_string());
    glib::spawn_future_local(async move {
        match client::call(Request::SendFiles { peer: id, paths }).await {
            Ok(_) => toast(&u, &format!("Sending {n} file{} to {name}", if n == 1 { "" } else { "s" })),
            Err(e) => toast(&u, &format!("Could not send: {e}")),
        }
    });
}

fn load_transfers(ui: &U) {
    let u = ui.clone();
    glib::spawn_future_local(async move {
        let Ok(v) = client::call(Request::Transfers).await else { return };
        let list: Vec<Transfer> = serde_json::from_value(v).unwrap_or_default();
        u.transfers_list.remove_all();
        u.transfer_rows.borrow_mut().clear();
        // The daemon lists newest first; rows are prepended, so add oldest first.
        for t in list.iter().rev() {
            upsert_transfer(&u, t);
        }
        u.transfers_section.set_visible(!list.is_empty());
    });
}

fn upsert_transfer(ui: &U, t: &Transfer) {
    if !ui.transfer_rows.borrow().contains_key(&t.id) {
        let r = transfer_row(ui, t);
        ui.transfers_list.prepend(&r.row);
        ui.transfer_rows.borrow_mut().insert(t.id, r);
    }
    ui.transfers_section.set_visible(true);
    let rows = ui.transfer_rows.borrow();
    let r = &rows[&t.id];
    let pct = if t.size == 0 { 1.0 } else { t.transferred as f64 / t.size as f64 };
    let who = if t.incoming { format!("from {}", t.peer_name) } else { format!("to {}", t.peer_name) };
    let status = match t.state.as_str() {
        "queued" => format!("{who} · queued"),
        "waiting" => format!("{who} · waiting for the device · {:.0}%", pct * 100.0),
        "active" => format!("{who} · {} of {} · {}/s", human(t.transferred), human(t.size), human(t.bytes_per_sec)),
        "done" => format!("{who} · {}", human(t.size)),
        "failed" => format!("{who} · failed: {}", t.error.as_deref().unwrap_or("unknown error")),
        "cancelled" => format!("{who} · cancelled{}", t.error.as_deref().map(|e| format!(" ({e})")).unwrap_or_default()),
        s => format!("{who} · {s}"),
    };
    r.subtitle.set_text(&status);
    r.subtitle.remove_css_class("error");
    if t.state == "failed" {
        r.subtitle.add_css_class("error");
    }
    let running = matches!(t.state.as_str(), "queued" | "waiting" | "active");
    r.progress.set_visible(running);
    r.progress.set_fraction(pct);
    r.cancel.set_visible(running);
    let saved = t.incoming && t.state == "done" && t.location.is_some();
    r.open.set_visible(saved);
    r.folder.set_visible(saved);
    *r.location.borrow_mut() = t.location.clone();
}

fn transfer_row(ui: &U, t: &Transfer) -> TransferRow {
    let outer = gtk::Box::new(gtk::Orientation::Vertical, 6);
    outer.set_margin_top(10);
    outer.set_margin_bottom(10);
    outer.set_margin_start(12);
    outer.set_margin_end(12);
    let top = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    let icon = gtk::Image::from_icon_name(if t.incoming { "go-down-symbolic" } else { "go-up-symbolic" });
    top.append(&icon);
    let text = gtk::Box::new(gtk::Orientation::Vertical, 2);
    text.set_hexpand(true);
    let title = label(&t.file_name, &[]);
    title.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
    let subtitle = label("", &["caption", "dim-label"]);
    subtitle.set_ellipsize(gtk::pango::EllipsizeMode::End);
    text.append(&title);
    text.append(&subtitle);
    top.append(&text);

    let location: Rc<RefCell<Option<String>>> = Rc::default();
    let open = gtk::Button::with_label("Open");
    open.add_css_class("flat");
    open.set_valign(gtk::Align::Center);
    {
        let (u, loc) = (ui.clone(), location.clone());
        open.connect_clicked(move |_| {
            if let Some(p) = loc.borrow().clone() {
                gtk::FileLauncher::new(Some(&gio::File::for_path(p))).launch(Some(&u.window), gio::Cancellable::NONE, |_| {});
            }
        });
    }
    let folder = gtk::Button::from_icon_name("folder-open-symbolic");
    folder.set_tooltip_text(Some("Show in folder"));
    folder.add_css_class("flat");
    folder.set_valign(gtk::Align::Center);
    {
        let (u, loc) = (ui.clone(), location.clone());
        folder.connect_clicked(move |_| {
            if let Some(p) = loc.borrow().clone() {
                gtk::FileLauncher::new(Some(&gio::File::for_path(p))).open_containing_folder(Some(&u.window), gio::Cancellable::NONE, |_| {});
            }
        });
    }
    let cancel = gtk::Button::from_icon_name("process-stop-symbolic");
    cancel.set_tooltip_text(Some("Cancel"));
    cancel.add_css_class("flat");
    cancel.set_valign(gtk::Align::Center);
    {
        let (u, id) = (ui.clone(), t.id);
        cancel.connect_clicked(move |_| {
            let u = u.clone();
            glib::spawn_future_local(async move {
                if let Err(e) = client::call(Request::CancelTransfer { id }).await {
                    toast(&u, &format!("Could not cancel: {e}"));
                }
            });
        });
    }
    top.append(&open);
    top.append(&folder);
    top.append(&cancel);
    outer.append(&top);
    let progress = gtk::ProgressBar::new();
    outer.append(&progress);
    let row = gtk::ListBoxRow::builder().child(&outer).activatable(false).build();
    TransferRow { row, subtitle, progress, cancel, open, folder, location }
}

fn show_preferences(ui: &U) {
    let dialog = adw::PreferencesDialog::new();
    dialog.set_title("Preferences");
    dialog.set_search_enabled(false);
    let page = adw::PreferencesPage::new();
    let group = adw::PreferencesGroup::builder()
        .title("Received files")
        .description("Files sent to this computer are saved here. Transfers in progress finish where they started.")
        .build();
    let row = adw::ActionRow::builder().title("Folder").subtitle("…").build();
    row.add_css_class("property");
    let change = gtk::Button::with_label("Change…");
    change.set_valign(gtk::Align::Center);
    row.add_suffix(&change);
    group.add(&row);
    page.add(&group);
    dialog.add(&page);

    let (u, r) = (ui.clone(), row.clone());
    glib::spawn_future_local(async move {
        match client::call(Request::GetConfig).await {
            Ok(v) => r.set_subtitle(v["download_dir"].as_str().unwrap_or("?")),
            Err(e) => toast(&u, &format!("Could not load settings: {e}")),
        }
    });
    let (u, r) = (ui.clone(), row.clone());
    change.connect_clicked(move |b| {
        let fd = gtk::FileDialog::builder().title("Choose where received files go").modal(true).build();
        let current = r.subtitle().map(|s| s.to_string()).unwrap_or_default();
        if !current.is_empty() {
            fd.set_initial_folder(Some(&gio::File::for_path(&current)));
        }
        let parent = b.root().and_downcast::<gtk::Window>();
        let (u, r) = (u.clone(), r.clone());
        fd.select_folder(parent.as_ref(), gio::Cancellable::NONE, move |res| {
            let Ok(f) = res else { return };
            let Some(path) = f.path() else {
                return toast(&u, "Please choose a local folder");
            };
            let (u, r) = (u.clone(), r.clone());
            let path = path.to_string_lossy().into_owned();
            glib::spawn_future_local(async move {
                match client::call(Request::SetDownloadDir { path }).await {
                    Ok(v) => {
                        let d = v["download_dir"].as_str().unwrap_or("?").to_string();
                        r.set_subtitle(&d);
                        toast(&u, &format!("Received files will be saved to {d}"));
                    }
                    Err(e) => toast(&u, &format!("Could not change folder: {e}")),
                }
            });
        });
    });
    dialog.present(Some(&ui.window));
}
