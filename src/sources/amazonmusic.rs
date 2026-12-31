use std::sync::{Arc, Mutex};

use futures_util::FutureExt;
use futures_util::future::join_all;
use indexmap::IndexMap;
use lazy_regex::{Regex, regex, regex_captures};
use serde_json::{Map, Value, json};
use tokio::sync::OnceCell;
use url::Url;

use super::{
    Loaded, Lost, Source, Task, Traits, Want, ahead, empty, exception, failure, isrc_search, mirror, track_of,
};
use crate::app::App;
use crate::js;
use crate::log;
use crate::matching::Options;
use crate::net::{Call, Payload, parse_json};
use crate::track::{TrackInfo, number};

const BOT_AGENT: &str = "Mozilla/5.0 (compatible; RustlinkBot/0.1)";
const AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/144.0.0.0 Safari/537.36";
const FALLBACK_DEVICE: &str = "13580682033287541";
const FALLBACK_SESSION: &str = "142-4001091-4160417";
const API: &str = "https://na.mesk.skill.music.a2z.com/api";
const CONFIG_LIFETIME_MS: i64 = 60_000;
const META_LIFETIME_MS: i64 = 300_000;
const META_LIMIT: usize = 200;
const MAX_DEPTH: usize = 15;

#[derive(Clone)]
struct Client {
    access_token: Value,
    csrf: Value,
    device: String,
    session: String,
}

#[derive(Clone, Default)]
struct Meta {
    duration: f64,
    isrc: Option<String>,
}

type Metas = IndexMap<String, (i64, Arc<OnceCell<Meta>>)>;

#[derive(Default)]
pub struct AmazonMusic {
    client: tokio::sync::Mutex<Option<(i64, Client)>>,
    metas: Mutex<Metas>,
}

fn text<'a>(value: &'a Value, path: &str) -> Option<&'a str> {
    js::at(value, path).as_str().filter(|text| !text.is_empty())
}

fn unescaped(text: &str) -> String {
    text.replace("&amp;", "&")
}

fn artist(item: &Value) -> Option<&str> {
    let by = if js::at(item, "byArtist").is_array() { "byArtist.0.name" } else { "byArtist.name" };
    text(item, by).or_else(|| text(item, "author.name"))
}

fn made_up_id(name: &str) -> String {
    name.bytes().fold(String::from("am-"), |id, byte| format!("{id}{byte:02x}"))
}

fn info(
    id: &str,
    author: &str,
    length: f64,
    title: &str,
    uri: &str,
    artwork: Option<Value>,
    isrc: Option<&str>,
) -> Value {
    let mut info = json!({
        "identifier": id,
        "isSeekable": true,
        "author": author,
        "length": number(length),
        "isStream": false,
        "position": 0,
        "title": title,
        "uri": uri,
        "artworkUrl": artwork,
        "isrc": isrc,
        "sourceName": "amazonmusic"
    });
    if artwork.is_none()
        && let Some(info) = info.as_object_mut()
    {
        info.shift_remove("artworkUrl");
    }
    info
}

fn single(info: Value) -> Loaded {
    Ok(json!({"loadType": "track", "data": track_of(info, json!({}))?}))
}

fn single_from(
    title: Option<&str>,
    author: Option<&str>,
    url: &str,
    image: Option<Value>,
    id: &str,
    length: f64,
    isrc: Option<&str>,
) -> Loaded {
    let or = |text: Option<&str>, other: &str| {
        text.map(js::trim).filter(|text| !text.is_empty()).unwrap_or(other).to_owned()
    };
    single(info(id, &or(author, "Unknown Artist"), length, &or(title, "Unknown Track"), url, image, isrc))
}

fn track_asin(url: &str) -> Option<&str> {
    let (_, rest) = url.split_once("trackAsin=")?;
    let end = ["&", "%26", "#"].iter().filter_map(|mark| rest.find(mark)).min().unwrap_or(rest.len());
    Some(&rest[..end]).filter(|asin| !asin.is_empty())
}

