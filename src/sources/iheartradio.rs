use futures_util::FutureExt;
use lazy_regex::{Lazy, Regex, lazy_regex, regex_captures};
use serde_json::{Map, Value, json};

use super::http::Http;
use super::{Audio, Loaded, Source, Task, Traits, Want, empty, track_of};
use crate::app::App;
use crate::js;
use crate::log;
use crate::net::Call;
use crate::streams::StreamRequest;
use crate::track::TrackInfo;

static STATION: Lazy<Regex> = lazy_regex!(r"https?://(?:www\.)?iheart\.com/live/(?:[a-zA-Z0-9-]+-)?([0-9]+)/?$");
const V2: &str = "https://us.api.iheart.com/api/v2";
const V1: &str = "https://api2.iheart.com/api/v1";
const AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.0.0 Safari/537.36";
const PREFERRED: &[&str] = &[
    "shoutcast_stream",
    "secure_mp3_pls_stream",
    "hls_stream",
    "mp3_pls_stream",
    "secure_hls_stream",
    "pivot_hls_stream",
];

pub struct IHeart;

fn text(record: &Value, key: &str) -> Option<String> {
    match record.get(key)? {
        value @ (Value::String(_) | Value::Number(_)) => Some(js::to_text(value)),
        _ => None,
    }
}

fn filled(record: &Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| text(record, key).filter(|value| !value.is_empty()))
}

fn records<'a>(record: &'a Value, key: &str) -> impl Iterator<Item = &'a Value> {
    record.get(key).and_then(Value::as_array).into_iter().flatten().filter(|value| value.is_object())
}

fn nested<'a>(record: &'a Value, key: &str) -> Option<&'a Value> {
    record.get(key).filter(|value| value.is_object())
}

fn identified(record: &Value) -> Option<&Value> {
    filled(record, &["id", "stationId"]).map(|_| record)
}

fn station_of(payload: &Value) -> Option<&Value> {
    let hit = payload.get("hits").and_then(|hits| hits.get(0)).filter(|hit| hit.is_object());
    let chosen = match hit {
        Some(hit) => nested(hit, "station").unwrap_or(hit),
        None => nested(payload, "station").unwrap_or(payload),
    };
    identified(chosen)
}

fn found_stations(payload: &Value) -> Vec<&Value> {
    let listed = payload.get("stations").and_then(Value::as_array).filter(|list| !list.is_empty());
    if listed.is_some() {
        return records(payload, "stations").filter_map(identified).collect();
    }
    let stations = nested(payload, "results").and_then(|results| nested(results, "stations"));
    let hits = stations.into_iter().flat_map(|stations| records(stations, "hits"));
    hits.map(|hit| nested(hit, "station").unwrap_or(hit)).filter_map(identified).collect()
}

fn build(station: &Value) -> Loaded {
    let id = filled(station, &["id", "stationId"]).unwrap_or_default();
    let city = records(station, "markets")
        .next()
        .and_then(|market| filled(market, &["cityName"]))
        .or_else(|| filled(station, &["city"]));
    let name =
        filled(station, &["name", "callLetters", "stationName"]).unwrap_or_else(|| format!("iHeart Station {id}"));
    let artwork = filled(station, &["logo", "newThumbnailUrl", "profileImage", "imageUrl"]);
    let info = json!({
        "identifier": id,
        "isSeekable": false,
        "author": city.as_deref().unwrap_or("iHeartRadio"),
        "length": 0,
        "isStream": true,
        "position": 0,
        "title": name,
        "uri": format!("https://www.iheart.com/live/{id}/"),
        "artworkUrl": artwork,
        "isrc": null,
        "sourceName": "iheartradio",
        "details": []
    });
    let genre = records(station, "genres")
        .next()
        .and_then(|genre| filled(genre, &["name"]))
        .or_else(|| nested(station, "genre").and_then(|genre| filled(genre, &["name"])))
        .or_else(|| text(station, "genreName"));
    let plugin = json!({
        "description": text(station, "description"),
        "genre": genre,
        "frequency": filled(station, &["freq", "frequency"]),
        "band": text(station, "band"),
        "city": city,
        "state": text(station, "stateAbbreviation"),
        "website": text(station, "website")
    });
    track_of(info, plugin)
}

fn select_stream(station: &Value) -> Option<String> {
    let empty = Map::new();
    let streams = nested(station, "streams").and_then(Value::as_object).unwrap_or(&empty);
    let value = |value: &Value| match value {
        Value::String(_) | Value::Number(_) => Some(js::to_text(value)).filter(|text| !text.is_empty()),
        _ => None,
    };
    PREFERRED.iter().find_map(|key| streams.get(*key).and_then(value)).or_else(|| streams.values().find_map(value))
}

fn failed(message: &str, severity: &str) -> Value {
    json!({"loadType": "error", "exception": {"message": message, "severity": severity}})
}

