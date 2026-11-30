// SPDX-License-Identifier: GPL-3.0-or-later

mod covers;
mod episode_list;
mod interact;
mod startup;
mod window;

use adw::prelude::*;
use gtk::{gio, glib};
use lytt::art;
use lytt::paths;
use lytt::store::{self, Store};
use std::cell::RefCell;
use std::rc::Rc;

fn main() -> glib::ExitCode {
    let trace = startup::Trace::start();
    let store = match open_library() {
        Ok(store) => store,
        Err(err) => {
            eprintln!("lytt: cannot open library: {err}");
            return glib::ExitCode::from(1);
        }
    };
    trace.mark("db");
    glib::set_application_name("Lytt");
    let app = adw::Application::builder()
        .application_id("io.github.isyourbrainfoss.Lytt")
        .flags(gio::ApplicationFlags::empty())
        .build();
    let controller = Rc::new(RefCell::new(None::<Rc<window::Window>>));
    let current = controller.clone();
    let store_for_window = store.clone();
    let trace_for_window = trace.clone();
    app.connect_activate(move |app| {
        if let Some(window) = app.active_window() {
            window.present();
            return;
        }
        add_icon_search_path();
        let window = window::Window::new(app, store_for_window.clone(), trace_for_window.clone());
        *current.borrow_mut() = Some(window);
    });
    app.connect_shutdown(move |_| {
        if let Some(window) = controller.borrow_mut().take() {
            window.flush_position();
        }
    });
    app.run()
}

/// Open the library, moving a host Podcast GTK directory the first time.
///
/// `LYTT_DATA_DIR` skips that move so tests and screenshots stay isolated.
/// Inside Flatpak the app id is different, so the sandbox data directory is
/// empty even when a host `podcast-gtk` folder exists. That copy is not visible
/// here and is not imported.
fn open_library() -> Result<Store, String> {
    let dir = paths::data_dir();
    if !paths::data_override_set() {
        if let Err(err) = store::migrate_legacy_library(&dir, &paths::legacy_data_dir()) {
            eprintln!("lytt: could not move the Podcast GTK library: {err}");
        }
    }
    if !art::cache_override_set() {
        if let Err(err) = art::migrate_legacy_cache(&art::cache_dir(), &art::legacy_cache_dir()) {
            eprintln!("lytt: could not move the Podcast GTK art cache: {err}");
        }
    }
    Store::open(&dir)
}

fn add_icon_search_path() {
    let Some(display) = gtk::gdk::Display::default() else {
        return;
    };
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("data/icons");
    gtk::IconTheme::for_display(&display).add_search_path(path);
}
