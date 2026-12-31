use std::sync::RwLock;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use bytes::Bytes;
use futures_util::{FutureExt, StreamExt, stream};
use http::Method;
use lazy_regex::{Regex, regex, regex_captures};
use serde_json::{Map, Value, json};
use tokio::sync::Mutex;

use super::{Loaded, Lost, Source, Task, Traits, Want, ahead, bare_search, empty, exception, failure, isrc_search};
use super::{mirror, spotify_auth, track_of};
use crate::app::App;
use crate::js;
use crate::log;
use crate::matching::Options;
use crate::net::{Call, Payload, parse_json};
use crate::track::TrackInfo;

const API: &str = "https://api.spotify.com/v1";
const CLIENT_API: &str = "https://spclient.wg.spotify.com";
const PATHFINDER: &str = "https://api-partner.spotify.com/pathfinder/v2/query";
const MARGIN_MS: i64 = 300_000;
const HOUR_MS: i64 = 3_600_000;
const MIN_LIFETIME_MS: i64 = 60_000;
const UPKEEP: Duration = Duration::from_secs(30);
const PARALLEL_PAGES: usize = 4;

struct Query {
    name: &'static str,
    hash: &'static str,
}

const TRACK: Query =
    Query { name: "getTrack", hash: "612585ae06ba435ad26369870deaae23b5c8800a256cd8a57e08eddc25a37294" };
const ALBUM: Query =
    Query { name: "getAlbum", hash: "b9bfabef66ed756e5e13f68a942deb60bd4125ec1f1be8cc42769dc0259b4b10" };
const PLAYLIST: Query =
    Query { name: "fetchPlaylist", hash: "e4b2953f160e58e38ac025d79b5a9b3aceee5c4c716598e9830bfceb69faff5f" };
const ARTIST: Query =
    Query { name: "queryArtistOverview", hash: "ae0e2958a4ab645b35ca19ac04d0495ae12d9c5d7b7286217674801a9aab281a" };
const RECOMMENDATIONS: Query = Query {
    name: "internalLinkRecommenderTrack",
    hash: "c77098ee9d6ee8ad3eb844938722db60570d040b49f41f5ec6e7be9160a7c86b",
};
const SEARCH: Query =
    Query { name: "searchDesktop", hash: "db61238974d27839a136c9dc02bfdbe3fab7635f21cf85976ebff9a1ee281345" };

#[derive(Clone, Copy, PartialEq)]
enum Tier {
    Official,
    Anonymous,
    Mobile,
}

impl Tier {
    const ALL: [Self; 3] = [Self::Official, Self::Anonymous, Self::Mobile];

    fn label(self) -> &'static str {
        match self {
            Self::Official => "official",
            Self::Anonymous => "anonymous",
            Self::Mobile => "mobile",
        }
    }

    fn stored_as(self) -> &'static str {
        match self {
            Self::Official => "spotify_access_token",
            Self::Anonymous => "spotify_anonymous_token",
            Self::Mobile => "spotify_mobile_token",
        }
    }

    fn next(self) -> Option<Self> {
        match self {
            Self::Official => Some(Self::Anonymous),
            Self::Anonymous => Some(Self::Mobile),
            Self::Mobile => None,
        }
    }
}

#[derive(Clone, Default)]
struct Token {
    value: Option<String>,
    expires_at: Option<i64>,
    refresh_at: Option<i64>,
}

#[derive(Default)]
struct Slot {
    token: RwLock<Token>,
    refreshing: Mutex<bool>,
}

pub struct Spotify {
    client_id: String,
    client_secret: String,
    sp_dc: Option<String>,
    external_auth: Option<String>,
    market: String,
    allow_explicit: bool,
    allow_local: bool,
    canvas: bool,
    slots: [Slot; 3],
}

struct Pages<'a> {
    query: &'a Query,
    variables: Value,
    root: &'static str,
    content: &'static str,
    size: usize,
}

fn text<'a>(value: &'a Value, path: &str) -> Option<&'a str> {
    js::at(value, path).as_str().filter(|text| !text.is_empty())
}

fn list<'a>(value: &'a Value, path: &str) -> &'a [Value] {
    js::at(value, path).as_array().map_or(&[], Vec::as_slice)
}

fn first_text(value: &Value, paths: &[&str]) -> Option<String> {
    paths.iter().find_map(|path| text(value, path)).map(str::to_owned)
}

fn first_filled(value: &Value, paths: &[&str]) -> Value {
    paths.iter().map(|path| js::at(value, path)).find(|value| js::truthy(value)).cloned().unwrap_or(json!(0))
}

fn joined<'a>(names: impl Iterator<Item = &'a str>) -> String {
    names.collect::<Vec<_>>().join(", ")
}

fn last_part(uri: &str) -> &str {
    uri.rsplit(':').next().unwrap_or_default()
}

fn author(item: &Value) -> String {
    let name = |artist: &'_ Value| first_text(artist, &["profile.name", "name"]).unwrap_or_default();
    let known = |names: String| if names.is_empty() { String::from("Unknown") } else { names };
    if let Some(artists) = js::at(item, "artists.items").as_array() {
        return known(artists.iter().map(name).collect::<Vec<_>>().join(", "));
    }
    let first = js::at(item, "firstArtist.items.0");
    if js::truthy(first) {
        let everyone = std::iter::once(first).chain(list(item, "otherArtists.items"));
        return known(joined(everyone.filter_map(|artist| text(artist, "profile.name"))));
    }
    js::at(item, "artists").as_array().map_or_else(
        || String::from("Unknown"),
        |artists| joined(artists.iter().map(|artist| text(artist, "name").unwrap_or_default())),
    )
}

fn is_local(item: &Value) -> bool {
    js::at(item, "is_local") == true || text(item, "uri").is_some_and(|uri| uri.starts_with("spotify:local:"))
}

