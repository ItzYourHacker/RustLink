use futures_util::FutureExt;
use indexmap::IndexMap;
use lazy_regex::{Lazy, Regex, lazy_regex, regex_replace};
use serde_json::{Map, Value, json};
use tokio::sync::OnceCell;
use url::form_urlencoded::{self, Serializer};

use super::{Audio, Loaded, Source, Task, Traits, Want, decode_component, empty, track_of};
use crate::app::App;
use crate::js;
use crate::log;
use crate::net::{Call, Payload, parse_json};
use crate::streams::{self, StreamRequest};
use crate::track::TrackInfo;

static LONG: Lazy<Regex> = lazy_regex!("^lazypytts:"i);
static SHORT: Lazy<Regex> = lazy_regex!("^lazytts:"i);
const VOICES: &str = "https://lazypy.ro/tts/assets/js/voices.json";
const CACHE_KEY: &str = "lazypytts_voices";
const CACHE_MS: i64 = 24 * 60 * 60 * 1000;

#[derive(Clone)]
struct Voice {
    id: String,
    name: String,
}

struct Service {
    name: String,
    char_limit: Option<f64>,
    count_bytes: bool,
    voices: IndexMap<String, Voice>,
    default: Option<Voice>,
}

#[derive(Default)]
struct Catalog(IndexMap<String, Service>);

pub struct LazyPyTts {
    service: String,
    voice: String,
    preferred: Value,
    enforce: bool,
    max_length: f64,
    catalog: OnceCell<Catalog>,
}

struct Speech {
    text: String,
    service: String,
    voice_id: String,
    voice_label: String,
    limit: f64,
    count_bytes: bool,
}

impl Speech {
    fn too_long(&self) -> Option<String> {
        let length = if self.count_bytes { self.text.len() } else { self.text.encode_utf16().count() };
        let unit = if self.count_bytes { "bytes" } else { "characters" };
        let limit = js::number_to_string(self.limit);
        (length as f64 > self.limit)
            .then(|| format!("Text too long for LazyPy TTS ({}). Max {limit} {unit}.", self.service))
    }

    fn form(&self) -> String {
        Serializer::new(String::new())
            .append_pair("service", &self.service)
            .append_pair("voice", &self.voice_id)
            .append_pair("text", &self.text)
            .finish()
    }
}

fn normal(value: &str) -> String {
    value.to_lowercase().chars().filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit()).collect()
}

fn voice_of(value: &Value) -> Option<Voice> {
    let text = |key: &str| value[key].as_str().filter(|text| !text.is_empty()).map(str::to_owned);
    Some(Voice { id: text("id")?, name: text("name")? })
}

fn cached(cache: &Value) -> Catalog {
    let services = cache["services"].as_object().into_iter().flatten().filter(|(_, service)| service.is_object());
    Catalog(
        services
            .map(|(key, service)| {
                let voices = service["voices"].as_object().into_iter().flatten();
                let name = service["name"].as_str().filter(|name| !name.is_empty()).unwrap_or(key);
                let entry = Service {
                    name: name.to_owned(),
                    char_limit: service["charLimit"].as_f64(),
                    count_bytes: service["countBytes"] == true,
                    voices: voices.filter_map(|(key, voice)| Some((key.clone(), voice_of(voice)?))).collect(),
                    default: voice_of(&service["defaultVoice"]),
                };
                (key.clone(), entry)
            })
            .collect(),
    )
}

