use futures_util::FutureExt;
use lazy_regex::{Lazy, Regex, lazy_regex, regex_captures};
use serde_json::{Map, Value, json};

use super::{Audio, Loaded, Source, Task, Traits, Want, empty, found_tracks, info_of, track_of};
use crate::app::App;
use crate::js;
use crate::matching;
use crate::net::{Call, Reply};
use crate::streams::StreamRequest;
use crate::track::{self, TrackInfo};

static PAGE: Lazy<Regex> = lazy_regex!(r"^https?://(?:www\.)?letras\.(?:mus\.br|com)/[a-z0-9-]+/[^/]+/?"i);
static ARTIST: Lazy<Regex> = lazy_regex!(r"^https?://(?:www\.)?letras\.(?:mus\.br|com)/([a-z0-9-]+)/"i);
const SOLR: &str = "https://solr.sscdn.co/letras/m1/";
const RADIO: &str = "https://api.letras.mus.br/v2/playlists/radio";

pub struct LetrasMus;

fn text(record: &Value, key: &str) -> Option<String> {
    match record.get(key)? {
        value @ (Value::String(_) | Value::Number(_)) => Some(js::to_text(value)),
        _ => None,
    }
}

fn filled(record: &Value, key: &str) -> Option<String> {
    text(record, key).filter(|value| !value.is_empty())
}

fn unescape(text: &str) -> String {
    [("&amp;", "&"), ("&quot;", "\""), ("&#39;", "'"), ("&#x27;", "'"), ("&lt;", "<"), ("&gt;", ">")]
        .iter()
        .fold(text.to_owned(), |text, (entity, plain)| text.replace(entity, plain))
}

fn first_group(pattern: &str, html: &str) -> Option<String> {
    let pattern = Regex::new(pattern).ok()?;
    Some(pattern.captures(html)?.get(1)?.as_str().to_owned())
}

