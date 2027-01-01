use std::time::Instant;

use super::*;
use crate::sources::youtube::cipher::Scrambled;

const REFUSED: &str = "URL pre-flight failed. Status: 403";
const REFUSED_RETRIES: usize = 2;

#[derive(Clone, Default)]
struct Format {
    itag: Value,
    mime: Value,
    quality_label: Value,
    bitrate: Value,
    audio_quality: Value,
    url: Value,
    signature_cipher: Value,
    audio_track: Value,
}

struct Chosen {
    index: usize,
    url: String,
}

impl Format {
    fn new(value: &Value) -> Self {
        let field = |name: &str| js::at(value, name).clone();
        Self {
            itag: field("itag"),
            mime: field("mimeType"),
            quality_label: field("qualityLabel"),
            bitrate: field("bitrate"),
            audio_quality: field("audioQuality"),
            url: field("url"),
            signature_cipher: field("signatureCipher"),
            audio_track: field("audioTrack"),
        }
    }

    fn to_json(&self) -> Value {
        let fields = [
            ("itag", &self.itag),
            ("mimeType", &self.mime),
            ("qualityLabel", &self.quality_label),
            ("bitrate", &self.bitrate),
            ("audioQuality", &self.audio_quality),
            ("url", &self.url),
            ("signatureCipher", &self.signature_cipher),
            ("audioTrack", &self.audio_track),
        ];
        let present = fields.into_iter().filter(|(_, value)| !value.is_null());
        Value::Object(present.map(|(name, value)| (name.to_owned(), value.clone())).collect())
    }
}

fn targets(app: &App, config: &Value, itag: Option<f64>) -> Vec<f64> {
    if let Some(itag) = itag.filter(|itag| *itag != 0.0) {
        return vec![itag];
    }
    let target = js::at(config, "targetItag");
    if js::truthy(target) {
        return vec![js::parse_number(&js::to_text(target))];
    }
    let quality =
        app.setting("playback.audio.quality").as_str().filter(|quality| !quality.is_empty()).unwrap_or("high");
    let mut itags: Vec<f64> = match quality {
        "high" => vec![251.0, 250.0, 140.0],
        "medium" => vec![250.0, 140.0],
        "low" => vec![249.0, 250.0, 140.0],
        "lowest" => vec![249.0, 139.0],
        _ => Vec::new(),
    };
    for extra in js::at(config, "allowItag").as_array().into_iter().flatten().filter_map(Value::as_f64) {
        if !itags.contains(&extra) {
            itags.push(extra);
        }
    }
    itags
}

fn container(mime: Option<&str>, is_stream: bool) -> Value {
    let Some(mime) = mime.map(str::to_lowercase) else { return Value::Null };
    let known = [("opus", "webm/opus"), ("mp4", "mp4"), ("mp3", "mp3"), ("aac", "aac")];
    match known.iter().find(|(name, _)| mime.contains(name)) {
        Some((_, format)) => (*format).into(),
        None if is_stream => "mpegts".into(),
        None => Value::Null,
    }
}

fn itag_list(itags: impl Iterator<Item = String>) -> String {
    itags.collect::<Vec<_>>().join(", ")
}

struct Mark<'a> {
    marks: &'a Mutex<HashSet<String>>,
    key: String,
}

impl<'a> Mark<'a> {
    fn set(marks: &'a Mutex<HashSet<String>>, key: String) -> Option<Self> {
        let is_new = marks.lock().ok()?.insert(key.clone());
        is_new.then(|| Self { marks, key })
    }
}

impl Drop for Mark<'_> {
    fn drop(&mut self) {
        if let Ok(mut marks) = self.marks.lock() {
            marks.remove(&self.key);
        }
    }
}