fn identifier(link: &str) -> Option<&str> {
    track_asin(link).or_else(|| link.split(['?', '#']).next()?.rsplit('/').next().filter(|id| !id.is_empty()))
}

fn clock_duration(text: &str) -> f64 {
    let parts: Option<Vec<i64>> = text.split(':').map(js::parse_int).collect();
    parts.map_or(0.0, |parts| parts.into_iter().fold(0, |total, part| total * 60 + part) as f64 * 1000.0)
}

fn iso_duration(text: &str) -> f64 {
    let Some((_, hours, minutes, seconds)) = regex_captures!(r"PT(?:([0-9]+)H)?(?:([0-9]+)M)?(?:([0-9]+)S)?", text)
    else {
        return 0.0;
    };
    let count = |text: &str| text.parse::<f64>().unwrap_or_default();
    (count(hours) * 3600.0 + count(minutes) * 60.0 + count(seconds)) * 1000.0
}

fn spoken_duration(text: &str) -> f64 {
    let text = text.to_uppercase();
    let parts = regex!("([0-9]+) *([HMS])").captures_iter(&text).map(|found| {
        let unit = match &found[2] {
            "H" => 3600.0,
            "M" => 60.0,
            _ => 1.0,
        };
        found[1].parse::<f64>().unwrap_or_default() * unit
    });
    parts.sum::<f64>() * 1000.0
}

fn find_isrc(value: &Value, depth: usize) -> Option<String> {
    if depth > MAX_DEPTH {
        return None;
    }
    let Value::Object(record) = value else {
        return value.as_array()?.iter().find_map(|item| find_isrc(item, depth + 1));
    };
    let nested = || {
        let parsed = parse_json(record.get("innerHTML")?.as_str()?).ok()?;
        text(&parsed, "isrcCode").map(str::to_owned)
    };
    text(value, "isrcCode")
        .map(str::to_owned)
        .or_else(nested)
        .or_else(|| record.values().find_map(|item| find_isrc(item, depth + 1)))
}

fn parsed(body: Value) -> Loaded {
    if body.is_string() { parse_json(body.as_str().unwrap_or_default()) } else { Ok(body) }
}

fn headers(client: &Client, page: &str) -> Map<String, Value> {
    let authentication = json!({
        "interface": "ClientAuthenticationInterface.v1_0.ClientTokenElement",
        "accessToken": client.access_token
    });
    let csrf = json!({
        "interface": "CSRFInterface.v1_0.CSRFHeaderElement",
        "token": js::at(&client.csrf, "token"),
        "timestamp": js::at(&client.csrf, "ts"),
        "rndNonce": js::at(&client.csrf, "rnd")
    });
    let fields = [
        ("x-amzn-authentication", js::stringify(&authentication)),
        ("x-amzn-device-model", String::from("WEBPLAYER")),
        ("x-amzn-device-width", String::from("1920")),
        ("x-amzn-device-height", String::from("1080")),
        ("x-amzn-device-family", String::from("WebPlayer")),
        ("x-amzn-device-id", client.device.clone()),
        ("x-amzn-user-agent", String::from(AGENT)),
        ("x-amzn-session-id", client.session.clone()),
        ("x-amzn-request-id", uuid::Uuid::new_v4().to_string()),
        ("x-amzn-device-language", String::from("en_US")),
        ("x-amzn-currency-of-preference", String::from("USD")),
        ("x-amzn-os-version", String::from("1.0")),
        ("x-amzn-application-version", String::from("1.0.10905.0")),
        ("x-amzn-device-time-zone", String::from("America/New_York")),
        ("x-amzn-timestamp", js::now_ms().to_string()),
        ("x-amzn-csrf", js::stringify(&csrf)),
        ("x-amzn-music-domain", String::from("music.amazon.com")),
        ("x-amzn-page-url", page.to_owned()),
        ("x-amzn-feature-flags", String::from("hd-supported,uhd-supported")),
        ("x-amnz-age-band", String::from("ADULT")),
        ("x-amzn-has-profile-id", String::from("true")),
    ];
    fields.into_iter().map(|(name, value)| (name.to_owned(), value.into())).collect()
}

