use std::sync::{Mutex, PoisonError};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use futures_util::{FutureExt, StreamExt, stream::FuturesUnordered};
use hmac::{Hmac, Mac};
use indexmap::IndexMap;
use lazy_regex::{regex, regex_replace_all};
use serde_json::{Value, json};
use sha1::Sha1;
use time::OffsetDateTime;
use time::macros::format_description;
use url::Url;

use super::{Provider, Wanted, clean, failed, line, plain_lines};
use crate::app::App;
use crate::js;
use crate::log;
use crate::net::{Call, Reply, parse_json};
use crate::sources::{Loaded, Task, empty};

const API: &str = "https://apic.musixmatch.com/ws/1.1";
const APP_ID: &str = "android-player-v1.0";
const TOKEN_LIFETIME_MS: i64 = 55_000;
const TOKEN_SAVE_MS: i64 = 5000;
const CACHE_MS: i64 = 180_000;
const CACHE_LIMIT: usize = 100;
const STORED_AS: &str = "musixmatch_token";
const AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/142.0.0.0 Safari/537.36";
const FIRST_COOKIE: &str = "AWSELB=unknown; x-mxm-user-id=undefined; x-mxm-token-guid=undefined; mxm-encrypted-token=";

type Params<'a> = Vec<(&'a str, &'a str)>;

#[derive(Clone)]
struct Token {
    value: String,
    until: i64,
    saved_at: i64,
}

pub struct Musixmatch {
    guid: String,
    secret: Option<String>,
    token: Mutex<Option<Token>>,
    renewing: tokio::sync::Mutex<()>,
    cookies: Mutex<IndexMap<String, String>>,
    cache: Mutex<IndexMap<String, (Value, i64)>>,
}

struct Found {
    subtitles: Vec<Value>,
    lyrics: Option<String>,
    track: Value,
}

fn squeezed(text: &str) -> String {
    text.split(js::is_space).filter(|word| !word.is_empty()).collect::<Vec<_>>().join(" ")
}

fn without_featuring(text: &str) -> String {
    let cut = regex!(r" feat\.| ft\.| featuring "i).find(text).map_or(text.len(), |found| found.start());
    js::trim(&text[..cut]).to_owned()
}

fn without_notes(text: &str) -> &str {
    let mut text = js::trim(text);
    while let Some((before, note)) = text.strip_suffix(')').and_then(|text| text.rsplit_once('(')) {
        let note = note.to_lowercase();
        let junk = ["official", "lyrics", "video", "audio", "mv", "visualizer", "hd", "4k"];
        if !junk.iter().any(|word| note.contains(word)) {
            break;
        }
        text = js::trim(before);
    }
    text
}

fn tidy(text: &str) -> String {
    without_featuring(without_notes(&squeezed(text)))
}

fn split(query: &str) -> (Option<String>, String) {
    let query = regex_replace_all!(
        r"\s*\[([^\]]*(?:official|lyrics?|video|audio|mv|visualizer|color\s*coded|hd|4k)[^\]]*)\]"i,
        query,
        ""
    );
    let cleaned = squeezed(&query);
    let cleaned = without_notes(&cleaned);
    let quoted = ['"', '\''].iter().find_map(|mark| cleaned.strip_prefix(*mark)?.strip_suffix(*mark));
    let cleaned = quoted.map_or(cleaned, js::trim);

    let halves = |artist: &str, title: &str| {
        let (artist, title) = (js::trim(artist), js::trim(title));
        (!artist.is_empty() && !title.is_empty()).then(|| (Some(tidy(artist)), tidy(title)))
    };
    for separator in [" - ", " – ", " — ", " ~ "] {
        if let Some(found) = cleaned.split_once(separator).and_then(|(artist, title)| halves(artist, title)) {
            return found;
        }
    }
    for separator in ['–', '—', '~', '-'] {
        let Some((artist, title)) = cleaned.split_once(separator) else { continue };
        if separator == '-' && !artist.ends_with(' ') && !title.starts_with(' ') {
            continue;
        }
        if let Some(found) = halves(artist, title) {
            return found;
        }
    }
    if !cleaned.contains(' ')
        && let Some((artist, title)) = cleaned.split_once('-')
        && !artist.is_empty()
        && !title.is_empty()
        && !title.contains('-')
    {
        return (Some(without_featuring(artist)), without_featuring(title));
    }
    (None, tidy(cleaned))
}

