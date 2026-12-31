use std::sync::RwLock;

use futures_util::FutureExt;
use futures_util::future::BoxFuture;
use lazy_regex::{Regex, regex, regex_captures, regex_is_match};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;

use super::{
    Audio, Loaded, Source, Task, Traits, Want, empty, failure, find_copy, found_tracks, isrc_search, play_copy,
    track_of,
};
use crate::app::App;
use crate::audio::input::{Feed, Output};
use crate::js;
use crate::log;
use crate::matching::Options;
use crate::net::{Call, Reply};
use crate::streams::{self, AudioStream, Ranged, StreamRequest};
use crate::track::{TrackInfo, number};
use blowfish::Blowfish;
use bytes::{Bytes, BytesMut};
use cbc::cipher::block_padding::NoPadding;
use cbc::cipher::{BlockDecryptMut, KeyIvInit};

const STRIPE: usize = 2048;
const STRIPE_VECTOR: [u8; 8] = [0, 1, 2, 3, 4, 5, 6, 7];
const DAY_MS: i64 = 24 * 60 * 60 * 1000;
const URL_LIFETIME_MS: i64 = 4 * 60 * 60 * 1000;
const GATEWAY: &str = "https://www.deezer.com/ajax/gw-light.php";
const API: &str = "https://api.deezer.com/2.0";

#[derive(Clone)]
struct Session {
    cookie: String,
    csrf: String,
    license: String,
}

pub struct Deezer {
    arl: String,
    decryption_key: String,
    session: RwLock<Option<Session>>,
    setup: Mutex<()>,
}

fn given(value: &Value) -> bool {
    !value.is_null() && value != ""
}

fn trimmed(value: &Value) -> Option<&str> {
    value.as_str().map(js::trim).filter(|text| !text.is_empty())
}

fn first_known(item: &Value, names: &[&str]) -> Value {
    names.iter().map(|name| js::at(item, name)).find(|value| !value.is_null()).cloned().unwrap_or_default()
}

fn milliseconds(value: &Value) -> Value {
    let seconds = match value {
        Value::Number(seconds) => seconds.as_f64(),
        Value::String(text) if !text.is_empty() => Some(js::parse_number(text)).filter(|seconds| seconds.is_finite()),
        _ => None,
    };
    number(seconds.unwrap_or_default() * 1000.0)
}

fn link(item: &Value, kind: &str, id: &str) -> String {
    js::at(item, "link")
        .as_str()
        .filter(|link| !link.is_empty())
        .map_or_else(|| format!("https://www.deezer.com/{kind}/{}", js::encode_uri_component(id)), str::to_owned)
}

fn track(item: &Value, cover: &Value) -> Result<Option<Value>, String> {
    let id = js::at(item, "id");
    if !given(id) {
        return Ok(None);
    }
    let id = js::to_text(id);
    let artwork = if cover.is_null() {
        first_known(item, &["album.cover_xl", "album.cover_big", "album.cover_medium"])
    } else {
        cover.clone()
    };
    let info = json!({
        "identifier": id,
        "isSeekable": true,
        "author": trimmed(js::at(item, "artist.name")).unwrap_or("Unknown Artist"),
        "length": milliseconds(js::at(item, "duration")),
        "isStream": false,
        "position": 0,
        "title": trimmed(js::at(item, "title")).unwrap_or("Unknown Title"),
        "uri": link(item, "track", &id),
        "artworkUrl": artwork,
        "isrc": js::at(item, "isrc"),
        "sourceName": "deezer",
        "details": []
    });
    let mut plugin = Map::new();
    let mut put = |name: &str, value: Value| plugin.insert(name.to_owned(), value);
    if let Some(name) = trimmed(js::at(item, "album.title")) {
        put("albumName", name.into());
    }
    for (name, field, kind) in [("albumUrl", "album.id", "album"), ("artistUrl", "artist.id", "artist")] {
        let id = js::at(item, field);
        if given(id) {
            put(name, format!("https://www.deezer.com/{kind}/{}", js::to_text(id)).into());
        }
    }
    for (name, field) in [("artistArtworkUrl", "artist.picture_xl"), ("previewUrl", "preview")] {
        let value = js::at(item, field);
        if js::truthy(value) {
            put(name, value.clone());
        }
    }
    track_of(info, Value::Object(plugin)).map(Some)
}