impl YouTube {
    async fn open_format(&self, app: &App, category: &str, format: &Format, script: Option<&str>) -> Option<String> {
        let mut url = filled(&format.url).map(str::to_owned);
        let mut signature = None;
        let mut n = None;
        let mut key = None;
        if let Some(sealed) = filled(&format.signature_cipher) {
            let part = |name: &str| {
                parse_query(sealed.as_bytes()).find(|(key, _)| key == name).map(|(_, value)| value.into_owned())
            };
            url = part("url").filter(|url| !url.is_empty());
            signature = part("s");
            key = part("sp").filter(|key| !key.is_empty()).or_else(|| Some(String::from("sig")));
            n = part("n");
        }
        let Some(script) = script else {
            return url.filter(|_| signature.as_deref().is_none_or(str::is_empty));
        };
        let url = url?;
        let scrambled =
            Scrambled { url: &url, signature: signature.as_deref(), signature_key: key.as_deref(), n: n.as_deref() };
        match self.cipher.unscramble(app, scrambled, script).await {
            Ok(url) => Some(url),
            Err(reason) => {
                log!("warn", category, "Failed to resolve format URL for itag {}: {reason}", js::to_text(&format.itag));
                None
            }
        }
    }

    async fn pick_stream(
        &self,
        app: &App,
        client: &Client,
        response: &Value,
        track: &TrackInfo,
        itag: Option<f64>,
    ) -> Loaded {
        let category = &format!("youtube-{}", client.name);
        let streaming = js::at(response, "streamingData");
        if !js::truthy(streaming) {
            log!("error", category, "No streaming data found for {}", track.identifier);
            return Ok(failure("No streaming data available.", "common", Some("UpstreamNoStream")));
        }
        let itags = targets(app, &self.config, itag);
        let listed = |name: &str| js::at(streaming, name).as_array().into_iter().flatten();
        let mut formats: Vec<Format> = listed("adaptiveFormats").chain(listed("formats")).map(Format::new).collect();
        if let Some(wanted) = track.audio_track.as_deref().filter(|wanted| !wanted.is_empty()) {
            let is_wanted = |format: &Format| js::at(&format.audio_track, "id") == wanted;
            if formats.iter().any(is_wanted) {
                log!("debug", category, "Found requested audio track: {wanted}");
                formats.retain(is_wanted);
            } else if formats.iter().any(|format| js::truthy(&format.audio_track)) {
                log!("warn", category, "Requested audio track {wanted} not found in client {}.", client.name);
                let message = "Requested audio track not available in this client.";
                return Ok(failure(message, "common", Some("AudioTrackNotFound")));
            }
        } else if formats.iter().any(|format| js::truthy(js::at(&format.audio_track, "audioIsDefault"))) {
            log!("debug", category, "Using default audio track.");
            formats.retain(|format| js::truthy(js::at(&format.audio_track, "audioIsDefault")));
        }
        let script = if client.needs_script {
            let script = self.cipher.script(app).await?;
            if script.is_none() {
                let message = "Failed to obtain player script for deciphering.";
                log!("error", category, "{message} Cannot extract stream data.");
                return Ok(failure(message, "fault", Some("Internal")));
            }
            script
        } else {
            None
        };
        let shown = itag_list(itags.iter().map(|itag| js::number_to_string(*itag)));
        log!("debug", category, "Initial target itags (from config/quality priority): {shown}");

        let rank = |format: &Format| itags.iter().position(|itag| Some(*itag) == format.itag.as_f64());
        let is_audio = |format: &Format| format.mime.as_str().is_some_and(|mime| mime.starts_with("audio/"));
        let mut candidates: Vec<(usize, usize)> = formats
            .iter()
            .enumerate()
            .filter(|(_, format)| is_audio(format))
            .filter_map(|(index, format)| rank(format).map(|rank| (rank, index)))
            .collect();
        candidates.sort_by_key(|(rank, _)| *rank);
        let shown = itag_list(candidates.iter().map(|(_, index)| js::to_text(&formats[*index].itag)));
        log!("debug", category, "Opus audio-only candidates: {shown}");

        let mut chosen = None;
        for (_, index) in candidates {
            if let Some(url) = self.open_format(app, category, &formats[index], script.as_deref()).await {
                chosen = Some(Chosen { index, url });
                break;
            }
        }
        if chosen.is_none() {
            log!("debug", category, "Opus audio-only failed. Attempting fallback to itag 18.");
            chosen = self.open_itag_18(app, category, &formats, script.as_deref()).await;
        }
        if let Some(chosen) = &chosen {
            let format = &mut formats[chosen.index];
            format.url = chosen.url.clone().into();
            log!(
                "debug",
                category,
                "Final resolved format: itag {}, mimeType {}",
                js::to_text(&format.itag),
                js::to_text(&format.mime)
            );
        }

        let playlist = js::at(streaming, "hlsManifestUrl");
        let listing: Vec<Value> = formats.iter().map(Format::to_json).collect();
        let direct =
            chosen.as_ref().map(|chosen| chosen.url.as_str()).filter(|url| !url.is_empty() && !track.is_stream);
        if direct.is_none() && !js::truthy(playlist) {
            let message = if chosen.is_none() {
                "No suitable audio stream found after all fallbacks."
            } else {
                "No suitable audio stream found."
            };
            let mut result = upstream(message);
            result["formats"] = listing.into();
            return Ok(result);
        }
        let format = chosen.as_ref().map(|chosen| &formats[chosen.index]);
        let mut result = Map::new();
        if let Some(url) = direct {
            result.insert(String::from("url"), url.into());
        }
        result.insert(String::from("protocol"), direct.map(|_| "http").into());
        result
            .insert(String::from("format"), container(format.and_then(|format| filled(&format.mime)), track.is_stream));
        if let Some(format) = format {
            result.insert(String::from("itag"), format.itag.clone());
        }
        result.insert(String::from("hlsUrl"), if js::truthy(playlist) { playlist.clone() } else { Value::Null });
        result.insert(String::from("formats"), listing.into());
        Ok(Value::Object(result))
    }

