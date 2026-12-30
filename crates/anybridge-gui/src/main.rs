//! anybridge-gui: desktop front-end for the anybridged daemon.
//!
//! The daemon owns all connections and keys; this app is just another IPC client (like the
//! `anybridge` CLI), so closing it never interrupts anything.

mod client;
mod ui;

use adw::prelude::*;
use gtk::glib;

pub const APP_ID: &str = "dev.anybridge.Anybridge";

fn main() -> glib::ExitCode {
    let app = adw::Application::builder().application_id(APP_ID).build();
    app.connect_activate(ui::activate);
    app.run()
}
