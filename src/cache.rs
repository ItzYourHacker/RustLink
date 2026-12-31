use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aes_gcm::aead::consts::U16;
use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::aes::Aes256;
use aes_gcm::{AesGcm, Key, Nonce};
use indexmap::IndexMap;
use rand::RngCore;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::js;
use crate::log;

type Cipher = AesGcm<Aes256, U16>;

const NONCE: usize = 16;
const TAG: usize = 16;

struct Entry {
    value: Value,
    created_at: i64,
    updated_at: i64,
    expires_at: Option<i64>,
}

struct Shared {
    name: &'static str,
    salt: &'static str,
    password: String,
    path: PathBuf,
    save_delay: Duration,
    max_entries: usize,
    on_disk: bool,
    entries: Mutex<IndexMap<String, Entry>>,
    saving: Mutex<bool>,
}

#[derive(Clone)]
pub struct Cache(Arc<Shared>);

impl Entry {
    fn expired(&self, now: i64) -> bool {
        self.expires_at.is_some_and(|until| now > until)
    }
}

fn fast_key(salt: &str, password: &str) -> [u8; 32] {
    Sha256::digest(format!("{salt}:{password}")).into()
}

fn legacy_key(salt: &str, password: &str) -> Option<[u8; 32]> {
    let mut key = [0; 32];
    let parameters = scrypt::Params::new(14, 8, 1, 32).ok()?;
    scrypt::scrypt(password.as_bytes(), salt.as_bytes(), &parameters, &mut key).ok()?;
    Some(key)
}

fn decrypt(data: &[u8], key: &[u8; 32]) -> Option<Value> {
    let (nonce, rest) = data.split_at_checked(NONCE)?;
    let (tag, body) = rest.split_at_checked(TAG)?;
    let mut sealed = body.to_vec();
    sealed.extend_from_slice(tag);
    let cipher = Cipher::new(Key::<Cipher>::from_slice(key));
    let plain = cipher.decrypt(Nonce::<U16>::from_slice(nonce), sealed.as_slice()).ok()?;
    serde_json::from_slice(&plain).ok()
}

fn encrypt(text: &str, key: &[u8; 32]) -> Option<Vec<u8>> {
    let mut nonce = [0; NONCE];
    rand::rng().fill_bytes(&mut nonce);
    let cipher = Cipher::new(Key::<Cipher>::from_slice(key));
    let sealed = cipher.encrypt(Nonce::<U16>::from_slice(&nonce), text.as_bytes()).ok()?;
    let (body, tag) = sealed.split_at_checked(sealed.len().checked_sub(TAG)?)?;
    Some([nonce.as_slice(), tag, body].concat())
}

fn read_entries(payload: Value) -> IndexMap<String, Entry> {
    let now = js::now_ms();
    let Value::Object(mut payload) = payload else {
        return IndexMap::new();
    };
    let raw = if !payload.contains_key("version") && !payload.contains_key("entries") {
        payload
    } else {
        match payload.remove("entries") {
            Some(Value::Object(entries)) => entries,
            _ => Map::new(),
        }
    };
    raw.into_iter()
        .map(|(key, value)| {
            let time = |name: &str| value.get(name).and_then(Value::as_f64).map(|time| time as i64);
            let created_at = time("createdAt").unwrap_or(now);
            let entry = Entry {
                created_at,
                updated_at: time("updatedAt").unwrap_or(created_at),
                expires_at: time("expiresAt").filter(|until| *until > 0),
                value: value.get("value").cloned().unwrap_or(value),
            };
            (key, entry)
        })
        .collect()
}

impl Cache {
    pub fn credentials(config: &Value) -> Self {
        Self::new(config, "Credentials", "rustlink-salt", "./.cache/credentials.bin", 1000, 0)
    }