fn subtitle_lines(body: &str) -> Vec<Value> {
    let parsed = parse_json(body).unwrap_or_default();
    let list = if parsed.is_array() { &parsed } else { js::at(&parsed, "subtitle") };
    let time = |item: &Value, path: &str| js::round(js::at(item, path).as_f64().unwrap_or_default() * 1000.0);
    let build = |item: &Value| {
        let text = Some(js::at(item, "text")).filter(|text| !text.is_null()).map(js::to_text).unwrap_or_default();
        line(&text, time(item, "time.total"), time(item, "time.duration"))
    };
    list.as_array().into_iter().flatten().map(build).collect()
}

fn text<'a>(value: &'a Value, path: &str) -> Option<&'a str> {
    js::at(value, path).as_str().filter(|text| !text.is_empty())
}

fn parsed(body: Value) -> Loaded {
    match body.as_str() {
        Some(text) => parse_json(text),
        None => Ok(body),
    }
}

fn macro_call(body: &Value, name: &str) -> Value {
    let calls = js::at(body, "macro_calls");
    calls.get(name).map(|call| js::at(call, "message.body").clone()).unwrap_or_default()
}

fn is_refusal(code: &Value) -> bool {
    code == 401 || code == 403
}

fn score(track: &Value, artist: Option<&str>, title: &str) -> f64 {
    let known = |name: &str| js::at(track, name).as_str().unwrap_or_default().to_lowercase();
    let likeness = |known: &str, wanted: &str| {
        if known == wanted {
            100.0
        } else if known.contains(wanted) {
            50.0
        } else if wanted.contains(known) {
            30.0
        } else {
            0.0
        }
    };
    let rating = js::at(track, "track_rating").as_f64().unwrap_or_default() / 10.0;
    let artist = artist.map_or(0.0, |artist| likeness(&known("artist_name"), &artist.to_lowercase()));
    rating + likeness(&known("track_name"), &title.to_lowercase()) + artist
}

impl Musixmatch {
    pub fn new(config: &Value) -> Self {
        Self {
            guid: uuid::Uuid::new_v4().to_string(),
            secret: text(config, "signatureSecret").map(str::to_owned),
            token: Mutex::default(),
            renewing: tokio::sync::Mutex::default(),
            cookies: Mutex::default(),
            cache: Mutex::default(),
        }
    }

    fn remember(&self, app: &App, value: String, now: i64) {
        let until = now + TOKEN_LIFETIME_MS;
        app.credentials.set(STORED_AS, json!({"value": value, "expires": until}), TOKEN_LIFETIME_MS);
        *self.token.lock().unwrap_or_else(PoisonError::into_inner) = Some(Token { value, until, saved_at: now });
    }

    fn current(&self, app: &App) -> Option<String> {
        let now = js::now_ms();
        let mut known = self.token.lock().unwrap_or_else(PoisonError::into_inner);
        let token = known.as_mut().filter(|token| now < token.until)?;
        token.until = now + TOKEN_LIFETIME_MS;
        if now - token.saved_at > TOKEN_SAVE_MS {
            token.saved_at = now;
            app.credentials.set(STORED_AS, json!({"value": token.value, "expires": token.until}), TOKEN_LIFETIME_MS);
        }
        Some(token.value.clone())
    }

    fn keep_cookies(&self, reply: &Reply) {
        let Ok(mut cookies) = self.cookies.lock() else { return };
        for header in reply.headers.get_all("set-cookie").iter().filter_map(|header| header.to_str().ok()) {
            let pair = header.split(';').next().unwrap_or_default();
            if let Some((name, value)) = pair
                .split_once('=')
                .filter(|(name, value)| !name.is_empty() && !value.is_empty() && !value.contains('='))
            {
                cookies.insert(js::trim(name).to_owned(), js::trim(value).to_owned());
            }
        }
    }

    fn cookie_header(&self) -> String {
        let cookies = self.cookies.lock().unwrap_or_else(PoisonError::into_inner);
        cookies.iter().map(|(name, value)| format!("{name}={value}")).collect::<Vec<_>>().join("; ")
    }

    fn forget_cookies(&self) {
        self.cookies.lock().unwrap_or_else(PoisonError::into_inner).clear();
    }

