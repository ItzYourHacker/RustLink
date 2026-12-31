use std::collections::HashSet;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use futures_util::FutureExt;
use lazy_regex::regex_captures;
use serde_json::Value;

use super::super::{Audio, Want};
use super::YouTube;
use super::cipher::Scrambled;
use super::clients::find;
use super::stream::cache_key;
use crate::app::App;
use crate::audio::input::Output;
use crate::hls::{self, Hls};
use crate::js;
use crate::log;
use crate::net::{Call, Net, Proxy};
use crate::streams::{self, AudioStream, StreamRequest};
use crate::track::TrackInfo;

const AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/125.0.0.0 Safari/537.36";
const URL_LIFETIME: Duration = Duration::from_secs(16_200);
const MOST_REFRESHES: u32 = 10;
const RECOVERY_DELAY_MS: u64 = 2000;
const LONGEST_DELAY_MS: u64 = 8000;
const RESETS_PER_URL: u32 = 3;
const SLOWEST: f64 = 128_000.0;
const SMALLEST_CHUNK: f64 = 64.0 * 1024.0;
const LARGEST_CHUNK: f64 = 512.0 * 1024.0;
const SHORTEST_TARGET: f64 = 2.0;
const USUAL_TARGET: f64 = 4.0;
const LONGEST_TARGET: f64 = 12.0;
const USUAL_BYTES_PER_SECOND: f64 = 16_000.0;

struct Chunked {
    app: Weak<App>,
    net: Arc<Net>,
    track: TrackInfo,
    url: String,
    proxy: Option<Proxy>,
    fetched: Instant,
    total: u64,
    received: u64,
    itag: Value,
    client: Option<String>,
    formats: Vec<Value>,
    failed: HashSet<String>,
    client_failures: u32,
    refreshes: u32,
    resets: u32,
    parked: bool,
    target: f64,
    chunks: u32,
    bytes_per_second: f64,
}

enum Step {
    Next,
    Done,
    Refresh { reason: String, failure: String },
    Wait(Duration),
}

fn range_of(header: &str) -> Option<(u64, u64)> {
    let (_, start, end) = regex_captures!(r"^bytes\s+([0-9]+)-([0-9]+)/(?:[0-9]+|\*)$"i, header)?;
    Some((start.parse().ok()?, end.parse().ok()?))
}

fn fallback<'a>(formats: &'a [Value], current: &Value, failed: &HashSet<String>) -> Option<&'a Value> {
    let mime = |format: &Value| js::at(format, "mimeType").as_str().unwrap_or_default().to_owned();
    let own = formats.iter().find(|format| js::at(format, "itag") == current).map(mime).unwrap_or_default();
    let container = if own.contains("webm") { "webm" } else { "mp4" };
    let usable = formats.iter().filter(|format| {
        let itag = js::at(format, "itag");
        let mime = mime(format);
        itag != current && !failed.contains(&js::to_text(itag)) && mime.contains("audio") && mime.contains(container)
    });
    let bitrate = |format: &Value| js::at(format, "bitrate").as_f64().unwrap_or_default();
    usable.reduce(|best, format| if bitrate(format) > bitrate(best) { format } else { best })
}

impl Chunked {
    fn request(&self, end: u64) -> Call {
        Call::get(self.url.as_str())
            .header("Range", format!("bytes={}-{end}", self.received))
            .header("Accept-Encoding", "identity;q=1, *;q=0")
            .header("Sec-Fetch-Dest", "video")
            .header("Sec-Fetch-Mode", "no-cors")
            .header("Sec-Fetch-Site", "same-origin")
            .header("Referer", self.url.as_str())
            .header("Accept", "*/*")
            .header("Accept-Language", "en-US,en;q=0.9")
            .header("Cache-Control", "no-cache")
            .header("Pragma", "no-cache")
            .header("Priority", "i")
            .via(self.proxy.clone())
            .timeout(30_000)
            .http1()
    }

    fn recovery_delay(&self) -> Duration {
        let doublings = self.refreshes.saturating_sub(1).min(8);
        Duration::from_millis((RECOVERY_DELAY_MS * 2_u64.pow(doublings)).min(LONGEST_DELAY_MS))
    }

    fn blame_format(&mut self) {
        if self.received == 0 && js::truthy(&self.itag) {
            self.failed.insert(js::to_text(&self.itag));
        }
    }

