use std::sync::Mutex;

use futures_util::FutureExt;
use http::Method;
use lazy_regex::{Lazy, Regex, lazy_regex, regex_captures};
use serde_json::{Value, json};

use super::{Audio, Loaded, Source, Task, Traits, Want, empty, track_of};
use crate::app::App;
use crate::hls::{self, Hls};
use crate::js;
use crate::log;
use crate::net::Call;
use crate::streams::{self, AudioStream, StreamRequest};
use crate::track::{self, TrackInfo};

static STATUS: Lazy<Regex> =
    lazy_regex!(r"https?://(?:(?:www|m(?:obile)?)\.)?(?:twitter|x)\.com/(?:[^/]+)/status/([0-9]+)"i);
const BEARER: &str =
    "Bearer AAAAAAAAAAAAAAAAAAAAANRILgAAAAAAnNwIzUejRCOuH5E6I8xnZz4puTs%3D1Zv7ttfk8LF81IUq16cHjhLTvJu4FA33AGWWjCpTnA";
const AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36";
const TOKEN_MS: i64 = 1000 * 60 * 60 * 3;
const URL_MS: i64 = 1000 * 60 * 60 * 2;

#[derive(Default)]
pub struct Twitter {
    guest: Mutex<(String, i64)>,
}

struct Post {
    identifier: String,
    author: String,
    length: f64,
    title: String,
    artwork: Option<String>,
    direct: String,
}

fn text(value: &Value) -> Option<String> {
    match value {
        Value::String(_) | Value::Number(_) => Some(js::to_text(value)),
        _ => None,
    }
}

fn parsed(body: &Value) -> Value {
    match body.as_str() {
        Some(text) => serde_json::from_str(text).unwrap_or_default(),
        None => body.clone(),
    }
}

fn syndication_token(identifier: &str) -> String {
    let number = js::parse_number(identifier);
    js::base36(number / 1e15 * std::f64::consts::PI).replace(['0', '.'], "")
}

fn best_url(variants: &Value) -> Option<String> {
    let listed: Vec<(Option<String>, f64, Option<String>)> = variants
        .as_array()
        .into_iter()
        .flatten()
        .filter(|variant| variant.is_object())
        .map(|variant| {
            let url = text(&variant["url"]).or_else(|| text(&variant["src"]));
            let kind = text(&variant["content_type"]).or_else(|| text(&variant["type"]));
            let estimated = url.as_deref().and_then(|url| {
                let (_, width, height) = regex_captures!("/([0-9]+)x([0-9]+)/", url)?;
                Some((js::parse_int(width)? * js::parse_int(height)?) as f64)
            });
            let bitrate = variant["bitrate"].as_f64().or(estimated).unwrap_or_default();
            (kind, bitrate, url.filter(|url| !url.is_empty()))
        })
        .collect();
    let of = |wanted: &'static str| {
        listed.iter().filter(move |(kind, _, url)| kind.as_deref() == Some(wanted) && url.is_some())
    };
    let best = of("video/mp4").rev().max_by(|a, b| a.1.total_cmp(&b.1));
    best.or_else(|| of("application/x-mpegURL").next()).and_then(|(_, _, url)| url.clone())
}

fn title_of(text: Option<String>) -> String {
    let text = text.unwrap_or_default();
    let cut = js::trim(text.split("https://t.co").next().unwrap_or_default());
    if cut.is_empty() { String::from("Twitter Content") } else { cut.to_owned() }
}

fn unwrapped(result: &Value) -> Option<&Value> {
    if !result.is_object() {
        return None;
    }
    if result["__typename"] == "TweetWithVisibilityResults" {
        return Some(&result["tweet"]).filter(|tweet| tweet.is_object());
    }
    Some(result)
}

fn from_graph(result: &Value) -> Option<Post> {
    let legacy = &result["legacy"];
    let identifier = text(&legacy["id_str"]).filter(|id| !id.is_empty())?;
    let media = js::at(legacy, "extended_entities.media").as_array()?;
    let media = media.iter().find(|media| media["type"] == "video" || media["type"] == "animated_gif")?;
    let video = &media["video_info"];
    let direct = best_url(&video["variants"])?;
    let author = text(js::at(result, "core.user_results.result.legacy.name"));
    Some(Post {
        identifier,
        author: author.unwrap_or_else(|| String::from("Twitter User")),
        length: video["duration_millis"].as_f64().unwrap_or_default(),
        title: title_of(text(&legacy["full_text"])),
        artwork: text(&media["media_url_https"]),
        direct,
    })
}

