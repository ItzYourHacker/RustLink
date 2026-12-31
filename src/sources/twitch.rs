use futures_util::FutureExt;
use lazy_regex::{Lazy, Regex, lazy_regex, regex_captures};
use serde_json::{Value, json};
use tokio::sync::RwLock;
use url::form_urlencoded::Serializer;

use super::{Audio, Loaded, Source, Task, Traits, Want, empty, exception, track_of};
use crate::app::App;
use crate::hls::{self, Hls};
use crate::js;
use crate::log;
use crate::net::Call;
use crate::streams::{self, AudioStream, StreamRequest};
use crate::track::{self, TrackInfo};

static LINK: Lazy<Regex> = lazy_regex!(
    r"^https?://(?:www\.|go\.|m\.)?twitch\.tv/(?:[A-Za-z0-9_]+/clip/([A-Za-z0-9_\x25-\x5F]+)|videos/([0-9]+)|([A-Za-z0-9_]+))"i
);
const GQL: &str = "https://gql.twitch.tv/gql";
const USHER: &str = "https://usher.ttvnw.net";
const CLIENT: &str = "kimne78kx3ncx6brgo4mv6wki5h1ko";
const WEEK_MS: i64 = 7 * 24 * 60 * 60 * 1000;

const CLIP_QUERY: &str = r#"query ClipsView($slug: ID!) {
        clip(slug: $slug) {
          id
          slug
          title
          broadcaster {
            id
            displayName
            login
          }
          videoQualities {
            quality
            sourceURL
          }
          thumbnailURL
          durationSeconds
        }
      }"#;

const LIVE_QUERY: &str = r#"query PlaybackAccessToken_Template($login: String!, $isLive: Boolean!, $vodID: ID!, $isVod: Boolean!, $playerType: String!, $platform: String!) {
        streamPlaybackAccessToken(channelName: $login, params: {platform: $platform, playerBackend: "mediaplayer", playerType: $playerType}) @include(if: $isLive) {
          value
          signature
          authorization {
            isForbidden
            forbiddenReasonCode
          }
          __typename
        }
      }"#;

const CLIP_TOKEN_QUERY: &str = r#"query ClipAccessToken($slug: ID!, $params: PlaybackAccessTokenParams!) {
        clip(slug: $slug) {
          playbackAccessToken(params: $params) {
            value
            signature
          }
        }
      }"#;

const VOD_QUERY: &str = r#"query PlaybackAccessToken_Template($isVod: Boolean!, $vodID: ID!, $playerType: String!, $platform: String!) {
        videoPlaybackAccessToken(id: $vodID, params: {platform: $platform, playerBackend: "mediaplayer", playerType: $playerType}) @include(if: $isVod) {
          value
          signature
        }
      }"#;

struct Identity {
    client: String,
    device: Option<String>,
}

pub struct Twitch {
    identity: RwLock<Identity>,
}

enum Resource<'a> {
    Clip(&'a str),
    Vod(&'a str),
    Channel(&'a str),
}

fn resource(url: &str) -> Option<Resource<'_>> {
    let found = LINK.captures(url)?;
    let group = |index: usize| found.get(index).map(|group| group.as_str());
    group(1).map(Resource::Clip).or_else(|| group(2).map(Resource::Vod)).or_else(|| group(3).map(Resource::Channel))
}

fn failed(message: &str, severity: &str) -> Value {
    json!({"loadType": "error", "exception": {"message": message, "severity": severity}})
}

fn text_or(value: &Value, otherwise: &str) -> String {
    if js::truthy(value) { js::to_text(value) } else { otherwise.to_owned() }
}

struct Listed<'a> {
    identifier: &'a str,
    uri: &'a str,
    title: String,
    author: String,
    length: f64,
    live: bool,
    artwork: Option<String>,
}

fn listed(item: Listed<'_>) -> Loaded {
    let info = json!({
        "identifier": item.identifier,
        "isSeekable": !item.live,
        "author": item.author,
        "length": track::number(item.length),
        "isStream": item.live,
        "position": 0,
        "title": item.title,
        "uri": item.uri,
        "artworkUrl": item.artwork.filter(|url| !url.is_empty()),
        "isrc": null,
        "sourceName": "twitch"
    });
    Ok(json!({"loadType": "track", "data": track_of(info, json!({}))?}))
}

fn persisted(hash: &str) -> Value {
    json!({"persistedQuery": {"version": 1, "sha256Hash": hash}})
}