    async fn with_youtube<R>(&self, act: impl AsyncFnOnce(&App, &YouTube) -> R) -> Option<R> {
        let app = self.app.upgrade()?;
        let youtube = app.sources.youtube(&app).await?;
        Some(act(&app, youtube).await)
    }

    async fn run(mut self, output: Output) -> Result<(), String> {
        while self.received < self.total {
            let step = if self.fetched.elapsed() > URL_LIFETIME {
                let failure = String::from("Failed to refresh expired URL");
                Step::Refresh { reason: String::from("URL age > 4.5h"), failure }
            } else {
                self.fetch(&output).await
            };
            match step {
                Step::Next => {}
                Step::Done => return Ok(()),
                Step::Wait(delay) => tokio::select! {
                    () = tokio::time::sleep(delay) => {}
                    () = output.closed() => return Ok(()),
                },
                Step::Refresh { reason, failure } => {
                    let refreshed = tokio::select! {
                        refreshed = self.refresh(&reason) => refreshed,
                        () = output.closed() => return Ok(()),
                    };
                    if !refreshed && self.parked {
                        output.closed().await;
                        return Ok(());
                    }
                    if !refreshed {
                        log!("error", "YouTube", "Fatal streaming error: {failure}");
                        return Err(failure);
                    }
                }
            }
        }
        Ok(())
    }

    async fn fetch(&mut self, output: &Output) -> Step {
        let title = self.track.title.clone();
        let bandwidth = self.with_youtube(async |_, youtube| youtube.bandwidth()).await.unwrap_or(SLOWEST);
        let size = (bandwidth / 8.0 * self.target).floor().clamp(SMALLEST_CHUNK, LARGEST_CHUNK) as u64;
        let (start, end) = (self.received, (self.received + size).min(self.total) - 1);
        let started = Instant::now();
        let response = match self.net.stream(&self.request(end)).await {
            Ok(response) => response,
            Err(reason) => return self.reset(&reason).await,
        };
        let status = response.status().as_u16();
        if let Some(proxy) = &self.proxy {
            let url = proxy.url.clone();
            self.with_youtube(async |_, youtube| youtube.report_proxy(&url, status == 206, status, started.elapsed()))
                .await;
        }
        match status {
            200 | 206 => {}
            416 if start > 0 => {
                let total = self.total;
                log!("debug", "YouTube", "HTTP 416 Range Not Satisfiable at {start}/{total} bytes -- stream completed");
                return Step::Done;
            }
            416 => {
                log!("warn", "YouTube", "HTTP 416 at byte 0 for \"{title}\" -- refreshing...");
                self.blame_format();
                let failure = String::from("HTTP 416: max URL refresh reached");
                return Step::Refresh { reason: String::from("HTTP 416"), failure };
            }
            403 | 404 => {
                self.client_failures += 1;
                log!(
                    "warn",
                    "YouTube",
                    "HTTP {status} for \"{title}\" (client: {}, failure #{}) -- refreshing...",
                    self.client.as_deref().unwrap_or("unknown"),
                    self.client_failures
                );
                self.blame_format();
                let failure = format!("HTTP {status}: max URL refresh reached");
                return Step::Refresh { reason: format!("HTTP {status}"), failure };
            }
            _ => {
                let delay = self.recovery_delay();
                log!("warn", "YouTube", "HTTP {status}, retrying in {}ms...", delay.as_millis());
                return Step::Wait(delay);
            }
        }
        let header = response.headers().get("content-range").and_then(|range| range.to_str().ok()).map(str::to_owned);
        let range = header.as_deref().filter(|_| status == 206).and_then(range_of);
        if !range.is_some_and(|(first, last)| first == start && last >= first && last <= end) {
            let shown = header.as_deref().unwrap_or("missing");
            log!(
                "warn",
                "YouTube",
                "Invalid range response for bytes={start}-{end}: HTTP {status}, Content-Range {shown}. Refreshing URL..."
            );
            let failure = String::from("Invalid HTTP range response");
            return Step::Refresh { reason: String::from("invalid range response"), failure };
        }
        self.receive(response, output).await
    }

