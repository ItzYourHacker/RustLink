use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::alphabet::URL_SAFE;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use bytes::Bytes;
use http::Method;
use serde_json::Value;
use tokio::sync::oneshot;

use super::Want;
use super::proto::{Fields, Writer};
use super::ump::{Part, Reader};
use crate::app::App;
use crate::audio::input::Output;
use crate::js;
use crate::log;
use crate::net::{Call, Net, Payload};
use crate::streams::{self, AudioStream};
use crate::track::TrackInfo;

const LOOSE: GeneralPurpose = GeneralPurpose::new(
    &URL_SAFE,
    GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
);
const REQUEST_EVERY: Duration = Duration::from_millis(500);
const REQUEST_TIMEOUT_MS: u64 = 30_000;
const USUAL_BANDWIDTH: f64 = 5_000_000.0;
const LEAST_BANDWIDTH: f64 = 500_000.0;
const MOST_IDLE: u32 = 12;
const MOST_RECOVERIES: u32 = 10;
const RESOLUTION: u64 = 1080;
const LIMITED: u64 = 2;

mod parts {
    pub const HEADER: u32 = 20;
    pub const MEDIA_END: u32 = 22;
    pub const POLICY: u32 = 35;
    pub const FORMAT: u32 = 42;
    pub const REDIRECT: u32 = 43;
    pub const ERROR: u32 = 44;
    pub const RELOAD: u32 = 46;
    pub const CONTEXT: u32 = 57;
    pub const PROTECTION: u32 = 58;
    pub const CONTEXT_POLICY: u32 = 59;
}

#[derive(Clone, Default)]
struct FormatId {
    itag: u64,
    modified: u64,
    xtags: String,
}

impl FormatId {
    fn read(data: Bytes) -> Self {
        let mut id = Self::default();
        for (field, value) in Fields(data) {
            match field {
                1 => id.itag = value.number(),
                2 => id.modified = value.number(),
                3 => id.xtags = value.text(),
                _ => {}
            }
        }
        id
    }

    fn write(&self) -> Writer {
        Writer::default().number(1, self.itag).number(2, self.modified).bytes(3, self.xtags.as_bytes())
    }
}

#[derive(Clone, Default)]
struct Header {
    itag: u64,
    xtags: String,
    sequence: u64,
    start: Option<u64>,
    duration: u64,
    timescale: u64,
    first: bool,
}

