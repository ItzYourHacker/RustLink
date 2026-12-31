use futures_util::FutureExt;
use lazy_regex::{Lazy, Regex, lazy_regex, regex_captures};
use serde_json::{Map, Value, json};
use url::form_urlencoded::Serializer;

use super::{Loaded, Source, Task, Traits, Want, empty, exception, info_of, track_of};
use crate::app::App;
use crate::js;
use crate::log;
use crate::net::Call;
use crate::track::{self, TrackInfo};

static LINK: Lazy<Regex> =
    lazy_regex!(r"^https?://(?:www\.)?(song\.link|album\.link|artist\.link|pods\.link|odesli\.co)/.+"i);
const ORDER: &[&str] = &[
    "spotify",
    "appleMusic",
    "youtubeMusic",
    "youtube",
    "deezer",
    "tidal",
    "amazonMusic",
    "soundcloud",
    "bandcamp",
    "audius",
    "audiomack",
    "pandora",
    "itunes",
    "amazonStore",
    "google",
    "googleStore",
    "napster",
    "yandex",
    "boomplay",
    "anghami",
    "spinrilla",
];
const CACHE_MS: i64 = 6 * 60 * 60 * 1000;
const AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/125.0.0.0 Safari/537.36";

pub struct SongLink {
    key: Option<String>,
    country: String,
    single: bool,
    preferred: Vec<String>,
    any: bool,
    scrape: bool,
    api: bool,
}

pub fn source_of(platform: &str) -> Option<&'static str> {
    Some(match platform {
        "spotify" => "spotify",
        "itunes" | "appleMusic" => "applemusic",
        "youtube" | "youtubeMusic" => "youtube",
        "deezer" => "deezer",
        "tidal" => "tidal",
        "amazonMusic" | "amazonStore" => "amazonmusic",
        "soundcloud" => "soundcloud",
        "bandcamp" => "bandcamp",
        "audius" => "audius",
        "audiomack" => "audiomack",
        "pandora" => "pandora",
        _ => return None,
    })
}

fn put_text(map: &mut Map<String, Value>, name: &str, value: &Value) {
    if let Some(text) = value.as_str().filter(|text| !text.is_empty()) {
        map.insert(name.to_owned(), text.into());
    }
}

fn links_of(payload: &Value) -> Option<&Map<String, Value>> {
    payload["linksByPlatform"].as_object()
}

fn from_page_data(root: &Value, country: &str) -> Option<Value> {
    let props = js::at(root, "props.pageProps");
    let page = props["pageData"].as_object()?;
    let sections = page.get("sections")?.as_array()?;
    let mut links = Map::new();
    let mut country = if country.is_empty() { String::from("US") } else { country.to_owned() };
    for link in sections.iter().filter_map(|section| section["links"].as_array()).flatten() {
        let platform = link["platform"].as_str().filter(|platform| !platform.is_empty());
        let url = link["url"].as_str().filter(|url| !url.is_empty());
        let (Some(platform), Some(url)) = (platform, url) else { continue };
        if link["show"] == false {
            continue;
        }
        let mut entry = Map::from_iter([(String::from("url"), Value::from(url))]);
        put_text(&mut entry, "nativeAppUriMobile", &link["nativeAppUriMobile"]);
        put_text(&mut entry, "nativeAppUriDesktop", &link["nativeAppUriDesktop"]);
        put_text(&mut entry, "entityUniqueId", &link["uniqueId"]);
        links.insert(platform.to_owned(), entry.into());
        if let Some(found) = link["country"].as_str().filter(|found| !found.is_empty()) {
            country = found.to_owned();
        }
    }
    if links.is_empty() {
        return None;
    }
    let mut payload = Map::new();
    put_text(&mut payload, "entityUniqueId", page.get("entityUniqueId").unwrap_or(&Value::Null));
    payload.insert(String::from("userCountry"), country.into());
    let address = [page.get("pageUrl"), props.get("pageUrl")]
        .into_iter()
        .flatten()
        .find(|url| url.as_str().is_some_and(|url| !url.is_empty()));
    put_text(&mut payload, "pageUrl", address.unwrap_or(&Value::Null));
    payload.insert(String::from("linksByPlatform"), links.into());
    Some(payload.into())
}

