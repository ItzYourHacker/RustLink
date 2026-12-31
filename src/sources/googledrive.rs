use futures_util::FutureExt;
use lazy_regex::{Lazy, Regex, lazy_regex, regex_captures, regex_captures_iter, regex_find, regex_is_match};
use serde_json::{Value, json};
use sha1::{Digest, Sha1};

use super::{Audio, Loaded, Source, Task, Traits, Want, decode_component, track_of};
use crate::app::App;
use crate::js;
use crate::log;
use crate::net::{Call, Payload};
use crate::resuming::Resuming;
use crate::streams::{AudioStream, StreamRequest};
use crate::track::{self, TrackInfo};

static FILE: Lazy<Regex> = lazy_regex!(
    r"https?://(?:docs|drive|drive\.usercontent)\.google\.com/(?:(?:uc|open|download)\?.*?id=|file/d/)([a-zA-Z0-9_-]{28,})"
);
static PLAYER: Lazy<Regex> = lazy_regex!(r"https?://video\.google\.com/get_player\?.*?docid=([a-zA-Z0-9_-]{28,})");
static FOLDER: Lazy<Regex> = lazy_regex!(r"https?://(?:docs|drive)\.google\.com/drive/folders/([a-zA-Z0-9_-]{28,})");
const KEY: &str = "AIzaSyDVQw45DwoYh632gvsP5vPDqEKvb-Ywnb8";
const AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/146.0.0.0 Safari/537.36";
const ORIGIN: &str = "https://drive.google.com";
const BOUNDARY: &str = "=====vc17a3rwnndj=====";
const UNKNOWN: &str = "Unknown Drive File";
const FIELDS: &str = "kind%2CnextPageToken%2Citems(kind%2CmodifiedDate%2CmodifiedByMeDate%2ClastViewedByMeDate%2CfileSize%2Cowners(kind%2CpermissionId%2Cid)%2ClastModifyingUser(kind%2CpermissionId%2Cid)%2ChasThumbnail%2CthumbnailVersion%2Ctitle%2Cid%2CresourceKey%2Cshared%2CsharedWithMeDate%2CuserPermission(role)%2CexplicitlyTrashed%2CmimeType%2CquotaBytesUsed%2Ccopyable%2CfileExtension%2CsharingUser(kind%2CpermissionId%2Cid)%2Cspaces%2Cversion%2CteamDriveId%2ChasAugmentedPermissions%2CcreatedDate%2CtrashingUser(kind%2CpermissionId%2Cid)%2CtrashedDate%2Cparents(id)%2CshortcutDetails(targetId%2CtargetMimeType%2CtargetLookupStatus)%2Ccapabilities(canCopy%2CcanDownload%2CcanEdit%2CcanAddChildren%2CcanDelete%2CcanRemoveChildren%2CcanShare%2CcanTrash%2CcanRename%2CcanReadTeamDrive%2CcanMoveTeamDriveItem)%2Clabels(starred%2Ctrashed%2Crestricted%2Cviewed))%2CincompleteSearch";

pub struct GoogleDrive {
    cookies: Option<String>,
}

struct Session {
    cookie: String,
    authorization: Option<String>,
}

fn sid_header(cookies: &str, origin: &str, now: i64) -> Option<String> {
    let mut found = std::collections::HashMap::new();
    for cookie in cookies.split(';') {
        let (name, value) = cookie.split_once('=').unwrap_or((cookie, ""));
        let (name, value) = (js::trim(name), js::trim(value));
        if !name.is_empty() && !value.is_empty() {
            found.insert(name, value);
        }
    }
    let secret = found.get("SAPISID").or_else(|| found.get("__Secure-3PAPISID"))?;
    let digest = Sha1::digest(format!("{now} {secret} {origin}").as_bytes());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    Some(format!("SAPISIDHASH {now}_{hex}"))
}

fn entities(text: &str) -> String {
    let plain = [("&#39;", "'"), ("&quot;", "\""), ("&amp;", "&"), ("&lt;", "<"), ("&gt;", ">")]
        .iter()
        .fold(text.to_owned(), |text, (entity, plain)| text.replace(entity, plain));
    js::trim(&plain).to_owned()
}