fn post(path: &str, body: &Value) -> Call {
    Call { payload: Payload::Text(js::stringify(body)), ..Call::new(http::Method::POST, format!("{API}/{path}")) }
        .header("User-Agent", AGENT)
        .header("Content-Type", "text/plain;charset=UTF-8")
        .header("Origin", "https://music.amazon.com")
        .plain()
        .http1()
}

#[derive(Default)]
struct Page {
    collection: Value,
    song: Value,
}

fn linked_data(body: &str) -> Page {
    let mut page = Page::default();
    for script in regex!(r#"<script [^>]*type="application/ld\+json"[^>]*>([\s\S]*?)</script>"#).captures_iter(body) {
        let content = unescaped(&script[1].replace("&quot;", "\""));
        if content.is_empty() {
            continue;
        }
        let entries = match parse_json(&content) {
            Ok(Value::Array(entries)) => entries,
            Ok(entry) => vec![entry],
            Err(reason) => {
                log!("debug", "AmazonMusic", "JSON-LD parse error: {reason}");
                continue;
            }
        };
        for entry in entries {
            match text(&entry, "@type") {
                Some("MusicAlbum" | "MusicGroup" | "Playlist") => page.collection = entry,
                Some("MusicRecording") => page.song = entry,
                _ => {}
            }
        }
    }
    page
}

fn rows(body: &str, origin: &str, name: &str, image: &Value) -> Vec<Value> {
    let rows = regex!(
        r#"<(music-image-row|music-text-row)[^>]*primary-text="([^"]+)"[^>]*primary-href="([^"]+)"(?:[^>]*secondary-text-1="([^"]+)")?[^>]*duration="([^"]+)"(?:[^>]*image-src="([^"]+)")?"#
    );
    rows.captures_iter(body)
        .map(|row| {
            let title = unescaped(&row[2]);
            let author = unescaped(row.get(4).map_or(name, |found| found.as_str()));
            let length = if row[5].contains(':') { clock_duration(&row[5]) } else { 0.0 };
            let image = row.get(6).map_or_else(|| image.clone(), |found| found.as_str().into());
            let id = identifier(&row[3]).map_or_else(|| made_up_id(&title), str::to_owned);
            info(&id, &author, length, &title, &format!("{origin}/tracks/{id}"), Some(image), None)
        })
        .collect()
}

