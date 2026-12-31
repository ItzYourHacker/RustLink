use futures_util::FutureExt;
use lazy_regex::{Lazy, Regex, lazy_regex};
use serde_json::{Map, Value, json};

use super::{Audio, Loaded, Source, Task, Traits, Want, empty, track_of};
use crate::app::App;
use crate::js;
use crate::log;
use crate::net::Call;
use crate::streams::{self, StreamRequest};
use crate::track::TrackInfo;

static SCHEME: Lazy<Regex> = lazy_regex!("^pipertts:");

pub struct PiperTts {
    url: Option<String>,
    options: Map<String, Value>,
}

fn title_of(text: &str) -> String {
    let units: Vec<u16> = text.encode_utf16().collect();
    if units.len() > 50 { format!("{}...", String::from_utf16_lossy(&units[..47])) } else { text.to_owned() }
}

fn load(query: &str) -> Loaded {
    if query.is_empty() {
        return Ok(empty());
    }
    let text = query.strip_prefix("pipertts:").unwrap_or(query);
    let info = json!({
        "identifier": text,
        "isSeekable": true,
        "author": "Piper TTS",
        "length": -1,
        "isStream": false,
        "position": 0,
        "title": title_of(text),
        "uri": format!("pipertts:{text}"),
        "artworkUrl": null,
        "isrc": null,
        "sourceName": "pipertts",
        "details": []
    });
    Ok(json!({"loadType": "track", "data": track_of(info, json!({}))?}))
}

impl PiperTts {
    pub fn new(config: &Value) -> Self {
        let url = js::at(config, "url").as_str().filter(|url| !url.is_empty());
        let mut options = Map::new();
        for name in ["voice", "speaker", "speaker_id", "length_scale", "noise_scale", "noise_w_scale"] {
            if let Some(value) = config.get(name).filter(|value| name != "voice" || js::truthy(value)) {
                options.insert(name.to_owned(), value.clone());
            }
        }
        Self { url: url.map(str::to_owned), options }
    }

    fn speech(&self, url: &str) -> Value {
        let text = url.strip_prefix("pipertts:").unwrap_or(url);
        let ending = if text.to_lowercase().ends_with(" tts") { "" } else { " tts" };
        let mut body = Map::from_iter([(String::from("text"), format!("{text}{ending}").into())]);
        body.extend(self.options.clone());
        body.into()
    }
}

impl Source for PiperTts {
    fn traits(&self) -> Traits {
        Traits { search_terms: &["pipertts"], patterns: vec![Regex::clone(&SCHEME)], priority: 50, ..Traits::default() }
    }

    fn setup<'a>(&'a self, _app: &'a App) -> Task<'a, bool> {
        async {
            if self.url.is_none() {
                log!("warn", "Piper", "Piper TTS is enabled but no URL is configured. Source will be disabled.");
                return false;
            }
            log!("info", "Sources", "Loaded Piper TTS source.");
            true
        }
        .boxed()
    }

    fn search<'a>(&'a self, _app: &'a App, query: &'a str, _term: &'a str, _kind: &'a str) -> Task<'a, Loaded> {
        async move { load(query) }.boxed()
    }

    fn resolve<'a>(&'a self, _app: &'a App, url: &'a str) -> Task<'a, Loaded> {
        async move { load(url) }.boxed()
    }

    fn audio<'a>(&'a self, app: &'a App, request: StreamRequest<'a>) -> Task<'a, Audio> {
        async move {
            let call = Call::post(self.url.as_deref().unwrap_or_default(), self.speech(request.url)).plain();
            let refusal = |status| (status != 200).then(|| format!("Piper TTS returned status {status}"));
            Ok(streams::fetch(app, call, refusal).await?.typed("wav"))
        }
        .boxed()
    }

    fn track_url<'a>(&'a self, _app: &'a App, track: &'a TrackInfo, _want: Want) -> Task<'a, Loaded> {
        async move { Ok(json!({"url": track.uri, "protocol": "piper", "format": "wav"})) }.boxed()
    }
}