fn from_syndication(identifier: &str, payload: &Value) -> Option<Post> {
    let video = &payload["video"];
    let media = if video.is_object() { video } else { &payload["mediaDetails"][0] };
    let direct = best_url(&media["variants"])?;
    Some(Post {
        identifier: identifier.to_owned(),
        author: text(&payload["user"]["name"]).unwrap_or_else(|| String::from("Twitter User")),
        length: media["durationMs"].as_f64().unwrap_or_default(),
        title: title_of(text(&payload["text"])),
        artwork: text(&media["poster"]),
        direct,
    })
}

fn build(post: Post, url: &str) -> Loaded {
    let playlist = post.direct.contains(".m3u8");
    let info = json!({
        "identifier": post.identifier,
        "isSeekable": true,
        "author": post.author,
        "length": track::number(post.length),
        "isStream": playlist,
        "position": 0,
        "title": post.title,
        "uri": url,
        "artworkUrl": post.artwork,
        "isrc": null,
        "sourceName": "twitter",
        "details": []
    });
    track_of(info, json!({"directUrl": post.direct, "isHLS": playlist}))
}

impl Twitter {
    async fn refresh(&self, app: &App) {
        let call = Call::new(Method::POST, "https://api.twitter.com/1.1/guest/activate.json")
            .header("Authorization", BEARER)
            .header("User-Agent", AGENT)
            .http1();
        match app.net.request(&call).await {
            Ok(reply) => {
                let found = text(&parsed(&reply.body)["guest_token"]).filter(|token| !token.is_empty());
                if let Some(found) = found.filter(|_| reply.status == 200)
                    && let Ok(mut guest) = self.guest.lock()
                {
                    *guest = (found, js::now_ms() + TOKEN_MS);
                }
            }
            Err(reason) => log!("error", "Twitter", "Guest token activation failed: {reason}"),
        }
    }

    fn guest(&self) -> (String, i64) {
        self.guest.lock().map(|guest| guest.clone()).unwrap_or_default()
    }

    async fn graph(&self, app: &App, operation: &str, variables: Value, features: Value) -> Loaded {
        let (token, expiry) = self.guest();
        if token.is_empty() || js::now_ms() > expiry {
            self.refresh(app).await;
        }
        let url = format!(
            "https://twitter.com/i/api/graphql/{operation}?variables={}&features={}",
            js::encode_uri_component(&js::stringify(&variables)),
            js::encode_uri_component(&js::stringify(&features))
        );
        let call = Call::get(url)
            .header("Authorization", BEARER)
            .header("x-guest-token", self.guest().0)
            .header("x-twitter-active-user", "yes")
            .header("x-twitter-client-language", "en")
            .header("User-Agent", AGENT)
            .header("Referer", "https://twitter.com/")
            .http1();
        Ok(parsed(&app.net.request(&call).await?.body))
    }

    async fn find(&self, app: &App, query: &str) -> Loaded {
        let limit = app.setting("search.maxResults").as_f64().filter(|n| *n > 0.0 && n.fract() == 0.0);
        let limit = limit.unwrap_or(10.0);
        let variables = json!({
            "rawQuery": format!("{query} filter:videos"),
            "count": track::number(limit),
            "querySource": "typed_query",
            "product": "Latest"
        });
        let features = json!({"responsive_web_graphql_timeline_navigation_enabled": true});
        let payload = self.graph(app, "gk_S_vsh_PyInisUnZun6Q/SearchTimeline", variables, features).await?;
        let instructions =
            js::at(&payload, "data.search_by_raw_query.search_timeline.timeline.instructions").as_array();
        let added = instructions.into_iter().flatten().filter(|entry| entry["type"] == "TimelineAddEntries");
        let mut tracks = Vec::new();
        for entry in added.filter_map(|instruction| instruction["entries"].as_array()).flatten() {
            let item = js::at(entry, "content.itemContent.tweet_results.result");
            let Some(tweet) = unwrapped(item) else { continue };
            let Some(post) = from_graph(tweet) else { continue };
            let url = format!("https://twitter.com/i/status/{}", post.identifier);
            tracks.push(build(post, &url)?);
            if tracks.len() as f64 >= limit {
                break;
            }
        }
        Ok(if tracks.is_empty() { empty() } else { json!({"loadType": "search", "data": tracks}) })
    }