    async fn open_itag_18(
        &self,
        app: &App,
        category: &str,
        formats: &[Format],
        script: Option<&str>,
    ) -> Option<Chosen> {
        const STUB_BITRATE: f64 = 32_000.0;
        let Some((index, format)) = formats.iter().enumerate().find(|(_, format)| format.itag.as_f64() == Some(18.0))
        else {
            log!("debug", category, "Itag 18 not found in available formats.");
            return None;
        };
        if let Some(bitrate) = format.bitrate.as_f64().filter(|bitrate| *bitrate < STUB_BITRATE) {
            log!(
                "debug",
                category,
                "Itag 18 is a stub ({} bit/s); leaving it for the next client.",
                js::number_to_string(bitrate)
            );
            return None;
        }
        let opened = self.open_format(app, category, format, script).await;
        if opened.is_none() {
            log!("debug", category, "Itag 18 found but could not be resolved.");
        }
        opened.map(|url| Chosen { index, url })
    }

    async fn stream_from(
        &self,
        app: &App,
        client: &Client,
        track: &TrackInfo,
        itag: Option<f64>,
        proxy: Option<&Snapshot>,
    ) -> Loaded {
        if client.music {
            let message = format!("{} client does not provide direct track URLs.", client.key);
            return Ok(failure(&message, "common", None));
        }
        let source = if track.source_name.is_empty() { "youtube" } else { &track.source_name };
        log!("debug", client.label, "Getting stream URL for: {} (ID: {}) on {source}", track.title, track.identifier);
        if client.key == "Web"
            && let Some(result) = self.proven_stream(app, client, track, proxy).await
        {
            return Ok(result);
        }
        let viewer = self.viewer(app, true);
        let headers = self.sign_in_headers(app, client).await;
        let reply = self.player(app, client, &viewer, &track.identifier, headers, proxy).await?;
        if reply.status != 200 {
            let message = format!("Failed to get player data for stream. Status: {}", reply.status);
            log!("error", client.log, "{message}");
            return Ok(upstream(&message));
        }
        if client.key == "Android"
            && let Some(result) = adaptive_stream(client, viewer.visitor.as_deref(), &reply.body)
        {
            log!("debug", client.label, "SABR URL found for {}. Using SABR protocol.", track.identifier);
            return Ok(result);
        }
        self.pick_stream(app, client, &reply.body, track, itag).await
    }