fn song_info(
    id: &str,
    author: &str,
    length: Value,
    title: &Value,
    uri: &str,
    artwork: Option<String>,
    isrc: Option<&str>,
) -> Value {
    json!({
        "identifier": id,
        "isSeekable": true,
        "author": author,
        "length": length,
        "isStream": false,
        "position": 0,
        "title": title,
        "uri": uri,
        "artworkUrl": artwork,
        "isrc": isrc,
        "sourceName": "spotify"
    })
}

fn web_track(item: &Value, artwork: Option<&str>) -> Option<Value> {
    let uri = text(item, "uri")?;
    if is_local(item) {
        return None;
    }
    let id = last_part(uri);
    let explicit = js::at(item, "contentRating.label") == "EXPLICIT" || js::at(item, "explicit") == true;
    let artwork = artwork
        .map(str::to_owned)
        .or_else(|| first_text(item, &["albumOfTrack.coverArt.sources.0.url", "album.images.0.url"]));
    let length = first_filled(item, &["duration.totalMilliseconds", "trackDuration.totalMilliseconds"]);
    let link = format!("https://open.spotify.com/track/{id}?explicit={explicit}");
    let isrc = text(item, "externalIds.isrc");
    track_of(song_info(id, &author(item), length, js::at(item, "name"), &link, artwork, isrc), json!({})).ok()
}

fn official_track(item: &Value, artwork: Option<&str>) -> Option<Value> {
    let id = text(item, "id")?;
    if is_local(item) {
        return None;
    }
    let names = joined(list(item, "artists").iter().map(|artist| text(artist, "name").unwrap_or_default()));
    let names = if names.is_empty() { "Unknown" } else { &names };
    let artwork = artwork.map(str::to_owned).or_else(|| first_text(item, &["album.images.0.url"]));
    let page = js::to_text(js::at(item, "external_urls.spotify"));
    let link = format!("{page}?explicit={}", js::at(item, "explicit") == true);
    let isrc = text(item, "external_ids.isrc");
    let length = js::at(item, "duration_ms").clone();
    track_of(song_info(id, names, length, js::at(item, "name"), &link, artwork, isrc), json!({})).ok()
}

fn collection(
    id: &str,
    kind: &str,
    title: &Value,
    author: &str,
    link: String,
    artwork: Option<String>,
    seekable: bool,
) -> Option<Value> {
    let info = json!({
        "title": title,
        "author": author,
        "length": 0,
        "identifier": id,
        "isSeekable": seekable,
        "isStream": false,
        "uri": link,
        "artworkUrl": artwork,
        "isrc": null,
        "sourceName": "spotify",
        "position": 0
    });
    track_of(info, json!({"type": kind})).ok()
}

fn web_results(data: &Value, kind: &str) -> Vec<Value> {
    let build = |item: &Value| {
        let item = js::at(item, "data");
        let id = last_part(js::at(item, "uri").as_str()?);
        let link = format!("https://open.spotify.com/{kind}/{id}");
        match kind {
            "album" => {
                let artists =
                    list(item, "artists.items").iter().map(|artist| text(artist, "profile.name").unwrap_or_default());
                let artwork = first_text(item, &["coverArt.sources.0.url"]);
                collection(id, kind, js::at(item, "name"), &joined(artists), link, artwork, true)
            }
            "playlist" => {
                let owner = text(item, "ownerV2.data.name").unwrap_or("Unknown");
                let artwork = first_text(item, &["images.items.0.sources.0.url"]);
                collection(id, kind, js::at(item, "name"), owner, link, artwork, false)
            }
            _ => {
                let artwork = first_text(item, &["visuals.avatarImage.sources.0.url"]);
                collection(id, kind, js::at(item, "profile.name"), "Spotify", link, artwork, false)
            }
        }
    };
    let path = match kind {
        "track" => {
            let items = list(data, "searchV2.tracksV2.items").iter();
            return items.filter_map(|item| web_track(js::at(item, "item.data"), None)).collect();
        }
        "album" => "searchV2.albumsV2.items",
        "playlist" => "searchV2.playlists.items",
        "artist" => "searchV2.artists.items",
        _ => return Vec::new(),
    };
    list(data, path).iter().filter_map(build).collect()
}

fn official_results(data: &Value, kind: &str) -> Vec<Value> {
    let items = data.get(format!("{kind}s")).map_or(&[][..], |page| list(page, "items"));
    let build = |item: &Value| {
        if kind == "track" {
            return official_track(item, None);
        }
        let id = text(item, "id")?;
        let names = joined(list(item, "artists").iter().map(|artist| text(artist, "name").unwrap_or_default()));
        let author = match kind {
            "artist" => "Spotify",
            _ if !names.is_empty() => &names,
            _ => text(item, "owner.display_name").unwrap_or("Unknown"),
        };
        let link = text(item, "external_urls.spotify")
            .map_or_else(|| format!("https://open.spotify.com/{kind}/{id}"), str::to_owned);
        let artwork = first_text(item, &["images.0.url"]);
        collection(id, kind, js::at(item, "name"), author, link, artwork, kind != "artist")
    };
    items.iter().filter_map(build).collect()
}

fn playlist(name: &str, tracks: Vec<Value>, plugin: Value) -> Value {
    json!({
        "loadType": "playlist",
        "data": {"info": {"name": name, "selectedTrack": 0}, "tracks": tracks, "pluginInfo": plugin}
    })
}

fn widest(sources: &[Value], widths: &[&str]) -> Value {
    let width = |source: &Value| widths.iter().find_map(|name| js::at(source, name).as_f64()).unwrap_or_default();
    let largest = sources.iter().rev().max_by(|a, b| width(a).total_cmp(&width(b)));
    largest.map(|source| js::at(source, "url").clone()).unwrap_or_default()
}