    async fn receive(&mut self, mut response: reqwest::Response, output: &Output) -> Step {
        let before = self.received;
        let mut spent = Duration::ZERO;
        loop {
            let asked = Instant::now();
            match response.chunk().await {
                Ok(Some(chunk)) => {
                    if self.received > before {
                        spent += asked.elapsed();
                    }
                    self.client_failures = 0;
                    self.resets = 0;
                    self.received += chunk.len() as u64;
                    if !output.give(chunk).await {
                        return Step::Done;
                    }
                }
                Ok(None) => break,
                Err(reason) => return self.reset(&reason.to_string()).await,
            }
        }
        let bytes = (self.received - before) as f64;
        let milliseconds = spent.as_secs_f64() * 1000.0;
        self.with_youtube(async |_, youtube| youtube.learn_bandwidth(bytes, milliseconds)).await;
        self.chunks += 1;
        self.target = match self.chunks {
            0..=2 => SHORTEST_TARGET,
            3..=5 => USUAL_TARGET,
            _ if bytes / self.bytes_per_second >= self.target * 0.8 => (self.target + 2.0).min(LONGEST_TARGET),
            _ => (self.target - 2.0).max(SHORTEST_TARGET),
        };
        Step::Next
    }

    async fn reset(&mut self, reason: &str) -> Step {
        self.with_youtube(async |_, youtube| youtube.slow_down()).await;
        log!("warn", "YouTube", "Connection reset at {} bytes. ({reason})", self.received);
        let delay = (250 * 2_u64.pow(self.resets.min(4))).min(1000);
        self.resets += 1;
        if self.resets < RESETS_PER_URL {
            let resets = self.resets;
            log!("warn", "YouTube", "Retrying same URL in {delay}ms (consecutive reset {resets})...");
            return Step::Wait(Duration::from_millis(delay));
        }
        log!("warn", "YouTube", "Same URL failed {} times, refreshing...", self.resets);
        self.resets = 0;
        let failure = String::from("ECONNRESET: max URL refresh reached");
        Step::Refresh { reason: String::from("multiple ECONNRESET on same URL"), failure }
    }

    fn next_itag(&self) -> Option<f64> {
        if self.received > 0 {
            return self.itag.as_f64();
        }
        if !self.failed.contains(&js::to_text(&self.itag)) {
            return None;
        }
        let itag = js::at(fallback(&self.formats, &self.itag, &self.failed)?, "itag").as_f64()?;
        log!("info", "YouTube", "Switching to itag {itag} for \"{}\"", self.track.title);
        Some(itag)
    }

    async fn refresh(&mut self, reason: &str) -> bool {
        let title = self.track.title.clone();
        self.refreshes += 1;
        if self.refreshes > MOST_REFRESHES {
            log!("error", "YouTube", "Max URL refresh ({MOST_REFRESHES}) reached for {title}");
            return false;
        }
        log!(
            "debug",
            "YouTube",
            "Refreshing URL for \"{title}\" (reason: {reason}, {}/{MOST_REFRESHES})",
            self.refreshes
        );
        let itag = self.next_itag();
        if self.client_failures >= 2
            && let Some(client) = self.client.clone()
        {
            log!(
                "warn",
                "YouTube",
                "Client {client} failed repeatedly mid-stream for \"{title}\". Rotating to next client in playback list..."
            );
            let (id, key) = (self.track.identifier.clone(), cache_key(&self.track));
            self.with_youtube(async |app, youtube| {
                youtube.mark_failing(&id, &client);
                app.track_cache.remove(&key);
            })
            .await;
            self.client_failures = 0;
        }
        let found = self
            .with_youtube(async |app, youtube| {
                let ask = async |itag| {
                    let want = Want { itag, refresh: true, unchecked: false };
                    let found = youtube.stream_url(app, &self.track, want).await;
                    found.map(|found| {
                        (js::truthy(js::at(&found, "url")) && found["exception"].is_null()).then_some(found)
                    })
                };
                match ask(itag).await {
                    Ok(None) if itag.is_some() => ask(None).await,
                    found => found,
                }
            })
            .await;
        match found {
            Some(Ok(Some(found))) => self.switch_to(&found),
            Some(Err(reason)) => {
                log!("error", "YouTube", "URL refresh failed: {reason}");
                false
            }
            _ => false,
        }
    }

