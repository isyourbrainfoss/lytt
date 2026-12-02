// SPDX-License-Identifier: GPL-3.0-or-later
//! App password in the desktop keyring.
//!
//! `oo7::Keyring::new` uses the Secret portal file backend when the process
//! is sandboxed (Flatpak) and the Secret Service over D-Bus otherwise. The
//! portal needs no extra Flatpak permission. The D-Bus fallback, used when
//! the portal is missing, needs `--talk-name=org.freedesktop.secrets`.
//!
//! Every call blocks on async-io. Callers run that on a worker thread so the
//! GTK loop is not stuck on D-Bus. The password is never written to SQLite,
//! GSettings, or a file of ours, and it is never formatted into an error.

use std::collections::HashMap;
use std::future::Future;

const APP_ID: &str = "io.github.isyourbrainfoss.Lytt";

/// `LYTT_SYNC_PASSWORD`, when set and non-empty, replaces the keyring read.
/// It is never written. Headless tests use it so they do not need a session
/// secret service.
pub fn password_override() -> Option<String> {
    std::env::var("LYTT_SYNC_PASSWORD")
        .ok()
        .filter(|value| !value.is_empty())
}

pub fn store_password(server: &str, user: &str, password: &str) -> Result<(), String> {
    let server = server.to_string();
    let user = user.to_string();
    let password = password.to_string();
    block_on(async move {
        let keyring = oo7::Keyring::new().await.map_err(keyring_error)?;
        keyring.unlock().await.map_err(keyring_error)?;
        let attrs = attributes(&server, &user);
        keyring
            .create_item("Lytt Nextcloud", &attrs, oo7::Secret::text(&password), true)
            .await
            .map_err(keyring_error)?;
        Ok(())
    })
}

pub fn load_password(server: &str, user: &str) -> Result<Option<String>, String> {
    if let Some(password) = password_override() {
        return Ok(Some(password));
    }
    let server = server.to_string();
    let user = user.to_string();
    block_on(async move {
        let keyring = oo7::Keyring::new().await.map_err(keyring_error)?;
        keyring.unlock().await.map_err(keyring_error)?;
        let attrs = attributes(&server, &user);
        let items = keyring.search_items(&attrs).await.map_err(keyring_error)?;
        let Some(item) = items.into_iter().next() else {
            return Ok(None);
        };
        let secret = item.secret().await.map_err(keyring_error)?;
        let text = String::from_utf8(secret.as_bytes().to_vec())
            .map_err(|_| "The saved app password could not be read".to_string())?;
        Ok(Some(text))
    })
}

pub fn delete_password(server: &str, user: &str) -> Result<(), String> {
    let server = server.to_string();
    let user = user.to_string();
    block_on(async move {
        let keyring = oo7::Keyring::new().await.map_err(keyring_error)?;
        keyring.unlock().await.map_err(keyring_error)?;
        let attrs = attributes(&server, &user);
        keyring.delete(&attrs).await.map_err(keyring_error)?;
        Ok(())
    })
}

fn attributes<'a>(server: &'a str, user: &'a str) -> HashMap<&'a str, &'a str> {
    HashMap::from([("application", APP_ID), ("server", server), ("user", user)])
}

fn keyring_error(err: impl std::fmt::Display) -> String {
    format!("Could not use the keyring ({err})")
}

fn block_on<T>(future: impl Future<Output = T>) -> T {
    async_io::block_on(future)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Stores a throwaway item and deletes it. Skipped unless `LYTT_KEYRING=1`,
    /// so CI does not need a Secret Service. `LYTT_SYNC_PASSWORD` must be unset
    /// or the read never touches the keyring.
    #[test]
    fn keyring_round_trip_when_requested() {
        if std::env::var("LYTT_KEYRING").ok().as_deref() != Some("1") {
            eprintln!("skipped keyring_round_trip (LYTT_KEYRING unset)");
            return;
        }
        if password_override().is_some() {
            panic!("unset LYTT_SYNC_PASSWORD before the keyring test");
        }
        let server = "https://lytt-keyring-test.invalid/index.php/apps/gpoddersync";
        let user = format!("lytt-{}", std::process::id());
        let password = "keyring-round-trip";
        let _guard = DeleteGuard {
            server,
            user: user.clone(),
        };
        store_password(server, &user, password).expect("store");
        match load_password(server, &user) {
            Ok(Some(loaded)) if loaded == password => {}
            Ok(_) => panic!("keyring read did not return the stored password"),
            Err(err) => panic!("keyring read failed: {err}"),
        }
        delete_password(server, &user).expect("delete");
        match load_password(server, &user) {
            Ok(None) => {}
            Ok(Some(_)) => panic!("keyring item was not deleted"),
            Err(err) => panic!("keyring read failed: {err}"),
        }
    }

    struct DeleteGuard<'a> {
        server: &'a str,
        user: String,
    }

    impl Drop for DeleteGuard<'_> {
        fn drop(&mut self) {
            let _ = delete_password(self.server, &self.user);
        }
    }
}