fn releases(popular: &[Value], groups: [&[Value]; 2]) -> Vec<Value> {
    let unwrapped = groups
        .into_iter()
        .flatten()
        .map(|item| Some(js::at(item, "releases.items.0")).filter(|release| !release.is_null()).unwrap_or(item));
    let mut seen = std::collections::HashSet::new();
    popular
        .iter()
        .chain(unwrapped)
        .filter(|release| text(release, "id").is_some_and(|id| seen.insert(id)))
        .map(|release| {
            let kind = js::at(release, "type").as_str().unwrap_or("album").to_lowercase();
            json!({
                "id": js::at(release, "id"),
                "name": js::at(release, "name").as_str().unwrap_or_default(),
                "type": kind,
                "year": js::at(release, "date.year"),
                "artworkUrl": widest(list(release, "coverArt.sources"), &["width"]),
                "trackCount": js::at(release, "tracks.totalCount")
            })
        })
        .collect()
}

fn renamed(item: &Value, fields: &[(&str, &str)]) -> Value {
    fields.iter().map(|(name, path)| ((*name).to_owned(), js::at(item, path).clone())).collect::<Map<_, _>>().into()
}

fn profile(artist: &Value) -> Value {
    let picture = |path: &str| widest(list(artist, path), &["width", "maxWidth"]);
    let related = list(artist, "relatedContent.relatedArtists.items").iter();
    let related =
        related.filter(|item| js::truthy(js::at(item, "id")) && js::truthy(js::at(item, "profile.name"))).map(|item| {
            json!({
                "id": js::at(item, "id"),
                "name": js::at(item, "profile.name"),
                "avatarUrl": widest(list(item, "visuals.avatarImage.sources"), &["width", "maxWidth"])
            })
        });
    let cities = list(artist, "stats.topCities.items").iter();
    let cities = cities
        .map(|item| renamed(item, &[("city", "city"), ("country", "country"), ("listeners", "numberOfListeners")]));
    let links = list(artist, "profile.externalLinks.items").iter();
    let links = links.map(|item| renamed(item, &[("name", "name"), ("url", "url")]));
    let concerts = list(artist, "goods.concerts.items").iter();
    let concerts = concerts
        .map(|item| js::at(item, "data"))
        .filter(|item| js::truthy(js::at(item, "startDateIsoString")))
        .map(|item| {
            let mut concert = renamed(
                item,
                &[
                    ("title", "title"),
                    ("city", "location.city"),
                    ("venue", "location.name"),
                    ("startsAt", "startDateIsoString"),
                ],
            );
            concert["festival"] = (js::at(item, "festival") == true).into();
            concert
        });
    json!({
        "verified": js::at(artist, "onPlatformReputationTrait.verification.isVerified") == true,
        "monthlyListeners": js::at(artist, "stats.monthlyListeners"),
        "followers": js::at(artist, "stats.followers"),
        "worldRank": js::at(artist, "stats.worldRank"),
        "biography": js::at(artist, "profile.biography.text"),
        "avatarUrl": picture("visuals.avatarImage.sources"),
        "headerUrl": picture("headerImage.data.sources"),
        "topCities": cities.collect::<Vec<_>>(),
        "relatedArtists": related.collect::<Vec<_>>(),
        "appearsOn": releases(&[], [list(artist, "relatedContent.appearsOn.items"), &[]]),
        "links": links.collect::<Vec<_>>(),
        "concerts": concerts.collect::<Vec<_>>()
    })
}

fn hex_id(id: &str) -> String {
    const ALPHABET: &str = "0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
    let digits = id.chars().filter_map(|c| ALPHABET.find(c));
    format!("{:032x}", digits.fold(0_u128, |total, digit| total.wrapping_mul(62).wrapping_add(digit as u128)))
}

fn after_version(next: &Value) -> Option<String> {
    next.as_str()?.split("/v1").nth(1).filter(|path| !path.is_empty()).map(str::to_owned)
}

fn set_isrc(track: &mut Value, isrc: &str) -> Result<(), String> {
    let mut info = track["info"].take();
    info["isrc"] = isrc.into();
    *track = track_of(info, track["pluginInfo"].take())?;
    Ok(())
}

fn fields(mut data: &[u8]) -> Vec<(u64, &[u8])> {
    fn varint(data: &mut &[u8]) -> Option<u64> {
        let mut value = 0_u64;
        for shift in (0..64).step_by(7) {
            let (byte, rest) = data.split_first()?;
            *data = rest;
            value |= u64::from(byte & 127) << shift;
            if byte & 128 == 0 {
                return Some(value);
            }
        }
        None
    }
    fn next<'a>(data: &mut &'a [u8]) -> Option<(u64, &'a [u8])> {
        let key = varint(data)?;
        let length = match key & 7 {
            0 => {
                varint(data)?;
                0
            }
            1 => 8,
            2 => varint(data)? as usize,
            5 => 4,
            _ => return None,
        };
        let (value, rest) = data.split_at(length.min(data.len()));
        *data = rest;
        Some((if key & 7 == 2 { key >> 3 } else { 0 }, value))
    }
    std::iter::from_fn(|| next(&mut data)).collect()
}

fn named_fields(data: &[u8], names: &[(u64, &str)]) -> Value {
    let found = fields(data);
    let value = |number: u64| {
        let bytes = found.iter().rev().find(|(field, _)| *field == number).map_or(&[][..], |(_, bytes)| bytes);
        String::from_utf8_lossy(bytes).into_owned()
    };
    names.iter().map(|(number, name)| ((*name).to_owned(), value(*number).into())).collect::<Map<_, _>>().into()
}