    async fn proven_stream(
        &self,
        app: &App,
        client: &Client,
        track: &TrackInfo,
        proxy: Option<&Snapshot>,
    ) -> Option<Value> {
        self.oauth.access_token(app).await;
        let proof = app.prover.generate(app, &track.identifier, None).await?;
        let mut context = client.context(&Viewer::default());
        context["client"]["visitorData"] = proof.visitor.as_str().into();
        let mut body = json!({
            "context": context,
            "videoId": track.identifier,
            "contentCheckOk": true,
            "racyCheckOk": true,
            "serviceIntegrityDimensions": {"poToken": proof.token}
        });
        match self.signature_timestamp(app).await {
            Ok(Some(timestamp)) => {
                body["playbackContext"] = json!({"contentPlaybackContext": {"signatureTimestamp": timestamp}});
            }
            Ok(None) => {}
            Err(reason) => log!("warn", client.label, "Failed to get STS: {reason}"),
        }
        let call = Call::post(format!("{API}/youtubei/v1/player?prettyPrint=false"), body)
            .header("User-Agent", client.agent)
            .header("X-Goog-Visitor-Id", proof.visitor.as_str())
            .header("X-Youtube-Client-Name", "1")
            .header("X-Youtube-Client-Version", client.version)
            .header("Origin", "https://www.youtube.com")
            .header("Referer", format!("https://www.youtube.com/watch?v={}", track.identifier))
            .plain()
            .via(proxy.map(Snapshot::proxy));
        let reply = app.net.request(&call).await.ok()?;
        let mut found = adaptive_stream(client, Some(&proof.visitor), &reply.body)?;
        let url = filled(js::at(&found, "url"))?.to_owned();
        if let Some(script) = self.cipher.script(app).await.ok()? {
            let hidden = Scrambled { url: &url, signature: None, signature_key: None, n: None };
            match self.cipher.unscramble(app, hidden, &script).await {
                Ok(url) => {
                    found["additionalData"]["serverAbrStreamingUrl"] = url.as_str().into();
                    found["url"] = url.into();
                }
                Err(reason) => {
                    log!("warn", client.label, "Failed to resolve SABR URL via cipher server: {reason}");
                }
            }
        }
        found["additionalData"]["poToken"] = proof.token.into();
        Some(found)
    }

    fn remember(&self, app: &App, track: &TrackInfo, result: &Value) {
        app.track_cache.set(&cache_key(track), result.clone(), URL_LIFETIME_MS);
    }

    fn cached(&self, app: &App, track: &TrackInfo) -> Option<Value> {
        let cached = app.track_cache.get(&cache_key(track))?;
        let proxy = filled(js::at(&cached, "additionalData.proxy.url"));
        if proxy.is_none_or(|url| self.proxies.contains(url)) {
            log!("debug", "YouTube", "Using cached URL for {}", track.identifier);
            return Some(cached);
        }
        log!("debug", "YouTube", "Cached proxy for {} is no longer in config. Forcing refresh...", track.identifier);
        None
    }

    async fn probe(
        &self,
        app: &App,
        url: &str,
        proxy: Option<&Snapshot>,
        started: Instant,
    ) -> Result<(u16, Option<u64>), String> {
        let call = Call::get(url).header("Range", "bytes=0-0").http1().via(proxy.map(Snapshot::proxy));
        let response = app.net.stream(&call).await?;
        let status = response.status().as_u16();
        if let Some(proxy) = proxy {
            self.proxies.report(&proxy.url, matches!(status, 200 | 206), status, started.elapsed());
        }
        let header = |name: &str| response.headers().get(name).and_then(|value| value.to_str().ok());
        let total = header("content-range")
            .and_then(|range| regex_captures!("/([0-9]+)", range))
            .and_then(|(_, total)| total.parse().ok());
        let length = total
            .filter(|total| *total > 0)
            .or_else(|| header("content-length").and_then(|length| length.parse().ok()));
        Ok((status, length))
    }

    async fn playlist_stream(
        &self,
        app: &App,
        client: &'static Client,
        track: &TrackInfo,
        url: &str,
        (proxy, started): (Option<&Snapshot>, Instant),
        label: &str,
    ) -> Result<Value, String> {
        let (status, _) = self.probe(app, url, proxy, started).await?;
        if !matches!(status, 200 | 206) {
            return Err(format!("{label} failed. Status: {status}, Error: undefined"));
        }
        log!("debug", "YouTube", "{label} check successful for client {}.", client.key);
        let mut extra = Map::new();
        extra.insert(String::from("client"), client.key.into());
        if let Some(proxy) = proxy {
            extra.insert(String::from("proxy"), proxy.to_json());
        }
        let result = json!({"url": url, "protocol": "hls", "format": "mpegts", "additionalData": extra});
        self.remember(app, track, &result);
        Ok(result)
    }

