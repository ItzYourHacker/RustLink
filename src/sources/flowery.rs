use std::sync::RwLock;

use futures_util::FutureExt;
use lazy_regex::{Regex, regex};
use serde_json::{Map, Value, json};
use url::Url;
use url::form_urlencoded::{Serializer, parse};

use super::{Audio, Loaded, Source, Task, Traits, Want, decode_component, empty, failure, track_of};
use crate::app::App;
use crate::js;
use crate::log;
use crate::net::Call;
use crate::streams::{self, StreamRequest};
use crate::track::TrackInfo;

const VOICES_URL: &str = "https://api.flowery.pw/v1/tts/voices";
const CACHE_KEY: &str = "flowery_voices";
const DAY_MS: i64 = 24 * 60 * 60 * 1000;
const SIX_HOURS_MS: i64 = 6 * 60 * 60 * 1000;

#[derive(Default)]
struct Voices {
    by_name: Map<String, Value>,
    default: Value,
}

pub struct Flowery {
    voice: String,
    translate: bool,
    silence: f64,
    speed: f64,
    enforce: bool,
    voices: RwLock<Voices>,
}

struct Settings {
    voice: String,
    translate: String,
    silence: String,
    speed: String,
}

fn is_id(value: &Value) -> bool {
    value.is_string() || value.is_number()
}

fn title_of(text: &str) -> String {
    let units: Vec<u16> = text.encode_utf16().collect();
    if units.len() > 50 { format!("{}...", String::from_utf16_lossy(&units[..47])) } else { text.to_owned() }
}

impl Flowery {
    pub fn new(config: &Value) -> Self {
        let number = |name: &str, fallback: f64| js::at(config, name).as_f64().unwrap_or(fallback);
        Self {
            voice: js::at(config, "voice").as_str().filter(|v| !v.is_empty()).unwrap_or("Salli").to_owned(),
            translate: js::at(config, "translate") == &Value::Bool(true),
            silence: number("silence", 0.0),
            speed: number("speed", 1.0),
            enforce: js::at(config, "enforceConfig") == &Value::Bool(true),
            voices: RwLock::default(),
        }
    }

    fn keep(&self, by_name: Map<String, Value>, default: Value) {
        if let Ok(mut voices) = self.voices.write() {
            *voices = Voices { by_name, default };
        }
    }

    fn restore(&self, app: &App) -> bool {
        let Some(cached) = app.credentials.get(CACHE_KEY) else { return false };
        let Some(map) = js::at(&cached, "voiceMap").as_object() else { return false };
        let by_name: Map<String, Value> =
            map.iter().filter(|(_, id)| is_id(id)).map(|(n, id)| (n.clone(), id.clone())).collect();
        let default = Some(js::at(&cached, "defaultVoiceId")).filter(|id| is_id(id)).cloned().unwrap_or_default();
        log!("debug", "Flowery", "Loaded {} voices from CredentialManager.", by_name.len());
        self.keep(by_name, default);
        true
    }

    async fn fetch_voices(&self, app: &App) {
        if self.restore(app) {
            return;
        }
        let reply = match app.net.request(&Call::get(VOICES_URL)).await {
            Ok(reply) => reply,
            Err(reason) => {
                log!("error", "Flowery", "Exception fetching voices: {reason}");
                return;
            }
        };
        let voice = |value: &Value| {
            let id = js::at(value, "id");
            js::at(value, "name").as_str().filter(|_| is_id(id)).map(|name| (name.to_owned(), id.clone()))
        };
        let list: Option<Vec<(String, Value)>> =
            js::at(&reply.body, "voices").as_array().and_then(|voices| voices.iter().map(voice).collect());
        let Some(list) = list.filter(|_| !reply.failed()) else {
            let reason = reply.error.unwrap_or_else(|| format!("Status {}", reply.status));
            log!("error", "Flowery", "Failed to fetch voices from {VOICES_URL}: {reason}");
            return;
        };
        let default = match voice(js::at(&reply.body, "default")) {
            Some((name, id)) => {
                log!("info", "Flowery", "Default voice set to: {name} ({})", js::to_text(&id));
                id
            }
            None => list.first().map_or(Value::Null, |(name, id)| {
                log!("info", "Flowery", "Using first available voice as default: {name} ({})", js::to_text(id));
                id.clone()
            }),
        };
        let by_name: Map<String, Value> = list.into_iter().map(|(name, id)| (name.to_lowercase(), id)).collect();
        let count = by_name.len();
        app.credentials.set(CACHE_KEY, json!({"voiceMap": by_name, "defaultVoiceId": default}), DAY_MS);
        self.keep(by_name, default);
        log!("debug", "Flowery", "Fetched {count} voices.");
    }