fn normal_title(title: &str) -> String {
    let title = js::trim(&title.replacen(" - Google Drive", "", 1)).to_owned();
    if regex_is_match!("virus scan warning"i, &title) { String::new() } else { title }
}

fn disposition_name(disposition: &str) -> Option<String> {
    let cleaned = |name: &str| {
        let kept: String = name.chars().filter(|c| !r#"\/:*?"<>|"#.contains(*c)).collect();
        Some(js::trim(&kept).to_owned()).filter(|name| !name.is_empty())
    };
    if let Some((_, encoded)) = regex_captures!(r"filename\*\s*=\s*UTF-8''([^;]+)"i, disposition)
        && let Ok(decoded) = decode_component(encoded)
    {
        return cleaned(&decoded);
    }
    cleaned(regex_captures!(r#"filename\s*=\s*"([^"]+)""#i, disposition)?.1)
}

fn format_of(title: &str) -> String {
    regex_captures!(r"\.([a-zA-Z0-9]+)$", title).map_or_else(|| String::from("mp3"), |(_, ext)| ext.to_lowercase())
}

fn track(identifier: &str, length: f64, title: Value, uri: &str, artwork: String) -> Value {
    json!({
        "identifier": identifier,
        "isSeekable": true,
        "author": "Google Drive",
        "length": track::number(length),
        "isStream": false,
        "position": 0,
        "title": title,
        "uri": uri,
        "artworkUrl": artwork,
        "isrc": null,
        "sourceName": "googledrive"
    })
}

fn encoded(info: Value) -> Loaded {
    let mut built = track_of(info, json!({}))?;
    built["info"].as_object_mut().map(|info| info.shift_remove("details"));
    Ok(built)
}

fn thumbnail(id: &str) -> String {
    format!("https://lh3.googleusercontent.com/d/{id}")
}

fn viewing(id: &str) -> String {
    format!("{ORIGIN}/file/d/{id}/view")
}

fn page_call(url: &str) -> Call {
    Call::get(url).header("User-Agent", AGENT).header("Accept-Language", "en-US,en;q=0.5")
}

fn playlist(name: String, tracks: Vec<Value>) -> Value {
    let data = json!({"info": {"name": name, "selectedTrack": 0}, "tracks": tracks, "pluginInfo": {}});
    json!({"loadType": "playlist", "data": data})
}

async fn embedded(app: &App, folder: &str) -> Result<Option<Value>, String> {
    let url = format!("{ORIGIN}/embeddedfolderview?id={folder}#list");
    let reply = app.net.request(&page_call(&url)).await?;
    let Some(html) = reply.body.as_str() else { return Ok(None) };
    let title = regex_captures!("<title>(.*?)</title>"i, html)
        .filter(|(_, title)| !title.is_empty())
        .map_or_else(|| String::from("Google Drive Folder"), |(_, title)| entities(title));
    let mut tracks = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for found in regex_captures_iter!(
        r#"<div class="flip-entry" id="entry-([A-Za-z0-9_-]{20,})"[\s\S]*?<a href="https://drive\.google\.com/file/d/([A-Za-z0-9_-]{20,})/view[^"]*"[\s\S]*?drive-thirdparty\.googleusercontent\.com/(?:128|16)/type/([^"/]+/[^"/]+)[\s\S]*?<div class="flip-entry-title">([\s\S]*?)</div>"#,
        html
    ) {
        let group = |index: usize| found.get(index).map_or("", |found| found.as_str());
        let (id, mime) = (group(2), entities(group(3)));
        let playable = mime.starts_with("audio/") || mime.starts_with("video/");
        if !playable || !seen.insert(id.to_owned()) {
            continue;
        }
        let name = entities(group(4));
        let name = if name.is_empty() { format!("Google Drive File {id}") } else { name };
        tracks.push(encoded(track(id, 0.0, name.into(), &viewing(id), thumbnail(id)))?);
    }
    Ok((!tracks.is_empty()).then(|| playlist(title, tracks)))
}

impl GoogleDrive {
    pub fn new(config: &Value) -> Self {
        let cookies = config["cookies"].as_str().filter(|cookies| !cookies.is_empty());
        Self { cookies: cookies.map(str::to_owned) }
    }

    async fn session(&self, app: &App, url: &str) -> Result<Session, String> {
        let reply = app.net.request(&page_call(url)).await?;
        let set: Vec<&str> = reply
            .headers
            .get_all("set-cookie")
            .iter()
            .filter_map(|value| value.to_str().ok()?.split(';').next())
            .collect();
        let cookie = self.cookies.clone().unwrap_or_else(|| set.join("; "));
        let authorization = sid_header(&cookie, ORIGIN, js::now_ms() / 1000);
        Ok(Session { cookie, authorization })
    }

    async fn disposition(&self, app: &App, id: &str, cookie: &str) -> Option<String> {
        let url = format!("{ORIGIN}/uc?id={id}&export=download&authuser=0");
        let mut probe = Call::get(url).header("User-Agent", AGENT).header("Referer", "https://drive.google.com/");
        if !cookie.is_empty() {
            probe = probe.header("Cookie", cookie);
        }
        probe.max_redirects = 10;
        let response = app.net.stream(&probe.http1()).await.ok()?;
        let header = response.headers().get("content-disposition")?;
        disposition_name(&header.as_bytes().iter().map(|byte| char::from(*byte)).collect::<String>())
    }

    async fn file(&self, app: &App, id: &str, url: &str) -> Loaded {
        let session = self.session(app, url).await?;
        let api = format!("https://content-workspacevideo-pa.googleapis.com/v1/drive/media/{id}/playback?key={KEY}");
        let mut call = Call::get(api)
            .header("Referer", "https://drive.google.com/")
            .header("Origin", ORIGIN)
            .header("User-Agent", AGENT);
        if let Some(authorization) = &session.authorization {
            call = call.header("Authorization", authorization.as_str());
        }
        if !session.cookie.is_empty() {
            call = call.header("Cookie", session.cookie.as_str());
        }
        let reply = app.net.request(&call).await?;
        let mut title = String::from(UNKNOWN);
        let mut duration = 0.0;
        let metadata = &reply.body["mediaMetadata"];
        if reply.error.is_none() && js::truthy(metadata) {
            if let Some(found) = metadata["title"].as_str().map(normal_title).filter(|title| !title.is_empty()) {
                title = found;
            }
            let seconds = &metadata["duration"];
            if js::truthy(seconds) {
                let seconds = js::parse_float(&js::to_text(seconds)).unwrap_or(f64::NAN);
                duration = js::round(seconds * 1000.0);
            }
        }
        if let Some(name) = self.disposition(app, id, &session.cookie).await {
            title = name;
        }
        if title == UNKNOWN {
            let url = format!("{ORIGIN}/uc?id={id}&export=download");
            let call = Call::get(url).header("User-Agent", AGENT).header("Cookie", session.cookie.as_str());
            let reply = app.net.request(&call).await?;
            let found = regex_captures!("<title>(.*?)</title>", reply.text()).map(|(_, title)| normal_title(title));
            if let Some(found) = found.filter(|title| !title.is_empty()) {
                title = found;
            }
        }
        Ok(track(id, duration, title.into(), url, thumbnail(id)))
    }

    async fn batch(&self, app: &App, folder: &str, url: &str) -> Loaded {
        let session = self.session(app, url).await?;
        let reply = app.net.request(&page_call(url).header("Cookie", session.cookie.as_str())).await?;
        let page = reply.body.as_str().ok_or("Failed to load folder page")?;
        let (_, key) = regex_captures!(r#""([A-Za-z0-9_]{39})""#, page).ok_or("API Key not found in folder page")?;
        let name = regex_captures!("<title>(.*?)</title>", page).filter(|(_, title)| !title.is_empty()).map_or_else(
            || String::from("Google Drive Folder"),
            |(_, title)| js::trim(&title.replacen(" - Google Drive", "", 1)).to_owned(),
        );
        let content = format!("multipart/mixed; boundary=\"{BOUNDARY}\"");
        let mut tracks = Vec::new();
        let mut token = String::new();
        loop {
            let path = format!(
                "/drive/v2beta/files?openDrive=true&reason=102&syncType=0&errorRecovery=false&q=trashed%20%3D%20false%20and%20'{folder}'%20in%20parents&fields={FIELDS}&appDataFilter=NO_APP_DATA&spaces=drive&pageToken={token}&maxResults=50&supportsTeamDrives=true&includeItemsFromAllDrives=true&corpora=default&orderBy=folder%2Ctitle_natural%20asc&retryCount=0&key={key} HTTP/1.1"
            );
            let body = format!(
                "--{BOUNDARY}\r\ncontent-type: application/http\r\ncontent-transfer-encoding: binary\r\n\r\nGET {path}\r\n\r\n--{BOUNDARY}--\r\n"
            );
            let batch = format!(
                "https://clients6.google.com/batch/drive/v2beta?key={key}&$ct={}",
                js::encode_uri_component(&content)
            );
            let mut call = Call::new(http::Method::POST, batch)
                .header("Content-Type", content.as_str())
                .header("Origin", ORIGIN)
                .header("User-Agent", AGENT)
                .header("Accept-Language", "en-US,en;q=0.5");
            call.payload = Payload::Text(body);
            if let Some(authorization) = &session.authorization {
                call = call.header("Authorization", authorization.as_str());
            }
            if !session.cookie.is_empty() {
                call = call.header("Cookie", session.cookie.as_str());
            }
            let reply = app.net.request(&call).await?;
            let text = reply.body.as_str().ok_or("Invalid batch response")?;
            let Some(found) = regex_find!(r"\{[\s\S]*\}", text) else {
                return Err(String::from(if text.contains("400 Bad Request") {
                    "Google Drive API rejected batch request (400 Bad Request). Are cookies properly configured?"
                } else {
                    "No JSON found in batch response"
                }));
            };
            let data: Value = serde_json::from_str(found).map_err(|error| error.to_string())?;
            if js::truthy(&data["error"]) {
                let message = &data["error"]["message"];
                let known = js::truthy(message).then(|| js::to_text(message));
                return Err(known.unwrap_or_else(|| String::from("Unknown API error")));
            }
            for item in data["items"].as_array().into_iter().flatten() {
                let mime = item["mimeType"].as_str().unwrap_or_default();
                if !mime.starts_with("audio/") && !mime.starts_with("video/") {
                    continue;
                }
                let id = js::to_text(&item["id"]);
                let artwork = if js::truthy(&item["hasThumbnail"]) {
                    thumbnail(&id)
                } else {
                    String::from("https://ssl.gstatic.com/images/branding/product/2x/drive_2020q4_48dp.png")
                };
                tracks.push(encoded(track(&id, 0.0, item["title"].clone(), &viewing(&id), artwork))?);
            }
            let next = &data["nextPageToken"];
            if !js::truthy(next) {
                break;
            }
            token = js::to_text(next);
        }
        Ok(playlist(name, tracks))
    }

    async fn load(&self, app: &App, url: &str) -> Loaded {
        if let Some(folder) = FOLDER.captures(url).and_then(|found| found.get(1)) {
            let folder = folder.as_str();
            let result = match embedded(app, folder).await {
                Ok(Some(found)) => Ok(found),
                Ok(None) => self.batch(app, folder, url).await,
                Err(reason) => Err(reason),
            };
            return result.or_else(|reason| {
                let message = format!("Folder resolution failed: {reason}");
                Ok(json!({"loadType": "error", "exception": {"message": message, "severity": "common"}}))
            });
        }
        let found = FILE.captures(url).or_else(|| PLAYER.captures(url)).and_then(|found| found.get(1));
        let Some(id) = found else { return Ok(json!({"loadType": "empty", "data": null})) };
        let info = self.file(app, id.as_str(), url).await?;
        Ok(json!({"loadType": "track", "data": encoded(info)?}))
    }
}

fn confirm_token(html: &str) -> Option<&str> {
    let linked = regex_captures!("[?&]confirm=([a-zA-Z0-9_-]+)", html);
    linked.or_else(|| regex_captures!(r#"name="confirm"\s+value="([a-zA-Z0-9_-]+)""#i, html)).map(|(_, token)| token)
}

impl Source for GoogleDrive {
    fn traits(&self) -> Traits {
        Traits {
            search_terms: &["gdsearch"],
            patterns: vec![Regex::clone(&FILE), Regex::clone(&PLAYER), Regex::clone(&FOLDER)],
            priority: 90,
            ..Traits::default()
        }
    }

    fn setup<'a>(&'a self, _app: &'a App) -> Task<'a, bool> {
        async {
            log!("info", "Sources", "Google Drive source initialized");
            true
        }
        .boxed()
    }

    fn search<'a>(&'a self, _app: &'a App, _query: &'a str, _term: &'a str, _kind: &'a str) -> Task<'a, Loaded> {
        async { Ok(json!({"loadType": "empty", "data": null})) }.boxed()
    }

    fn resolve<'a>(&'a self, app: &'a App, url: &'a str) -> Task<'a, Loaded> {
        async move { self.load(app, url).await }.boxed()
    }

    fn audio<'a>(&'a self, app: &'a App, request: StreamRequest<'a>) -> Task<'a, Audio> {
        async move {
            let session = self.session(app, &viewing(&request.track.identifier)).await?;
            let call = |url: &str| {
                let mut call =
                    Call::get(url).header("User-Agent", AGENT).header("Referer", "https://drive.google.com/");
                if !session.cookie.is_empty() {
                    call = call.header("Cookie", session.cookie.as_str());
                }
                call.max_redirects = 10;
                call
            };
            let open = |url: String| async move {
                let response = app.net.stream(&call(&url).http1()).await;
                let response = response.map_err(|reason| format!("Drive stream error: {reason}"))?;
                let status = response.status().as_u16();
                if status >= 400 { Err(format!("Drive returned status {status}")) } else { Ok(response) }
            };
            let kind_of = |response: &reqwest::Response| {
                let kind = response.headers().get("content-type").and_then(|kind| kind.to_str().ok());
                kind.unwrap_or_default().to_owned()
            };
            let mut response = open(request.url.to_owned()).await?;
            let mut kind = kind_of(&response);
            if kind.contains("text/html") {
                let page = app.net.request(&call(response.url().as_str())).await?;
                let refused = |why: &str| format!("Failed to bypass Drive confirmation ({why})");
                let html = page.body.as_str().ok_or_else(|| refused("invalid HTML response"))?;
                let token = confirm_token(html).ok_or_else(|| refused("missing token"))?;
                let id = &request.track.identifier;
                let confirmed = format!(
                    "https://drive.usercontent.google.com/download?id={id}&export=download&confirm={token}&authuser=0"
                );
                response = open(confirmed).await?;
                kind = kind_of(&response);
                if kind.contains("text/html") {
                    return Err(refused("received HTML"));
                }
            }
            if kind.is_empty() {
                kind = Some(format_of(&request.track.title))
                    .filter(|kind| !kind.is_empty())
                    .unwrap_or_else(|| "mp3".into());
            }
            let resuming = Resuming::new(app, call(response.url().as_str()).http1())
                .without_id3(&kind, request.url)
                .refreshing(app, request.track);
            Ok(AudioStream::new(resuming.start(response), Some(kind)))
        }
        .boxed()
    }

    fn track_url<'a>(&'a self, _app: &'a App, track: &'a TrackInfo, _want: Want) -> Task<'a, Loaded> {
        async move {
            let url = format!("{ORIGIN}/uc?id={}&export=download&authuser=0", track.identifier);
            Ok(json!({"url": url, "format": format_of(&track.title)}))
        }
        .boxed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headers_and_names_are_read_like_the_original() {
        let header = sid_header("a=1; SAPISID=s3cr3t", ORIGIN, 1);
        assert_eq!(header.map(|header| header.len()), Some("SAPISIDHASH 1_".len() + 40));
        assert_eq!(sid_header("a=1", ORIGIN, 1), None);
        assert_eq!(disposition_name("attachment; filename*=UTF-8''a%20b%3F.mp3"), Some(String::from("a b.mp3")));
        assert_eq!(disposition_name("attachment; filename=\"x:y.ogg\""), Some(String::from("xy.ogg")));
        assert_eq!(format_of("x.OGG"), "ogg");
    }
}