fn collection(item: &Value, kind: &str) -> Result<Option<Value>, String> {
    let id = js::at(item, "id");
    if !given(id) {
        return Ok(None);
    }
    let id = js::to_text(id);
    let (name, missing) = if kind == "artist" { ("name", "Unknown Artist") } else { ("title", "Unknown Title") };
    let author = match kind {
        "album" => trimmed(js::at(item, "artist.name")).unwrap_or("Unknown Artist"),
        "playlist" => {
            trimmed(js::at(item, "user.name")).or_else(|| trimmed(js::at(item, "creator.name"))).unwrap_or("Deezer")
        }
        _ => "Deezer",
    };
    let info = json!({
        "title": trimmed(js::at(item, name)).unwrap_or(missing),
        "author": author,
        "length": 0,
        "identifier": id,
        "isStream": false,
        "uri": link(item, kind, &id),
        "artworkUrl": first_known(item, &["cover_xl", "cover_big", "cover_medium", "picture_xl", "picture_big", "picture_medium"]),
        "isrc": null,
        "sourceName": "deezer",
        "position": 0,
        "details": [],
        "isSeekable": kind != "artist"
    });
    let mut plugin = json!({"type": kind});
    let count = js::at(item, "nb_tracks");
    if count.is_number() {
        plugin["trackCount"] = count.clone();
    }
    track_of(info, plugin).map(Some)
}

fn recommendation(item: &Value) -> Result<Option<Value>, String> {
    let id = js::at(item, "SNG_ID");
    if id.is_null() {
        return Ok(None);
    }
    let id = js::to_text(id);
    let picture = js::at(item, "ALB_PICTURE");
    let artwork = js::truthy(picture).then(|| {
        format!("https://e-cdns-images.dzcdn.net/images/cover/{}/1000x1000-000000-80-0-0.jpg", js::to_text(picture))
    });
    let info = json!({
        "identifier": id,
        "isSeekable": true,
        "author": trimmed(js::at(item, "ART_NAME")).unwrap_or("Unknown Artist"),
        "length": milliseconds(js::at(item, "DURATION")),
        "isStream": false,
        "position": 0,
        "title": trimmed(js::at(item, "SNG_TITLE")).unwrap_or("Unknown Title"),
        "uri": format!("https://www.deezer.com/track/{id}"),
        "artworkUrl": artwork,
        "isrc": js::at(item, "ISRC"),
        "sourceName": "deezer",
        "details": []
    });
    track_of(info, json!({})).map(Some)
}

fn gateway_error(error: &Value) -> Option<String> {
    let texts = |values: Vec<&Value>| {
        let texts: Vec<&str> = values.into_iter().filter_map(Value::as_str).filter(|text| !text.is_empty()).collect();
        (!texts.is_empty()).then(|| texts.join("; "))
    };
    match error {
        Value::String(text) => Some(text.clone()).filter(|text| !text.is_empty()),
        Value::Array(items) => texts(items.iter().collect()),
        Value::Object(map) => texts(map.values().collect()),
        _ => None,
    }
}

fn told(reply: &Reply, fallback: &str) -> Option<String> {
    if let Some(error) = &reply.error {
        return Some(error.clone());
    }
    let error = js::at(&reply.body, "error");
    js::truthy(error).then(|| js::at(error, "message").as_str().unwrap_or(fallback).to_owned())
}

fn is_kind(kind: &str) -> bool {
    matches!(kind, "track" | "album" | "playlist" | "artist")
}

fn listed(items: &Value, cover: &Value) -> Result<Vec<Value>, String> {
    items.as_array().into_iter().flatten().filter_map(|item| track(item, cover).transpose()).collect()
}

fn playlist(kind: &str, name: String, tracks: Vec<Value>, plugin: Value) -> Value {
    if tracks.is_empty() {
        return empty();
    }
    json!({
        "loadType": kind,
        "data": {"info": {"name": name, "selectedTrack": 0}, "pluginInfo": plugin, "tracks": tracks}
    })
}

