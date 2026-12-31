use futures_util::FutureExt;
use serde_json::{Value, json};
use url::form_urlencoded::Serializer;

use super::{Audio, Loaded, Source, Task, Traits, Want, empty, failure, track_of};
use crate::app::App;
use crate::js;
use crate::log;
use crate::net::Call;
use crate::streams::{self, StreamRequest};
use crate::track::TrackInfo;

const STREAM_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/108.0.0.0 Safari/537.36";
const SIX_HOURS_MS: i64 = 6 * 60 * 60 * 1000;

pub struct GoogleTts {
    language: String,
}

fn title_of(text: &str) -> String {
    let units: Vec<u16> = text.encode_utf16().collect();
    if units.len() > 50 {
        format!("TTS: {}...", String::from_utf16_lossy(&units[..47]))
    } else {
        format!("TTS: {text}")
    }
}

impl GoogleTts {
    pub fn new(config: &Value) -> Self {
        let language = js::at(config, "language").as_str().filter(|language| !language.is_empty());
        Self { language: language.unwrap_or("en-US").to_owned() }
    }

    fn url(&self, text: &str) -> String {
        let query = Serializer::new(String::new())
            .append_pair("ie", "UTF-8")
            .append_pair("q", text)
            .append_pair("tl", &self.language)
            .append_pair("total", "1")
            .append_pair("idx", "0")
            .append_pair("textlen", &text.encode_utf16().count().to_string())
            .append_pair("client", "gtx")
            .finish();
        format!("https://translate.google.com/translate_tts?{query}")
    }

    fn load(&self, query: &str) -> Loaded {
        if query.is_empty() {
            return Ok(empty());
        }
        let info = json!({
            "identifier": format!("gtts:{query}"),
            "isSeekable": true,
            "author": "Google TTS",
            "length": -1,
            "isStream": false,
            "position": 0,
            "title": title_of(query),
            "uri": self.url(query),
            "artworkUrl": null,
            "isrc": null,
            "sourceName": "google-tts",
            "details": []
        });
        match track_of(info, json!({})) {
            Ok(track) => Ok(json!({"loadType": "track", "data": track})),
            Err(reason) => Ok(failure(&reason, "fault", Some("Exception"))),
        }
    }
}

impl Source for GoogleTts {
    fn traits(&self) -> Traits {
        Traits { search_terms: &["gtts", "speak", "tts"], priority: 50, ..Traits::default() }
    }

    fn setup<'a>(&'a self, _app: &'a App) -> Task<'a, bool> {
        async {
            log!("info", "Sources", "Loaded Google TTS source.");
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
            let call = Call::get(request.url).header("User-Agent", STREAM_AGENT);
            streams::fetch(app, call, |status| (status != 200).then(|| format!("Google TTS returned status {status}")))
                .await
        }
        .boxed()
    }

    fn track_url<'a>(&'a self, app: &'a App, track: &'a TrackInfo, want: Want) -> Task<'a, Loaded> {
        async move {
            let key = format!("google-tts:{}", track.identifier);
            if !want.refresh
                && let Some(cached) = app.track_cache.get(&key)
            {
                return Ok(cached);
            }
            let result = json!({"url": track.uri, "protocol": "https", "format": "mp3"});
            app.track_cache.set(&key, result.clone(), SIX_HOURS_MS);
            Ok(result)
        }
        .boxed()
    }
}
