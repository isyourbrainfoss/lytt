// SPDX-License-Identifier: GPL-3.0-or-later
//! Keep audio alive while a podcast is playing.
//!
//! Two inhibitors run together:
//! - `GApplication` inhibit for suspend only (not idle), plus `hold()` so hiding
//!   the window does not quit the process.
//! - The XDG desktop portal Inhibit for suspend only, when a session bus exists.
//!   Idle is not requested, so a phone screen can still blank and lock.
//!
//! A cookie of 0 means the window system refused the GTK inhibit. That cookie
//! is never passed to `uninhibit`. Portal errors are ignored. This has not
//! been run on a phone.

use gtk::{gio, prelude::*};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use zbus::zvariant::{OwnedObjectPath, Value};

/// Portal flag 4 is "suspend". Idle (8) is deliberately not requested: on a
/// phone it would keep the screen from blanking and locking while playing.
const PORTAL_FLAGS_SUSPEND: u32 = 4;

pub struct Inhibit {
    app: adw::Application,
    gtk_cookie: Cell<u32>,
    /// Dropping the guard releases the `GApplication` hold.
    hold: RefCell<Option<gio::ApplicationHoldGuard>>,
    portal: RefCell<Option<PortalInhibit>>,
}

struct PortalInhibit {
    conn: zbus::blocking::Connection,
    handle: OwnedObjectPath,
}

impl Inhibit {
    pub fn new(app: &adw::Application) -> Self {
        Self {
            app: app.clone(),
            gtk_cookie: Cell::new(0),
            hold: RefCell::new(None),
            portal: RefCell::new(None),
        }
    }

    pub fn set_playing(&self, playing: bool) {
        if playing {
            self.acquire();
        } else {
            self.release();
        }
    }

    fn acquire(&self) {
        if self.gtk_cookie.get() == 0 {
            let cookie = self.app.inhibit(
                None::<&gtk::Window>,
                gtk::ApplicationInhibitFlags::SUSPEND,
                Some("Playing a podcast"),
            );
            self.gtk_cookie.set(cookie);
        }
        if self.hold.borrow().is_none() {
            *self.hold.borrow_mut() = Some(self.app.hold());
        }
        if self.portal.borrow().is_none() {
            if let Some(portal) = portal_inhibit() {
                *self.portal.borrow_mut() = Some(portal);
            }
        }
    }

    fn release(&self) {
        let cookie = self.gtk_cookie.replace(0);
        if cookie != 0 {
            self.app.uninhibit(cookie);
        }
        self.hold.borrow_mut().take();
        if let Some(portal) = self.portal.borrow_mut().take() {
            portal.close();
        }
    }
}

fn portal_inhibit() -> Option<PortalInhibit> {
    let conn = zbus::blocking::Connection::session().ok()?;
    let proxy = zbus::blocking::Proxy::new(
        &conn,
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.Inhibit",
    )
    .ok()?;
    let mut options: HashMap<&str, Value<'_>> = HashMap::new();
    options.insert("reason", Value::from("Playing a podcast"));
    options.insert("flags", Value::from(PORTAL_FLAGS_SUSPEND));
    let handle: OwnedObjectPath = proxy.call("Inhibit", &("", options)).ok()?;
    Some(PortalInhibit { conn, handle })
}

impl PortalInhibit {
    fn close(self) {
        let Ok(proxy) = zbus::blocking::Proxy::new(
            &self.conn,
            "org.freedesktop.portal.Desktop",
            self.handle.as_str(),
            "org.freedesktop.portal.Request",
        ) else {
            return;
        };
        let _ = proxy.call::<_, _, ()>("Close", &());
    }
}