fn first_canvas(data: &[u8]) -> Option<Value> {
    let (_, canvas) = fields(data).into_iter().find(|(field, _)| *field == 1)?;
    let mut decoded =
        named_fields(canvas, &[(1, "id"), (2, "canvasUrl"), (5, "trackUri"), (6, "artist"), (11, "canvasUri")]);
    let artist = fields(canvas).into_iter().rev().find(|(field, _)| *field == 6).map_or(&[][..], |(_, bytes)| bytes);
    decoded["artist"] = named_fields(artist, &[(1, "artistUri"), (2, "artistName"), (3, "artistImgUrl")]);
    Some(decoded)
}

impl Spotify {
    pub fn new(config: &Value) -> Self {
        let owned = |name: &str| text(config, name).map(str::to_owned);
        Self {
            client_id: owned("clientId").unwrap_or_default(),
            client_secret: owned("clientSecret").unwrap_or_default(),
            sp_dc: owned("sp_dc"),
            external_auth: owned("externalAuthUrl"),
            market: owned("market").unwrap_or_else(|| String::from("US")),
            allow_explicit: js::at(config, "allowExplicit").as_bool().unwrap_or(true),
            allow_local: js::truthy(js::at(config, "allowLocalFiles")),
            canvas: js::at(config, "fetchCanvas") != false,
            slots: Default::default(),
        }
    }

    fn slot(&self, tier: Tier) -> &Slot {
        let [official, anonymous, mobile] = &self.slots;
        match tier {
            Tier::Official => official,
            Tier::Anonymous => anonymous,
            Tier::Mobile => mobile,
        }
    }

    fn stored(&self, tier: Tier) -> Token {
        self.slot(tier).token.read().map(|token| token.clone()).unwrap_or_default()
    }

    fn token(&self, tier: Tier) -> Option<String> {
        self.stored(tier).value
    }

    fn change(&self, tier: Tier, change: impl FnOnce(&mut Token)) {
        if let Ok(mut token) = self.slot(tier).token.write() {
            change(&mut token);
        }
    }

    fn keep(&self, app: &App, tier: Tier, value: &str, lifetime: i64) {
        let expires_at = js::now_ms() + lifetime;
        self.change(tier, |token| {
            *token = Token {
                value: Some(value.to_owned()),
                expires_at: Some(expires_at),
                refresh_at: (lifetime > MARGIN_MS).then_some(expires_at - MARGIN_MS),
            };
        });
        app.credentials.set(tier.stored_as(), value.into(), lifetime);
    }

    fn uses_web(&self) -> bool {
        self.token(Tier::Anonymous).is_some() || self.sp_dc.is_some()
    }

    async fn ensure(&self, app: &App, tier: Tier) -> bool {
        let token = self.stored(tier);
        if token.value.is_some() && token.expires_at.is_some_and(|at| js::now_ms() < at - MARGIN_MS) {
            return true;
        }
        self.renew(app, tier).await
    }

    async fn renew(&self, app: &App, tier: Tier) -> bool {
        let refreshing = &self.slot(tier).refreshing;
        match refreshing.try_lock() {
            Ok(mut result) => {
                *result = self.refresh(app, tier).await.unwrap_or_else(|reason| {
                    log!("error", "Spotify", "Exception during {} refresh: {reason}", tier.label());
                    false
                });
                *result
            }
            Err(_) => *refreshing.lock().await,
        }
    }

    async fn refresh(&self, app: &App, tier: Tier) -> Result<bool, String> {
        if tier == Tier::Official {
            if self.client_id.is_empty() || self.client_secret.is_empty() {
                return Ok(false);
            }
            let key = STANDARD.encode(format!("{}:{}", self.client_id, self.client_secret));
            let call = Call {
                payload: Payload::Text(String::from("grant_type=client_credentials")),
                ..Call::new(Method::POST, "https://accounts.spotify.com/api/token")
            };
            let call = call
                .header("Authorization", format!("Basic {key}"))
                .header("Content-Type", "application/x-www-form-urlencoded")
                .plain()
                .http1();
            let reply = app.net.request(&call).await?;
            let Some(token) = text(&reply.body, "access_token").filter(|_| reply.status == 200) else {
                return Ok(false);
            };
            let seconds = js::at(&reply.body, "expires_in").as_i64().filter(|seconds| *seconds != 0).unwrap_or(3600);
            self.keep(app, tier, token, seconds * 1000);
            return Ok(true);
        }
        let (cookie, product) =
            if tier == Tier::Mobile { (self.sp_dc.as_deref(), "mobile-web-player") } else { (None, "web-player") };
        match spotify_auth::token(app, cookie, product).await {
            Ok(data) if self.keep_web(app, tier, &data) => return Ok(true),
            Ok(_) => {}
            Err(reason) => log!("debug", "Spotify", "{} token request failed: {reason}", tier.label()),
        }
        let Some(url) = &self.external_auth else { return Ok(false) };
        match app.net.request(&Call::get(url).http1()).await {
            Ok(reply) => Ok(reply.status == 200 && self.keep_web(app, Tier::Anonymous, &reply.body)),
            Err(reason) => {
                log!("debug", "Spotify", "External auth refresh failed: {reason}");
                Ok(false)
            }
        }
    }

    fn keep_web(&self, app: &App, tier: Tier, data: &Value) -> bool {
        let Some(token) = text(data, "accessToken") else { return false };
        let until = js::at(data, "accessTokenExpirationTimestampMs").as_i64().filter(|until| *until != 0);
        let lifetime = until.map_or(HOUR_MS, |until| until - js::now_ms());
        self.keep(app, tier, token, lifetime.max(MIN_LIFETIME_MS));
        true
    }