impl Deezer {
    fn song_key(&self, data: &Value) -> Result<[u8; 16], String> {
        let song = js::at(data, "SNG_ID");
        if !js::truthy(song) {
            return Err(String::from("Deezer stream metadata is missing the song identifier."));
        }
        self.track_key(&js::to_text(song))
    }

    fn track_key(&self, song: &str) -> Result<[u8; 16], String> {
        let secret = <&[u8; 16]>::try_from(self.decryption_key.as_bytes()).map_err(|_| {
            String::from("A valid 16-character Deezer decryptionKey is not provided in the configuration.")
        })?;
        let digest = format!("{:x}", md5::Md5::digest(song.as_bytes()));
        let digest = digest.as_bytes();
        Ok(std::array::from_fn(|index| digest[index] ^ digest[index + 16] ^ secret[index]))
    }

    pub fn new(config: &Value) -> Self {
        Self {
            decryption_key: js::at(config, "decryptionKey").as_str().unwrap_or_default().to_owned(),
            arl: js::trim(js::at(config, "arl").as_str().unwrap_or_default()).to_owned(),
            session: RwLock::new(None),
            setup: Mutex::new(()),
        }
    }

    fn session(&self) -> Option<Session> {
        self.session.read().ok()?.clone()
    }

    fn keep(&self, session: Option<Session>) {
        if let Ok(mut current) = self.session.write() {
            *current = session;
        }
    }

    async fn sign_in(&self, app: &App) -> bool {
        let _turn = self.setup.lock().await;
        log!("info", "Sources", "Initializing Deezer source...");
        let fingerprint: String = Sha256::digest(&self.arl).iter().map(|byte| format!("{byte:02x}")).collect();
        let stored = |name: &str| {
            let value = app.credentials.get(name)?;
            value.as_str().filter(|text| !text.is_empty()).map(str::to_owned)
        };
        if stored("deezer_arl_fingerprint").as_deref() == Some(fingerprint.as_str())
            && let (Some(csrf), Some(license), Some(cookie)) =
                (stored("deezer_csrf_token"), stored("deezer_license_token"), stored("deezer_cookie"))
        {
            self.keep(Some(Session { cookie, csrf, license }));
            log!("info", "Sources", "Loaded Deezer credentials from CredentialManager.");
            return true;
        }
        match self.fetch_session(app).await {
            Ok(Some(session)) => {
                app.credentials.set("deezer_csrf_token", session.csrf.clone().into(), DAY_MS);
                app.credentials.set("deezer_license_token", session.license.clone().into(), DAY_MS);
                app.credentials.set("deezer_cookie", session.cookie.clone().into(), DAY_MS);
                app.credentials.set("deezer_arl_fingerprint", fingerprint.into(), DAY_MS);
                self.keep(Some(session));
                log!("info", "Sources", "Deezer source setup successfully.");
                true
            }
            Ok(None) => {
                self.keep(None);
                log!(
                    "warn",
                    "Deezer",
                    "No authenticated Deezer session. Metadata remains available; direct audio needs a valid ARL."
                );
                true
            }
            Err(reason) => {
                log!("error", "Sources", "Failed to setup Deezer source: {reason}");
                false
            }
        }
    }

    async fn fetch_session(&self, app: &App) -> Result<Option<Session>, String> {
        let url = format!("{GATEWAY}?method=deezer.getUserData&input=3&api_version=1.0&api_token=");
        let mut call = Call::get(url).http1();
        let arl = if self.arl.is_empty() { String::new() } else { format!("arl={}", self.arl) };
        if !arl.is_empty() {
            call = call.header("Cookie", arl.as_str());
        }
        let reply = app.net.request(&call).await?;
        let results = js::at(&reply.body, "results");
        if !js::truthy(results) {
            return Err(String::from("Failed to fetch Deezer user data."));
        }
        let user = js::at(results, "USER.USER_ID");
        if user.is_null() || js::to_text(user) == "0" {
            return Ok(None);
        }
        let set: Vec<&str> =
            reply.headers.get_all("set-cookie").iter().filter_map(|cookie| cookie.to_str().ok()).collect();
        let cookie = [arl, set.join("; ")].into_iter().filter(|part| !part.is_empty()).collect::<Vec<_>>().join("; ");
        let text = |path: &str| js::at(results, path).as_str().unwrap_or_default().to_owned();
        let session = Session { cookie, csrf: text("checkForm"), license: text("USER.OPTIONS.license_token") };
        if session.cookie.is_empty() || session.csrf.is_empty() || session.license.is_empty() {
            return Err(String::from("CSRF token, license token, or cookie was missing."));
        }
        Ok(Some(session))
    }

