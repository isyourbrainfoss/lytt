// SPDX-License-Identifier: GPL-3.0-or-later

mod covers;
mod window;

use adw::prelude::*;
use gtk::{gio, glib};
use podcast_gtk::paths;
use podcast_gtk::store::Store;
use std::cell::RefCell;
use std::rc::Rc;

fn main() -> glib::ExitCode {
    let store = match Store::open(&paths::data_dir()) {
        Ok(store) => store,
        Err(err) => {
            eprintln!("podcast-gtk: cannot open library: {err}");
            return glib::ExitCode::from(1);
        }
    };
    glib::set_application_name("Podcast GTK");
    let app = adw::Application::builder()
        .application_id("io.github.isyourbrainfoss.PodcastGtk")
        .flags(gio::ApplicationFlags::empty())
        .build();
    let controller = Rc::new(RefCell::new(None::<Rc<window::Window>>));
    let current = controller.clone();
    let store_for_window = store.clone();
    app.connect_activate(move |app| {
        if let Some(window) = app.active_window() {
            window.present();
            return;
        }
        add_icon_search_path();
        let window = window::Window::new(app, store_for_window.clone());
        *current.borrow_mut() = Some(window);
    });
    app.connect_shutdown(move |_| {
        if let Some(window) = controller.borrow_mut().take() {
            window.flush_position();
        }
    });
    app.run()
}

fn add_icon_search_path() {
    let Some(display) = gtk::gdk::Display::default() else {
        return;
    };
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("data/icons");
    gtk::IconTheme::for_display(&display).add_search_path(path);
}