    async fn api(&self, app: &App, path: &str, mut tier: Tier, body: Option<&Value>) -> Option<Value> {
        let url = if path.starts_with("http") { path.to_owned() } else { format!("{API}{path}") };
        let own_api = path.contains("pathfinder") || path.contains("spclient");
        let mut retry = 0;
        loop {
            let ready = self.ensure(app, tier).await;
            let Some(token) = self.token(tier).filter(|_| ready) else {
                tier = tier.next().filter(|_| retry < 3)?;
                retry += 1;
                continue;
            };
            let mut call = Call::get(url.as_str())
                .header("Authorization", format!("Bearer {token}"))
                .header("Accept", "application/json")
                .http1();
            if let Some(body) = body {
                call.method = Method::POST;
                call.payload = Payload::Json(body.clone());
                call = call.header("Content-Type", "application/json; charset=utf-8").plain();
            }
            if tier != Tier::Official {
                call = call
                    .header("Accept-Language", "pt-BR,pt;q=0.9,en-US;q=0.8,en;q=0.7")
                    .header("App-Platform", "WebPlayer")
                    .header("Spotify-App-Version", "1.2.87.221.ge160d899")
                    .header("Referer", "https://open.spotify.com/");
            }
            let reply = match app.net.request(&call).await {
                Ok(reply) => reply,
                Err(reason) => {
                    log!("error", "Spotify", "API Request failed for {path}: {reason}");
                    return None;
                }
            };
            match reply.status {
                200 | 201 => return Some(reply.body),
                429 if retry >= 3 => return None,
                429 => match tier.next() {
                    Some(next) => tier = next,
                    None => {
                        let wait = js::parse_int(reply.header("retry-after").unwrap_or("5")).unwrap_or_default().max(0);
                        log!("warn", "Spotify", "Rate limited on {path}. Waiting {wait}s (retry {}/3)...", retry + 1);
                        tokio::time::sleep(Duration::from_secs(wait.unsigned_abs())).await;
                    }
                },
                401 | 403 => {
                    self.change(tier, |token| token.expires_at = Some(0));
                    if retry >= 3 {
                        return None;
                    }
                    tier = tier.next().unwrap_or(tier);
                }
                _ => tier = tier.next().filter(|_| retry < 1 && !own_api)?,
            }
            retry += 1;
        }
    }

    async fn web(&self, app: &App, query: &Query, variables: Value, partial: bool) -> Option<Value> {
        let body = json!({
            "variables": variables,
            "operationName": query.name,
            "extensions": {"persistedQuery": {"version": 1, "sha256Hash": query.hash}}
        });
        let mut reply = self.api(app, PATHFINDER, Tier::Anonymous, Some(&body)).await?;
        let data = reply.get_mut("data").map(Value::take).unwrap_or_default();
        let errors = js::at(&reply, "errors");
        if js::truthy(errors) {
            let errors = js::stringify(errors);
            if !partial || data.is_null() {
                log!("error", "Spotify", "Pathfinder error in {}: {errors}", query.name);
                return None;
            }
            log!("warn", "Spotify", "Pathfinder error in {} (partial data used): {errors}", query.name);
        }
        Some(data).filter(js::truthy)
    }

    pub async fn official_track(&self, app: &App, id: &str) -> Option<Value> {
        if !self.ensure(app, Tier::Official).await {
            return None;
        }
        self.api(app, &format!("/tracks/{id}"), Tier::Official, None).await
    }

    async fn metadata(&self, app: &App, id: &str) -> Value {
        let url = format!("{CLIENT_API}/metadata/4/track/{}?market=from_token", hex_id(id));
        let Some(body) = self.api(app, &url, Tier::Mobile, None).await else { return Value::Null };
        let Some(raw) = body.as_str() else { return body };
        parse_json(raw).unwrap_or_else(|_| match regex_captures!("[A-Z0-9]{12}", raw) {
            Some(isrc) => json!({"external_id": [{"type": "isrc", "id": isrc}]}),
            None => Value::Null,
        })
    }

    async fn canvas(&self, app: &App, id: &str) -> Option<Value> {
        let token = self.token(Tier::Mobile).filter(|_| self.canvas)?;
        let uri = format!("spotify:track:{id}");
        let length = u8::try_from(uri.len()).ok()?;
        let request = [&[0x0a, length + 2, 0x0a, length], uri.as_bytes()].concat();
        let call = Call {
            payload: Payload::Bytes(Bytes::from(request)),
            ..Call::new(Method::POST, format!("{CLIENT_API}/canvaz-cache/v0/canvases"))
        };
        let call = call
            .header("Accept", "application/protobuf")
            .header("Content-Type", "application/x-www-form-urlencoded")
            .header("User-Agent", "Spotify/9.0.34.593 iOS/18.4 (iPhone15,3)")
            .header("Authorization", format!("Bearer {token}"))
            .plain()
            .http1();
        let (reply, bytes) = app.net.bytes(&call).await.ok()?;
        first_canvas(&bytes).filter(|_| (200..300).contains(&reply.status))
    }

    async fn find(&self, app: &App, query: &str, kind: &str) -> Loaded {
        let limit = app.setting("search.maxResults").as_f64().unwrap_or(10.0).clamp(1.0, 50.0) as u32;
        if self.uses_web() {
            let variables = json!({
                "searchTerm": query,
                "offset": 0,
                "limit": limit,
                "numberOfTopResults": 5,
                "includeAudiobooks": false,
                "includeArtistHasConcertsField": false,
                "includePreReleases": false
            });
            let data = self.web(app, &SEARCH, variables, false).await.unwrap_or_default();
            let mut results = web_results(&data, kind);
            if let Some(first) = results.first_mut() {
                if kind == "track" && js::at(first, "info.isrc").is_null() {
                    let known = self.metadata(app, &js::to_text(js::at(first, "info.identifier"))).await;
                    let isrc = list(&known, "external_id").iter().find(|id| js::at(id, "type") == "isrc");
                    if let Some(isrc) = isrc.and_then(|isrc| text(isrc, "id")) {
                        set_isrc(first, isrc)?;
                    }
                }
                return Ok(json!({"loadType": "search", "data": results}));
            }
        }
        if self.token(Tier::Official).is_none() {
            return Ok(empty());
        }
        let path =
            format!("/search?q={}&type={kind}&limit={limit}&market={}", js::encode_uri_component(query), self.market);
        let results = official_results(&self.api(app, &path, Tier::Official, None).await.unwrap_or_default(), kind);
        Ok(if results.is_empty() { empty() } else { json!({"loadType": "search", "data": results}) })
    }