    async fn gateway(&self, app: &App, session: &Session, method: &str, body: Value) -> Result<Reply, String> {
        let url = format!("{GATEWAY}?method={method}&input=3&api_version=1.0&api_token={}", session.csrf);
        app.net.request(&Call::post(url, body).header("Cookie", session.cookie.as_str()).plain()).await
    }

    async fn by_isrc(&self, app: &App, isrc: &str) -> Result<Option<Value>, String> {
        let reply = app.net.request(&Call::get(format!("{API}/track/isrc:{isrc}"))).await?;
        if let Some(message) = told(&reply, "Failed to fetch track by ISRC.") {
            return if js::at(&reply.body, "error.code") == 800 { Ok(None) } else { Err(message) };
        }
        if !reply.body.is_object() {
            return Ok(None);
        }
        track(&reply.body, &Value::Null)
    }

    async fn find(&self, app: &App, query: &str, kind: &str) -> Loaded {
        let isrc = regex_captures!("^(?:isrc:)?([A-Z]{2}-?[A-Z0-9]{3}-?[0-9]{2}-?[0-9]{5})$"i, js::trim(query));
        if let Some((_, isrc)) = isrc {
            let isrc = isrc.replace('-', "").to_uppercase();
            return Ok(match self.by_isrc(app, &isrc).await {
                Ok(Some(track)) => json!({"loadType": "search", "data": [track]}),
                Ok(None) => empty(),
                Err(reason) => {
                    log!("warn", "Deezer", "ISRC lookup failed for {isrc}: {reason}");
                    empty()
                }
            });
        }
        let kind = if is_kind(kind) { kind } else { "track" };
        let reply =
            app.net.request(&Call::get(format!("{API}/search/{kind}?q={}", js::encode_uri_component(query)))).await?;
        if let Some(message) = told(&reply, "Failed to search Deezer.") {
            return Ok(failure(&message, "common", None));
        }
        let limit = app.setting("search.maxResults").as_f64().filter(|limit| *limit > 0.0).unwrap_or(10.0) as usize;
        if js::at(&reply.body, "total") == 0 {
            return Ok(empty());
        }
        let items = js::at(&reply.body, "data").as_array().into_iter().flatten().take(limit);
        let results: Vec<Value> = if kind == "track" {
            items
                .filter(|item| js::at(item, "type") == "track" && js::at(item, "readable") != false)
                .filter_map(|item| track(item, &Value::Null).transpose())
                .collect::<Result<_, _>>()?
        } else {
            items.filter_map(|item| collection(item, kind).transpose()).collect::<Result<_, _>>()?
        };
        Ok(if results.is_empty() { empty() } else { json!({"loadType": "search", "data": results}) })
    }

    async fn recommend(&self, app: &App, query: &str) -> Loaded {
        let Some(session) = self.session() else {
            return Ok(failure("Deezer gateway credentials are not available.", "fault", None));
        };
        let mix = |id: &str| ("song.getSearchTrackMix", json!({"sng_id": id, "start_with_input_track": "true"}));
        let (method, body) = if let Some(id) = query.strip_prefix("artist=") {
            ("song.getSmartRadio", json!({"art_id": js::trim(id)}))
        } else if let Some(id) = query.strip_prefix("track=") {
            mix(js::trim(id))
        } else if regex_is_match!("^[0-9]+$", query) {
            mix(query)
        } else {
            let result = self.find(app, query, "track").await?;
            match found_tracks(&result).first() {
                Some(track) => mix(&js::to_text(js::at(track, "info.identifier"))),
                None => return Ok(empty()),
            }
        };
        if query == "artist=" || query == "track=" {
            return Ok(empty());
        }
        let reply = self.gateway(app, &session, method, body).await?;
        if let Some(error) = reply.error {
            return Ok(failure(&error, "fault", None));
        }
        let items = js::at(&reply.body, "results.data").as_array().into_iter().flatten();
        let tracks: Vec<Value> = items.filter_map(|item| recommendation(item).transpose()).collect::<Result<_, _>>()?;
        Ok(playlist("playlist", String::from("Deezer Recommendations"), tracks, json!({"type": "recommendations"})))
    }