fn search_payload(root: &Value) -> Option<Value> {
    let mut stack = vec![root];
    let mut visited = 0;
    while visited < 10_000 {
        let Some(current) = stack.pop() else { break };
        visited += 1;
        let Some(object) = current.as_object() else { continue };
        if links_of(current).is_some() && current["entitiesByUniqueId"].is_object() {
            return Some(current.clone());
        }
        for value in object.values() {
            match value {
                Value::Array(items) => stack.extend(items),
                Value::Object(_) => stack.push(value),
                _ => {}
            }
        }
    }
    None
}

fn failed(message: &str) -> Value {
    json!({"loadType": "error", "exception": {"message": message, "severity": "fault"}})
}

fn text<'a>(item: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|key| item[*key].as_str().filter(|value| !value.is_empty()))
}

fn found_track(item: &Value) -> Result<Option<Value>, String> {
    let id = &item["trackId"];
    if !item.is_object() || id.is_null() {
        return Ok(None);
    }
    let kind = item["kind"].as_str().or_else(|| item["wrapperType"].as_str());
    let wrapper = item["wrapperType"].as_str().unwrap_or_default();
    let song = kind == Some("song");
    let episode = kind == Some("podcast-episode") || wrapper == "podcastEpisode";
    let podcast = kind == Some("podcast") || wrapper == "track";
    if !song && !episode && !podcast {
        return Ok(None);
    }
    let feed = item["feedUrl"].as_str();
    let uri = episode
        .then(|| text(item, &["episodeUrl", "previewUrl"]))
        .flatten()
        .or_else(|| feed.filter(|feed| podcast && !feed.is_empty()))
        .or_else(|| text(item, &["trackViewUrl", "collectionViewUrl"]));
    let Some(uri) = uri else { return Ok(None) };
    let info = json!({
        "identifier": js::to_text(id),
        "isSeekable": true,
        "author": text(item, &["artistName", "collectionArtistName", "artistViewUrl"]).unwrap_or("Unknown Artist"),
        "length": track::number(item["trackTimeMillis"].as_f64().unwrap_or_default()),
        "isStream": false,
        "position": 0,
        "title": text(item, &["trackName", "collectionName"]).unwrap_or("Unknown Title"),
        "uri": uri,
        "artworkUrl": text(item, &["artworkUrl600", "artworkUrl100", "artworkUrl60"]),
        "isrc": text(item, &["isrc"]),
        "sourceName": "songlink"
    });
    let kind = kind.filter(|kind| !kind.is_empty()).or(Some(wrapper).filter(|wrapper| !wrapper.is_empty()));
    let plugin = json!({"kind": kind.unwrap_or("track"), "feedUrl": feed.filter(|feed| !feed.is_empty())});
    track_of(info, plugin).map(Some)
}

impl SongLink {
    pub fn new(config: &Value) -> Self {
        let flag = |name: &str| config[name].as_bool().unwrap_or(true);
        let listed = config["preferredPlatforms"]
            .as_array()
            .map(|list| list.iter().filter_map(Value::as_str).map(str::to_owned).collect::<Vec<_>>());
        Self {
            key: config["apiKey"].as_str().filter(|key| !key.is_empty()).map(str::to_owned),
            country: config["userCountry"].as_str().unwrap_or("US").to_owned(),
            single: flag("songIfSingle"),
            preferred: listed.unwrap_or_else(|| ORDER.iter().map(|name| (*name).to_owned()).collect()),
            any: flag("fallbackToAny"),
            scrape: flag("useScrapeFallback"),
            api: flag("useApi"),
        }
    }

    fn api_url(&self, url: &str) -> String {
        let mut query = Serializer::new(String::new());
        query.append_pair("url", url);
        if !self.country.is_empty() {
            query.append_pair("userCountry", &self.country);
        }
        if self.single {
            query.append_pair("songIfSingle", "true");
        }
        if let Some(key) = &self.key {
            query.append_pair("key", key);
        }
        format!("https://api.song.link/v1-alpha.1/links?{}", query.finish())
    }

