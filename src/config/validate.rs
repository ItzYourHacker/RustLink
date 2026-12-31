use serde_json::{Map, Value};

use crate::js;
use crate::log;

#[derive(Clone, Copy)]
enum Fallback {
    Required,
    Optional,
    Flag(bool),
    Number(i64),
    Text(&'static str),
}

use Fallback::{Flag, Number, Optional, Required, Text};

enum Kind {
    Object(&'static [Field]),
    Boolean,
    Number { min: Option<i64>, max: Option<i64> },
    Text { min: usize, allowed: &'static [&'static str] },
    Array(&'static Kind),
    Either(&'static [Kind]),
}

struct Field(&'static str, Kind, Fallback);

const fn object(name: &'static str, fields: &'static [Field]) -> Field {
    Field(name, Kind::Object(fields), Required)
}

const fn optional_object(name: &'static str, fields: &'static [Field]) -> Field {
    Field(name, Kind::Object(fields), Optional)
}

const fn any_object(name: &'static str) -> Field {
    object(name, &[])
}

const fn maybe_object(name: &'static str) -> Field {
    optional_object(name, &[])
}

const fn boolean(name: &'static str, fallback: Fallback) -> Field {
    Field(name, Kind::Boolean, fallback)
}

const fn integer(name: &'static str, min: i64, max: Option<i64>, fallback: Fallback) -> Field {
    Field(name, Kind::Number { min: Some(min), max }, fallback)
}

const fn text(name: &'static str, fallback: Fallback) -> Field {
    Field(name, Kind::Text { min: 0, allowed: &[] }, fallback)
}

const fn choice(name: &'static str, allowed: &'static [&'static str], fallback: Fallback) -> Field {
    Field(name, Kind::Text { min: 0, allowed }, fallback)
}

const STRING: Kind = Kind::Text { min: 0, allowed: &[] };
const STRINGS: Kind = Kind::Array(&STRING);
const OBJECTS: Kind = Kind::Array(&Kind::Object(&[]));

const CONNECTION: &[Field] = &[integer("interval", 1000, None, Required), integer("timeout", 1000, None, Required)];

const SCHEMA: &[Field] = &[
    object(
        "server",
        &[
            text("host", Text("0.0.0.0")),
            integer("port", 1, Some(65535), Number(3000)),
            choice("engine", &["default", "bun"], Text("default")),
            Field("password", Kind::Text { min: 1, allowed: &[] }, Optional),
            boolean("useBunServer", Flag(true)),
            boolean("cors", Flag(false)),
        ],
    ),
    object(
        "cluster",
        &[
            boolean("enabled", Flag(true)),
            integer("workers", 0, None, Required),
            integer("minWorkers", 0, None, Number(1)),
            optional_object(
                "timeouts",
                &[integer("heavyMs", 100, None, Number(6000)), integer("fastMs", 100, None, Number(4000))],
            ),
        ],
    ),
    object(
        "logging",
        &[text("level", Text("info")), object("file", &[boolean("enabled", Flag(false)), text("path", Text("logs"))])],
    ),
    object("connection", CONNECTION),
    object("rateLimit", &[boolean("enabled", Flag(true)), any_object("global"), any_object("perIp")]),
    object("dosProtection", &[boolean("enabled", Flag(true)), any_object("thresholds"), any_object("mitigation")]),
    boolean("trustProxy", Flag(false)),
    object(
        "network",
        &[
            object(
                "proxy",
                &[
                    boolean("enabled", Flag(false)),
                    choice(
                        "strategy",
                        &["RoundRobin", "LeastConnections", "LowestLatency", "WeightedHealth"],
                        Required,
                    ),
                ],
            ),
            object("connection", CONNECTION),
        ],
    ),
    object(
        "search",
        &[
            integer("maxResults", 1, Some(100), Number(10)),
            Field("defaultSource", Kind::Either(&[STRINGS, STRING]), Required),
            Field("unifiedSources", STRINGS, Optional),
            boolean("resolveExternalLinks", Flag(false)),
            boolean("fetchChannelInfo", Flag(false)),
        ],
    ),
    object(
        "playback",
        &[
            integer("maxPlaylistLength", 0, None, Number(100)),
            integer("playerUpdateInterval", 100, None, Number(2000)),
            integer("statsUpdateInterval", 100, None, Number(30000)),
            integer("trackStuckThresholdMs", 100, None, Number(10000)),
            integer("eventTimeoutMs", 100, None, Number(3000)),
            integer("zombieThresholdMs", 100, None, Number(300_000)),
            optional_object(
                "sponsorblock",
                &[
                    boolean("enabled", Flag(false)),
                    text("api", Optional),
                    Field("categories", STRINGS, Optional),
                    Field("actionTypes", STRINGS, Optional),
                ],
            ),
            maybe_object("filters"),
            optional_object(
                "audio",
                &[
                    choice("quality", &["high", "medium", "low", "lowest"], Required),
                    text("encryption", Optional),
                    text("resamplingQuality", Optional),
                    boolean("loudnessNormalizer", Optional),
                    maybe_object("fading"),
                    optional_object(
                        "crossfade",
                        &[
                            boolean("enabled", Flag(false)),
                            integer("duration", 0, Some(30000), Optional),
                            choice("curve", &["linear", "sine", "sinusoidal"], Optional),
                            choice("mode", &["preload", "stream"], Optional),
                            integer("minBufferMs", 20, Some(30000), Optional),
                            integer("bufferMs", 0, Some(30000), Optional),
                        ],
                    ),
                ],
            ),
            maybe_object("voiceReceive"),
            maybe_object("mix"),
        ],
    ),
    object(
        "api",
        &[
            boolean("enableTrackStreamEndpoint", Flag(false)),
            boolean("enableLoadStreamEndpoint", Flag(false)),
            maybe_object("metrics"),
        ],
    ),
    object("experimental", &[boolean("enableHoloTracks", Flag(false))]),
    object(
        "sources",
        &[
            maybe_object("youtube"),
            maybe_object("spotify"),
            maybe_object("applemusic"),
            maybe_object("vkmusic"),
            maybe_object("deezer"),
            maybe_object("tidal"),
            maybe_object("jiosaavn"),
            maybe_object("gaana"),
            maybe_object("yandexmusic"),
            maybe_object("eternalbox"),
            maybe_object("songlink"),
            maybe_object("http"),
            maybe_object("flowery"),
            maybe_object("lazypytts"),
            maybe_object("pipertts"),
            maybe_object("audius"),
            maybe_object("qobuz"),
            maybe_object("monochrome"),
            maybe_object("pandora"),
            maybe_object("amazonmusic"),
            maybe_object("bluesky"),
            maybe_object("anghami"),
            maybe_object("rss"),
            maybe_object("mixcloud"),
            maybe_object("audiomack"),
            maybe_object("bandcamp"),
            maybe_object("newgrounds"),
            optional_object("soundcloud", &[boolean("enabled", Flag(false)), text("clientId", Optional)]),
            optional_object("local", &[boolean("enabled", Flag(false)), text("basePath", Optional)]),
            maybe_object("vimeo"),
            maybe_object("iheartradio"),
            maybe_object("telegram"),
            maybe_object("shazam"),
            maybe_object("bilibili"),
            maybe_object("genius"),
            maybe_object("pinterest"),
            maybe_object("google-tts"),
            maybe_object("instagram"),
            maybe_object("kwai"),
            maybe_object("twitch"),
            maybe_object("nicovideo"),
            maybe_object("reddit"),
            maybe_object("tumblr"),
            maybe_object("twitter"),
            maybe_object("lastfm"),
            maybe_object("netease"),
            maybe_object("letrasmus"),
            maybe_object("googledrive"),
            maybe_object("tiktok"),
        ],
    ),
    any_object("lyrics"),
    any_object("meanings"),
    any_object("metrics"),
    any_object("mix"),
    Field("plugins", OBJECTS, Optional),
    maybe_object("pluginConfig"),
];

fn joined(parent: &str, name: &str) -> String {
    match (parent.is_empty(), name.contains('-')) {
        (true, _) => name.to_owned(),
        (false, true) => format!("{parent}['{name}']"),
        (false, false) => format!("{parent}.{name}"),
    }
}

fn filled(fallback: Fallback) -> Option<Value> {
    match fallback {
        Flag(value) => Some(value.into()),
        Number(value) => Some(value.into()),
        Text(value) => Some(value.into()),
        Required | Optional => None,
    }
}

type Errors = Vec<(String, String)>;

fn fail(errors: &mut Errors, field: &str, message: impl FnOnce(&str) -> String) {
    errors.push((field.to_owned(), message(field)));
}

fn required(errors: &mut Errors, field: &str) {
    fail(errors, field, |field| format!("The '{field}' field is required."));
}

fn fields(map: &mut Map<String, Value>, schema: &[Field], parent: &str, errors: &mut Errors) {
    for Field(name, kind, fallback) in schema {
        let field = joined(parent, name);
        match map.get_mut(*name).filter(|value| !value.is_null()) {
            Some(value) => check(value, kind, &field, errors),
            None => match filled(*fallback) {
                Some(value) => {
                    map.insert((*name).to_owned(), value);
                }
                None if matches!(fallback, Required) => required(errors, &field),
                None => {}
            },
        }
        if !errors.is_empty() {
            return;
        }
    }
}

fn check(value: &mut Value, kind: &Kind, field: &str, errors: &mut Errors) {
    match kind {
        Kind::Object(schema) => match value.as_object_mut() {
            Some(map) => fields(map, schema, field, errors),
            None => fail(errors, field, |field| format!("The '{field}' must be an Object.")),
        },
        Kind::Boolean => {
            if !value.is_boolean() {
                fail(errors, field, |field| format!("The '{field}' field must be a boolean."));
            }
        }
        Kind::Number { min, max } => {
            let Some(number) = value.as_f64().filter(|number| number.is_finite()) else {
                return fail(errors, field, |field| format!("The '{field}' field must be a number."));
            };
            if let Some(min) = min.filter(|min| number < *min as f64) {
                fail(errors, field, |field| format!("The '{field}' field must be greater than or equal to {min}."));
            }
            if let Some(max) = max.filter(|max| number > *max as f64) {
                fail(errors, field, |field| format!("The '{field}' field must be less than or equal to {max}."));
            }
            if number % 1.0 != 0.0 {
                fail(errors, field, |field| format!("The '{field}' field must be an integer."));
            }
        }
        Kind::Text { min, allowed } => {
            let Some(text) = value.as_str() else {
                return fail(errors, field, |field| format!("The '{field}' field must be a string."));
            };
            if text.encode_utf16().count() < *min {
                fail(errors, field, |field| {
                    format!("The '{field}' field length must be greater than or equal to {min} characters long.")
                });
            }
            if !allowed.is_empty() && !allowed.contains(&text) {
                fail(errors, field, |field| format!("The '{field}' field does not match any of the allowed values."));
            }
        }
        Kind::Array(item) => {
            let Some(items) = value.as_array_mut() else {
                return fail(errors, field, |field| format!("The '{field}' field must be an array."));
            };
            for (index, value) in items.iter_mut().enumerate() {
                if value.is_null() {
                    required(errors, field);
                } else {
                    check(value, item, &format!("{field}[{index}]"), errors);
                }
            }
        }
        Kind::Either(kinds) => {
            let mut collected = Errors::new();
            for kind in *kinds {
                let mut own = Errors::new();
                check(value, kind, field, &mut own);
                if own.is_empty() {
                    return;
                }
                collected.append(&mut own);
            }
            errors.append(&mut collected);
        }
    }
}

fn apply(config: &mut Value) -> Errors {
    let mut errors = Errors::new();
    match config.as_object_mut() {
        Some(map) => fields(map, SCHEMA, "", &mut errors),
        None => required(&mut errors, &js::to_text(config)),
    }
    errors
}

pub fn validate(config: &mut Value) -> Result<(), String> {
    let errors = apply(config);
    if errors.is_empty() {
        log!("info", "Config", "Configuration validated successfully.");
        return Ok(());
    }
    for (field, message) in &errors {
        log!("error", "Config", "Validation error at {field}: {message}");
    }
    let messages: Vec<&str> = errors.iter().map(|(_, message)| message.as_str()).collect();
    Err(format!(
        "Error: Configuration validation failed: {}\n    at ConfigValidationManager.validate",
        messages.join(", ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn change(config: &mut Value, change: &Value) -> bool {
        let Some(path) = change.get(0).and_then(Value::as_array) else { return false };
        let Some((last, parents)) = path.split_last() else { return false };
        let mut parent = config;
        for part in parents {
            let Some(next) = part.as_str().and_then(|part| parent.get_mut(part)) else { return false };
            parent = next;
        }
        let (Some(map), Some(key)) = (parent.as_object_mut(), last.as_str()) else { return false };
        match change.get(1) {
            Some(value) => map.insert(key.to_owned(), value.clone()),
            None => map.shift_remove(key),
        };
        true
    }

    #[test]
    fn matches_results_recorded_from_the_original() -> Result<(), String> {
        let mut lines = include_str!("../../tests/config.jsonl").lines();
        let parse = |line: &str| serde_json::from_str::<Value>(line).map_err(|error| error.to_string());
        let base = parse(lines.next().unwrap_or_default())?;
        for line in lines {
            let case = parse(line)?;
            let mut config = base["base"].clone();
            for step in case["changes"].as_array().into_iter().flatten() {
                assert!(change(&mut config, step), "{line}");
            }
            let mut expected = config.clone();
            for added in case["added"].as_array().into_iter().flatten() {
                assert!(change(&mut expected, added), "{line}");
            }
            let errors = apply(&mut config);
            let messages: Vec<&str> = errors.iter().map(|(_, message)| message.as_str()).collect();
            let error =
                (!messages.is_empty()).then(|| format!("Configuration validation failed: {}", messages.join(", ")));
            assert_eq!(json!(error), case["error"], "{line}");
            assert_eq!(config, expected, "{line}");
        }
        Ok(())
    }
}
