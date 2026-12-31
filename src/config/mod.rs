pub mod script;
mod validate;

pub use validate::validate;

use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use crate::js;
use crate::log;

const MIGRATIONS: &[(&str, &str)] = &[
    ("host", "server.host"),
    ("port", "server.port"),
    ("password", "server.password"),
    ("useBunServer", "server.useBunServer"),
    ("cors", "server.cors"),
    ("trustProxy", "trustProxy"),
    ("connection", "connection"),
    ("proxy", "network.proxy"),
    ("routePlanner", "network.routePlanner"),
    ("maxSearchResults", "search.maxResults"),
    ("defaultSearchSource", "search.defaultSource"),
    ("unifiedSearchSources", "search.unifiedSources"),
    ("resolveExternalLinks", "search.resolveExternalLinks"),
    ("fetchChannelInfo", "search.fetchChannelInfo"),
    ("maxAlbumPlaylistLength", "playback.maxPlaylistLength"),
    ("playerUpdateInterval", "playback.playerUpdateInterval"),
    ("statsUpdateInterval", "playback.statsUpdateInterval"),
    ("trackStuckThresholdMs", "playback.trackStuckThresholdMs"),
    ("eventTimeoutMs", "playback.eventTimeoutMs"),
    ("zombieThresholdMs", "playback.zombieThresholdMs"),
    ("sponsorblock", "playback.sponsorblock"),
    ("filters", "playback.filters"),
    ("audio", "playback.audio"),
    ("voiceReceive", "playback.voiceReceive"),
    ("mix", "playback.mix"),
    ("enableTrackStreamEndpoint", "api.enableTrackStreamEndpoint"),
    ("enableLoadStreamEndpoint", "api.enableLoadStreamEndpoint"),
    ("dosProtection", "dosProtection"),
    ("rateLimit", "rateLimit"),
    ("metrics", "metrics"),
    ("enableHoloTracks", "experimental.enableHoloTracks"),
    ("commandTimeout", "cluster.timeouts.heavyMs"),
    ("fastCommandTimeout", "cluster.timeouts.fastMs"),
    ("localPath", "sources.local.basePath"),
    ("spotifyClientId", "sources.spotify.clientId"),
    ("spotifyClientSecret", "sources.spotify.clientSecret"),
    ("spotifyMarket", "sources.spotify.market"),
    ("spotifyPlaylistLimit", "sources.spotify.playlistLoadLimit"),
    ("spotifyAlbumLimit", "sources.spotify.albumLoadLimit"),
    ("youtubeAllowItag", "sources.youtube.allowItag"),
    ("youtubeTargetItag", "sources.youtube.targetItag"),
    ("youtubeGetOAuthToken", "sources.youtube.getOAuthToken"),
    ("youtubeHl", "sources.youtube.hl"),
    ("youtubeGl", "sources.youtube.gl"),
    ("soundcloudClientId", "sources.soundcloud.clientId"),
    ("applemusicMarket", "sources.applemusic.market"),
    ("deezerMasterDecryptionKey", "sources.deezer.masterDecryptionKey"),
    ("tidalToken", "sources.tidal.token"),
];
const EMBEDDED_DEFAULT: &str = include_str!("../../assets/config.default.ts");

pub struct Bootstrap {
    pub config: Value,
    pub cluster_enabled: bool,
}

fn get<'a>(root: &'a Value, path: &str) -> Option<&'a Value> {
    path.split('.').try_fold(root, |current, part| current.as_object()?.get(part))
}

fn set(root: &mut Value, path: &str, value: Value) {
    let mut current = root;
    let mut parts = path.split('.').peekable();
    while let Some(part) = parts.next() {
        if !matches!(current, Value::Object(_) | Value::Array(_)) {
            *current = Value::Object(Map::new());
        }
        let Some(map) = current.as_object_mut() else { return };
        if parts.peek().is_none() {
            map.insert(part.to_owned(), value);
            return;
        }
        current = map.entry(part).or_insert(Value::Null);
    }
}