    async fn song(&self, app: &App, id: &str) -> Loaded {
        if self.uses_web() {
            let query = self.web(app, &TRACK, json!({"uri": format!("spotify:track:{id}")}), false);
            let (data, extra) =
                ahead(query, async { tokio::join!(self.metadata(app, id), self.canvas(app, id)) }).await;
            let song = data
                .as_ref()
                .map(|data| js::at(data, "trackUnion"))
                .filter(|song| js::at(song, "__typename") != "NotFound");
            if let Some(mut track) = song.and_then(|song| web_track(song, None)) {
                let missing = js::at(&track, "info.isrc").is_null();
                if missing || self.canvas {
                    let (known, canvas) = extra.await;
                    if let Some(canvas) = canvas {
                        track["pluginInfo"]["canvas"] = json!({"canvasesList": [canvas]});
                    }
                    if let Some(isrc) = text(&known, "external_id.0.id").filter(|_| missing) {
                        set_isrc(&mut track, isrc)?;
                    }
                }
                return Ok(json!({"loadType": "track", "data": track}));
            }
        }
        if self.token(Tier::Official).is_some()
            && let Some(data) =
                self.api(app, &format!("/tracks/{id}?market={}", self.market), Tier::Official, None).await
            && let Some(track) = official_track(&data, None)
        {
            return Ok(json!({"loadType": "track", "data": track}));
        }
        Ok(empty())
    }

    async fn page(&self, app: &App, pages: &Pages<'_>, index: usize) -> Option<Value> {
        let mut variables = pages.variables.clone();
        variables["offset"] = (index * pages.size).into();
        variables["limit"] = pages.size.into();
        let mut data = self.web(app, pages.query, variables, false).await?;
        let root = data.get_mut(pages.root).map(Value::take)?;
        Some(root).filter(|root| js::truthy(root) && js::at(root, "__typename") != "NotFound")
    }

    async fn pages(
        &self,
        app: &App,
        pages: Pages<'_>,
        limit: usize,
        build: impl Fn(&Value, &Value) -> Option<Value>,
    ) -> (Option<String>, Vec<Value>) {
        let mut tracks = Vec::new();
        let Some(first) = self.page(app, &pages, 0).await else { return (None, tracks) };
        let name = js::to_text(js::at(&first, "name"));
        let total =
            js::at(&first, pages.content).get("totalCount").and_then(Value::as_u64).unwrap_or_default() as usize;
        let mut add = |page: &Value| {
            let items =
                js::at(page, pages.content).get("items").and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
            tracks.extend(items.iter().filter_map(|item| build(page, item)).take(limit - tracks.len()));
            items.len() == pages.size && tracks.len() < limit
        };
        if add(&first) {
            let requests = (1..total.div_ceil(pages.size)).map(|index| self.page(app, &pages, index));
            let mut requests = stream::iter(requests).buffered(PARALLEL_PAGES);
            while let Some(Some(page)) = requests.next().await {
                if !add(&page) {
                    break;
                }
            }
        }
        (Some(name), tracks)
    }

    fn track_limit(app: &App) -> usize {
        app.setting("playback.maxPlaylistLength").as_u64().filter(|limit| *limit > 0).unwrap_or(1000) as usize
    }

    async fn album(&self, app: &App, id: &str) -> Loaded {
        let limit = Self::track_limit(app);
        let mut name = None;
        if self.uses_web() {
            let pages = Pages {
                query: &ALBUM,
                variables: json!({"uri": format!("spotify:album:{id}"), "locale": "en", "offset": 0, "limit": 0}),
                root: "albumUnion",
                content: "tracksV2",
                size: 300,
            };
            let build =
                |page: &Value, item: &Value| web_track(js::at(item, "track"), text(page, "coverArt.sources.0.url"));
            let (found, tracks) = self.pages(app, pages, limit, build).await;
            name = found;
            if !tracks.is_empty() {
                return Ok(playlist(name.as_deref().unwrap_or("Unknown Album"), tracks, json!({})));
            }
        }
        let mut tracks: Vec<Value> = Vec::new();
        let mut next = Some(format!("/albums/{id}?market={}", self.market));
        while let Some(path) = next.filter(|_| tracks.len() < limit) {
            let Some(page) = self.api(app, &path, Tier::Official, None).await else { break };
            if tracks.is_empty() {
                name = Some(js::to_text(js::at(&page, "name")));
            }
            let items = list(&page, "tracks.items");
            if items.is_empty() {
                break;
            }
            let artwork = text(&page, "images.0.url");
            tracks.extend(items.iter().filter_map(|item| official_track(item, artwork)).take(limit - tracks.len()));
            next = after_version(js::at(&page, "tracks.next"));
        }
        if tracks.is_empty() {
            return Ok(empty());
        }
        Ok(playlist(name.as_deref().unwrap_or("Unknown Album"), tracks, json!({})))
    }

    fn local_track(&self, item: &Value) -> Option<Value> {
        if !self.allow_local {
            return None;
        }
        let name = js::to_text(js::at(item, "name"));
        let length = first_filled(item, &["duration_ms", "duration.totalMilliseconds"]);
        let link = format!("spotify:local:{}", js::encode_uri_component(&name));
        track_of(song_info("local", &author(item), length, &name.into(), &link, None, None), json!({"localFile": true}))
            .ok()
    }