    async fn load(&self, app: &App, kind: &str, id: &str) -> Loaded {
        let reply = app.net.request(&Call::get(format!("{API}/{kind}/{id}"))).await?;
        if let Some(message) = told(&reply, "Failed to resolve Deezer URL.") {
            let missing = js::at(&reply.body, "error.code") == 800;
            return Ok(if missing { empty() } else { failure(&message, "fault", None) });
        }
        let entity = &reply.body;
        if !entity.is_object() {
            return Ok(empty());
        }
        let limit = |fallback: f64| {
            app.setting("playback.maxPlaylistLength").as_f64().filter(|limit| *limit > 0.0).unwrap_or(fallback)
        };
        match kind {
            "track" => Ok(match track(entity, &Value::Null)? {
                Some(track) => json!({"loadType": "track", "data": track}),
                None => empty(),
            }),
            "artist" => {
                let url = format!("{API}/artist/{id}/top?limit={}", js::number_to_string(limit(25.0)));
                let top = app.net.request(&Call::get(url)).await?;
                if let Some(message) = told(&top, "Failed to fetch Deezer artist top tracks.") {
                    return Ok(failure(&message, "common", None));
                }
                let tracks = listed(js::at(&top.body, "data"), js::at(entity, "picture_xl"))?;
                let name = js::at(entity, "name").as_str().unwrap_or("Unknown Artist");
                Ok(playlist("artist", format!("{name}'s Top Tracks"), tracks, json!({})))
            }
            _ => {
                let unavailable = |message: Option<String>| {
                    failure(message.as_deref().unwrap_or("Could not fetch playlist tracks."), "common", None)
                };
                let Some(list) = js::at(entity, "tracklist").as_str().filter(|list| !list.is_empty()) else {
                    return Ok(unavailable(None));
                };
                let page = app
                    .net
                    .request(&Call::get(format!("{list}?limit={}", js::number_to_string(limit(1000.0)))))
                    .await?;
                let items = js::at(&page.body, "data");
                if page.error.is_some() || items.as_array().is_none_or(Vec::is_empty) {
                    return Ok(unavailable(page.error));
                }
                let tracks = listed(items, &first_known(entity, &["cover_xl", "picture_xl"]))?;
                let name = js::at(entity, "title").as_str().unwrap_or("Unknown Deezer Collection").to_owned();
                Ok(playlist("playlist", name, tracks, json!({})))
            }
        }
    }

    async fn direct(&self, app: &App, session: &Session, identifier: &str) -> Result<Option<Value>, String> {
        let reply = self.gateway(app, session, "song.getListData", json!({"sng_ids": [identifier]})).await?;
        if let Some(error) = reply.error.or_else(|| gateway_error(js::at(&reply.body, "error"))) {
            return Err(error);
        }
        let song = js::at(&reply.body, "results.data.0");
        let token = js::at(song, "TRACK_TOKEN");
        if !js::truthy(token) {
            return Err(String::from("Deezer track token was not found."));
        }
        let formats: Vec<Value> = ["FLAC", "MP3_256", "MP3_128", "MP3_MISC"]
            .iter()
            .map(|format| json!({"cipher": "BF_CBC_STRIPE", "format": format}))
            .collect();
        let body = json!({
            "license_token": session.license,
            "media": [{"type": "FULL", "formats": formats}],
            "track_tokens": [token]
        });
        let reply = app.net.request(&Call::post("https://media.deezer.com/v1/get_url", body).plain()).await?;
        if let Some(error) = reply.error {
            return Err(error);
        }
        let media = js::at(&reply.body, "data.0.media.0");
        let url = js::at(media, "sources.0.url");
        let Some(format) = js::at(media, "format").as_str().filter(|format| !format.is_empty() && js::truthy(url))
        else {
            return Ok(None);
        };
        let format = if format.starts_with("MP3") { "mp3" } else { "flac" };
        Ok(Some(json!({"url": url, "protocol": "https", "format": format, "additionalData": song})))
    }