    async fn asked_api(&self, app: &App, url: &str) -> Result<Option<Value>, String> {
        let url = self.api_url(url);
        let reply = app.net.request(&Call::get(url).http1()).await?;
        Ok((reply.status == 200 && links_of(&reply.body).is_some()).then_some(reply.body))
    }

    async fn scraped(&self, app: &App, url: &str) -> Result<Option<Value>, String> {
        let reply = app.net.request(&Call::get(url).header("User-Agent", AGENT).http1()).await?;
        if reply.status != 200 {
            return Ok(None);
        }
        let Some((_, data)) =
            regex_captures!(r#"<script[^>]*id="__NEXT_DATA__"[^>]*>([\s\S]*?)</script>"#i, reply.text())
        else {
            return Ok(None);
        };
        let root: Value = serde_json::from_str(data).map_err(|error| error.to_string())?;
        let payload = from_page_data(&root, &self.country).or_else(|| search_payload(&root));
        Ok(payload.filter(|payload| links_of(payload).is_some()))
    }

    pub async fn data(&self, app: &App, url: &str) -> Option<Value> {
        if self.api {
            match self.asked_api(app, url).await {
                Ok(Some(payload)) => return Some(payload),
                Ok(None) => {}
                Err(reason) => log!("debug", "SongLink", "API failed: {reason}"),
            }
        }
        if !self.scrape {
            return None;
        }
        self.scraped(app, url).await.unwrap_or_else(|reason| {
            log!("debug", "SongLink", "HTML scrape failed: {reason}");
            None
        })
    }

    pub fn order<'a>(&'a self, links: &'a Map<String, Value>) -> Vec<&'a str> {
        let base: Vec<&str> = if self.preferred.is_empty() {
            ORDER.to_vec()
        } else {
            self.preferred.iter().map(String::as_str).collect()
        };
        let extra = self.any.then(|| links.keys().map(String::as_str)).into_iter().flatten();
        let mut ordered: Vec<&str> = Vec::new();
        for platform in base.into_iter().filter(|platform| links.contains_key(*platform)).chain(extra) {
            if !ordered.contains(&platform) {
                ordered.push(platform);
            }
        }
        ordered
    }

    async fn load(&self, app: &App, url: &str) -> Loaded {
        let key = format!("songlink:{url}");
        if let Some(cached) = app.track_cache.get(&key) {
            return Ok(cached);
        }
        let data = self.data(app, url).await.unwrap_or_default();
        let Some(links) = links_of(&data).filter(|links| !links.is_empty()) else { return Ok(empty()) };
        let mut shared = Map::new();
        put_text(&mut shared, "pageUrl", &data["pageUrl"]);
        put_text(&mut shared, "entityUniqueId", &data["entityUniqueId"]);
        put_text(&mut shared, "userCountry", &data["userCountry"]);
        shared.insert(String::from("linksByPlatform"), Value::Object(links.clone()));
        for platform in self.order(links) {
            let link = links[platform]["url"].as_str().filter(|link| !link.is_empty());
            let (Some(link), Some(source)) = (link, source_of(platform)) else { continue };
            let enabled = js::truthy(js::at(app.setting("sources").get(source).unwrap_or(&Value::Null), "enabled"));
            if !enabled || !app.sources.has(app, source).await {
                continue;
            }
            let mut result = match app.sources.resolve(app, link).await {
                Ok(result) => result,
                Err(reason) => {
                    log!("debug", "SongLink", "Failed to resolve {platform} link: {reason}");
                    continue;
                }
            };
            let kind = result["loadType"].as_str().unwrap_or_default().to_owned();
            if matches!(kind.as_str(), "" | "empty" | "error") {
                continue;
            }
            let decorated = match kind.as_str() {
                "track" => {
                    let mut extra = shared.clone();
                    extra.insert(String::from("selectedPlatform"), platform.into());
                    extra.insert(String::from("selectedUrl"), link.into());
                    Some(("songlink", Value::Object(extra)))
                }
                "playlist" => Some(("songlinkUrl", link.into())),
                _ => None,
            };
            if let Some((name, value)) = decorated
                && let Some(data) = result.get_mut("data").and_then(Value::as_object_mut)
            {
                let mut plugin = data.get("pluginInfo").and_then(Value::as_object).cloned().unwrap_or_default();
                plugin.insert(name.to_owned(), value);
                data.insert(String::from("pluginInfo"), plugin.into());
            }
            app.track_cache.set(&key, result.clone(), CACHE_MS);
            return Ok(result);
        }
        Ok(failed("No supported platform links found for this Song.link URL."))
    }

    async fn find(&self, app: &App, query: &str) -> Loaded {
        let limit = app.setting("search.maxResults").as_f64().unwrap_or(10.0);
        let country = if self.country.is_empty() { "US" } else { &self.country };
        let query = Serializer::new(String::new())
            .append_pair("term", query)
            .append_pair("country", country)
            .append_pair("entity", "song,album,podcast,podcastEpisode")
            .append_pair("limit", &js::number_to_string(limit))
            .append_pair("callback", "__jp33")
            .finish();
        let url = format!("https://itunes.apple.com/search?{query}");
        let reply = app.net.request(&Call::get(url).http1()).await?;
        if reply.status != 200 {
            return Ok(empty());
        }
        let payload = match reply.body.as_str() {
            Some(text) => text
                .split_once('(')
                .and_then(|(_, rest)| rest.rsplit_once(')'))
                .and_then(|(json, _)| serde_json::from_str::<Value>(json).ok())
                .unwrap_or_default(),
            None => reply.body,
        };
        let items = payload["results"].as_array().into_iter().flatten();
        let tracks = items.filter_map(|item| found_track(item).transpose()).collect::<Result<Vec<_>, _>>()?;
        Ok(if tracks.is_empty() { empty() } else { json!({"loadType": "search", "data": tracks}) })
    }

    async fn stream(&self, app: &App, track: &TrackInfo) -> Loaded {
        let Some(uri) = track.uri.as_deref().filter(|uri| !uri.is_empty()) else {
            return Ok(exception("Missing track URL.", "common"));
        };
        let resolved = app.sources.resolve(app, uri).await?;
        let data = &resolved["data"];
        let info = &data["info"];
        let complete = ["identifier", "title", "author", "uri", "sourceName"].iter().all(|k| info[*k].is_string())
            && info["length"].is_number();
        if resolved["loadType"] != "track" || !complete {
            return Ok(exception("Resolved URL did not return a playable track.", "common"));
        }
        let stream = app.sources.track_url(app, &info_of(info), Want::default(), false).await?;
        let mut result = Map::from_iter([(String::from("newTrack"), data.clone())]);
        if let Value::Object(stream) = stream {
            result.extend(stream);
        }
        Ok(Value::Object(result))
    }
}

impl Source for SongLink {
    fn as_songlink(&self) -> Option<&SongLink> {
        Some(self)
    }

    fn traits(&self) -> Traits {
        Traits { search_terms: &["slsearch"], patterns: vec![Regex::clone(&LINK)], priority: 95, ..Traits::default() }
    }

    fn setup<'a>(&'a self, _app: &'a App) -> Task<'a, bool> {
        async { true }.boxed()
    }

    fn search<'a>(&'a self, app: &'a App, query: &'a str, _term: &'a str, _kind: &'a str) -> Task<'a, Loaded> {
        async move {
            self.find(app, query).await.or_else(|reason| {
                log!("error", "SongLink", "Search failed: {reason}");
                Ok(failed(&reason))
            })
        }
        .boxed()
    }

    fn resolve<'a>(&'a self, app: &'a App, url: &'a str) -> Task<'a, Loaded> {
        async move {
            self.load(app, url).await.or_else(|reason| {
                log!("error", "SongLink", "Resolution failed: {reason}");
                Ok(failed(&reason))
            })
        }
        .boxed()
    }

    fn track_url<'a>(&'a self, app: &'a App, track: &'a TrackInfo, _want: Want) -> Task<'a, Loaded> {
        async move { self.stream(app, track).await.or_else(|reason| Ok(exception(&reason, "fault"))) }.boxed()
    }
}