pub fn migrate(old: &Value) -> Value {
    let mut config = old.clone();
    for (key, path) in MIGRATIONS {
        if let Some(value) = old.get(key)
            && get(&config, path).is_none()
        {
            set(&mut config, path, value.clone());
        }
    }
    if let Some(connection) = get(&config, "connection").filter(|v| js::truthy(v)).cloned() {
        set(&mut config, "network.connection", connection);
    }
    if let Some(metrics) = get(&config, "metrics").filter(|v| js::truthy(v)).cloned() {
        set(&mut config, "api.metrics", metrics);
    }
    for (from, to) in [("commandTimeout", "heavyMs"), ("fastCommandTimeout", "fastMs")] {
        let target = format!("cluster.timeouts.{to}");
        if get(&config, &target).is_none_or(|v| !v.is_number())
            && let Some(value) = get(&config, &format!("cluster.{from}")).filter(|v| v.is_number()).cloned()
        {
            set(&mut config, &target, value);
        }
    }
    if get(&config, "network.proxy").is_none_or(|v| !v.is_object() && !v.is_array()) {
        let proxy = json!({
            "enabled": false,
            "strategy": "RoundRobin",
            "retries": 3,
            "timeout": 10000,
            "shuffleOnStart": true,
            "list": []
        });
        set(&mut config, "network.proxy", proxy);
    }
    config
}

fn merge(base: &Value, custom: &Value) -> Value {
    let mut merged = base.as_object().cloned().unwrap_or_default();
    for (key, value) in custom.as_object().into_iter().flatten() {
        merged.insert(key.clone(), value.clone());
    }
    for section in ["sources", "lyrics", "meanings", "pluginConfig"] {
        let mut values = Map::new();
        for side in [base, custom] {
            for (key, value) in side.get(section).and_then(Value::as_object).into_iter().flatten() {
                values.insert(key.clone(), value.clone());
            }
        }
        merged.insert(section.to_owned(), Value::Object(values));
    }
    Value::Object(merged)
}

fn is_plain_key(key: &str) -> bool {
    let word = |c: char| c.is_ascii_alphabetic() || c == '_' || c == '$';
    key.chars().next().is_some_and(word) && key.chars().all(|c| word(c) || c.is_ascii_digit())
}

fn to_literal(value: &Value, indent: usize) -> String {
    let outer = " ".repeat(indent);
    let inner = " ".repeat(indent + 2);
    let separator = format!(",\n{inner}");
    match value {
        Value::String(text) => format!("'{}'", text.replace('\'', "\\'")),
        Value::Array(items) if items.is_empty() => String::from("[]"),
        Value::Array(items) => {
            let items: Vec<_> = items.iter().map(|item| to_literal(item, indent + 2)).collect();
            format!("[\n{inner}{}\n{outer}]", items.join(&separator))
        }
        Value::Object(map) if map.is_empty() => String::from("{}"),
        Value::Object(map) => {
            let items: Vec<_> = map
                .iter()
                .map(|(key, value)| {
                    let key = if is_plain_key(key) { key.clone() } else { format!("'{key}'") };
                    format!("{key}: {}", to_literal(value, indent + 2))
                })
                .collect();
            format!("{{\n{inner}{}\n{outer}}}", items.join(&separator))
        }
        other => js::to_text(other),
    }
}

fn persist(config: &Value, file_name: &str) {
    if !file_name.ends_with(".js") && !file_name.starts_with("config.default") {
        return;
    }
    let content = format!("export const config = {}\n\nexport default config\n", to_literal(config, 0));
    match std::fs::write("config.ts", content) {
        Ok(()) => println!("[INFO] Config: Automatically updated local config.ts from {file_name}"),
        Err(error) => println!("[WARN] Config: Failed to persist updated configuration: {error}"),
    }
}

fn apply_environment(config: &mut Value, prefix: &str) {
    let Some(map) = config.as_object_mut() else { return };
    for (key, current) in map.iter_mut() {
        let name = format!("{prefix}_{}", key.to_uppercase());
        if let Ok(text) = std::env::var(&name) {
            match current {
                Value::Bool(flag) => *flag = text.to_lowercase() == "true",
                Value::Number(_) => {
                    let number = js::parse_number(&text);
                    if number.is_nan() {
                        log!(
                            "warn",
                            "Config",
                            "Environment variable {name} has non-numeric value \"{text}\"; expected a number, keeping default."
                        );
                    } else {
                        *current = crate::track::number(number);
                    }
                }
                Value::String(value) => *value = text,
                Value::Array(_) => override_list(current, &name, &text),
                Value::Null | Value::Object(_) => {}
            }
        } else if current.is_object() {
            apply_environment(current, &name);
        }
    }
}