fn best_variant(playlist: &str) -> Option<&str> {
    let lines: Vec<&str> = playlist.split('\n').collect();
    let mut best = (0, None);
    for (index, line) in lines.iter().enumerate() {
        let line = js::trim(line);
        if !line.starts_with("#EXT-X-STREAM-INF:") {
            continue;
        }
        let bandwidth = regex_captures!("BANDWIDTH=([0-9]+)", line).and_then(|(_, text)| js::parse_int(text));
        if let Some(bandwidth) = bandwidth.filter(|bandwidth| *bandwidth > best.0) {
            best = (bandwidth, lines.get(index + 1).copied());
        }
    }
    best.1.filter(|url| !url.is_empty()).or_else(|| {
        let audio = lines.iter().filter(|line| line.starts_with("#EXT-X-MEDIA:") && line.contains("TYPE=AUDIO"));
        audio.into_iter().find_map(|line| regex_captures!(r#"URI="([^"]+)""#, line).map(|(_, url)| url))
    })
}

fn signed(pairs: &[(&str, &str)], token: &Value) -> String {
    let mut query = Serializer::new(String::new());
    for (name, value) in pairs.iter().take(1) {
        query.append_pair(name, value);
    }
    query.append_pair("token", &js::to_text(&token["value"]));
    query.append_pair("sig", &js::to_text(&token["signature"]));
    for (name, value) in pairs.iter().skip(1) {
        query.append_pair(name, value);
    }
    query.finish()
}

impl Twitch {
    pub fn new() -> Self {
        Self { identity: RwLock::new(Identity { client: CLIENT.to_owned(), device: None }) }
    }

    async fn prime(&self, app: &App) -> Result<(), String> {
        let held = |key: &str| {
            app.credentials.get(key).as_ref().and_then(Value::as_str).filter(|v| !v.is_empty()).map(str::to_owned)
        };
        let mut identity = self.identity.write().await;
        if let (Some(client), Some(device)) = (held("twitch_client_id"), held("twitch_device_id")) {
            *identity = Identity { client, device: Some(device) };
            log!("info", "Twitch", "Successfully loaded parameters from CredentialManager.");
            return Ok(());
        }
        let call = Call::get("https://www.twitch.tv/")
            .header("User-Agent", "Mozilla/5.0 (X11; Linux x86_64; rv:109.0) Gecko/20100101 Firefox/111.0")
            .header("Accept", "text/html,application/xhtml+xml,application/xml;q=0.9,image/webp,*/*;q=0.8")
            .http1();
        let reply = app.net.request(&call).await?;
        if reply.failed() {
            let reason = reply.error.unwrap_or_else(|| reply.status.to_string());
            return Err(format!("Twitch page fetch failed: {reason}"));
        }
        let body = match reply.body.as_str() {
            Some(text) => text.to_owned(),
            None => js::stringify(&reply.body),
        };
        match regex_captures!(r#"clientId="([A-Za-z0-9_]+)""#, &body) {
            Some((_, client)) => identity.client = client.to_owned(),
            None => log!("warn", "Twitch", "Could not extract dynamic Client-ID, using fallback."),
        }
        let cookies = reply.headers.get_all("set-cookie").iter().filter_map(|value| value.to_str().ok());
        let unique = cookies.into_iter().find(|cookie| cookie.contains("unique_id="));
        if let Some((_, device)) = unique.and_then(|cookie| regex_captures!("unique_id=([^;]+);", cookie)) {
            identity.device = Some(device.to_owned());
        }
        if identity.device.is_none() {
            log!("warn", "Twitch", "Could not extract unique device ID from cookies.");
        }
        app.credentials.set("twitch_client_id", identity.client.clone().into(), WEEK_MS);
        if let Some(device) = &identity.device {
            app.credentials.set("twitch_device_id", device.clone().into(), WEEK_MS);
        }
        log!("info", "Twitch", "Twitch source primed. Client ID: {}", identity.client);
        Ok(())
    }

    async fn gql(&self, app: &App, payload: Value) -> Result<Value, String> {
        let mut call = Call::post(GQL, payload).header("Content-Type", "application/json").plain().http1();
        {
            let identity = self.identity.read().await;
            call = call.header("Client-ID", identity.client.clone());
            if let Some(device) = &identity.device {
                call = call.header("X-Device-ID", device.clone());
            }
        }
        let reply = app.net.request(&call).await?;
        if reply.failed() {
            let reason = reply.error.unwrap_or_else(|| reply.status.to_string());
            return Err(format!("Twitch GraphQL request failed: {reason}"));
        }
        Ok(reply.body)
    }

    async fn clip(&self, app: &App, slug: &str) -> Result<Value, String> {
        let payload = json!({
            "operationName": "ClipsView",
            "query": CLIP_QUERY,
            "variables": {"slug": slug},
            "extensions": persisted("0d6d8d951d3b5305a3f2a0f2661b8a6a6d25dc042b155d8df8586905f0a0f435")
        });
        Ok(js::at(&self.gql(app, payload).await?, "data.clip").clone())
    }

    async fn load_clip(&self, app: &App, slug: &str, url: &str) -> Loaded {
        let clip = self.clip(app, slug).await?;
        if !js::truthy(&clip) {
            return Ok(failed("Clip not found.", "common"));
        }
        let identifier = js::to_text(&clip["slug"]);
        listed(Listed {
            identifier: &identifier,
            uri: url,
            title: text_or(&clip["title"], "Twitch Clip"),
            author: text_or(js::at(&clip, "broadcaster.displayName"), "Unknown"),
            length: (clip["durationSeconds"].as_f64().unwrap_or_default() * 1000.0).floor(),
            live: false,
            artwork: clip["thumbnailURL"].as_str().map(str::to_owned),
        })
    }

    async fn load_vod(&self, app: &App, id: &str, url: &str) -> Loaded {
        let payload = json!({
            "operationName": "VideoMetadata",
            "variables": {"videoID": id, "channelLogin": ""},
            "extensions": persisted("226edb3e692509f727fd56821f5653c05740242c82b0388883e0c0e75dcbf687")
        });
        let reply = self.gql(app, payload).await?;
        let video = js::at(&reply, "data.video");
        if !js::truthy(video) {
            return Ok(failed("VOD not found.", "common"));
        }
        let artwork = video["previewThumbnailURL"]
            .as_str()
            .map(|url| url.replacen("{width}", "640", 1).replacen("{height}", "360", 1));
        listed(Listed {
            identifier: id,
            uri: url,
            title: text_or(&video["title"], "Twitch VOD"),
            author: text_or(js::at(video, "owner.displayName"), "Unknown"),
            length: (video["lengthSeconds"].as_f64().unwrap_or_default() * 1000.0).floor(),
            live: false,
            artwork,
        })
    }

    async fn load_channel(&self, app: &App, channel: &str, url: &str) -> Loaded {
        let login = channel.to_lowercase();
        let payload = json!({
            "operationName": "StreamMetadata",
            "variables": {"channelLogin": login},
            "extensions": persisted("1c719a40e481453e5c48d9bb585d971b8b372f8ebb105b17076722264dfa5b3e")
        });
        let reply = self.gql(app, payload).await?;
        if js::at(&reply, "data.user.stream.type") != "live" {
            return Ok(failed("Channel is not currently live.", "common"));
        }
        listed(Listed {
            identifier: &login,
            uri: url,
            title: text_or(js::at(&reply, "data.user.lastBroadcast.title"), "Twitch Live Stream"),
            author: channel.to_owned(),
            length: 0.0,
            live: true,
            artwork: Some(format!("https://static-cdn.jtvnw.net/previews-ttv/live_user_{login}-640x360.jpg")),
        })
    }

    async fn live_url(&self, app: &App, channel: &str) -> Loaded {
        let login = channel.to_lowercase();
        let payload = json!({
            "operationName": "PlaybackAccessToken_Template",
            "query": LIVE_QUERY,
            "variables": {
                "isLive": true,
                "login": login,
                "isVod": false,
                "vodID": "",
                "playerType": "site",
                "platform": "web"
            }
        });
        let reply = self.gql(app, payload).await?;
        let token = js::at(&reply, "data.streamPlaybackAccessToken");
        if !js::truthy(token) {
            return Err(String::from("Failed to obtain live playback access token."));
        }
        let pairs = [("player_type", "site"), ("allow_source", "true"), ("allow_audio_only", "true")];
        let url = format!("{USHER}/api/channel/hls/{login}.m3u8?{}", signed(&pairs, token));
        let reply = app.net.request(&Call::get(url).http1()).await?;
        let Some(playlist) = reply.body.as_str().filter(|_| !reply.failed()) else {
            let reason = reply.error.unwrap_or_else(|| reply.status.to_string());
            return Err(format!("Failed to fetch HLS master playlist: {reason}"));
        };
        let url = best_variant(playlist).ok_or("No compatible variants found in HLS playlist.")?;
        Ok(json!({"url": url, "protocol": "hls", "format": "mpegts"}))
    }

    async fn clip_url(&self, app: &App, slug: &str) -> Loaded {
        let clip = self.clip(app, slug).await?;
        let qualities = clip["videoQualities"].as_array().filter(|list| !list.is_empty());
        let qualities = qualities.ok_or("Clip metadata lookup failed.")?;
        let rank = |quality: &Value| js::parse_int(&js::to_text(&quality["quality"])).unwrap_or_default();
        let best = qualities.iter().rev().max_by_key(|quality| rank(quality));
        let best = best.ok_or("No playable qualities identified for clip.")?;
        let payload = json!({
            "operationName": "ClipAccessToken",
            "query": CLIP_TOKEN_QUERY,
            "variables": {
                "slug": slug,
                "params": {"platform": "web", "playerBackend": "mediaplayer", "playerType": "embed"}
            }
        });
        let reply = self.gql(app, payload).await?;
        let token = js::at(&reply, "data.clip.playbackAccessToken");
        if !js::truthy(token) {
            return Err(String::from("Failed to obtain clip playback access token."));
        }
        let url = format!("{}?{}", js::to_text(&best["sourceURL"]), signed(&[], token));
        Ok(json!({"url": url, "protocol": "https", "format": "mp4"}))
    }

    async fn vod_url(&self, app: &App, id: &str) -> Loaded {
        let payload = json!({
            "operationName": "PlaybackAccessToken_Template",
            "query": VOD_QUERY,
            "variables": {"isVod": true, "vodID": id, "playerType": "site", "platform": "web"}
        });
        let reply = self.gql(app, payload).await?;
        let token = js::at(&reply, "data.videoPlaybackAccessToken");
        if !js::truthy(token) {
            return Err(String::from("Failed to obtain VOD playback access token."));
        }
        let pairs = [("player_type", "html5"), ("allow_source", "true"), ("allow_audio_only", "true")];
        let url = format!("{USHER}/vod/{id}.m3u8?{}", signed(&pairs, token));
        Ok(json!({"url": url, "protocol": "hls", "format": "mpegts"}))
    }
}

impl Source for Twitch {
    fn traits(&self) -> Traits {
        Traits { patterns: vec![Regex::clone(&LINK)], priority: 70, ..Traits::default() }
    }

    fn setup<'a>(&'a self, app: &'a App) -> Task<'a, bool> {
        async move {
            match self.prime(app).await {
                Ok(()) => true,
                Err(reason) => {
                    log!("error", "Twitch", "Failed to bootstrap Twitch source: {reason}");
                    false
                }
            }
        }
        .boxed()
    }

    fn search<'a>(&'a self, _app: &'a App, _query: &'a str, _term: &'a str, _kind: &'a str) -> Task<'a, Loaded> {
        async { Ok(failed("Twitch source does not support catalog search.", "common")) }.boxed()
    }

    fn resolve<'a>(&'a self, app: &'a App, url: &'a str) -> Task<'a, Loaded> {
        async move {
            let result = match resource(url) {
                Some(Resource::Clip(slug)) => self.load_clip(app, slug, url).await,
                Some(Resource::Vod(id)) => self.load_vod(app, id, url).await,
                Some(Resource::Channel(channel)) => self.load_channel(app, channel, url).await,
                None => return Ok(empty()),
            };
            result.or_else(|reason| Ok(failed(&reason, "fault")))
        }
        .boxed()
    }

    fn audio<'a>(&'a self, app: &'a App, request: StreamRequest<'a>) -> Task<'a, Audio> {
        async move {
            if request.protocol != "hls" {
                let refusal = |status| (status != 200).then(|| format!("Direct stream fetch failed: {status}"));
                return streams::fetch_typed(app, Call::get(request.url).http1(), "video/mp4", refusal).await;
            }
            let hls = Hls {
                url: request.url.to_owned(),
                headers: Vec::new(),
                proxy: None,
                segmented: false,
                start: request.start,
                rewrite: None,
            };
            Ok(AudioStream::new(hls::open(app, hls), Some(String::from("mpegts"))))
        }
        .boxed()
    }

    fn track_url<'a>(&'a self, app: &'a App, track: &'a TrackInfo, _want: Want) -> Task<'a, Loaded> {
        async move {
            let result = match resource(track.uri.as_deref().unwrap_or_default()) {
                Some(Resource::Clip(slug)) => self.clip_url(app, slug).await,
                Some(Resource::Vod(id)) => self.vod_url(app, id).await,
                Some(Resource::Channel(channel)) => self.live_url(app, channel).await,
                None => return Ok(exception("Invalid Twitch URI provided.", "common")),
            };
            result.or_else(|reason| Ok(exception(&reason, "fault")))
        }
        .boxed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_are_placed_in_the_original_order() {
        let token = json!({"value": "v", "signature": "s"});
        assert_eq!(
            signed(&[("player_type", "site"), ("allow_source", "true")], &token),
            "player_type=site&token=v&sig=s&allow_source=true"
        );
        assert_eq!(signed(&[], &token), "token=v&sig=s");
    }
}