    async fn stream_with(
        &self,
        app: &App,
        client: &'static Client,
        track: &TrackInfo,
        want: Want,
        last_resort: &mut Option<Value>,
    ) -> Result<Value, String> {
        let name = client.key;
        if client.signs_in && self.oauth.is_limited().await {
            return Err(String::from("every YouTube login is resting"));
        }
        log!("debug", "YouTube", "Attempting to get track URL for {} with client: {name}", track.title);
        let picked = self.proxies.pick();
        let proxy = picked.as_ref();
        let started = Instant::now();
        let mut found = self.stream_from(app, client, track, want.itag, proxy).await.inspect_err(|reason| {
            log!("warn", "YouTube", "Client {name} threw an exception in getTrackUrl: {reason}");
        })?;

        let exception = js::at(&found, "exception");
        if js::truthy(exception) {
            if js::at(exception, "cause") == "UpstreamNoStream"
                && let Ok(mut failing) = self.failing.lock()
            {
                failing.entry(track.identifier.clone()).or_default().insert(name);
            }
            if let Some(proxy) = proxy {
                self.proxies.report(&proxy.url, false, 500, started.elapsed());
            }
            let message = js::to_text(js::at(exception, "message"));
            log!("debug", "YouTube", "Client {name} failed: {message}");
            return Err(message);
        }
        if js::at(&found, "protocol") == "sabr" {
            if let Some(proxy) = proxy {
                self.proxies.report(&proxy.url, true, 200, started.elapsed());
            }
            found["additionalData"]["client"] = name.into();
            return Ok(found);
        }

        let direct = filled(js::at(&found, "url")).map(str::to_owned);
        let playlist = filled(js::at(&found, "hlsUrl")).map(str::to_owned);
        let finish = |mut found: Value, length: Option<Option<u64>>| {
            let mut extra = Map::new();
            if let Some(length) = length {
                extra.insert(String::from("contentLength"), length.into());
            }
            if let Some(proxy) = proxy {
                extra.insert(String::from("proxy"), proxy.to_json());
            }
            for field in ["itag", "formats"] {
                if let Some(value) = found.get(field) {
                    extra.insert(field.to_owned(), value.clone());
                }
            }
            extra.insert(String::from("client"), name.into());
            found["additionalData"] = Value::Object(extra);
            self.remember(app, track, &found);
            found
        };
        let Some(url) = direct else {
            let Some(playlist) = playlist else {
                return Err(String::from("no stream"));
            };
            return self.playlist_stream(app, client, track, &playlist, (proxy, started), "HLS-only").await;
        };
        if want.unchecked {
            return Ok(finish(found, None));
        }
        let (status, length) = self.probe(app, &url, proxy, started).await.inspect_err(|reason| {
            log!("warn", "YouTube", "Client {name} threw an exception in getTrackUrl: {reason}");
        })?;
        if matches!(status, 200 | 206) {
            log!("debug", "YouTube", "URL pre-flight check successful for client {name}.");
            return Ok(finish(found, Some(length)));
        }
        let message = format!("URL pre-flight failed. Status: {status}, Error: undefined");
        log!("warn", "YouTube", "Client {name}: {message}");
        match playlist.filter(|_| status == 403 && last_resort.is_none()) {
            Some(playlist) => {
                log!("warn", "YouTube", "Direct URL 403, attempting HLS fallback for client {name}.");
                let result =
                    self.playlist_stream(app, client, track, &playlist, (proxy, started), "HLS fallback").await?;
                if track.is_stream {
                    return Ok(result);
                }
                *last_resort = Some(result);
                Err(format!("Direct URL: {message}"))
            }
            None => Err(format!("Direct URL: {message}")),
        }
    }