    fn stream<'a>(&'a self, app: &'a App, wanted: &'a TrackInfo, refresh: bool) -> Task<'a, Loaded> {
        async move {
            let key = format!("deezer:{}", wanted.identifier);
            if !refresh && let Some(cached) = app.track_cache.get(&key) {
                return Ok(cached);
            }
            if let Some(session) = self.session() {
                match self.direct(app, &session, &wanted.identifier).await {
                    Ok(Some(result)) => {
                        app.track_cache.set(&key, result.clone(), URL_LIFETIME_MS);
                        return Ok(result);
                    }
                    Ok(None) => {}
                    Err(reason) if reason.to_lowercase().contains("csrf") && !refresh => {
                        log!(
                            "warn",
                            "Deezer",
                            "CSRF token expired ({reason}). Evicting cache and refreshing credentials..."
                        );
                        for name in ["deezer_csrf_token", "deezer_license_token", "deezer_cookie"] {
                            app.credentials.remove(name);
                        }
                        self.keep(None);
                        if self.sign_in(app).await && self.session().is_some() {
                            log!("info", "Deezer", "Credentials refreshed. Retrying direct stream...");
                            return self.stream(app, wanted, true).await;
                        }
                        log!("warn", "Deezer", "Failed to refresh credentials. Falling back to search.");
                    }
                    Err(reason) => {
                        log!(
                            "warn",
                            "Deezer",
                            "Direct stream failed for {}: {reason}. Falling back to default search.",
                            wanted.title
                        );
                    }
                }
            }
            let query = format!("{} {}", wanted.title, wanted.author);
            let searches = [isrc_search(wanted, &query), query];
            match find_copy(app, wanted, &searches, &Options::default()).await {
                Ok(copy) => play_copy(app, &copy, copy.clone(), Want::default()).await,
                Err(_) => Ok(failure("No suitable alternative found.", "fault", Some("StreamLink"))),
            }
        }
        .boxed()
    }
}

fn pattern() -> &'static Regex {
    regex!(r"^https?://(?:www\.)?deezer\.com/(?:[a-z]+(?:-[a-z]+)?/)?(track|album|playlist|artist)/([0-9]+)(?:\?.*)?$")
}

fn decrypt_stripe(key: &[u8; 16], block: &mut [u8]) -> Result<(), String> {
    let cipher = cbc::Decryptor::<Blowfish>::new_from_slices(key, &STRIPE_VECTOR);
    let cipher = cipher.map_err(|reason| reason.to_string())?;
    cipher.decrypt_padded_mut::<NoPadding>(block).map(drop).map_err(|reason| reason.to_string())
}

struct Stripes {
    key: [u8; 16],
    index: u64,
    pending: BytesMut,
}

impl Stripes {
    fn new(key: [u8; 16], index: u64) -> Self {
        Self { key, index, pending: BytesMut::new() }
    }

    fn push(&mut self, chunk: &[u8]) -> Result<Bytes, String> {
        self.pending.extend_from_slice(chunk);
        let whole = self.pending.len() - self.pending.len() % STRIPE;
        let mut ready = self.pending.split_to(whole);
        for block in ready.as_chunks_mut::<STRIPE>().0 {
            if self.index.is_multiple_of(3) {
                decrypt_stripe(&self.key, block)?;
            }
            self.index += 1;
        }
        Ok(ready.freeze())
    }
}

async fn decrypted(mut response: reqwest::Response, mut stripes: Stripes, output: Output) -> Result<(), String> {
    while let Some(chunk) = response.chunk().await.map_err(|reason| reason.to_string())? {
        if !output.give(stripes.push(&chunk)?).await {
            return Ok(());
        }
    }
    output.give(stripes.pending.freeze()).await;
    Ok(())
}