    async fn fetch_token(&self, app: &App) -> Result<String, (bool, String)> {
        let call = Call::get(format!("{API}/token.get?app_id={APP_ID}"))
            .header("accept", "*/*")
            .header("accept-language", "en")
            .header("cookie", FIRST_COOKIE)
            .header("user-agent", AGENT)
            .http1();
        let reply = app.net.request(&call).await.map_err(|reason| (false, reason))?;
        self.keep_cookies(&reply);
        if reply.status != 200 {
            return Err((matches!(reply.status, 401 | 403), format!("HTTP {}", reply.status)));
        }
        let body = parsed(reply.body).map_err(|reason| (false, reason))?;
        let code = js::at(&body, "message.header.status_code");
        let hint = js::at(&body, "message.header.hint").as_str().unwrap_or_default();
        let refused = is_refusal(code) || hint.to_lowercase().contains("captcha");
        if code != 200 {
            let number = code.as_i64().unwrap_or_default();
            let reason = if hint.is_empty() { format!("Musixmatch API error {number}") } else { hint.to_owned() };
            return Err((refused, reason));
        }
        let token = text(&body, "message.body.user_token").map(str::to_owned);
        token.ok_or_else(|| (refused, String::from(if hint.is_empty() { "No token in response" } else { hint })))
    }

    async fn token(&self, app: &App, refused: Option<&str>) -> Result<String, String> {
        if let Some(token) = self.current(app).filter(|token| refused != Some(token)) {
            return Ok(token);
        }
        let _turn = self.renewing.lock().await;
        if let Some(token) = self.current(app).filter(|token| refused != Some(token)) {
            return Ok(token);
        }
        let token = match self.fetch_token(app).await {
            Err((true, _)) => {
                self.forget_cookies();
                self.fetch_token(app).await
            }
            result => result,
        };
        let token = token.map_err(|(_, reason)| reason)?;
        self.remember(app, token.clone(), js::now_ms());
        Ok(token)
    }

    fn signed(&self, url: &Url, secret: &str) -> Result<String, String> {
        let day = OffsetDateTime::now_utc()
            .format(format_description!("[year][month][day]"))
            .map_err(|reason| reason.to_string())?;
        let mut mac = Hmac::<Sha1>::new_from_slice(secret.as_bytes()).map_err(|reason| reason.to_string())?;
        mac.update(format!("{url}{day}").as_bytes());
        let signature = js::encode_uri_component(&STANDARD.encode(mac.finalize().into_bytes()));
        Ok(format!("{url}&signature={signature}&signature_protocol=sha1"))
    }

    async fn call(
        &self,
        app: &App,
        endpoint: &str,
        params: &Params<'_>,
        token: Option<&str>,
    ) -> Result<(u16, Value), String> {
        let mut url = Url::parse(&format!("{API}/{endpoint}")).map_err(|_| String::from("Invalid URL"))?;
        url.query_pairs_mut()
            .extend_pairs(params)
            .append_pair("app_id", APP_ID)
            .extend_pairs(token.map(|token| ("usertoken", token)))
            .append_pair("guid", &self.guid);
        let url = match &self.secret {
            Some(secret) => self.signed(&url, secret)?,
            None => url.into(),
        };
        let call = Call::get(url)
            .header("accept", "application/json")
            .header("user-agent", AGENT)
            .header("cookie", self.cookie_header())
            .http1();
        let reply = app.net.request(&call).await?;
        if self.secret.is_none() {
            self.keep_cookies(&reply);
        }
        Ok((reply.status, parsed(reply.body)?))
    }

    async fn request(&self, app: &App, endpoint: &str, params: Params<'_>) -> Result<Option<Value>, String> {
        let token = if self.secret.is_none() { Some(self.token(app, None).await?) } else { None };
        let (mut status, mut body) = self.call(app, endpoint, &params, token.as_deref()).await?;
        if matches!(status, 401 | 403) || is_refusal(js::at(&body, "message.header.status_code")) {
            let Some(token) = token else { return Ok(None) };
            if text(&body, "message.header.hint").is_some_and(|hint| hint.to_lowercase().contains("captcha")) {
                self.forget_cookies();
            }
            let token = self.token(app, Some(&token)).await?;
            (status, body) = self.call(app, endpoint, &params, Some(&token)).await?;
        }
        let good = status == 200 && js::at(&body, "message.header.status_code") == 200;
        Ok(good.then(|| js::at(&body, "message.body").clone()).filter(js::truthy))
    }