    pub fn stream_url<'a>(&'a self, app: &'a App, track: &'a TrackInfo, want: Want) -> Task<'a, Loaded> {
        async move {
            if track.uri.as_ref().is_some_and(|uri| uri.contains("olak=true"))
                && let Some(result) = self.album_copy(app, track, want).await
            {
                return Ok(result);
            }
            if !want.refresh
                && let Some(cached) = self.cached(app, track)
            {
                return Ok(cached);
            }
            let mut order = names(js::at(&self.config, "clients.playback"));
            if order.is_empty() {
                order.push(String::from("Web"));
            }
            let failing = self
                .failing
                .lock()
                .ok()
                .and_then(|failing| failing.get(&track.identifier).cloned())
                .unwrap_or_default();
            let mut last_resort = None;
            let mut refused = Vec::new();
            for name in order {
                let Some(client) = find(&name) else { continue };
                if failing.contains(client.key) {
                    log!("debug", "YouTube", "Skipping known failing client {name} for track {}", track.identifier);
                    continue;
                }
                match self.stream_with(app, client, track, want, &mut last_resort).await {
                    Ok(result) => return Ok(result),
                    Err(reason) if reason.contains(REFUSED) => refused.push(client),
                    Err(_) => {}
                }
            }
            for client in refused.repeat(REFUSED_RETRIES) {
                log!("debug", "YouTube", "Asking client {} for another URL after a 403.", client.key);
                if let Ok(result) = self.stream_with(app, client, track, want, &mut last_resort).await {
                    return Ok(result);
                }
            }
            if let Some(result) = last_resort {
                return Ok(result);
            }
            if let Some(wanted) = track.audio_track.as_deref().filter(|wanted| !wanted.is_empty()) {
                log!(
                    "warn",
                    "YouTube",
                    "Requested audio track \"{wanted}\" not found on any client. Falling back to default audio."
                );
                let plain = TrackInfo { audio_track: None, ..track.clone() };
                return self.stream_url(app, &plain, Want { itag: want.itag, ..Want::default() }).await;
            }
            if let Some(mirrored) = self.mirror(app, track, want).await {
                return Ok(mirrored);
            }
            log!("error", "YouTube", "Failed to get a working track URL from any configured client.");
            Ok(failure("Failed to get a working track URL from any client.", "fault", Some("All clients failed.")))
        }
        .boxed()
    }

    async fn album_copy(&self, app: &App, track: &TrackInfo, want: Want) -> Option<Value> {
        log!("debug", "YouTube", "Resolving mirrored audio track for official album: {}", track.identifier);
        let mut wanted = track.clone();
        if let Some((author, title)) = track.title.split_once(" - ").filter(|(author, _)| !author.is_empty()) {
            wanted.author = js::trim(author).to_owned();
            wanted.title = js::trim(title).to_owned();
        }
        let query = format!("{} {}", wanted.author, wanted.title);
        let result = self.search_by(app, &query, "ytmsearch", "track").await;
        let best = matching::best(found_tracks(&result), &wanted, &matching::Options::default())?;
        let info = js::at(best, "info");
        let options = Want { unchecked: false, ..want };
        let stream = self.stream_url(app, &info_of(info), options).await.ok()?;
        let mut copy = Map::new();
        copy.insert(String::from("newTrack"), json!({"info": info}));
        for field in ["url", "protocol", "format", "additionalData", "exception"] {
            if let Some(value) = stream.get(field).filter(|value| !value.is_null()) {
                copy.insert(field.to_owned(), value.clone());
            }
        }
        Some(Value::Object(copy))
    }

    async fn mirror(&self, app: &App, track: &TrackInfo, want: Want) -> Option<Value> {
        let key = format!("{}:{}:{}", track.identifier, track.title, track.author);
        let _mark = Mark::set(&self.mirroring, key)?;
        self.mirror_from_others(app, track, want).await
    }

    async fn mirror_from_others(&self, app: &App, track: &TrackInfo, want: Want) -> Option<Value> {
        let defaults = match app.setting("search.defaultSource") {
            Value::Array(_) => names(app.setting("search.defaultSource")),
            other => vec![js::to_text(other)],
        };
        let mut order: Vec<String> = names(js::at(&self.config, "fallbackSources"));
        order.extend(defaults);
        order.extend(MIRRORS.iter().map(|name| (*name).to_owned()));
        let query = format!("{} {}", track.title, track.author);
        let query = js::trim(&query);
        if query.is_empty() {
            return None;
        }
        let mut tried = HashSet::new();
        for name in order {
            if NOT_MIRRORS.contains(&name.as_str()) || !tried.insert(name.clone()) || !app.sources.has(app, &name).await
            {
                continue;
            }
            let attempt = async {
                let result = app.sources.search(app, &name, query).await?;
                let Some(best) = matching::best(found_tracks(&result), track, &matching::Options::default()) else {
                    return Ok(None);
                };
                let info = info_of(js::at(best, "info"));
                if matches!(info.source_name.as_str(), "youtube" | "ytmusic") {
                    return Ok(None);
                }
                let options = Want { unchecked: false, ..want };
                let mut stream = app.sources.track_url(app, &info, options, false).await?;
                if js::truthy(js::at(&stream, "exception")) {
                    return Ok(None);
                }
                log!("warn", "YouTube", "Fallback source succeeded via {} for \"{}\".", info.source_name, info.title);
                stream["newTrack"] = best.clone();
                Ok(Some(stream))
            };
            match attempt.await {
                Ok(Some(stream)) => return Some(stream),
                Ok(None) => {}
                Err::<_, String>(reason) => log!("debug", "YouTube", "Fallback source {name} failed: {reason}"),
            }
        }
        None
    }
}

