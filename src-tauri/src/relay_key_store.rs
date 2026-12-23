//! Stores the relay access key in the OS credential store (Windows Credential Manager, macOS
//! Keychain) instead of the plain-text `settings.json`.

use keyring::{Entry, Error};

const ACCOUNT: &str = "relay-access-key";

fn describe(e: Error) -> String {
    format!("trousseau du système indisponible : {e}")
}

pub fn load(service: &str) -> Result<Option<String>, String> {
    match Entry::new(service, ACCOUNT).and_then(|entry| entry.get_password()) {
        Ok(key) => Ok(Some(key)),
        Err(Error::NoEntry) => Ok(None),
        Err(e) => Err(describe(e)),
    }
}

/// Stores `key` and reads it back, so that the caller can safely drop its own copy.
pub fn store(service: &str, key: &str) -> Result<(), String> {
    Entry::new(service, ACCOUNT)
        .and_then(|entry| entry.set_password(key))
        .map_err(describe)?;
    if load(service)?.as_deref() == Some(key) {
        Ok(())
    } else {
        Err("le trousseau du système n'a pas conservé la clé du relais".into())
    }
}

pub fn clear(service: &str) -> Result<(), String> {
    match Entry::new(service, ACCOUNT).and_then(|entry| entry.delete_credential()) {
        Ok(()) | Err(Error::NoEntry) => Ok(()),
        Err(e) => Err(describe(e)),
    }
}

#[cfg(all(test, any(windows, target_os = "macos")))]
mod tests {
    use super::*;

    #[test]
    fn key_roundtrips_and_clears_in_the_system_store() {
        let service = format!("zaimule-test-{}", std::process::id());
        assert_eq!(load(&service).unwrap(), None);
        store(&service, "first-relay-key-0123").unwrap();
        store(&service, "second-relay-key-4567").unwrap();
        let loaded = load(&service);
        clear(&service).unwrap();
        assert_eq!(loaded.unwrap().as_deref(), Some("second-relay-key-4567"));
        assert_eq!(load(&service).unwrap(), None);
        clear(&service).unwrap();
    }
}