impl IHeart {
    async fn api(&self, app: &App, url: &str) -> Option<Value> {
        let call = Call::get(url)
            .header("User-Agent", AGENT)
            .header("Accept", "application/json")
            .header("Origin", "https://www.iheart.com")
            .header("Referer", "https://www.iheart.com/")
            .http1();
        let reply = match app.net.request(&call).await {
            Ok(reply) => reply,
            Err(reason) => {
                log!("error", "iHeart", "Request failed for {url}: {reason}");
                return None;
            }
        };
        if reply.failed() {
            let reason = reply.error.unwrap_or_else(|| reply.status.to_string());
            log!("warn", "iHeart", "HTTP {reason} for {url}");
            return None;
        }
        let body = match reply.body.as_str() {
            Some(text) => serde_json::from_str(text).unwrap_or_default(),
            None => reply.body,
        };
        body.is_object().then_some(body)
    }

    async fn playlist_entry(&self, app: &App, url: String) -> String {
        let reply = app.net.request(&Call::get(url.as_str()).header("User-Agent", AGENT).http1()).await;
        let found = reply.ok().filter(|reply| !reply.failed()).and_then(|reply| {
            let (_, entry) = regex_captures!("(?mR)^File[0-9]+=(.+)$", reply.text())?;
            Some(js::trim(entry).to_owned()).filter(|entry| !entry.is_empty())
        });
        found.unwrap_or(url)
    }

    async fn stream_url(&self, app: &App, id: &str) -> Option<String> {
        let data = self.api(app, &format!("{V2}/content/liveStations/{id}")).await?;
        let Some(url) = select_stream(station_of(&data)?) else {
            log!("warn", "iHeart", "No stream URL found for station {id}");
            return None;
        };
        Some(if url.ends_with(".pls") { self.playlist_entry(app, url).await } else { url })
    }

    async fn by_id(&self, app: &App, id: &str) -> Loaded {
        let Some(data) = self.api(app, &format!("{V2}/content/liveStations/{id}")).await else {
            return Ok(failed(&format!("iHeart station {id} not found."), "common"));
        };
        let Some(station) = station_of(&data) else {
            return Ok(failed(&format!("iHeart station {id} returned an unreadable payload."), "fault"));
        };
        let track = build(station)?;
        log!("info", "iHeart", "Resolved station {id}: {}", js::to_text(js::at(&track, "info.title")));
        Ok(json!({"loadType": "track", "data": track}))
    }

    async fn find(&self, app: &App, query: &str) -> Loaded {
        let limit = app.setting("search.maxResults").as_f64().filter(|n| *n > 0.0 && n.fract() == 0.0);
        let limit = limit.unwrap_or(10.0) as usize;
        let url = format!(
            "{V1}/catalog/searchAll?keywords={}&bestMatch=True&queryStation=True&queryArtist=False&queryTrack=False&queryTalkShow=True&startIndex=0&maxRows={limit}&queryFeaturedStation=True&queryBundle=False&queryTalkTheme=False&amp_version=4.11.0",
            js::encode_uri_component(query)
        );
        let Some(data) = self.api(app, &url).await else { return Ok(empty()) };
        let mut tracks = found_stations(&data).into_iter().map(build).collect::<Result<Vec<_>, _>>()?;
        tracks.truncate(limit);
        Ok(if tracks.is_empty() { empty() } else { json!({"loadType": "search", "data": tracks}) })
    }
}

impl Source for IHeart {
    fn traits(&self) -> Traits {
        Traits {
            search_terms: &["ihsearch", "iheartradio"],
            patterns: vec![Regex::clone(&STATION)],
            priority: 60,
            ..Traits::default()
        }
    }

    fn setup<'a>(&'a self, _app: &'a App) -> Task<'a, bool> {
        async {
            log!("info", "Sources", "Loaded iHeartRadio source.");
            true
        }
        .boxed()
    }

    fn search<'a>(&'a self, app: &'a App, query: &'a str, _term: &'a str, _kind: &'a str) -> Task<'a, Loaded> {
        async move {
            self.find(app, query).await.or_else(|reason| {
                log!("error", "iHeart", "Search failed: {reason}");
                Ok(failed(&reason, "fault"))
            })
        }
        .boxed()
    }

    fn resolve<'a>(&'a self, app: &'a App, url: &'a str) -> Task<'a, Loaded> {
        async move {
            match STATION.captures(url).and_then(|found| found.get(1)) {
                Some(id) => self.by_id(app, id.as_str()).await,
                None => Ok(empty()),
            }
        }
        .boxed()
    }

    fn audio<'a>(&'a self, app: &'a App, request: StreamRequest<'a>) -> Task<'a, Audio> {
        async move {
            let http = Http::new(app.setting("sources.http"));
            if app.sources.has(app, "http").await {
                return http.audio(app, request).await;
            }
            Err(String::from("http source not available for stream delegation."))
        }
        .boxed()
    }

    fn track_url<'a>(&'a self, app: &'a App, track: &'a TrackInfo, _want: Want) -> Task<'a, Loaded> {
        async move {
            let Some(url) = self.stream_url(app, &track.identifier).await else {
                let message = format!("Could not resolve stream URL for iHeart station {}.", track.identifier);
                return Ok(json!({
                    "exception": {"message": message, "severity": "fault"},
                    "url": "",
                    "protocol": "http"
                }));
            };
            let mut relayed = track.clone();
            relayed.uri = Some(url);
            relayed.source_name = String::from("http");
            app.sources.track_url(app, &relayed, Want::default(), false).await
        }
        .boxed()
    }
}