    pub fn tracks(config: &Value) -> Self {
        let limit =
            js::at(config, "playback.maxPlaylistLength").as_f64().map_or(5000, |limit| limit.max(100.0) as usize);
        Self::new(config, "TrackCache", "rustlink-track-salt", "./.cache/tracks.bin", 5000, limit)
    }

    fn new(
        config: &Value,
        name: &'static str,
        salt: &'static str,
        path: &str,
        delay_ms: u64,
        max_entries: usize,
    ) -> Self {
        let on_disk = match js::at(config, "cache.diskEnabled") {
            Value::Null => true,
            value => js::truthy(value),
        };
        let cache = Self(Arc::new(Shared {
            name,
            salt,
            password: js::to_text(js::at(config, "server.password")),
            path: path.into(),
            save_delay: Duration::from_millis(delay_ms),
            max_entries,
            on_disk,
            entries: Mutex::new(IndexMap::new()),
            saving: Mutex::new(false),
        }));
        cache.load();
        cache
    }

    fn load(&self) {
        let shared = &self.0;
        if !shared.on_disk {
            return;
        }
        let data = match std::fs::read(&shared.path) {
            Ok(data) if data.len() >= NONCE + TAG => data,
            Ok(_) => return,
            Err(error) => {
                if error.kind() != std::io::ErrorKind::NotFound {
                    log!("error", shared.name, "Failed to load cache: {error}");
                }
                return;
            }
        };
        let current = decrypt(&data, &fast_key(shared.salt, &shared.password));
        let payload =
            current.or_else(|| legacy_key(shared.salt, &shared.password).and_then(|key| decrypt(&data, &key)));
        let Some(payload) = payload else {
            log!("error", shared.name, "Failed to load cache: Unsupported state or unable to authenticate data");
            return;
        };
        let mut loaded = read_entries(payload);
        let now = js::now_ms();
        loaded.retain(|_, entry| !entry.expired(now));
        let count = loaded.len();
        if let Ok(mut entries) = shared.entries.lock() {
            *entries = loaded;
        }
        self.enforce_limit();
        log!("debug", shared.name, "Loaded {count} entries from disk.");
    }

    fn enforce_limit(&self) {
        if self.0.max_entries == 0 {
            return;
        }
        if let Ok(mut entries) = self.0.entries.lock() {
            let overflow = entries.len().saturating_sub(self.0.max_entries);
            entries.drain(..overflow);
        }
    }

    pub fn get(&self, key: &str) -> Option<Value> {
        self.entry(key).map(|(value, _)| value)
    }

    pub fn entry(&self, key: &str) -> Option<(Value, Option<i64>)> {
        let mut entries = self.0.entries.lock().ok()?;
        let expired = entries.get(key)?.expired(js::now_ms());
        if expired {
            entries.shift_remove(key);
            drop(entries);
            self.save_soon();
            return None;
        }
        if self.0.max_entries > 0 {
            let index = entries.get_index_of(key)?;
            let last = entries.len() - 1;
            entries.move_index(index, last);
        }
        entries.get(key).map(|entry| (entry.value.clone(), entry.expires_at))
    }

    pub fn set(&self, key: &str, value: Value, ttl_ms: i64) {
        let now = js::now_ms();
        if let Ok(mut entries) = self.0.entries.lock() {
            let created_at = match entries.get(key) {
                Some(entry) if self.0.max_entries == 0 => entry.created_at,
                _ => now,
            };
            let expires_at = (ttl_ms > 0).then(|| now + ttl_ms);
            entries.insert(key.to_owned(), Entry { value, created_at, updated_at: now, expires_at });
        }
        self.enforce_limit();
        self.save_soon();
    }

    pub fn remove(&self, key: &str) {
        let removed = self.0.entries.lock().is_ok_and(|mut entries| entries.shift_remove(key).is_some());
        if removed {
            self.save_soon();
        }
    }