fn ingest(data: &Map<String, Value>) -> (Catalog, usize) {
    let mut catalog = Catalog::default();
    let mut total = 0;
    for (name, service) in data {
        let Some(listed) = service["voices"].as_array() else { continue };
        let key = normal(name);
        if key.is_empty() {
            continue;
        }
        let mut voices = IndexMap::new();
        let mut default = None;
        for voice in listed.iter().filter(|voice| voice.is_object()) {
            let first = |keys: &[&str]| {
                let found = keys.iter().map(|key| &voice[*key]).find(|value| !value.is_null());
                found.map(|value| js::trim(&js::to_text(value)).to_owned())
            };
            let id = first(&["vid", "id", "name"]).unwrap_or_default();
            let label = first(&["name", "vid"]).unwrap_or_else(|| id.clone());
            if id.is_empty() && label.is_empty() {
                continue;
            }
            let entry = Voice {
                id: if id.is_empty() { label.clone() } else { id.clone() },
                name: if label.is_empty() { id.clone() } else { label.clone() },
            };
            let by_name = normal(&entry.name);
            if !by_name.is_empty() {
                voices.insert(by_name, entry.clone());
            }
            let by_id = normal(&id);
            if !by_id.is_empty() {
                voices.entry(by_id).or_insert_with(|| entry.clone());
            }
            default.get_or_insert(entry);
            total += 1;
        }
        let entry = Service {
            name: name.clone(),
            char_limit: service["charLimit"].as_f64(),
            count_bytes: service["countBytes"] == true,
            voices,
            default,
        };
        catalog.0.insert(key, entry);
    }
    (catalog, total)
}

fn to_cache(catalog: &Catalog, total: usize) -> Value {
    let voice = |voice: &Voice| json!({"id": voice.id, "name": voice.name});
    let services: Map<String, Value> = catalog
        .0
        .iter()
        .map(|(key, service)| {
            let voices: Map<String, Value> =
                service.voices.iter().map(|(key, entry)| (key.clone(), voice(entry))).collect();
            let entry = json!({
                "name": service.name,
                "charLimit": service.char_limit.map(crate::track::number),
                "countBytes": service.count_bytes,
                "voices": voices,
                "defaultVoice": service.default.as_ref().map(voice)
            });
            (key.clone(), entry)
        })
        .collect();
    json!({"services": services, "totalVoices": total})
}

async fn fetch(app: &App) -> Catalog {
    if let Some(cache) = app.credentials.get(CACHE_KEY).filter(|cache| cache["services"].is_object()) {
        let total = js::to_text(&cache["totalVoices"]);
        log!("debug", "LazyPy", "Loaded {total} LazyPy voices from CredentialManager.");
        return cached(&cache);
    }
    let reply = match app.net.request(&Call::get(VOICES)).await {
        Ok(reply) => reply,
        Err(reason) => {
            log!("error", "LazyPy", "Exception fetching LazyPy voices: {reason}");
            return Catalog::default();
        }
    };
    let Some(data) = reply.body.as_object().filter(|_| !reply.failed()) else {
        let reason = reply.error.unwrap_or_else(|| format!("Status {}", reply.status));
        log!("error", "LazyPy", "Failed to fetch LazyPy voices: {reason}");
        return Catalog::default();
    };
    let (catalog, total) = ingest(data);
    app.credentials.set(CACHE_KEY, to_cache(&catalog, total), CACHE_MS);
    log!("debug", "LazyPy", "Fetched {total} LazyPy voices across {} services.", catalog.0.len());
    catalog
}

fn decoded(value: String) -> String {
    decode_component(&value).unwrap_or(value)
}

fn parse(catalog: &Catalog, query: &str) -> (String, String, String) {
    let raw = js::trim(query);
    let raw = regex_replace!("^lazypytts:"i, raw, "");
    let raw = regex_replace!("^lazytts:"i, &raw, "");
    let named: Vec<(String, String)> =
        form_urlencoded::parse(raw.trim_start_matches('?').as_bytes()).into_owned().collect();
    let get = |key: &str| named.iter().find(|(name, _)| name == key).map(|(_, value)| value.clone());
    let any = |keys: &[&str]| keys.iter().find_map(|key| get(key).filter(|value| !value.is_empty()));
    let (service, voice, text) = if raw.contains('=') && get("text").is_some() {
        (
            any(&["service", "svc"]).unwrap_or_default(),
            any(&["voice", "voice_id", "voiceId"]).unwrap_or_default(),
            get("text").unwrap_or_default(),
        )
    } else {
        let parts: Vec<&str> = raw.split(':').collect();
        match parts.as_slice() {
            [service, voice, rest @ ..] if !rest.is_empty() && catalog.0.contains_key(&normal(service)) => {
                ((*service).to_owned(), (*voice).to_owned(), rest.join(":"))
            }
            [voice, rest @ ..] if !rest.is_empty() => (String::new(), (*voice).to_owned(), rest.join(":")),
            _ => (String::new(), String::new(), raw.to_string()),
        }
    };
    (decoded(service), decoded(voice), decoded(text))
}