impl Source for Deezer {
    fn traits(&self) -> Traits {
        Traits {
            search_terms: &["dzsearch", "dzisrc", "dzrec"],
            patterns: vec![pattern().clone(), Regex::clone(regex!(r"^https?://link\.deezer\.com/s/([a-zA-Z0-9]+)"))],
            priority: 80,
            ..Traits::default()
        }
    }

    fn setup<'a>(&'a self, app: &'a App) -> Task<'a, bool> {
        self.sign_in(app).boxed()
    }

    fn search<'a>(&'a self, app: &'a App, query: &'a str, term: &'a str, kind: &'a str) -> Task<'a, Loaded> {
        async move {
            if term != "dzrec" {
                return self.find(app, query, kind).await;
            }
            self.recommend(app, query).await.or_else(|reason| Ok(failure(&reason, "fault", None)))
        }
        .boxed()
    }

    fn resolve<'a>(&'a self, app: &'a App, url: &'a str) -> Task<'a, Loaded> {
        async move {
            if url.contains("link.deezer.com") {
                let page = app.net.request(&Call::get(url).http1()).await?;
                let found = regex_captures!("/(track|album|playlist|artist)/([0-9]+)", page.text());
                return match found {
                    Some((_, kind, id)) => self.load(app, kind, id).await,
                    None => Ok(empty()),
                };
            }
            match pattern().captures(url) {
                Some(found) => self.load(app, &found[1], &found[2]).await,
                None => Ok(empty()),
            }
        }
        .boxed()
    }

    fn audio<'a>(&'a self, app: &'a App, request: StreamRequest<'a>) -> Task<'a, Audio> {
        async move {
            let key = self.song_key(request.data)?;
            let response = app.net.stream(&Call::get(request.url)).await?;
            match response.status().as_u16() {
                200 | 206 => {}
                status => return Err(format!("Request failed with status {status}")),
            }
            Ok(AudioStream::new(streams::produce(|output| decrypted(response, Stripes::new(key, 0), output)), None))
        }
        .boxed()
    }

    fn ranged<'a>(&'a self, app: &'a App, data: &'a Value) -> BoxFuture<'a, Result<Feed, String>> {
        async move {
            let key = self.song_key(js::at(data, "additionalData"))?;
            let call = Call::get(js::at(data, "url").as_str().unwrap_or_default());
            let decrypt = move |response, stripe, output| decrypted(response, Stripes::new(key, stripe), output);
            Ranged::new(app, call).transformed(STRIPE as u64, decrypt).open().await
        }
        .boxed()
    }

    fn track_url<'a>(&'a self, app: &'a App, track: &'a TrackInfo, want: Want) -> Task<'a, Loaded> {
        self.stream(app, track, want.refresh)
    }
}

#[cfg(test)]
mod tests {
    use sha1::{Digest, Sha1};

    use super::*;

    #[test]
    fn songs_decrypt_like_the_original() -> Result<(), String> {
        let hex = |bytes: &[u8]| -> String { bytes.iter().map(|byte| format!("{byte:02x}")).collect() };
        let deezer = Deezer::new(&json!({"decryptionKey": "0123456789abcdef"}));
        let key = deezer.track_key("3135556")?;
        assert_eq!(hex(&key), "3b693134386b6d636d666264666e306e");
        let mut value = 5_u32;
        let next = |_| {
            value = value.wrapping_mul(1_103_515_245).wrapping_add(12345);
            (value >> 16) as u8
        };
        let song: Vec<u8> = (0..STRIPE * 7 + 100).map(next).collect();
        for size in [700, STRIPE, song.len()] {
            let mut stripes = Stripes::new(key, 2);
            let mut heard = Vec::new();
            for chunk in song.chunks(size) {
                heard.extend_from_slice(&stripes.push(chunk)?);
            }
            heard.extend_from_slice(&stripes.pending);
            assert_eq!(hex(&Sha1::digest(&heard)), "66fd03e47b08e8dd48aef0cc17172ad8cc685019");
        }
        let whole = Stripes::new(key, 0).push(&song)?;
        for first in 0..7 {
            let from = first * STRIPE;
            assert_eq!(Stripes::new(key, first as u64).push(&song[from..])?, whole[from..]);
        }
        assert!(Deezer::new(&json!({})).track_key("1").is_err());
        Ok(())
    }
}