    fn save_soon(&self) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else { return };
        match self.0.saving.lock() {
            Ok(mut saving) if !*saving => *saving = true,
            _ => return,
        }
        let cache = self.clone();
        runtime.spawn(async move {
            tokio::time::sleep(cache.0.save_delay).await;
            if let Ok(mut saving) = cache.0.saving.lock() {
                *saving = false;
            }
            let _ = tokio::task::spawn_blocking(move || cache.save()).await;
        });
    }

    pub fn purge(&self) {
        let now = js::now_ms();
        let changed = self.0.entries.lock().is_ok_and(|mut entries| {
            let before = entries.len();
            entries.retain(|_, entry| !entry.expired(now));
            entries.len() != before
        });
        if changed {
            self.save_soon();
        }
    }

    pub fn save(&self) {
        let shared = &self.0;
        if !shared.on_disk {
            return;
        }
        let now = js::now_ms();
        let Ok(entries) = shared.entries.lock() else { return };
        let list: Map<String, Value> = entries
            .iter()
            .filter(|(_, entry)| !entry.expired(now))
            .map(|(key, entry)| {
                let value = json!({
                    "value": entry.value,
                    "createdAt": entry.created_at,
                    "updatedAt": entry.updated_at,
                    "expiresAt": entry.expires_at
                });
                (key.clone(), value)
            })
            .collect();
        drop(entries);
        let payload = js::stringify(&json!({"version": 1, "savedAt": now, "entries": list}));
        let Some(sealed) = encrypt(&payload, &fast_key(shared.salt, &shared.password)) else { return };
        let temporary = shared.path.with_extension("bin.tmp");
        let written = shared
            .path
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| std::fs::write(&temporary, &sealed))
            .and_then(|()| std::fs::rename(&temporary, &shared.path));
        match written {
            Ok(()) => log!("debug", shared.name, "Force saved to disk."),
            Err(error) => log!("error", shared.name, "Failed to force save: {error}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries_end_with_their_lifetime_and_leave_the_file() {
        let folder = std::env::temp_dir().join(format!("rustlink-cache-{}", std::process::id()));
        let path = folder.join("entries.bin").to_string_lossy().into_owned();
        let open = || Cache::new(&json!({"server": {"password": "p"}}), "Test", "salt", &path, 1000, 3);
        let cache = open();
        cache.set("short", json!(1), 30);
        cache.set("long", json!(2), 60_000);
        cache.set("endless", json!(3), 0);
        assert_eq!(cache.get("short"), Some(json!(1)));
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(cache.get("short"), None);
        cache.set("short", json!(1), 30);
        std::thread::sleep(Duration::from_millis(50));
        cache.purge();
        cache.save();
        let count = |cache: &Cache| cache.0.entries.lock().map_or(0, |entries| entries.len());
        assert_eq!((count(&cache), count(&open())), (2, 2));
        cache.set("a", json!(4), 0);
        cache.set("b", json!(5), 0);
        assert_eq!((count(&cache), cache.get("long")), (3, None));
        assert!(std::fs::remove_dir_all(&folder).is_ok());
    }

    #[test]
    fn sealed_payloads_open_with_the_same_password_only() {
        let key = fast_key("rustlink-salt", "secret");
        let sealed = encrypt(r#"{"a":1}"#, &key).unwrap_or_default();
        assert_eq!(decrypt(&sealed, &key), Some(json!({"a": 1})));
        assert_eq!(decrypt(&sealed, &fast_key("rustlink-salt", "other")), None);
    }

    #[test]
    fn reads_a_file_written_by_the_original() {
        let sealed = include_bytes!("../tests/credentials.bin");
        let payload = decrypt(sealed, &fast_key("rustlink-salt", "youshallnotpass")).unwrap_or_default();
        let entries = read_entries(payload);
        assert_eq!(entries.get("example").map(|entry| &entry.value), Some(&json!({"token": "夜", "n": 1.5})));
        assert_eq!(entries.get("example").and_then(|entry| entry.expires_at), None);
    }
}