fn read_page(url: &str, body: &str, wanted: Option<&str>) -> Result<Option<Value>, String> {
    let header =
        regex_captures!(r#"<music-detail-header[^>]*primary-text="([^"]+)""#, body).map(|(_, name)| unescaped(name));
    let header_image = regex_captures!(r#"<music-detail-header[^>]*image-src="([^"]+)""#, body).map(|(_, image)| image);
    let shared_image = regex_captures!(r#"<meta property="og:image" content="([^"]+)""#, body).map(|(_, image)| image);
    let artwork: Value = header_image.or(shared_image).into();
    let page = linked_data(body);

    let name = artist(&page.collection).map(str::to_owned).or(header).unwrap_or_else(|| String::from("Unknown Artist"));
    let image = Some(js::at(&page.collection, "image")).filter(|image| js::truthy(image)).unwrap_or(&artwork);
    let mut tracks = Vec::new();
    let listed = js::at(&page.collection, "track");
    if js::truthy(listed) {
        for item in listed.as_array().ok_or("collection.track is not iterable")? {
            let title = js::at(item, "name").as_str().ok_or("Track without a name")?;
            let last = |path: &str| text(item, path)?.rsplit('/').next().filter(|id| !id.is_empty());
            let id = last("url").or_else(|| last("@id")).map_or_else(|| made_up_id(title), str::to_owned);
            let author = artist(item).unwrap_or(&name);
            let length = text(item, "duration").map_or(0.0, iso_duration);
            let uri = text(item, "url").unwrap_or(url);
            tracks.push(info(&id, author, length, title, uri, Some(image.clone()), text(item, "isrcCode")));
        }
    }
    if tracks.is_empty() {
        let origin = Url::parse(url)
            .map_or_else(|_| String::from("https://music.amazon.com"), |url| url.origin().ascii_serialization());
        tracks = rows(body, &origin, &name, image);
    }

    if let Some(first) = tracks.first() {
        if let Some(id) = wanted {
            let (path, query) = (format!("/{id}"), format!("={id}"));
            let selected = tracks.iter().find(|track| {
                let uri = js::at(track, "uri").as_str().unwrap_or_default();
                js::at(track, "identifier") == id || uri.ends_with(&path) || uri.ends_with(&query)
            });
            if let Some(selected) = selected {
                return single(selected.clone()).map(Some);
            }
        } else if url.contains("/tracks/") {
            return single(first.clone()).map(Some);
        }
        let kind = match text(&page.collection, "@type") {
            Some("MusicAlbum") => "album",
            Some("MusicGroup") => "artist",
            _ => "playlist",
        };
        let tracks: Vec<Value> = tracks.into_iter().map(|info| track_of(info, json!({}))).collect::<Result<_, _>>()?;
        return Ok(Some(json!({
            "loadType": kind,
            "data": {"info": {"name": name, "selectedTrack": 0}, "tracks": tracks, "pluginInfo": {}}
        })));
    }

    let song = &page.song;
    if song.is_null() {
        return Ok(None);
    }
    let isrc = text(song, "isrcCode");
    let id = text(song, "id")
        .or(isrc)
        .or_else(|| url.rsplit('/').next().filter(|id| !id.is_empty()))
        .unwrap_or("am-unknown");
    let image = Some(js::at(song, "image")).filter(|image| !image.is_null()).cloned().unwrap_or(artwork);
    let length = text(song, "duration").map_or(0.0, iso_duration);
    single_from(js::at(song, "name").as_str(), artist(song), url, Some(image), id, length, isrc).map(Some)
}

impl AmazonMusic {
    async fn client(&self, app: &App) -> Result<Option<Client>, String> {
        let mut known = self.client.lock().await;
        if let Some((at, client)) = known.as_ref()
            && js::now_ms() - at < CONFIG_LIFETIME_MS
        {
            return Ok(Some(client.clone()));
        }
        let call = Call::get("https://music.amazon.com/config.json").header("User-Agent", AGENT).http1();
        let reply = app.net.request(&call).await?;
        if reply.status != 200 {
            return Ok(None);
        }
        let config = parsed(reply.body)?;
        if !js::truthy(js::at(&config, "csrf.token")) {
            return Ok(None);
        }
        let real = |name: &str, fallback: &str| {
            text(&config, name).filter(|value| !value.starts_with("000")).unwrap_or(fallback).to_owned()
        };
        let client = Client {
            access_token: text(&config, "accessToken").unwrap_or_default().into(),
            csrf: js::at(&config, "csrf").clone(),
            device: real("deviceId", FALLBACK_DEVICE),
            session: real("sessionId", FALLBACK_SESSION),
        };
        *known = Some((js::now_ms(), client.clone()));
        Ok(Some(client))
    }

    async fn meta(&self, app: &App, id: &str) -> Meta {
        let cell = self.metas.lock().map(|mut metas| {
            let now = js::now_ms();
            if let Some((at, cell)) = metas.get(id)
                && now - at < META_LIFETIME_MS
            {
                return Arc::clone(cell);
            }
            if metas.len() >= META_LIMIT {
                metas.shift_remove_index(0);
            }
            let cell = Arc::new(OnceCell::new());
            metas.insert(id.to_owned(), (now, Arc::clone(&cell)));
            cell
        });
        let cell = cell.unwrap_or_default();
        cell.get_or_init(|| async {
            self.fetch_meta(app, id).await.unwrap_or_else(|reason| {
                log!("warn", "AmazonMusic", "Failed to fetch meta for {id}: {reason}");
                Meta::default()
            })
        })
        .await
        .clone()
    }

    async fn fetch_meta(&self, app: &App, id: &str) -> Result<Meta, String> {
        let Some(client) = self.client(app).await? else { return Ok(Meta::default()) };
        let mut fields = headers(&client, &format!("https://music.amazon.com/tracks/{id}"));
        for name in [
            "x-amzn-referer",
            "x-amzn-affiliate-tags",
            "x-amzn-ref-marker",
            "x-amzn-weblab-id-overrides",
            "x-amzn-video-player-token",
            "x-amzn-has-profile-id",
            "x-amzn-age-band",
        ] {
            fields.insert(name.to_owned(), "".into());
        }
        let body = json!({"id": id, "userHash": r#"{"level":"LIBRARY_MEMBER"}"#, "headers": js::stringify(&fields)});
        let reply = app.net.request(&post("cosmicTrack/displayCatalogTrack", &body)).await?;
        if reply.status != 200 {
            return Ok(Meta::default());
        }
        let data = parsed(reply.body)?;
        let keys: Vec<&String> = data.as_object().into_iter().flat_map(Map::keys).collect();
        log!("debug", "AmazonMusic", "API response keys: {}", js::stringify(&keys));
        let duration = text(&data, "methods.0.template.headerTertiaryText").map_or(0.0, spoken_duration);
        let isrc = find_isrc(&data, 0);
        log!("debug", "AmazonMusic", "Extracted ISRC for {id}: {}", isrc.as_deref().unwrap_or("null"));
        Ok(Meta { duration, isrc })
    }

    async fn page(&self, app: &App, url: &str, wanted: Option<&str>) -> Option<Value> {
        let attempt = async {
            let reply = app.net.request(&Call::get(url).header("User-Agent", BOT_AGENT).http1()).await?;
            match reply.body.as_str() {
                Some(body) if reply.status == 200 => read_page(url, body, wanted),
                _ => Ok(None),
            }
        };
        attempt.await.unwrap_or_else(|reason| {
            log!("debug", "AmazonMusic", "fetchJsonLd failed for {url}: {reason}");
            None
        })
    }

    async fn odesli(&self, app: &App, url: &str, id: &str) -> Value {
        let attempt = async {
            let page = url.split('?').next().filter(|page| !page.is_empty()).unwrap_or(url);
            let call =
                Call::get(format!("https://api.song.link/v1-alpha.1/links?url={}", js::encode_uri_component(page)));
            let reply = app.net.request(&call.http1()).await?;
            let data = parsed(reply.body)?;
            let entities = js::at(&data, "entitiesByUniqueId");
            if reply.status != 200 || !entities.is_object() {
                return Ok(empty());
            }
            let matches = |entity: &&Value| js::at(entity, "id").as_str().is_some_and(|known| known.contains(id));
            let main = text(&data, "entityUniqueId").and_then(|name| entities.get(name));
            let entity = main.filter(matches).or_else(|| entities.as_object()?.values().find(matches));
            let Some(entity) = entity else { return Ok(empty()) };
            let field = |name: &str| js::at(entity, name).as_str();
            let image = entity.get("thumbnailUrl").cloned();
            single_from(
                field("title"),
                field("artistName"),
                url,
                image,
                field("id").unwrap_or_default(),
                0.0,
                text(entity, "isrc"),
            )
        };
        attempt.await.unwrap_or_else(|reason: String| {
            log!("debug", "AmazonMusic", "Odesli fallback failed for {url}: {reason}");
            empty()
        })
    }

    async fn song(&self, app: &App, url: &str, id: &str) -> Loaded {
        let (page, meta) = ahead(self.page(app, url, Some(id)), self.meta(app, id)).await;
        let Some(mut result) = page.filter(|page| js::at(page, "loadType") == "track") else {
            return Ok(self.odesli(app, url, id).await);
        };
        let info = &mut result["data"]["info"];
        if js::at(info, "length") == 0 || js::at(info, "isrc").is_null() {
            let known = js::to_text(js::at(info, "isrc"));
            log!(
                "debug",
                "AmazonMusic",
                "Fetching API meta for {id} (length={}, isrc={known})",
                js::to_text(js::at(info, "length"))
            );
            let meta = meta.await;
            let isrc = meta.isrc.as_deref().unwrap_or("null");
            log!(
                "debug",
                "AmazonMusic",
                "API meta result: duration={}, isrc={isrc}",
                js::number_to_string(meta.duration)
            );
            meta.fill(info);
            result["data"] = track_of(info.take(), json!({}))?;
        }
        Ok(result)
    }

    async fn find(&self, app: &App, query: &str) -> Loaded {
        let Some(client) = self.client(app).await? else { return Ok(empty()) };
        let page = format!(
            "https://music.amazon.com/search/{}?filter=IsLibrary%7Cfalse&sc=none",
            js::encode_uri_component(query)
        );
        let keyword = json!({
            "interface": "Web.TemplatesInterface.v1_0.Touch.SearchTemplateInterface.SearchKeywordClientInformation",
            "keyword": ""
        });
        let body = json!({
            "filter": r#"{"IsLibrary":["false"]}"#,
            "keyword": js::stringify(&keyword),
            "suggestedKeyword": query,
            "userHash": r#"{"level":"LIBRARY_MEMBER"}"#,
            "headers": js::stringify(&headers(&client, &page))
        });
        let call = post("showSearch", &body).header("x-amzn-csrf", js::to_text(js::at(&client.csrf, "token")));
        let reply = app.net.request(&call).await?;
        if reply.status != 200 {
            return Ok(empty());
        }
        let data = parsed(reply.body)?;
        let widgets = js::at(&data, "methods.0.template.widgets").as_array().into_iter().flatten();
        let items = widgets.flat_map(|widget| js::at(widget, "items").as_array().into_iter().flatten());
        let mut found: Vec<Value> = items
            .filter(|item| {
                let square = text(item, "interface").is_some_and(|kind| kind.contains("SquareHorizontalItemElement"));
                js::at(item, "label") == "song" || square
            })
            .filter_map(|item| {
                let id = identifier(text(item, "primaryLink.deeplink")?)?;
                let label = |name: &str| {
                    text(item, name)
                        .or_else(|| js::at(item, name).get("text")?.as_str().filter(|text| !text.is_empty()))
                };
                let author = label("secondaryText").unwrap_or("Unknown Artist");
                let title = label("primaryText").unwrap_or("Unknown Track");
                let uri = format!("https://music.amazon.com/tracks/{id}");
                Some(info(id, author, 0.0, title, &uri, item.get("image").cloned(), None))
            })
            .collect();
        if found.is_empty() {
            return Ok(empty());
        }
        let metas = found.iter().take(5).map(|info| {
            let id = js::to_text(js::at(info, "identifier"));
            async move { self.meta(app, &id).await }
        });
        let metas = join_all(metas).await;
        for (info, meta) in found.iter_mut().zip(metas) {
            meta.fill(info);
        }
        let tracks: Vec<Value> = found.into_iter().map(|info| track_of(info, json!({}))).collect::<Result<_, _>>()?;
        Ok(json!({"loadType": "search", "data": tracks}))
    }
}

impl Meta {
    fn fill(self, info: &mut Value) {
        if self.duration > 0.0 {
            info["length"] = number(self.duration);
        }
        if let Some(isrc) = self.isrc {
            info["isrc"] = isrc.into();
        }
    }
}

fn pattern() -> &'static Regex {
    regex!(r"https?://music\.amazon\.[a-z.]+/(?:.*/)?(track|album|playlist|artist)s?/([a-z0-9]+)"i)
}

fn product_pattern() -> &'static Regex {
    regex!(r"https?://(?:www\.)?amazon\.[a-z.]+/dp/([a-z0-9]+)"i)
}

impl Source for AmazonMusic {
    fn traits(&self) -> Traits {
        Traits {
            search_terms: &["amazonmusic", "azsearch"],
            patterns: vec![pattern().clone(), product_pattern().clone()],
            priority: 100,
            ..Traits::default()
        }
    }

    fn setup<'a>(&'a self, _app: &'a App) -> Task<'a, bool> {
        async { true }.boxed()
    }

    fn search<'a>(&'a self, app: &'a App, query: &'a str, _term: &'a str, _kind: &'a str) -> Task<'a, Loaded> {
        async move { Ok(self.find(app, query).await.unwrap_or_else(|_| empty())) }.boxed()
    }

    fn resolve<'a>(&'a self, app: &'a App, url: &'a str) -> Task<'a, Loaded> {
        async move {
            let (kind, id) = match (pattern().captures(url), product_pattern().captures(url)) {
                (Some(found), _) => (found[1].to_owned(), found[2].to_owned()),
                (None, Some(found)) => (String::from("track"), found[1].to_owned()),
                (None, None) => return Ok(empty()),
            };
            let result = if let Some(asin) = track_asin(url) {
                self.song(app, url, asin).await
            } else {
                match kind.as_str() {
                    "track" => self.song(app, url, &id).await,
                    "album" | "playlist" | "artist" => {
                        match self.page(app, url, None).await.filter(|page| js::at(page, "loadType") == "playlist") {
                            Some(page) => Ok(page),
                            None => Ok(self.odesli(app, url, &id).await),
                        }
                    }
                    _ => Ok(empty()),
                }
            };
            Ok(result.unwrap_or_else(|reason| {
                log!("error", "AmazonMusic", "Resolution failed: {reason}");
                failure(&reason, "fault", None)
            }))
        }
        .boxed()
    }

    fn track_url<'a>(&'a self, app: &'a App, track: &'a TrackInfo, _want: Want) -> Task<'a, Loaded> {
        async move {
            let search = isrc_search(track, &format!("{} {}", track.title, track.author));
            match mirror(app, track, &[search], &Options::default(), Want::default()).await {
                Ok(stream) => Ok(stream),
                Err(Lost::Failed(reason)) => Err(reason),
                Err(_) => Ok(exception("No suitable alternative stream found.", "fault")),
            }
        }
        .boxed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_are_read_in_every_notation() {
        assert_eq!(clock_duration("1:02:03"), 3_723_000.0);
        assert_eq!(clock_duration("a:03"), 0.0);
        assert_eq!(iso_duration("PT1H2M3S"), 3_723_000.0);
        assert_eq!(spoken_duration("1 hour 2 minutes"), 3_720_000.0);
        assert_eq!(spoken_duration("3 MINUTES AND 5 SECONDS"), 185_000.0);
    }

    #[test]
    fn identifiers_come_from_the_link() {
        assert_eq!(identifier("/albums/B1?trackAsin=B2&x=1"), Some("B2"));
        assert_eq!(identifier("/tracks/B3?x=1#y"), Some("B3"));
        assert_eq!(identifier("/tracks/"), None);
    }

    #[test]
    fn collections_in_linked_data_become_playlists() -> Result<(), String> {
        let body = r#"<script type="application/ld+json">{"@type":"Playlist","author":{"name":"Me"},"track":[{"name":"A","url":"https://music.amazon.com/tracks/B1","duration":"PT1M"}]}</script>"#;
        let page = read_page("https://music.amazon.com/playlists/P", body, None)?.unwrap_or_default();
        assert_eq!(js::at(&page, "loadType"), "playlist");
        assert_eq!(js::at(&page, "data.tracks.0.info.identifier"), "B1");
        assert_eq!(js::at(&page, "data.tracks.0.info.length"), 60_000);
        Ok(())
    }
}