    async fn all_at_once(&self, app: &App, title: &str, artist: Option<&str>) -> Result<Option<Found>, String> {
        let mut params = vec![
            ("format", "json"),
            ("namespace", "lyrics_richsynched"),
            ("subtitle_format", "mxm"),
            ("q_track", title),
        ];
        params.extend(artist.map(|artist| ("q_artist", artist)));
        let Some(body) = self.request(app, "macro.subtitles.get", params).await? else { return Ok(None) };
        let lyrics = text(&macro_call(&body, "track.lyrics.get"), "lyrics.lyrics_body").map(str::to_owned);
        let subtitles = macro_call(&body, "track.subtitles.get");
        let subtitles = text(&subtitles, "subtitle_list.0.subtitle.subtitle_body").map(subtitle_lines);
        if lyrics.is_none() && subtitles.is_none() {
            return Ok(None);
        }
        let track = js::at(&macro_call(&body, "matcher.track.get"), "track").clone();
        Ok(Some(Found { subtitles: subtitles.unwrap_or_default(), lyrics, track }))
    }

    async fn subtitles(&self, app: &App, id: &str) -> Result<Vec<Value>, String> {
        let params = vec![("track_id", id), ("subtitle_format", "mxm")];
        let body = self.request(app, "track.subtitle.get", params).await?.unwrap_or_default();
        Ok(text(&body, "subtitle.subtitle_body").map(subtitle_lines).unwrap_or_default())
    }

    async fn search_with_subtitles(&self, app: &App, title: &str, artist: &str) -> Result<Option<Found>, String> {
        let both = format!("{artist} {title}");
        let params = vec![
            ("page_size", "3"),
            ("page", "1"),
            ("s_track_rating", "desc"),
            ("f_has_subtitle", "1"),
            ("q_track", title),
            ("q_artist", artist),
            ("q_track_artist", &both),
        ];
        let body = self.request(app, "track.search", params).await?.unwrap_or_default();
        for item in js::at(&body, "track_list").as_array().into_iter().flatten() {
            let track = js::at(item, "track");
            let id = js::at(track, "track_id");
            if !js::truthy(id) {
                continue;
            }
            let subtitles = self.subtitles(app, &js::to_text(id)).await.unwrap_or_default();
            if !subtitles.is_empty() {
                return Ok(Some(Found { subtitles, lyrics: None, track: track.clone() }));
            }
        }
        Ok(None)
    }

    async fn search(&self, app: &App, artist: Option<&str>, title: &str) -> Result<Option<Value>, String> {
        let mut params: Params = artist.map(|artist| ("q_artist", artist)).into_iter().collect();
        params.extend([("q_track", title), ("page_size", "3"), ("page", "1"), ("s_track_rating", "desc")]);
        let body = self.request(app, "track.search", params).await?.unwrap_or_default();
        let tracks = js::at(&body, "track_list").as_array().into_iter().flatten().map(|item| js::at(item, "track"));
        let best =
            tracks.map(|track| (score(track, artist, title), track)).reduce(|a, b| if b.0 > a.0 { b } else { a });
        Ok(best.map(|(_, track)| track.clone()).filter(js::truthy))
    }

    async fn find(&self, app: &App, artist: &str, title: &str) -> Result<Option<Found>, String> {
        if title.is_empty() {
            return Ok(None);
        }
        let artist = Some(artist).filter(|artist| !artist.is_empty());
        if let Some(artist) = artist {
            let mut lookups: FuturesUnordered<Task<'_, _>> = FuturesUnordered::new();
            lookups.push(self.all_at_once(app, title, Some(artist)).boxed());
            lookups.push(self.search_with_subtitles(app, title, artist).boxed());
            while let Some(result) = lookups.next().await {
                if let Ok(Some(found)) = result {
                    return Ok(Some(found));
                }
            }
        }
        if let Some(found) = self.all_at_once(app, title, None).await? {
            return Ok(Some(found));
        }
        let mut track = match artist {
            Some(artist) => self.search(app, Some(artist), title).await?,
            None => None,
        };
        if track.is_none() {
            track = self.search(app, None, title).await?;
        }
        let Some(track) = track.filter(|track| js::truthy(js::at(track, "track_id"))) else { return Ok(None) };
        let id = js::to_text(js::at(&track, "track_id"));
        let (subtitles, lyrics) =
            tokio::join!(self.subtitles(app, &id), self.request(app, "track.lyrics.get", vec![("track_id", &id)]));
        let lyrics = lyrics.ok().flatten().and_then(|body| text(&body, "lyrics.lyrics_body").map(str::to_owned));
        Ok(Some(Found { subtitles: subtitles.unwrap_or_default(), lyrics, track }))
    }

    fn cached(&self, key: &str) -> Option<Value> {
        let mut cache = self.cache.lock().ok()?;
        let (value, until) = cache.shift_remove(key)?;
        if until <= js::now_ms() {
            return None;
        }
        cache.insert(key.to_owned(), (value.clone(), until));
        Some(value)
    }