pub fn cache_key(track: &TrackInfo) -> String {
    let language = track.audio_track.as_deref().filter(|language| !language.is_empty());
    let language = language.map(|language| format!(":{language}")).unwrap_or_default();
    format!("youtube:{}{language}", track.identifier)
}

fn adaptive_stream(client: &Client, visitor: Option<&str>, response: &Value) -> Option<Value> {
    let streaming = first(response, &["streamingData", "streaming_data"]);
    let url = filled(first(streaming, &["serverAbrStreamingUrl", "server_abr_streaming_url"]))?;
    let listed = |value: &'_ Value| value.as_array().cloned().unwrap_or_default();
    let mut formats = listed(js::at(streaming, "formats"));
    formats.extend(listed(first(streaming, &["adaptiveFormats", "adaptive_formats"])));
    let describe = |format: &Value| {
        let mut entry = Map::new();
        let fields: [(&str, &[&str]); 14] = [
            ("itag", &["itag"]),
            ("lastModified", &["lastModified", "last_modified_ms"]),
            ("xtags", &["xtags"]),
            ("width", &["width"]),
            ("height", &["height"]),
            ("mimeType", &["mimeType", "mime_type"]),
            ("audioQuality", &["audioQuality", "audio_quality"]),
            ("bitrate", &["bitrate"]),
            ("averageBitrate", &["averageBitrate", "average_bitrate"]),
            ("quality", &["quality"]),
            ("qualityLabel", &["qualityLabel", "quality_label"]),
            ("audioTrackId", &["audioTrack.id"]),
            ("approxDurationMs", &["approxDurationMs", "approx_duration_ms"]),
            ("contentLength", &["contentLength", "content_length"]),
        ];
        for (name, paths) in fields {
            let value = first(format, paths);
            if !value.is_null() {
                entry.insert(name.to_owned(), value.clone());
            }
        }
        entry.insert(String::from("isDrc"), js::truthy(js::at(format, "isDrc")).into());
        Value::Object(entry)
    };
    let formats: Vec<Value> = formats.iter().map(describe).collect();
    let config =
        js::at(response, "playerConfig.mediaCommonConfig.mediaUstreamerRequestConfig.videoPlaybackUstreamerConfig");
    let (number, version) = if client.key == "Web" { (1, client.version) } else { (3, "20.51.39") };
    let mut extra = Map::new();
    extra.insert(String::from("serverAbrStreamingUrl"), url.into());
    if !config.is_null() {
        extra.insert(String::from("videoPlaybackUstreamerConfig"), config.clone());
    }
    extra.insert(String::from("visitorData"), visitor.into());
    extra.insert(String::from("clientInfo"), json!({"clientName": number, "clientVersion": version}));
    extra.insert(String::from("formats"), formats.into());
    extra.insert(String::from("accessToken"), Value::Null);
    extra.insert(String::from("userAgent"), client.agent.into());
    Some(json!({"protocol": "sabr", "url": url, "additionalData": extra}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn an_abandoned_lookup_can_be_repeated() {
        let marks = Mutex::default();
        let lookup = async {
            let _mark = Mark::set(&marks, String::from("song"));
            std::future::pending::<()>().await;
        };
        assert!(tokio::time::timeout(std::time::Duration::from_millis(5), lookup).await.is_err());
        let first = Mark::set(&marks, String::from("song"));
        assert!(first.is_some() && Mark::set(&marks, String::from("song")).is_none());
    }
}