fn meta(html: &str, property: &str) -> Option<String> {
    let found =
        first_group(&format!(r#"(?i)<meta[^>]+property=["']{property}["'][^>]+content=["']([^"']+)["'][^>]*>"#), html)
            .or_else(|| {
                first_group(
                    &format!(r#"(?i)<meta[^>]+content=["']([^"']+)["'][^>]+property=["']{property}["'][^>]*>"#),
                    html,
                )
            })?;
    Some(unescape(&found))
}

fn canonical(html: &str) -> Option<String> {
    let link = regex_captures!(r#"<link[^>]+rel=["']canonical["'][^>]+href=["']([^"']+)["'][^>]*>"#i, html);
    link.map(|(_, link)| unescape(link)).or_else(|| meta(html, "og:url"))
}

fn lyric_data(html: &str) -> Value {
    let found = regex_captures!(r"_omq\.push\(\['ui/lyric',\s*(\{[\s\S]*?\})\s*,"i, html);
    found.and_then(|(_, data)| serde_json::from_str(data).ok()).unwrap_or_default()
}

fn jsonp(body: &str) -> Value {
    let body = js::trim(body);
    let inner = match body.strip_prefix("LetrasSug(").and_then(|rest| rest.strip_suffix(')')) {
        Some(inner) => inner,
        None => match (body.find('('), body.rfind(')')) {
            (Some(start), Some(end)) if end > start => &body[start + 1..end],
            _ => body,
        },
    };
    serde_json::from_str(inner).unwrap_or_default()
}

fn html_of(reply: &Reply) -> Option<&str> {
    reply.body.as_str().filter(|html| !html.is_empty() && !reply.failed())
}

fn status_of(reply: &Reply) -> String {
    reply.error.clone().unwrap_or_else(|| reply.status.to_string())
}

fn failed(message: &str, severity: &str) -> Value {
    json!({"loadType": "error", "exception": {"message": message, "severity": severity}})
}

fn build(uri: &str, author: Value, length: f64, title: Value, artwork: Option<String>) -> Loaded {
    let info = json!({
        "identifier": uri,
        "isSeekable": true,
        "author": author,
        "length": track::number(length),
        "isStream": false,
        "position": 0,
        "title": title,
        "uri": uri,
        "artworkUrl": artwork,
        "isrc": null,
        "sourceName": "letrasmus",
        "details": []
    });
    track_of(info, json!({}))
}

fn complete(track: &Value) -> bool {
    let info = &track["info"];
    track["encoded"].is_string()
        && ["title", "author", "uri"].iter().all(|key| info[*key].is_string())
        && info["length"].is_number()
}

fn first_track(result: &Value) -> Option<&Value> {
    match result["loadType"].as_str() {
        Some("track") => Some(&result["data"]).filter(|track| complete(track)),
        Some("playlist") => {
            let tracks = result["data"]["tracks"].as_array()?;
            tracks.first().filter(|_| tracks.iter().all(complete))
        }
        _ => None,
    }
}

fn with_stream(track: &Value, stream: Value) -> Value {
    let mut result = Map::from_iter([(String::from("newTrack"), track.clone())]);
    if let Value::Object(stream) = stream {
        result.extend(stream);
    }
    result.into()
}

fn limit(app: &App) -> usize {
    let configured = app.setting("search.maxResults").as_f64().filter(|n| *n > 0.0 && n.fract() == 0.0);
    configured.unwrap_or(10.0) as usize
}

async fn solr(app: &App, query: &str) -> Result<Vec<Value>, String> {
    let url = format!("{SOLR}?q={}&wt=json&callback=LetrasSug", js::encode_uri_component(query));
    let reply = app.net.request(&Call::get(url).http1()).await?;
    let Some(body) = html_of(&reply) else {
        return Err(format!("Letras search failed: {}", status_of(&reply)));
    };
    let parsed = jsonp(body);
    let docs = js::at(&parsed, "response.docs").as_array().into_iter().flatten();
    let mut tracks = Vec::new();
    for doc in docs.filter(|doc| text(doc, "t").as_deref() == Some("2")) {
        let (Some(dns), Some(url)) = (filled(doc, "dns"), filled(doc, "url")) else { continue };
        if tracks.len() >= limit(app) {
            break;
        }
        let uri = format!("https://www.letras.mus.br/{dns}/{url}/");
        let author = filled(doc, "art").unwrap_or_else(|| String::from("Unknown"));
        let title = filled(doc, "txt").unwrap_or_else(|| String::from("Unknown"));
        tracks.push(build(&uri, author.into(), 0.0, title.into(), filled(doc, "img"))?);
    }
    Ok(tracks)
}

fn results(tracks: Vec<Value>) -> Value {
    if tracks.is_empty() { empty() } else { json!({"loadType": "search", "data": tracks}) }
}

impl LetrasMus {
    async fn recommend(&self, app: &App, query: &str) -> Loaded {
        let slug_of = |url: &str| ARTIST.captures(url).and_then(|found| found.get(1)).map(|m| m.as_str().to_owned());
        let mut slug = slug_of(query);
        if slug.is_none()
            && let Ok(found) = solr(app, query).await
        {
            slug = found.first().and_then(|track| track["info"]["uri"].as_str()).and_then(slug_of);
        }
        let Some(slug) = slug else { return Ok(empty()) };
        let reply = app.net.request(&Call::get(format!("{RADIO}/{slug}/")).http1()).await?;
        if reply.failed() || !reply.body.is_object() {
            return Ok(failed(&format!("Letras recommendation failed: {}", status_of(&reply)), "fault"));
        }
        let mut tracks = Vec::new();
        for song in reply.body["SongList"].as_array().into_iter().flatten() {
            let (Some(dns), Some(url)) = (filled(song, "DNS"), filled(song, "URL")) else { continue };
            if tracks.len() >= limit(app) {
                break;
            }
            let uri = format!("https://www.letras.mus.br/{dns}/{url}/");
            let author = filled(song, "Artist").unwrap_or_else(|| String::from("Unknown"));
            let title = filled(song, "Name").unwrap_or_else(|| String::from("Unknown"));
            tracks.push(build(&uri, author.into(), 0.0, title.into(), None)?);
        }
        Ok(results(tracks))
    }

    async fn load(&self, app: &App, url: &str) -> Loaded {
        let reply = app.net.request(&Call::get(url).http1()).await?;
        let Some(html) = html_of(&reply) else {
            return Ok(failed(&format!("Failed to fetch Letras page: {}", status_of(&reply)), "fault"));
        };
        let data = lyric_data(html);
        let pick = |key: &str| Some(&data[key]).filter(|value| js::truthy(value)).cloned();
        let title = pick("Name")
            .or_else(|| meta(html, "og:title").filter(|title| !title.is_empty()).map(Value::from))
            .unwrap_or_else(|| "Unknown".into());
        let author = pick("Artist").unwrap_or_else(|| "Unknown".into());
        let uri = canonical(html).filter(|uri| !uri.is_empty()).unwrap_or_else(|| url.to_owned());
        let mut artwork = meta(html, "og:image").filter(|artwork| !artwork.is_empty());
        let mut length = 0.0;
        if let Some(video) = pick("YoutubeID") {
            let video = format!("https://www.youtube.com/watch?v={}", js::to_text(&video));
            if let Ok(resolved) = app.sources.resolve(app, &video).await
                && let Some(found) = first_track(&resolved)
            {
                length = found["info"]["length"].as_f64().unwrap_or_default();
                if artwork.is_none() {
                    artwork = found["info"]["artworkUrl"].as_str().filter(|u| !u.is_empty()).map(str::to_owned);
                }
            }
        }
        Ok(json!({"loadType": "track", "data": build(&uri, author, length, title, artwork)?}))
    }

    async fn video_of(&self, app: &App, url: &str) -> Option<String> {
        let reply = app.net.request(&Call::get(url).http1()).await.ok()?;
        let data = lyric_data(html_of(&reply)?);
        Some(&data["YoutubeID"]).filter(|id| js::truthy(id)).map(js::to_text)
    }

    async fn stream(&self, app: &App, track: &TrackInfo) -> Loaded {
        let video = match track.uri.as_deref().filter(|uri| !uri.is_empty()) {
            Some(uri) => self.video_of(app, uri).await,
            None => None,
        };
        if let Some(video) = video {
            let resolved = app.sources.resolve(app, &format!("https://www.youtube.com/watch?v={video}")).await?;
            if let Some(found) = first_track(&resolved) {
                let stream = app.sources.track_url(app, &info_of(&found["info"]), Want::default(), false).await?;
                return Ok(with_stream(found, stream));
            }
        }
        let query = format!("{} {}", track.title, track.author);
        let found = app.sources.search_with_default(app, js::trim(&query)).await;
        let tracks = found_tracks(&found);
        if tracks.is_empty() {
            return Ok(failed("No suitable alternative found.", "fault"));
        }
        let best = matching::best(tracks, track, &matching::Options::default()).and_then(|best| {
            let same =
                |other: &&Value| ["title", "author", "uri"].iter().all(|key| other["info"][*key] == best["info"][*key]);
            tracks.iter().find(same)
        });
        let Some(best) = best else {
            return Ok(failed("No suitable alternative found after filtering.", "common"));
        };
        let stream = app.sources.track_url(app, &info_of(&best["info"]), Want::default(), false).await?;
        Ok(with_stream(best, stream))
    }
}

impl Source for LetrasMus {
    fn traits(&self) -> Traits {
        Traits {
            search_terms: &["lmsearch", "lmrec"],
            patterns: vec![Regex::clone(&PAGE)],
            priority: 40,
            ..Traits::default()
        }
    }

    fn setup<'a>(&'a self, _app: &'a App) -> Task<'a, bool> {
        async { true }.boxed()
    }

    fn search<'a>(&'a self, app: &'a App, query: &'a str, term: &'a str, _kind: &'a str) -> Task<'a, Loaded> {
        async move {
            let result =
                if term == "lmrec" { self.recommend(app, query).await } else { solr(app, query).await.map(results) };
            result.or_else(|reason| Ok(failed(&reason, "fault")))
        }
        .boxed()
    }

    fn resolve<'a>(&'a self, app: &'a App, url: &'a str) -> Task<'a, Loaded> {
        async move {
            if !PAGE.is_match(url) {
                return Ok(empty());
            }
            self.load(app, url).await.or_else(|reason| Ok(failed(&reason, "fault")))
        }
        .boxed()
    }

    fn audio<'a>(&'a self, _app: &'a App, request: StreamRequest<'a>) -> Task<'a, Audio> {
        async move {
            let source = &request.track.source_name;
            Err(format!("Circular stream resolution detected for source {source}."))
        }
        .boxed()
    }

    fn track_url<'a>(&'a self, app: &'a App, track: &'a TrackInfo, _want: Want) -> Task<'a, Loaded> {
        async move { self.stream(app, track).await.or_else(|reason| Ok(failed(&reason, "fault"))) }.boxed()
    }
}