    fn switch_to(&mut self, found: &Value) -> bool {
        let extra = js::at(found, "additionalData");
        if let Some(client) = js::at(extra, "client").as_str().filter(|client| !client.is_empty()) {
            self.client = Some(client.to_owned());
        }
        let itag = js::at(found, "itag");
        let changed = js::truthy(itag) && js::truthy(&self.itag) && *itag != self.itag;
        if self.received > 0 && changed {
            log!(
                "warn",
                "YouTube",
                "Client rotation changed format ({} -> {}) at {} bytes for \"{}\". Parking stream so the player can seek-recover at the exact position on the next client...",
                js::to_text(&self.itag),
                js::to_text(itag),
                self.received,
                self.track.title
            );
            self.parked = true;
            return false;
        }
        js::at(found, "url").as_str().unwrap_or_default().clone_into(&mut self.url);
        self.proxy = Proxy::read(js::at(extra, "proxy")).or_else(|| self.proxy.take());
        if js::truthy(itag) {
            self.itag = itag.clone();
        }
        if let Some(formats) = js::at(found, "formats").as_array() {
            self.formats.clone_from(formats);
        }
        if self.received == 0
            && let Some(length) = js::at(extra, "contentLength").as_u64().filter(|length| *length > 0)
        {
            self.total = length;
        }
        self.fetched = Instant::now();
        self.resets = 0;
        log!(
            "debug",
            "YouTube",
            "URL refreshed for \"{}\" (itag {}, client: {})",
            self.track.title,
            js::to_text(&self.itag),
            self.client.as_deref().unwrap_or("unknown")
        );
        true
    }
}

impl YouTube {
    fn bandwidth(&self) -> f64 {
        self.bandwidth.lock().map_or(SLOWEST, |bandwidth| bandwidth.max(SLOWEST))
    }

    fn learn_bandwidth(&self, bytes: f64, milliseconds: f64) {
        if bytes > 0.0
            && milliseconds > 0.0
            && let Ok(mut bandwidth) = self.bandwidth.lock()
        {
            let measured = bytes * 8.0 / milliseconds * 1000.0;
            *bandwidth = (0.25 * measured + 0.75 * bandwidth.max(SLOWEST)).max(SLOWEST);
        }
    }

    fn slow_down(&self) {
        if let Ok(mut bandwidth) = self.bandwidth.lock() {
            *bandwidth = (*bandwidth * 0.7).max(SLOWEST);
        }
    }

    fn mark_failing(&self, id: &str, client: &str) {
        if let Some(client) = find(client)
            && let Ok(mut failing) = self.failing.lock()
        {
            failing.entry(id.to_owned()).or_default().insert(client.key);
        }
    }

    fn report_proxy(&self, url: &str, success: bool, status: u16, took: Duration) {
        self.proxies.report(url, success, status, took);
    }

    async fn content_length(&self, app: &App, url: &str) -> Result<Option<u64>, String> {
        let head = Call::new(http::Method::HEAD, url).http1().timeout(5000);
        let answer = app.net.stream(&head).await?;
        let header = |response: &reqwest::Response, name: &str| {
            response.headers().get(name).and_then(|value| value.to_str().ok()).map(str::to_owned)
        };
        let length = header(&answer, "content-length").and_then(|length| length.parse().ok());
        if answer.status() == 403 {
            return Err(String::from("URL returned 403 Forbidden"));
        }
        if length.is_some_and(|length| length > 0) {
            return Ok(length);
        }
        let proxy = self.proxies.pick().map(|picked| picked.proxy());
        let probe = app.net.stream(&Call::get(url).header("Range", "bytes=0-0").via(proxy).http1()).await?;
        let total = header(&probe, "content-range");
        Ok(total.and_then(|range| range.rsplit('/').next().and_then(|total| total.parse().ok())))
    }

    pub(super) async fn open(&self, app: &App, request: StreamRequest<'_>) -> Audio {
        let track = request.track;
        log!("debug", "YouTube", "Loading stream for \"{}\" with protocol {}", track.title, request.protocol);
        let opened = match request.protocol {
            "sabr" => super::sabr::open(app, track, request.data, request.start)
                .await
                .map(|stream| stream.starting_at(request.start)),
            "hls" => Ok(self.open_playlist(app, request.url).await),
            _ if request.url.is_empty() => Err(String::from("No direct URL")),
            _ => self.open_file(app, &request).await,
        };
        opened.inspect_err(|reason| {
            log!("error", "YouTube", "Error loading stream for {}: {reason}", track.identifier);
        })
    }