impl Header {
    fn read(data: Bytes) -> (u8, Self) {
        let (mut id, mut header, mut ticks, mut start_ticks) = (0, Self::default(), 0, 0);
        for (field, value) in Fields(data) {
            match field {
                1 => id = value.number() as u8,
                3 => header.itag = value.number(),
                5 => header.xtags = value.text(),
                8 => header.first = value.number() > 0,
                9 => header.sequence = value.number(),
                11 => header.start = Some(value.number()),
                12 => header.duration = value.number(),
                13 => {
                    let format = FormatId::read(value.bytes());
                    header.itag = if format.itag > 0 { format.itag } else { header.itag };
                    header.xtags = if format.xtags.is_empty() { header.xtags } else { format.xtags };
                }
                15 => {
                    for (field, value) in Fields(value.bytes()) {
                        match field {
                            1 => start_ticks = value.number(),
                            2 => ticks = value.number(),
                            3 => header.timescale = value.number(),
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
        if header.duration == 0 && header.timescale > 0 {
            header.duration = (ticks * 1000).div_ceil(header.timescale);
        }
        if header.start.unwrap_or_default() == 0 && header.timescale > 0 {
            header.start = Some(start_ticks * 1000 / header.timescale);
        }
        (id, header)
    }
}

struct Segment {
    header: Header,
    number: u64,
    bytes: usize,
    sent: usize,
    known: bool,
}

struct Session {
    url: String,
    config: Vec<u8>,
    token: Vec<u8>,
    client: (u64, String),
    visitor: String,
    agent: String,
    access: Option<String>,
    format: FormatId,
    language: String,
    webm: bool,
}

pub fn decoded(value: &Value) -> Vec<u8> {
    value.as_str().and_then(|text| LOOSE.decode(text.replace('+', "-").replace('/', "_")).ok()).unwrap_or_default()
}

impl Session {
    fn read(found: &Value) -> Result<Self, String> {
        let data = js::at(found, "additionalData");
        let text = |name: &str| js::at(data, name).as_str().unwrap_or_default().to_owned();
        let bitrate = |format: &Value| js::at(format, "bitrate").as_f64().unwrap_or_default();
        let mime = |format: &Value| js::at(format, "mimeType").as_str().unwrap_or_default().to_owned();
        let formats = js::at(data, "formats").as_array().map(Vec::as_slice).unwrap_or_default();
        let audio = formats.iter().filter(|format| mime(format).contains("audio"));
        let best = audio.reduce(|best, format| if bitrate(format) > bitrate(best) { format } else { best });
        let best = best.ok_or("No audio format available in SABR stream")?;
        let address = js::at(data, "serverAbrStreamingUrl").as_str().or_else(|| js::at(found, "url").as_str());
        let mut url = url::Url::parse(address.unwrap_or_default()).map_err(|reason| reason.to_string())?;
        set_query(&mut url, &[("alr", "yes"), ("ump", "1"), ("srfvp", "1")]);
        let config = decoded(js::at(data, "videoPlaybackUstreamerConfig"));
        let client = js::at(data, "clientInfo");
        if config.is_empty() || !client.is_object() {
            return Err(String::from("Missing config"));
        }
        let modified = js::to_number(js::at(best, "lastModified"));
        Ok(Self {
            url: url.into(),
            config,
            token: decoded(js::at(data, "poToken")),
            client: (js::at(client, "clientName").as_u64().unwrap_or(1), js::to_text(js::at(client, "clientVersion"))),
            visitor: text("visitorData"),
            agent: text("userAgent"),
            access: js::at(data, "accessToken").as_str().map(str::to_owned),
            format: FormatId {
                itag: js::at(best, "itag").as_u64().unwrap_or_default(),
                modified: if modified.is_finite() { modified as u64 } else { 0 },
                xtags: js::at(best, "xtags").as_str().unwrap_or_default().to_owned(),
            },
            language: js::at(best, "audioTrackId").as_str().unwrap_or_default().to_owned(),
            webm: mime(best).contains("webm"),
        })
    }
}

#[cfg(test)]
impl Session {
    fn testing(format: FormatId) -> Self {
        Self {
            url: String::new(),
            config: Vec::new(),
            token: Vec::new(),
            client: (0, String::new()),
            visitor: String::new(),
            agent: String::new(),
            access: None,
            format,
            language: String::new(),
            webm: true,
        }
    }
}

fn set_query(url: &mut url::Url, values: &[(&str, &str)]) {
    let is_set = |name: &str| values.iter().any(|(set, _)| *set == name);
    let kept: Vec<(String, String)> = url.query_pairs().into_owned().filter(|(name, _)| !is_set(name)).collect();
    url.query_pairs_mut().clear().extend_pairs(kept).extend_pairs(values);
}

#[derive(Clone, Copy, PartialEq)]
enum Recovery {
    Protection,
    Reload,
    Starvation,
    Http,
}

impl Recovery {
    fn name(self) -> &'static str {
        match self {
            Self::Protection => "protection",
            Self::Reload => "reload",
            Self::Starvation => "starvation",
            Self::Http => "http",
        }
    }
}

struct Sabr {
    app: Weak<App>,
    net: Arc<Net>,
    track: TrackInfo,
    session: Session,
    ready: Option<oneshot::Sender<()>>,
    requests: u32,
    reached: f64,
    located: bool,
    partial: (u64, usize),
    bandwidth: f64,
    cookie: Bytes,
    backoff: Duration,
    contexts: BTreeMap<u64, (Bytes, bool)>,
    formats: Vec<FormatId>,
    segments: HashMap<u8, Segment>,
    received: HashSet<u64>,
    sequence: u64,
    last: Option<u64>,
    news: Vec<Header>,
    ranges: Option<Vec<Header>>,
    progress: u32,
    limited: u32,
    idle: u32,
    recoveries: u32,
    recovery: Option<Recovery>,
    failure: Option<String>,
    finished: bool,
}

impl Sabr {
    fn new(app: &App, track: &TrackInfo, session: Session, ready: Option<oneshot::Sender<()>>, start: f64) -> Self {
        Self {
            app: app.handle(),
            net: Arc::clone(&app.net),
            track: track.clone(),
            session,
            ready,
            requests: 0,
            reached: start,
            located: false,
            partial: (0, 0),
            bandwidth: USUAL_BANDWIDTH,
            cookie: Bytes::new(),
            backoff: Duration::ZERO,
            contexts: BTreeMap::new(),
            formats: Vec::new(),
            segments: HashMap::new(),
            received: HashSet::new(),
            sequence: 0,
            last: None,
            news: Vec::new(),
            ranges: None,
            progress: 0,
            limited: 0,
            idle: 0,
            recoveries: 0,
            recovery: None,
            failure: None,
            finished: false,
        }
    }

    fn format_id(&self) -> FormatId {
        if !self.session.format.xtags.is_empty() {
            return self.session.format.clone();
        }
        let known = self.formats.iter().find(|format| format.itag == self.session.format.itag);
        let known = known.unwrap_or(&self.session.format);
        let modified = if known.modified > 0 { known.modified } else { self.session.format.modified };
        FormatId { modified, ..known.clone() }
    }

    fn body(&mut self) -> Bytes {
        let format = self.format_id();
        let state = Writer::default()
            .number(16, RESOLUTION)
            .number(21, RESOLUTION)
            .number(23, self.bandwidth.max(LEAST_BANDWIDTH) as u64)
            .number(28, self.reached as u64)
            .number(34, 1)
            .float(35, 1.0)
            .number(40, 1)
            .number(44, 1)
            .bytes(69, self.session.language.as_bytes());
        let mut message = Writer::default().message(1, state);
        if !self.formats.is_empty() {
            message = message.message(2, format.write());
        }
        let ranges = self.ranges.get_or_insert_with(|| std::mem::take(&mut self.news));
        if let (Some(first), Some(last)) = (ranges.first(), ranges.last()) {
            let duration: u64 = ranges.iter().map(|header| header.duration).sum();
            let timescale = if first.timescale > 0 { first.timescale } else { 1000 };
            let ticks = duration * timescale / 1000;
            let start = first.start.unwrap_or_default();
            let time = Writer::default().number(1, start).number(2, ticks).number(3, timescale);
            let range = Writer::default()
                .message(1, format.write())
                .number(2, start)
                .number(3, duration)
                .number(4, first.sequence)
                .number(5, last.sequence)
                .message(6, time);
            message = message.message(3, range);
        }
        let (client, version) = &self.session.client;
        let client = Writer::default().number(16, *client).bytes(17, version.as_bytes());
        let mut context = Writer::default().message(1, client).bytes(2, &self.session.token).bytes(3, &self.cookie);
        for (kind, (value, _)) in self.contexts.iter().filter(|(_, (_, active))| *active) {
            context = context.message(5, Writer::default().number(1, *kind).bytes(2, value));
        }
        for (kind, _) in self.contexts.iter().filter(|(_, (_, active))| !active) {
            context = context.number(6, *kind);
        }
        message.bytes(5, &self.session.config).message(16, format.write()).message(19, context).finish()
    }

    fn call(&mut self) -> Result<Call, String> {
        let body = self.body();
        let mut url = url::Url::parse(&self.session.url).map_err(|reason| reason.to_string())?;
        set_query(&mut url, &[("rn", &self.requests.to_string())]);
        log!("debug", "SABR", "Traffic -> rn={} body={}B cookieLen={}", self.requests, body.len(), self.cookie.len());
        self.requests += 1;
        let (client, version) = &self.session.client;
        let mut call = Call::new(Method::POST, url)
            .header("content-type", "application/x-protobuf")
            .header("accept", "application/vnd.yt-ump")
            .header("x-goog-visitor-id", self.session.visitor.as_str())
            .header("x-youtube-client-name", client.to_string())
            .header("x-youtube-client-version", version.as_str())
            .header("origin", "https://www.youtube.com")
            .header("referer", format!("https://www.youtube.com/watch?v={}", self.track.identifier))
            .header("user-agent", self.session.agent.as_str())
            .timeout(REQUEST_TIMEOUT_MS);
        if let Some(token) = &self.session.access {
            call = call.header("authorization", format!("Bearer {token}"));
        }
        call.payload = Payload::Bytes(body);
        Ok(call)
    }

    fn on_part(&mut self, kind: u32, data: Bytes) {
        match kind {
            parts::HEADER => self.on_header(data),
            parts::MEDIA_END => {
                if let Some(segment) = data.first().and_then(|id| self.segments.remove(id)) {
                    self.on_segment(segment);
                }
            }
            parts::POLICY => {
                self.cookie = Bytes::new();
                self.backoff = Duration::ZERO;
                for (field, value) in Fields(data) {
                    match field {
                        4 => self.backoff = Duration::from_millis(value.number()),
                        7 => self.cookie = value.bytes(),
                        _ => {}
                    }
                }
            }
            parts::FORMAT => self.on_format(data),
            parts::REDIRECT => {
                if let Some((_, url)) = Fields(data).find(|(field, _)| *field == 1) {
                    self.session.url = url.text();
                }
            }
            parts::ERROR => {
                let (mut name, mut code) = (String::new(), 0);
                for (field, value) in Fields(data) {
                    match field {
                        1 => name = value.text(),
                        2 => code = value.number(),
                        _ => {}
                    }
                }
                self.failure.get_or_insert(format!("SABR Error: {code} {name}"));
            }
            parts::RELOAD => {
                log!("warn", "SABR", "Reload requested by server. Reason: unknown");
                self.recovery = Some(Recovery::Reload);
            }
            parts::CONTEXT => self.on_context(data),
            parts::CONTEXT_POLICY => {
                for (field, value) in Fields(data) {
                    let kind = value.number();
                    match field {
                        1 | 2 => drop(self.contexts.get_mut(&kind).map(|(_, active)| *active = field == 1)),
                        3 => drop(self.contexts.remove(&kind)),
                        _ => {}
                    }
                }
            }
            parts::PROTECTION => self.on_protection(data),
            _ => {}
        }
    }

    fn on_format(&mut self, data: Bytes) {
        let (mut format, mut last) = (FormatId::default(), 0);
        for (field, value) in Fields(data) {
            match field {
                2 => format = FormatId::read(value.bytes()),
                4 => last = value.number(),
                _ => {}
            }
        }
        if self.formats.iter().any(|known| known.itag == format.itag && known.xtags == format.xtags) {
            return;
        }
        log!("debug", "SABR", "Format init: key={}:{} endSeg={last}", format.itag, format.xtags);
        if last > 0 && format.itag == self.session.format.itag {
            self.last = Some(last);
        }
        self.formats.push(format);
    }

    fn on_context(&mut self, data: Bytes) {
        let (mut kind, mut value, mut active) = (None, Bytes::new(), false);
        for (field, found) in Fields(data) {
            match field {
                1 => kind = Some(found.number()),
                3 => value = found.bytes(),
                4 => active = found.number() > 0,
                _ => {}
            }
        }
        if let Some(kind) = kind.filter(|_| !value.is_empty()) {
            let active = active || self.contexts.get(&kind).is_some_and(|(_, active)| *active);
            self.contexts.insert(kind, (value, active));
        }
    }

    fn on_protection(&mut self, data: Bytes) {
        let status = Fields(data).find(|(field, _)| *field == 1).map_or(0, |(_, value)| value.number());
        if status != LIMITED {
            self.limited = 0;
            return;
        }
        self.limited += 1;
        log!(
            "warn",
            "SABR",
            "Stream Protection Status: {status} (Limited Playback), observation {} without media progress.",
            self.limited
        );
        if self.limited >= 2 {
            self.recovery.get_or_insert(Recovery::Protection);
        }
    }

    fn on_header(&mut self, data: Bytes) {
        let (id, header) = Header::read(data);
        let number = match (header.first, header.sequence) {
            (true, _) => 0,
            (false, 0) => self.sequence + 1,
            (false, sequence) => sequence,
        };
        self.sequence = self.sequence.max(number);
        let known = self.received.contains(&number);
        let shown = if known { "Duplicate media header" } else { "MediaHeader" };
        log!("debug", "SABR", "{shown}: id={id} itag={} seq={number} dur={}ms", header.itag, header.duration);
        let sent = if self.partial.0 == number { self.partial.1 } else { 0 };
        self.segments.insert(id, Segment { header, number, bytes: 0, sent, known });
    }

    fn on_segment(&mut self, segment: Segment) {
        if segment.known {
            return;
        }
        self.partial = (0, 0);
        let header = segment.header;
        if header.duration > 0 && segment.bytes > 0 {
            self.progress += 1;
            self.limited = 0;
            self.recoveries = 0;
            self.recovery = self.recovery.filter(|recovery| *recovery != Recovery::Protection);
            if !header.first {
                let start = header.start.map_or(self.reached, |start| start as f64);
                self.reached = self.reached.max(start + header.duration as f64);
            }
            let format = &self.session.format;
            if header.itag == format.itag && header.xtags == format.xtags {
                self.news.push(header);
            }
        }
        self.received.insert(segment.number);
        if self.last.is_some_and(|last| segment.number >= last) {
            log!("info", "SABR", "Stream complete: received final segment {}", segment.number);
            self.finished = true;
        }
    }

    async fn exchange(&mut self, output: &Output) -> Result<bool, Recovery> {
        let started = Instant::now();
        let refused = |reason: String| {
            log!("warn", "SABR", "HTTP failure detected: {reason}. Triggering session recovery...");
            Recovery::Http
        };
        let call = self.call().map_err(refused)?;
        let mut response = self.net.stream(&call).await.map_err(refused)?;
        if !response.status().is_success() {
            return Err(refused(format!("HTTP {}", response.status().as_u16())));
        }
        let (mut reader, mut bytes, mut waited) = (Reader::default(), 0, Duration::ZERO);
        while let Some(chunk) = response.chunk().await.map_err(|reason| refused(reason.to_string()))? {
            bytes += chunk.len();
            reader.push(&chunk);
            for part in reader.by_ref() {
                match part {
                    Part::Whole(kind, data) => self.on_part(kind, data),
                    Part::Media(id, data) => {
                        let Some(segment) = self.segments.get_mut(&id) else { continue };
                        let repeated = segment.sent.saturating_sub(segment.bytes).min(data.len());
                        segment.bytes += data.len();
                        if segment.known || repeated == data.len() {
                            continue;
                        }
                        self.partial = (segment.number, segment.bytes);
                        if !segment.header.first {
                            if let Some(start) = segment.header.start.filter(|_| !self.located) {
                                output.starts_at(start as f64);
                            }
                            self.located = true;
                            if let Some(ready) = self.ready.take() {
                                let _ = ready.send(());
                            }
                        }
                        let data = data.slice(repeated..);
                        let asked = Instant::now();
                        if !output.give(data).await {
                            return Ok(false);
                        }
                        waited += asked.elapsed();
                    }
                }
            }
        }
        let took = started.elapsed().saturating_sub(waited).as_secs_f64();
        if bytes > 0 && took > 0.0 {
            self.bandwidth = 0.15 * (bytes as f64 * 8.0 / took) + 0.85 * self.bandwidth;
        }
        Ok(true)
    }

    async fn prove(&mut self) {
        if self.requests > 0 || !self.session.token.is_empty() {
            return;
        }
        let Some(app) = self.app.upgrade() else { return };
        let known = Some(self.session.visitor.as_str());
        let Some(proof) = app.prover.generate(&app, &self.track.identifier, known).await else { return };
        self.session.token = decoded(&proof.token.into());
        if self.session.visitor.is_empty() {
            self.session.visitor = proof.visitor;
        }
        log!("debug", "SABR", "Generated PO Token for session start. Used existing VD: true");
    }

    async fn recover(&mut self, reason: Recovery) -> Result<(), String> {
        self.recoveries += 1;
        if self.recoveries > MOST_RECOVERIES {
            return Err(format!("SABR session failed {MOST_RECOVERIES} times in a row"));
        }
        let title = &self.track.title;
        log!("warn", "YouTube", "SABR {} recovery requested for {title}. Refreshing session...", reason.name());
        let app = self.app.upgrade().ok_or("The server is stopping")?;
        if reason == Recovery::Protection {
            app.prover.reset().await;
        }
        let youtube = app.sources.youtube(&app).await.ok_or("YouTube is not enabled")?;
        let want = Want { refresh: true, unchecked: false, itag: None };
        let found = youtube.stream_url(&app, &self.track, want).await?;
        if js::at(&found, "protocol") != "sabr" {
            log!("warn", "YouTube", "SABR recovery failed: No SABR session available for recovery");
            return Err(String::from("No SABR session available for recovery"));
        }
        self.session = Session::read(&found)?;
        self.formats.clear();
        self.segments.clear();
        self.news.clear();
        self.ranges = None;
        self.contexts.clear();
        self.cookie = Bytes::new();
        self.requests = 0;
        self.idle = 0;
        self.limited = 0;
        self.failure = None;
        Ok(())
    }

    async fn run(mut self, output: Output) -> Result<(), String> {
        while !self.finished {
            let asked = Instant::now();
            tokio::select! {
                () = tokio::time::sleep(std::mem::take(&mut self.backoff)) => {}
                () = output.closed() => return Ok(()),
            }
            self.prove().await;
            let before = self.progress;
            let recovery = match self.exchange(&output).await {
                Ok(true) => {
                    if self.progress > before {
                        self.ranges = None;
                        self.idle = 0;
                    } else if !self.backoff.is_zero() {
                        self.ranges = None;
                        self.idle += 1;
                        if self.idle >= MOST_IDLE {
                            log!("warn", "SABR", "Stall detected (noMediaStreak={}).", self.idle);
                            self.recovery.get_or_insert(Recovery::Starvation);
                        }
                    }
                    self.recovery.take()
                }
                Ok(false) => return Ok(()),
                Err(recovery) => Some(recovery),
            };
            match (recovery, self.failure.take()) {
                _ if self.finished => break,
                (Some(recovery), _) => self.recover(recovery).await?,
                (None, Some(failure)) => {
                    log!("error", "YouTube", "SABR stream error: {failure}");
                    return Err(failure);
                }
                (None, None) => {}
            }
            tokio::select! {
                () = tokio::time::sleep(REQUEST_EVERY.saturating_sub(asked.elapsed())) => {}
                () = output.closed() => return Ok(()),
            }
        }
        Ok(())
    }
}

pub async fn open(app: &App, track: &TrackInfo, data: &Value, start: f64) -> Result<AudioStream, String> {
    let session = Session::read(&serde_json::json!({"additionalData": data}))?;
    let kind = if session.webm { "webm/opus" } else { "m4a" };
    let (sender, ready) = oneshot::channel();
    let (failed, failure) = oneshot::channel();
    let sabr = Sabr::new(app, track, session, Some(sender), start);
    let feed = streams::produce(|output| async move {
        output.starts_at(start);
        let result = sabr.run(output).await;
        let _ = failed.send(result.clone());
        result
    });
    if ready.await.is_err() {
        let reason = failure.await.ok().and_then(Result::err);
        return Err(reason.unwrap_or_else(|| String::from("SABR stream ended before data")));
    }
    Ok(AudioStream::new(feed, Some(kind.to_owned())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing;

    fn header(id: u64, sequence: u64, start: u64) -> Bytes {
        let format = Writer::default().number(1, 251);
        let header = Writer::default().number(1, id).message(13, format).number(9, sequence);
        header.number(11, start).number(12, 10_000).finish()
    }

    #[test]
    fn asks_for_what_follows_the_audio_it_got() {
        let app = testing::app();
        let format = FormatId { itag: 251, ..FormatId::default() };
        let mut sabr = Sabr::new(&app, &TrackInfo::default(), Session::testing(format), None, 60_000.0);
        sabr.on_part(parts::HEADER, header(1, 6, 50_000));
        assert!((sabr.reached, sabr.news.len()) == (60_000.0, 0));
        for (id, sequence, start, reached) in [(1, 6, 50_000, 60_000.0), (2, 7, 60_000, 70_000.0)] {
            sabr.on_part(parts::HEADER, header(id, sequence, start));
            if let Some(segment) = sabr.segments.get_mut(&(id as u8)) {
                segment.bytes = 1;
            }
            sabr.on_part(parts::MEDIA_END, Bytes::from(vec![id as u8]));
            assert!(sabr.reached == reached);
        }
        let numbers: Vec<u64> = sabr.news.iter().map(|header| header.sequence).collect();
        assert_eq!(numbers, [6, 7]);
    }
}