    fn web_or_local(&self, item: &Value) -> Option<Value> {
        if is_local(item) { self.local_track(item) } else { web_track(item, None) }
    }

    async fn playlist(&self, app: &App, id: &str) -> Loaded {
        let limit = Self::track_limit(app);
        let mut name = None;
        if self.token(Tier::Anonymous).is_some() || id.starts_with("37i9dQZ") {
            let pages = Pages {
                query: &PLAYLIST,
                variables: json!({
                    "uri": format!("spotify:playlist:{id}"),
                    "offset": 0,
                    "limit": 0,
                    "enableWatchFeedEntrypoint": false
                }),
                root: "playlistV2",
                content: "content",
                size: 100,
            };
            let (found, tracks) =
                self.pages(app, pages, limit, |_, item| self.web_or_local(js::at(item, "itemV2.data"))).await;
            name = found;
            if !tracks.is_empty() {
                return Ok(playlist(name.as_deref().unwrap_or("Unknown Playlist"), tracks, json!({})));
            }
        }
        if let Some(about) =
            self.api(app, &format!("/playlists/{id}?market={}", self.market), Tier::Official, None).await
        {
            name = Some(js::to_text(js::at(&about, "name")));
        }
        let mut tracks: Vec<Value> = Vec::new();
        let mut next = Some(format!("/playlists/{id}/items?market={}", self.market));
        while let Some(path) = next.filter(|_| tracks.len() < limit) {
            let page = self.api(app, &path, Tier::Official, None).await.unwrap_or_default();
            let items = list(&page, "items");
            if items.is_empty() {
                break;
            }
            let found = items.iter().filter_map(|item| {
                let song = ["item", "track"].iter().map(|name| js::at(item, name)).find(|song| js::truthy(song))?;
                if is_local(song) || js::at(item, "is_local") == true {
                    self.local_track(song)
                } else {
                    official_track(song, None)
                }
            });
            tracks.extend(found.take(limit - tracks.len()));
            next = after_version(js::at(&page, "next"));
        }
        if tracks.is_empty() {
            return Ok(empty());
        }
        Ok(playlist(name.as_deref().unwrap_or("Unknown Playlist"), tracks, json!({})))
    }

    async fn artist(&self, app: &App, id: &str) -> Loaded {
        self.ensure(app, Tier::Anonymous).await;
        if self.token(Tier::Anonymous).is_none() {
            return Ok(empty());
        }
        let variables = json!({"uri": format!("spotify:artist:{id}"), "locale": "en", "includePrerelease": false});
        let data = self.web(app, &ARTIST, variables, true).await.unwrap_or_default();
        let artist = js::at(&data, "artistUnion");
        if !js::truthy(artist) {
            return Ok(empty());
        }
        let songs = list(artist, "discography.topTracks.items");
        let tracks = songs.iter().filter_map(|item| web_track(js::at(item, "track"), None)).collect();
        let groups = [list(artist, "discography.albums.items"), list(artist, "discography.singles.items")];
        let plugin = json!({
            "releases": releases(list(artist, "discography.popularReleasesAlbums.items"), groups),
            "profile": profile(artist)
        });
        Ok(playlist(&format!("{}'s Top Tracks", js::to_text(js::at(artist, "profile.name"))), tracks, plugin))
    }

    async fn mix(&self, app: &App, id: &str, token: &str) -> Result<Option<Value>, String> {
        let url = format!("{CLIENT_API}/inspiredby-mix/v2/seed_to_playlist/spotify:track:{id}?response-format=json");
        let reply = app.net.request(&Call::get(url).header("Authorization", format!("Bearer {token}")).http1()).await?;
        let Some(uri) = text(&reply.body, "mediaItems.0.uri").filter(|_| reply.status == 200) else { return Ok(None) };
        let result = self.playlist(app, uri.split(':').nth(2).unwrap_or_default()).await?;
        Ok(Some(result).filter(|result| !list(result, "data.tracks").is_empty()))
    }

    async fn recommend(&self, app: &App, seed: &str) -> Loaded {
        let Some(token) = self.token(Tier::Anonymous).or_else(|| self.token(Tier::Official)) else {
            return Ok(empty());
        };
        let seed = js::trim(seed);
        let web = seed.starts_with("http://") || seed.starts_with("https://");
        let id = if seed.contains("seed_tracks=") {
            regex_captures!("seed_tracks=([A-Za-z0-9]+)", seed).map(|(_, id)| id)
        } else if web {
            regex_captures!("/track/([A-Za-z0-9]+)", seed).map(|(_, id)| id)
        } else if let Some(rest) = seed.strip_prefix("spotify:track:") {
            rest.split(':').next()
        } else {
            seed.split(',').next().map(js::trim)
        };
        let id = id.filter(|id| !id.is_empty()).unwrap_or(seed);

        match self.mix(app, id, &token).await {
            Ok(Some(result)) => return Ok(result),
            Ok(None) => {}
            Err(reason) => log!("debug", "Spotify", "Radio mix recommendations failed for {id}: {reason}"),
        }
        let most = app.setting("playback.maxPlaylistLength").as_u64().filter(|limit| *limit > 0).unwrap_or(50) as usize;
        let variables = json!({"uri": format!("spotify:track:{id}"), "limit": most.min(50)});
        let data = self.web(app, &RECOMMENDATIONS, variables, false).await.unwrap_or_default();
        let items = list(&data, "seoRecommendedTrack.items").iter();
        let tracks: Vec<Value> = items.filter_map(|item| self.web_or_local(js::at(item, "data"))).take(most).collect();
        if tracks.is_empty() {
            return Ok(empty());
        }
        Ok(playlist(&format!("Spotify Recommendations for {id}"), tracks, json!({})))
    }
}