    async fn attempt(&self, app: &App, identifier: &str, url: &str) -> Result<Option<Value>, String> {
        let variables = json!({
            "tweetId": identifier,
            "withCommunity": false,
            "includePromotedContent": false,
            "withVoice": true
        });
        let features = json!({
            "creator_subscriptions_tweet_preview_api_enabled": true,
            "responsive_web_graphql_timeline_navigation_enabled": true,
            "longform_notetweets_inline_media_enabled": true,
            "tweet_with_visibility_results_prefer_gql_limited_actions_policy_enabled": true
        });
        let payload = self.graph(app, "2ICDjqPd81tulZcYrtpTuQ/TweetResultByRestId", variables, features).await?;
        let result = js::at(&payload, "data.tweetResult.result");
        if let Some(post) = unwrapped(result).and_then(from_graph) {
            return build(post, url).map(Some);
        }
        let embed = format!(
            "https://cdn.syndication.twimg.com/tweet-result?id={identifier}&token={}&lang=en",
            syndication_token(identifier)
        );
        let reply = app.net.request(&Call::get(embed).header("User-Agent", "Googlebot").http1()).await?;
        from_syndication(identifier, &parsed(&reply.body)).map(|post| build(post, url)).transpose()
    }

    async fn load(&self, app: &App, url: &str) -> Loaded {
        let Some(identifier) = STATUS.captures(url).and_then(|found| found.get(1)) else { return Ok(empty()) };
        let identifier = identifier.as_str();
        Ok(match self.attempt(app, identifier, url).await {
            Ok(Some(track)) => json!({"loadType": "track", "data": track}),
            Ok(None) => empty(),
            Err(reason) => {
                log!("error", "Twitter", "Resolution failed for {identifier}: {reason}");
                empty()
            }
        })
    }

    async fn stream(&self, app: &App, track: &TrackInfo, refresh: bool) -> Loaded {
        let key = format!("twitter:{}", track.identifier);
        if !refresh && let Some(cached) = app.track_cache.get(&key) {
            return Ok(cached);
        }
        let resolved = self.load(app, track.uri.as_deref().unwrap_or_default()).await?;
        let plugin = js::at(&resolved, "data.pluginInfo");
        let (Some(url), Some(playlist)) = (plugin["directUrl"].as_str(), plugin["isHLS"].as_bool()) else {
            return Ok(json!({
                "loadType": "error",
                "exception": {"message": "Failed to extract Twitter media URL", "severity": "fault"}
            }));
        };
        let result = json!({
            "url": url,
            "protocol": if playlist { "hls" } else { "https" },
            "format": if playlist { "m3u8" } else { "mp4" }
        });
        app.track_cache.set(&key, result.clone(), URL_MS);
        Ok(result)
    }
}

impl Source for Twitter {
    fn traits(&self) -> Traits {
        Traits { patterns: vec![Regex::clone(&STATUS)], priority: 70, ..Traits::default() }
    }

    fn setup<'a>(&'a self, app: &'a App) -> Task<'a, bool> {
        async move {
            self.refresh(app).await;
            true
        }
        .boxed()
    }

    fn search<'a>(&'a self, app: &'a App, query: &'a str, _term: &'a str, _kind: &'a str) -> Task<'a, Loaded> {
        async move {
            self.find(app, query).await.or_else(|reason| {
                log!("error", "Twitter", "Search failed: {reason}");
                Ok(empty())
            })
        }
        .boxed()
    }

    fn resolve<'a>(&'a self, app: &'a App, url: &'a str) -> Task<'a, Loaded> {
        async move { self.load(app, url).await }.boxed()
    }

    fn audio<'a>(&'a self, app: &'a App, request: StreamRequest<'a>) -> Task<'a, Audio> {
        async move {
            let call =
                Call::get(request.url).header("User-Agent", AGENT).header("Referer", "https://twitter.com/").http1();
            if !request.url.contains(".m3u8") {
                return Ok(streams::fetch(app, call, streams::any).await?.typed("video/mp4"));
            }
            let hls = Hls {
                url: request.url.to_owned(),
                headers: call.headers,
                proxy: None,
                segmented: true,
                start: request.start,
                rewrite: None,
            };
            Ok(AudioStream::new(hls::open(app, hls), Some(String::from("fmp4"))))
        }
        .boxed()
    }

    fn track_url<'a>(&'a self, app: &'a App, track: &'a TrackInfo, want: Want) -> Task<'a, Loaded> {
        async move { self.stream(app, track, want.refresh).await }.boxed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn syndication_tokens_match_javascript() {
        let ids = ["20", "1234567890123456789", "1799999999999999999", "1000000000000000"];
        assert_eq!(ids.map(syndication_token), ["6dq1a2xwd93", "2zqic77uqyk", "4d2v7cbm2xj", "353i5ab8p5f"]);
    }
}