    async fn open_playlist(&self, app: &App, url: &str) -> AudioStream {
        let script = self.cipher.script(app).await.ok().flatten();
        let handle = app.handle();
        let rewrite = move |url: String| {
            let (handle, script) = (handle.clone(), script.clone());
            async move {
                let (_, n) = regex_captures!("/n/([^/]+)", &url)?;
                let (app, script) = (handle.upgrade()?, script?);
                let youtube = app.sources.youtube(&app).await?;
                let scrambled = Scrambled { url: &url, signature: None, signature_key: None, n: Some(n) };
                let found = youtube.cipher.unscramble(&app, scrambled, &script).await;
                found.inspect_err(|reason| log!("warn", "YouTube", "Failed to resolve n-token: {reason}")).ok()
            }
            .boxed()
        };
        let header = |name: &str, value: &str| (name.to_owned(), value.to_owned());
        let hls = Hls {
            url: url.to_owned(),
            headers: vec![
                header("User-Agent", AGENT),
                header("Referer", "https://www.youtube.com/"),
                header("Origin", "https://www.youtube.com"),
            ],
            rewrite: Some(Arc::new(rewrite)),
            ..Hls::default()
        };
        AudioStream::new(hls::open(app, hls), None)
    }

    async fn open_file(&self, app: &App, request: &StreamRequest<'_>) -> Audio {
        let (track, data) = (request.track, request.data);
        let known = js::at(data, "contentLength").as_u64().filter(|length| *length > 0);
        let length = match known {
            Some(length) => Some(length),
            None => self.content_length(app, request.url).await?,
        };
        let proxy = Proxy::read(js::at(data, "proxy")).or_else(|| self.proxies.pick().map(|picked| picked.proxy()));
        let Some(total) = length.filter(|length| *length > 0) else {
            let call = Call::get(request.url).via(proxy).timeout(20_000).http1();
            let refusal = |status| (!matches!(status, 200 | 206)).then(|| format!("HTTP status {status}"));
            return streams::fetch(app, call, refusal).await;
        };
        log!(
            "debug",
            "YouTube",
            "Using Chunked HTTP buffering for {} ({}MB)",
            track.title,
            js::round(total as f64 / 1024.0 / 1024.0)
        );
        let seconds = track.length / 1000.0;
        let chunked = Chunked {
            app: app.handle(),
            net: Arc::clone(&app.net),
            track: track.clone(),
            url: request.url.to_owned(),
            proxy,
            fetched: Instant::now(),
            total,
            received: 0,
            itag: js::at(data, "itag").clone(),
            client: js::at(data, "client").as_str().map(str::to_owned),
            formats: js::at(data, "formats").as_array().cloned().unwrap_or_default(),
            failed: HashSet::new(),
            client_failures: 0,
            refreshes: 0,
            resets: 0,
            parked: false,
            target: USUAL_TARGET,
            chunks: 0,
            bytes_per_second: if seconds > 0.0 { total as f64 / seconds } else { USUAL_BYTES_PER_SECOND },
        };
        Ok(AudioStream::new(streams::produce(|output| chunked.run(output)), None))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::sources::Source;

    #[tokio::test(start_paused = true)]
    async fn a_client_that_failed_gets_another_chance() {
        let youtube = YouTube::new(&Value::Null);
        youtube.mark_failing("song", "TV");
        let app = crate::testing::app();
        let failing = || youtube.failing.lock().map_or(0, |failing| failing.len());
        let mut upkeep = Source::upkeep(&youtube, &app);
        for (minutes, left) in [(9, 1), (2, 0)] {
            assert!(tokio::time::timeout(Duration::from_secs(minutes * 60), &mut upkeep).await.is_err());
            assert_eq!(failing(), left);
        }
    }

    #[test]
    fn ranges_are_read_strictly() {
        assert_eq!(range_of("bytes 0-99/1000"), Some((0, 99)));
        assert_eq!(range_of("Bytes  5-9/*"), Some((5, 9)));
        assert_eq!(range_of("bytes */1000"), None);
    }

    #[test]
    fn a_failed_format_falls_back_to_the_best_of_its_kind() {
        let formats = [
            json!({"itag": 251, "mimeType": "audio/webm; codecs=\"opus\"", "bitrate": 160}),
            json!({"itag": 140, "mimeType": "audio/mp4", "bitrate": 128}),
            json!({"itag": 249, "mimeType": "audio/webm", "bitrate": 50}),
            json!({"itag": 250, "mimeType": "audio/webm", "bitrate": 70}),
            json!({"itag": 244, "mimeType": "video/webm", "bitrate": 900}),
        ];
        let mut failed = HashSet::from([String::from("251")]);
        let chosen = |failed: &HashSet<String>| fallback(&formats, &json!(251), failed).map(|format| &format["itag"]);
        assert_eq!(chosen(&failed), Some(&json!(250)));
        failed.extend([String::from("250"), String::from("249")]);
        assert_eq!(chosen(&failed), None);
    }
}