    fn url(&self, text: &str, query: &str) -> String {
        let mut settings = Settings {
            voice: self.voice.clone(),
            translate: self.translate.to_string(),
            silence: js::number_to_string(self.silence),
            speed: js::number_to_string(self.speed),
        };
        if !self.enforce {
            for (name, value) in parse(query.as_bytes()) {
                match name.as_ref() {
                    "voice" if !value.is_empty() => settings.voice = value.into_owned(),
                    "translate" => settings.translate = value.into_owned(),
                    "silence" => settings.silence = value.into_owned(),
                    "speed" => settings.speed = value.into_owned(),
                    _ => {}
                }
            }
        }
        let found = self.voices.read().ok().and_then(|voices| {
            let named = voices.by_name.get(&settings.voice.to_lowercase()).filter(|id| js::truthy(id));
            named.or(Some(&voices.default)).filter(|id| js::truthy(id)).map(js::to_text)
        });
        let voice = found.unwrap_or_else(|| {
            log!(
                "warn",
                "Flowery",
                "Voice \"{}\" not found and no default voice available. Using fallback voice ID.",
                settings.voice
            );
            String::from("default")
        });
        let query = Serializer::new(String::new())
            .append_pair("voice", &voice)
            .append_pair("text", text)
            .append_pair("translate", &settings.translate)
            .append_pair("silence", &settings.silence)
            .append_pair("audio_format", "mp3")
            .append_pair("speed", &settings.speed)
            .finish();
        format!("https://api.flowery.pw/v1/tts?{query}")
    }

    fn track(title: &str, uri: &str, identifier: &str) -> Loaded {
        let info = json!({
            "identifier": identifier,
            "isSeekable": true,
            "author": "Flowery TTS",
            "length": -1,
            "isStream": false,
            "position": 0,
            "title": title,
            "uri": uri,
            "artworkUrl": null,
            "isrc": null,
            "sourceName": "flowery",
            "details": []
        });
        Ok(json!({"loadType": "track", "data": track_of(info, json!({}))?}))
    }
}

fn caught(result: Loaded) -> Loaded {
    result.or_else(|reason| Ok(failure(&reason, "fault", Some("Exception"))))
}

pub fn mp3_url(uri: &str) -> String {
    let Ok(mut url) = Url::parse(uri) else { return uri.to_owned() };
    let mut pairs: Vec<(String, String)> = url.query_pairs().into_owned().collect();
    let first = pairs.iter().position(|(name, _)| name == "audio_format");
    match first {
        Some(index) => {
            pairs[index].1 = String::from("mp3");
            let mut seen = 0;
            pairs.retain(|(name, _)| {
                seen += usize::from(name == "audio_format");
                name != "audio_format" || seen == 1
            });
        }
        None => pairs.push((String::from("audio_format"), String::from("mp3"))),
    }
    url.query_pairs_mut().clear().extend_pairs(pairs);
    url.into()
}

impl Source for Flowery {
    fn traits(&self) -> Traits {
        Traits {
            search_terms: &["ftts", "flowery"],
            patterns: vec![Regex::clone(regex!("^ftts://"))],
            priority: 50,
            ..Traits::default()
        }
    }

    fn setup<'a>(&'a self, app: &'a App) -> Task<'a, bool> {
        async move {
            log!("info", "Sources", "Loaded Flowery TTS source.");
            self.fetch_voices(app).await;
            true
        }
        .boxed()
    }

    fn search<'a>(&'a self, _app: &'a App, query: &'a str, _term: &'a str, _kind: &'a str) -> Task<'a, Loaded> {
        async move {
            if query.is_empty() {
                return Ok(empty());
            }
            caught(Self::track(&title_of(query), &self.url(query, ""), &format!("ftts:{query}")))
        }
        .boxed()
    }

    fn resolve<'a>(&'a self, _app: &'a App, url: &'a str) -> Task<'a, Loaded> {
        async move {
            let run = || {
                let (text, query) = match url.strip_prefix("ftts://") {
                    Some(rest) => {
                        let (text, query) = rest.split_once('?').unwrap_or((rest, ""));
                        (decode_component(text)?, query)
                    }
                    None => (url.to_owned(), ""),
                };
                if text.is_empty() {
                    return Ok(empty());
                }
                Self::track(&title_of(&text), &self.url(&text, query), url)
            };
            caught(run())
        }
        .boxed()
    }

    fn audio<'a>(&'a self, app: &'a App, request: StreamRequest<'a>) -> Task<'a, Audio> {
        async move {
            let call =
                Call::get(mp3_url(request.url)).header("User-Agent", "rustlink/FloweryTTS").header("Accept", "*/*");
            streams::fetch(app, call, |status| (status != 200).then(|| format!("Flowery TTS returned status {status}")))
                .await
        }
        .boxed()
    }

    fn track_url<'a>(&'a self, app: &'a App, track: &'a TrackInfo, want: Want) -> Task<'a, Loaded> {
        async move {
            let key = format!("flowery:{}", track.identifier);
            if !want.refresh
                && let Some(cached) = app.track_cache.get(&key)
            {
                return Ok(cached);
            }
            let url = track.uri.as_deref().map_or_else(|| String::from("null"), mp3_url);
            let result = json!({"url": url, "protocol": "https", "format": "mp3"});
            app.track_cache.set(&key, result.clone(), SIX_HOURS_MS);
            Ok(result)
        }
        .boxed()
    }
}