fn override_list(current: &mut Value, name: &str, text: &str) {
    let parsed = serde_json::from_str::<Value>(text).ok().filter(Value::is_array);
    let list = parsed.or_else(|| {
        let parts: Vec<Value> =
            text.split(',').map(js::trim).filter(|part| !part.is_empty()).map(Value::from).collect();
        (!parts.is_empty()).then_some(Value::Array(parts))
    });
    match list {
        Some(list) => *current = list,
        None => {
            log!("warn", "Config", "Environment variable {name} has invalid array value \"{text}\"; keeping default.")
        }
    }
}

fn first_config(candidates: &[&str]) -> Result<Option<(Value, String)>, String> {
    for name in candidates {
        let path = Path::new(name);
        if !path.exists() {
            continue;
        }
        let exported = script::evaluate(path)?;
        let Some(exported) = exported else {
            return Err(format!("Invalid configuration in \"{name}\": file must export a configuration object."));
        };
        let value = serde_json::from_str(&exported).map_err(|error| error.to_string())?;
        return Ok(Some((value, (*name).to_owned())));
    }
    Ok(None)
}

fn embedded_default() -> Result<Value, String> {
    let directory: PathBuf = std::env::temp_dir().join(format!("rustlink-config-{:08x}", rand::random::<u32>()));
    std::fs::create_dir(&directory).map_err(|error| error.to_string())?;
    let file = directory.join("config.default.ts");
    let result = std::fs::write(&file, EMBEDDED_DEFAULT)
        .map_err(|error| error.to_string())
        .and_then(|()| script::evaluate(&file));
    let _ = std::fs::remove_dir_all(&directory);
    let text = result?.ok_or("The built-in configuration is empty.")?;
    serde_json::from_str(&text).map_err(|error| error.to_string())
}

pub fn load() -> Result<Bootstrap, String> {
    let (defaults, default_name) = match first_config(&["config.default.ts", "config.default.js"])? {
        Some(found) => found,
        None => (embedded_default()?, String::from("config.default.ts")),
    };
    let custom = first_config(&["config.ts", "config.js"])?;
    let (custom, file_name) = match custom {
        Some((value, name)) => {
            log!("info", "Config", "Loaded configuration from {name}");
            (value, name)
        }
        None => {
            log!("info", "Config", "No custom config.ts found. Using defaults.");
            (Value::Object(Map::new()), default_name)
        }
    };

    let mut config = migrate(&merge(&defaults, &custom));
    persist(&config, &file_name);
    apply_environment(&mut config, "RUSTLINK");

    let forced = std::env::var("CLUSTER_ENABLED").is_ok_and(|value| value.to_lowercase() == "true");
    let cluster_enabled = forced || js::truthy(js::at(&config, "cluster.enabled"));
    Ok(Bootstrap { config, cluster_enabled })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn built_in_default_evaluates() -> Result<(), String> {
        let mut config = embedded_default()?;
        validate(&mut config)?;
        assert_eq!(js::at(&config, "server.port"), &json!(2333));
        assert_eq!(js::at(&config, "sources.flowery.speed"), &json!(1));
        Ok(())
    }

    #[test]
    fn migration_keeps_explicit_values() {
        let config =
            migrate(&json!({"port": 1, "server": {"port": 2}, "password": "x", "cluster": {"commandTimeout": 9}}));
        assert_eq!(js::at(&config, "server.port"), &json!(2));
        assert_eq!(js::at(&config, "server.password"), &json!("x"));
        assert_eq!(js::at(&config, "cluster.timeouts.heavyMs"), &json!(9));
        assert_eq!(js::at(&config, "network.proxy.strategy"), &json!("RoundRobin"));
    }
}