    fn cache(&self, key: String, value: &Value) {
        let Ok(mut cache) = self.cache.lock() else { return };
        let now = js::now_ms();
        cache.retain(|_, (_, until)| *until > now);
        while cache.len() >= CACHE_LIMIT {
            cache.shift_remove_index(0);
        }
        cache.insert(key, (value.clone(), now + CACHE_MS));
    }

    async fn load(&self, app: &App, wanted: &Wanted<'_>) -> Loaded {
        let (artist, title) = match split(&wanted.info.title) {
            (Some(artist), title) if !artist.is_empty() => (artist, title),
            _ => (clean(&wanted.info.author, false), clean(&wanted.info.title, true)),
        };
        let key = format!("{}|{}", js::trim(&artist.to_lowercase()), js::trim(&title.to_lowercase()));
        if let Some(result) = self.cached(&key) {
            log!("debug", "Lyrics", "Cache hit");
            return Ok(result);
        }
        log!("info", "Lyrics", "Searching: \"{title}\" by \"{artist}\"");
        let result = match self.find(app, &artist, &title).await? {
            None => empty(),
            Some(found) => {
                let synced = !found.subtitles.is_empty();
                let lines =
                    if synced { found.subtitles } else { found.lyrics.as_deref().map(plain_lines).unwrap_or_default() };
                if lines.is_empty() {
                    empty()
                } else {
                    let name = |field: &str| text(&found.track, field).unwrap_or("undefined");
                    log!("info", "Lyrics", "Found: \"{}\" by {}", name("track_name"), name("artist_name"));
                    log!("info", "Lyrics", "Success: {} lines (synced: {synced})", lines.len());
                    let name = text(&found.track, "track_name").unwrap_or("Unknown");
                    json!({
                        "loadType": "lyrics",
                        "data": {"name": name, "synced": synced, "lines": lines, "provider": "musixmatch"}
                    })
                }
            }
        };
        self.cache(key, &result);
        Ok(result)
    }
}

impl Provider for Musixmatch {
    fn setup<'a>(&'a self, app: &'a App) -> Task<'a, bool> {
        async {
            let kind = if self.secret.is_some() { "signature" } else { "automatic token" };
            log!("info", "Lyrics", "Musixmatch using {kind} authentication");
            if self.secret.is_none()
                && let Some(stored) = app.credentials.get(STORED_AS)
                && let Some(value) = text(&stored, "value")
            {
                let token = Token {
                    value: value.to_owned(),
                    until: js::at(&stored, "expires").as_i64().unwrap_or_default(),
                    saved_at: 0,
                };
                *self.token.lock().unwrap_or_else(PoisonError::into_inner) = Some(token);
                log!("info", "Lyrics", "Loaded Musixmatch token from CredentialManager");
            }
            true
        }
        .boxed()
    }

    fn lyrics<'a>(&'a self, app: &'a App, wanted: &'a Wanted<'a>) -> Task<'a, Loaded> {
        async move {
            Ok(self.load(app, wanted).await.unwrap_or_else(|reason| {
                log!("error", "Lyrics", "Failed: {reason}");
                failed(&reason, "fault")
            }))
        }
        .boxed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remembered_lyrics_end_and_make_room() {
        let provider = Musixmatch::new(&Value::Null);
        let age = |by: i64| {
            if let Ok(mut cache) = provider.cache.lock() {
                cache.values_mut().for_each(|(_, until)| *until -= by);
            }
        };
        let count = || provider.cache.lock().map_or(0, |cache| cache.len());
        provider.cache(String::from("a"), &json!(1));
        age(CACHE_MS - 1000);
        assert_eq!(provider.cached("a"), Some(json!(1)));
        age(1000);
        provider.cache(String::from("b"), &json!(2));
        assert_eq!((provider.cached("a"), count()), (None, 1));
        for song in 0..CACHE_LIMIT * 2 {
            provider.cache(song.to_string(), &json!(3));
        }
        assert_eq!((count(), provider.cached("b")), (CACHE_LIMIT, None));
    }

    #[test]
    fn titles_are_split_like_the_original() -> Result<(), String> {
        for case in include_str!("../../tests/musixmatch.jsonl").lines() {
            let case = parse_json(case)?;
            let query = js::at(&case, "query").as_str().unwrap_or_default();
            let (artist, title) = split(query);
            assert_eq!(json!({"artist": artist, "title": title}), case["split"], "{query}");
        }
        Ok(())
    }
}