impl LazyPyTts {
    pub fn new(config: &Value) -> Self {
        let text = |key: &str, fallback: &str| {
            config[key].as_str().filter(|value| !value.is_empty()).unwrap_or(fallback).to_owned()
        };
        Self {
            service: text("service", "Cerence"),
            voice: text("voice", "Luciana"),
            preferred: config["service"].clone(),
            enforce: config["enforceConfig"] == true,
            max_length: config["maxTextLength"].as_f64().filter(|limit| *limit > 0.0).unwrap_or(3000.0),
            catalog: OnceCell::new(),
        }
    }

    fn speech(&self, catalog: &Catalog, query: &str) -> Speech {
        let (asked_service, asked_voice, text) = parse(catalog, query);
        let wanted_service = if self.enforce { self.service.clone() } else { asked_service };
        let wanted_voice = if self.enforce { self.voice.clone() } else { asked_voice };
        let get = |name: &str| catalog.0.get(&normal(name)).filter(|_| !normal(name).is_empty());
        let mut service = get(&wanted_service);
        let mut name = wanted_service;
        let mut voice = None;
        let key = normal(&wanted_voice);
        if !self.enforce && service.is_none() && !key.is_empty() {
            let preferred = self.preferred.as_str().and_then(get).into_iter();
            let found = preferred
                .chain(catalog.0.values())
                .find_map(|service| service.voices.get(&key).map(|voice| (service, voice)));
            if let Some((found, its_voice)) = found {
                service = Some(found);
                name = found.name.clone();
                voice = Some(its_voice);
            }
        }
        if service.is_none()
            && let Some(fallback) = get(&self.service).or_else(|| catalog.0.values().next())
        {
            service = Some(fallback);
            name = fallback.name.clone();
        }
        if voice.is_none()
            && let Some(service) = service
        {
            voice = service.voices.get(&key).filter(|_| !wanted_voice.is_empty());
            if voice.is_none() && !self.enforce {
                voice = service.voices.get(&normal(&self.voice));
            }
            voice = voice.or(service.default.as_ref());
        }
        let label = match voice {
            Some(voice) => voice.name.clone(),
            None if wanted_voice.is_empty() => self.voice.clone(),
            None => wanted_voice,
        };
        let limit = service.and_then(|service| service.char_limit).filter(|limit| *limit > 0.0);
        Speech {
            text: js::trim(&text).to_owned(),
            service: if name.is_empty() { self.service.clone() } else { name },
            voice_id: voice.map_or_else(|| label.clone(), |voice| voice.id.clone()),
            voice_label: label,
            limit: limit.map_or(self.max_length, |limit| limit.min(self.max_length)),
            count_bytes: service.is_some_and(|service| service.count_bytes),
        }
    }

    fn load(&self, query: &str) -> Loaded {
        if query.is_empty() {
            return Ok(empty());
        }
        let fallback = Catalog::default();
        let speech = self.speech(self.catalog.get().unwrap_or(&fallback), query);
        if speech.text.is_empty() {
            return Ok(empty());
        }
        if let Some(message) = speech.too_long() {
            return Ok(json!({
                "loadType": "error",
                "exception": {"message": message, "severity": "fault", "cause": "BadRequest"}
            }));
        }
        let query = speech.form();
        let units: Vec<u16> = speech.text.encode_utf16().collect();
        let title = if units.len() > 50 {
            format!("{}...", String::from_utf16_lossy(&units[..47]))
        } else {
            speech.text.clone()
        };
        let info = json!({
            "identifier": format!("lazypytts:{query}"),
            "isSeekable": true,
            "author": "LazyPy TTS",
            "length": -1,
            "isStream": false,
            "position": 0,
            "title": format!("TTS ({}): {title}", speech.voice_label),
            "uri": format!("lazypytts:{query}"),
            "artworkUrl": null,
            "isrc": null,
            "sourceName": "lazypytts"
        });
        match track_of(info, json!({})) {
            Ok(track) => Ok(json!({"loadType": "track", "data": track})),
            Err(reason) => Ok(json!({
                "loadType": "error",
                "exception": {"message": reason, "severity": "fault", "cause": "Exception"}
            })),
        }
    }
}