fn pattern() -> &'static Regex {
    regex!(
        r"https?://(?:open\.)?spotify\.com/(?:intl-[a-zA-Z]{2}/)?(track|album|playlist|artist|episode|show)/([a-zA-Z0-9]+)"
    )
}

fn local_pattern() -> &'static Regex {
    regex!(r"https?://(?:open\.)?spotify\.com/(?:intl-[a-zA-Z]{2}/)?local/[^?#]+")
}

impl Source for Spotify {
    fn as_spotify(&self) -> Option<&Spotify> {
        Some(self)
    }

    fn traits(&self) -> Traits {
        Traits {
            search_terms: &["spsearch", "sprec"],
            patterns: vec![pattern().clone(), local_pattern().clone()],
            priority: 95,
            ..Traits::default()
        }
    }

    fn setup<'a>(&'a self, app: &'a App) -> Task<'a, bool> {
        async move {
            for tier in Tier::ALL {
                if let Some((value, expires_at)) = app.credentials.entry(tier.stored_as()) {
                    let value = value.as_str().filter(|value| !value.is_empty()).map(str::to_owned);
                    self.change(tier, |token| *token = Token { value, expires_at, refresh_at: None });
                }
            }
            tokio::join!(
                async {
                    if !self.client_id.is_empty() && !self.client_secret.is_empty() {
                        self.ensure(app, Tier::Official).await;
                    }
                },
                self.ensure(app, Tier::Anonymous),
                self.ensure(app, Tier::Mobile),
            );
            let [official, anonymous, mobile] = Tier::ALL.map(|tier| self.token(tier).is_some());
            if !official && !anonymous && !mobile {
                log!("warn", "Spotify", "Spotify source enabled but failed to initialize any authentication tier.");
                return false;
            }
            log!(
                "info",
                "Spotify",
                "Source initialized. Official: {official}, Anonymous: {anonymous}, Mobile: {mobile}"
            );
            true
        }
        .boxed()
    }

    fn upkeep<'a>(&'a self, app: &'a App) -> Task<'a, ()> {
        async move {
            let mut timer = tokio::time::interval(UPKEEP);
            loop {
                timer.tick().await;
                for tier in Tier::ALL {
                    if self.stored(tier).refresh_at.is_some_and(|at| at <= js::now_ms()) {
                        self.change(tier, |token| token.refresh_at = None);
                        self.renew(app, tier).await;
                    }
                }
            }
        }
        .boxed()
    }

    fn search<'a>(&'a self, app: &'a App, query: &'a str, term: &'a str, kind: &'a str) -> Task<'a, Loaded> {
        async move {
            if term == "sprec" {
                return self.recommend(app, query).await;
            }
            self.find(app, query, kind).await.or_else(|reason| Ok(failure(&reason, "fault", None)))
        }
        .boxed()
    }

    fn resolve<'a>(&'a self, app: &'a App, url: &'a str) -> Task<'a, Loaded> {
        async move {
            if local_pattern().is_match(url) {
                return Ok(failure("Spotify local files are not supported for direct resolution.", "common", None));
            }
            let Some(found) = pattern().captures(url) else { return Ok(empty()) };
            let id = &found[2];
            let result = match &found[1] {
                "track" => self.song(app, id).await,
                "album" => self.album(app, id).await,
                "playlist" => self.playlist(app, id).await,
                "artist" => self.artist(app, id).await,
                _ => Ok(failure("Episodes and podcasts are not supported.", "common", None)),
            };
            result.or_else(|reason| Ok(failure(&reason, "fault", None)))
        }
        .boxed()
    }

    fn track_url<'a>(&'a self, app: &'a App, track: &'a TrackInfo, _want: Want) -> Task<'a, Loaded> {
        async move {
            let query = format!("{} {}", track.title, track.author);
            let searches = [isrc_search(track, &query), query, bare_search(track)];
            let options = Options { allow_explicit: self.allow_explicit, ..Options::default() };
            Ok(match mirror(app, track, &searches, &options, Want::default()).await {
                Ok(stream) => stream,
                Err(Lost::Nothing) => exception("No alternative stream found for this track.", "fault"),
                Err(Lost::Unsuitable) => exception("No suitable matching alternative was found.", "fault"),
                Err(Lost::Failed(reason)) => exception(&format!("Delegation failed: {reason}"), "fault"),
            })
        }
        .boxed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn track_ids_become_hexadecimal() {
        assert_eq!(hex_id("4uLU6hMCjMI75M1A2tKUQC"), "93bc414a606747b2b612491ef83d5a3e");
    }

    #[test]
    fn the_largest_picture_wins_and_ties_keep_their_order() {
        let sources =
            [json!({"url": "a", "width": 1}), json!({"url": "b", "width": 3}), json!({"url": "c", "width": 3})];
        assert_eq!(widest(&sources, &["width"]), "b");
        assert_eq!(widest(&[], &["width"]), Value::Null);
    }

    #[test]
    fn canvases_are_read_from_protobuf() {
        let artist = [&[0x12, 3][..], b"Rui"].concat();
        let canvas = [&[0x0a, 2][..], b"id", &[0x12, 1], b"u", &[0x32, 5], &artist].concat();
        let reply = [&[0x10, 5, 0x0a, canvas.len() as u8][..], &canvas].concat();
        let expected = json!({
            "id": "id",
            "canvasUrl": "u",
            "trackUri": "",
            "artist": {"artistUri": "", "artistName": "Rui", "artistImgUrl": ""},
            "canvasUri": ""
        });
        assert_eq!(first_canvas(&reply), Some(expected));
    }
}