impl Source for LazyPyTts {
    fn traits(&self) -> Traits {
        Traits {
            search_terms: &["lazypytts", "lazytts"],
            patterns: vec![Regex::clone(&LONG), Regex::clone(&SHORT)],
            priority: 50,
            ..Traits::default()
        }
    }

    fn setup<'a>(&'a self, app: &'a App) -> Task<'a, bool> {
        async {
            self.catalog.get_or_init(|| fetch(app)).await;
            log!("info", "Sources", "Loaded LazyPy TTS source.");
            true
        }
        .boxed()
    }

    fn search<'a>(&'a self, _app: &'a App, query: &'a str, _term: &'a str, _kind: &'a str) -> Task<'a, Loaded> {
        async move { self.load(query) }.boxed()
    }

    fn resolve<'a>(&'a self, _app: &'a App, url: &'a str) -> Task<'a, Loaded> {
        async move { self.load(url) }.boxed()
    }

    fn audio<'a>(&'a self, app: &'a App, request: StreamRequest<'a>) -> Task<'a, Audio> {
        async move {
            let fallback = Catalog::default();
            let speech = self.speech(self.catalog.get().unwrap_or(&fallback), request.url);
            if speech.text.is_empty() {
                return Err(String::from("LazyPy TTS text is empty."));
            }
            if let Some(reason) = speech.too_long() {
                return Err(reason);
            }
            let mut call = Call::new(http::Method::POST, "https://lazypy.ro/tts/request_tts.php")
                .header("Accept", "*/*")
                .header("Content-Type", "application/x-www-form-urlencoded")
                .header("Origin", "https://lazypy.ro")
                .header("Referer", "https://lazypy.ro/tts/")
                .header("User-Agent", "rustlink/LazyPyTTS")
                .plain();
            call.payload = Payload::Text(speech.form());
            let reply = app.net.request(&call).await?;
            if reply.failed() || !js::truthy(&reply.body) {
                return Err(reply.error.unwrap_or_else(|| format!("LazyPy TTS returned status {}", reply.status)));
            }
            let body = match reply.body.as_str() {
                Some(text) => parse_json(text)?,
                None => reply.body,
            };
            let filled = |name: &str| js::at(&body, name).as_str().filter(|text| !text.is_empty());
            let url = filled("audio_url").filter(|_| js::truthy(js::at(&body, "success")));
            let url = url.ok_or_else(|| filled("error_msg").unwrap_or("LazyPy TTS request failed.").to_owned())?;
            let audio = Call::get(url).header("Accept", "*/*").header("User-Agent", "rustlink/LazyPyTTS");
            streams::fetch(app, audio, streams::any).await
        }
        .boxed()
    }

    fn track_url<'a>(&'a self, _app: &'a App, track: &'a TrackInfo, _want: Want) -> Task<'a, Loaded> {
        async move { Ok(json!({"url": track.uri, "protocol": "lazypytts", "format": "mp3"})) }.boxed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_are_split_like_the_original() {
        let data = json!({"Cerence": {"voices": [{"vid": "v1", "name": "Luciana"}, {"vid": "v2", "name": "Tom"}]}});
        let source = LazyPyTts::new(&json!({}));
        let (catalog, total) = ingest(data.as_object().unwrap_or(&Map::new()));
        assert_eq!(total, 2);
        let said = |query: &str| {
            let speech = source.speech(&catalog, query);
            format!("{}|{}|{}", speech.service, speech.voice_id, speech.text)
        };
        assert_eq!(said("lazytts:hi"), "Cerence|v1|hi");
        assert_eq!(said("Tom:a:b"), "Cerence|v2|a:b");
        assert_eq!(said("cerence:tom:x%20y"), "cerence|v2|x y");
        assert_eq!(said("voice=Tom&text=a+b"), "Cerence|v2|a b");
        assert_eq!(cached(&to_cache(&catalog, total)).0.len(), 1);
    }
}
