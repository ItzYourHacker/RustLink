use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use aes::cipher::block_padding::NoPadding;
use aes::cipher::{BlockDecryptMut, KeyIvInit};
use bytes::Bytes;
use futures_util::StreamExt;
use futures_util::future::BoxFuture;
use futures_util::stream::FuturesOrdered;
use serde_json::Value;
use tokio::sync::Notify;

use super::{Media, Playlist, Variant, parse};
use crate::app::App;
use crate::audio::input::{Feed, Output};
use crate::js;
use crate::log;
use crate::net::{Call, Net, Proxy};
use crate::streams;

const MOST_REMEMBERED: usize = 200;
const MOST_WAITING: usize = 500;
const LARGEST_GAP: i64 = 30;
const RELOADS_PER_MASTER: u32 = 3;
const LIVE_SEGMENTS: usize = 12;
const STUCK_RELOADS: u32 = 10;
const RETRY: Duration = Duration::from_secs(3);
const SEGMENT_TIMEOUT_MS: u64 = 15_000;
const SEGMENT_TRIES: u32 = 3;
const KEPT_KEYS: usize = 20;
const BLOCK: usize = 16;

pub type Rewrite = Arc<dyn Fn(String) -> BoxFuture<'static, Option<String>> + Send + Sync>;

#[derive(Default)]
pub struct Hls {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub proxy: Option<Proxy>,
    pub segmented: bool,
    pub start: f64,
    pub rewrite: Option<Rewrite>,
}

#[derive(Default)]
struct Waiting {
    segments: VecDeque<Value>,
    closed: bool,
}

struct Shared {
    net: Arc<Net>,
    hls: Hls,
    waiting: Mutex<Waiting>,
    added: Notify,
}

enum Part {
    Whole(Bytes),
    Flowing(reqwest::Response),
}

pub fn open(app: &App, hls: Hls) -> Feed {
    let shared = Arc::new(Shared { net: Arc::clone(&app.net), hls, waiting: Mutex::default(), added: Notify::new() });
    streams::produce(|output| async move {
        let reader = Reader::new(Arc::clone(&shared));
        let closed = output.clone();
        let read = async {
            let done = reader.run(&output).await;
            shared.change(|waiting| waiting.closed = true);
            done
        };
        let both = async { tokio::join!(read, shared.write(&output)) };
        tokio::select! {
            (read, ()) = both => read,
            () = closed.closed() => Ok(()),
        }
    })
}

fn decrypt_with<C>(key: &[u8], iv: &[u8], data: &[u8]) -> Result<Bytes, String>
where
    cbc::Decryptor<C>: KeyIvInit + BlockDecryptMut,
    C: aes::cipher::BlockCipher + BlockDecryptMut,
{
    let failed = |reason: &dyn std::fmt::Display| format!("Decryption failed: {reason}");
    let cipher = cbc::Decryptor::<C>::new_from_slices(key, iv).map_err(|reason| failed(&reason))?;
    let mut plain = data.to_vec();
    cipher.decrypt_padded_mut::<NoPadding>(&mut plain).map_err(|reason| failed(&reason))?;
    Ok(plain.into())
}

fn decrypt(method: &str, key: &[u8], iv: &[u8], data: &[u8]) -> Result<Bytes, String> {
    if method == "AES-128" {
        decrypt_with::<aes::Aes128>(key, iv, data)
    } else {
        decrypt_with::<aes::Aes256>(key, iv, data)
    }
}

fn initial_vector(key: &Value, sequence: i64) -> Vec<u8> {
    let own = js::at(key, "iv.data").as_array();
    let own =
        own.map(|bytes| bytes.iter().filter_map(Value::as_u64).filter_map(|byte| u8::try_from(byte).ok()).collect());
    own.unwrap_or_else(|| [0; 8].into_iter().chain(sequence.to_be_bytes()).collect())
}

fn identity(segment: &Value) -> String {
    js::to_text(js::at(segment, "sequence"))
}

fn sequence(segment: &Value) -> i64 {
    js::at(segment, "sequence").as_i64().unwrap_or_default()
}

fn choose(variants: &[Variant]) -> Option<&Variant> {
    let sounds = |variant: &&Variant| variant.codecs.contains("mp4a") || variant.codecs.contains("opus");
    let sound_only = |variant: &&Variant| sounds(variant) && !variant.codecs.contains("avc1");
    variants.iter().find(sound_only).or_else(|| variants.iter().find(sounds)).or_else(|| variants.first())
}

impl Shared {
    fn change<R>(&self, act: impl FnOnce(&mut Waiting) -> R) -> R {
        let result = act(&mut self.waiting.lock().unwrap_or_else(PoisonError::into_inner));
        self.added.notify_one();
        result
    }

    fn call(&self, url: &str, range: &Value) -> Call {
        let mut call = Call::get(url).http1().via(self.hls.proxy.clone()).timeout(SEGMENT_TIMEOUT_MS);
        call.headers.extend(self.hls.headers.iter().cloned());
        let number = |name: &str| js::at(range, name).as_i64();
        match number("offset").zip(number("length")) {
            Some((offset, length)) => call.header("Range", format!("bytes={offset}-{}", offset + length - 1)),
            None => call,
        }
    }

    async fn address(&self, url: &str) -> String {
        let rewritten = match &self.hls.rewrite {
            Some(rewrite) => rewrite(url.to_owned()).await,
            None => None,
        };
        rewritten.unwrap_or_else(|| url.to_owned())
    }

    async fn whole(&self, url: &str, range: &Value, what: &str) -> Result<Bytes, String> {
        let (reply, bytes) = self.net.bytes(&self.call(url, range)).await?;
        if reply.error.is_some() || !matches!(reply.status, 200 | 206) {
            return Err(format!("{what} failed: {}", reply.status));
        }
        Ok(bytes)
    }

    async fn key(&self, key: &Value, keys: &tokio::sync::Mutex<Vec<(String, Bytes)>>) -> Result<Option<Bytes>, String> {
        let method = js::at(key, "method").as_str().unwrap_or("NONE");
        let Some(uri) = js::at(key, "uri").as_str().filter(|_| method != "NONE") else { return Ok(None) };
        let mut keys = keys.lock().await;
        if let Some((_, known)) = keys.iter().find(|(known, _)| known == uri) {
            return Ok(Some(known.clone()));
        }
        let found = self.whole(&self.address(uri).await, &Value::Null, "Key fetch").await?;
        if keys.len() >= KEPT_KEYS {
            keys.remove(0);
        }
        keys.push((uri.to_owned(), found.clone()));
        Ok(Some(found))
    }

    async fn segment(&self, segment: &Value, keys: &tokio::sync::Mutex<Vec<(String, Bytes)>>) -> Result<Part, String> {
        let url = self.address(js::at(segment, "url").as_str().unwrap_or_default()).await;
        let (key, range) = (js::at(segment, "key"), js::at(segment, "byteRange"));
        if let Some(secret) = self.key(key, keys).await? {
            let data = self.whole(&url, range, "Segment").await?;
            let method = js::at(key, "method").as_str().unwrap_or_default();
            return decrypt(method, &secret, &initial_vector(key, sequence(segment)), &data).map(Part::Whole);
        }
        if self.hls.segmented {
            return self.whole(&url, range, "Segment").await.map(Part::Whole);
        }
        let response = self.net.stream(&self.call(&url, range)).await?;
        match response.status().as_u16() {
            200 | 206 => Ok(Part::Flowing(response)),
            status => Err(format!("Segment failed: {status}")),
        }
    }

    async fn segment_with_retries(
        &self,
        segment: Value,
        keys: &tokio::sync::Mutex<Vec<(String, Bytes)>>,
    ) -> Option<(Value, Part)> {
        let mut attempt = 1;
        loop {
            let reason = match self.segment(&segment, keys).await {
                Ok(part) => return Some((segment, part)),
                Err(reason) => reason,
            };
            if reason.contains(" failed: ") || attempt > SEGMENT_TRIES {
                let id = identity(&segment);
                log!("error", "HLSHandler", "Segment fetch permanently failed {id}: {reason}");
                return None;
            }
            let delay = 2_u64.pow(attempt) * 500;
            log!(
                "warn",
                "HLSHandler",
                "Segment fetch failed (attempt {attempt}/{SEGMENT_TRIES}): {reason}. Retrying in {delay}ms..."
            );
            tokio::time::sleep(Duration::from_millis(delay)).await;
            attempt += 1;
        }
    }

    async fn next(&self) -> Option<Value> {
        loop {
            let (segment, closed) = {
                let mut waiting = self.waiting.lock().unwrap_or_else(PoisonError::into_inner);
                (waiting.segments.pop_front(), waiting.closed)
            };
            if segment.is_some() || closed {
                return segment;
            }
            self.added.notified().await;
        }
    }

    async fn map(
        &self,
        segment: &Value,
        last: &mut Option<String>,
        keys: &tokio::sync::Mutex<Vec<(String, Bytes)>>,
    ) -> Result<Option<Bytes>, String> {
        let map = js::at(segment, "map");
        let Some(uri) = js::at(map, "uri").as_str().filter(|uri| last.as_deref() != Some(*uri)) else {
            return Ok(None);
        };
        let mut data = self.whole(uri, js::at(map, "byteRange"), "Map fetch").await?;
        let key = js::at(segment, "key");
        if js::at(key, "iv").is_object()
            && data.len().is_multiple_of(BLOCK)
            && let Some(secret) = self.key(key, keys).await?
        {
            let method = js::at(key, "method").as_str().unwrap_or_default();
            data = decrypt(method, &secret, &initial_vector(key, 0), &data)?;
        }
        *last = Some(uri.to_owned());
        Ok(Some(data))
    }

    async fn write(&self, output: &Output) {
        let ahead = if self.hls.segmented { 3 } else { 2 };
        let keys = tokio::sync::Mutex::new(Vec::new());
        let mut fetching = FuturesOrdered::new();
        let mut more = true;
        let mut last_map = None;
        loop {
            let found = tokio::select! {
                biased;
                segment = self.next(), if more && fetching.len() < ahead => {
                    match segment {
                        Some(segment) => fetching.push_back(self.segment_with_retries(segment, &keys)),
                        None => more = false,
                    }
                    continue;
                }
                Some(found) = fetching.next() => found,
                else => return,
            };
            let Some((segment, part)) = found else { continue };
            match self.map(&segment, &mut last_map, &keys).await {
                Ok(Some(map)) => {
                    if !output.give(map).await {
                        return;
                    }
                }
                Ok(None) => {}
                Err(reason) => {
                    log!("error", "HLSHandler", "Segment processing error: {reason}");
                    continue;
                }
            }
            let sent = match part {
                Part::Whole(data) => Ok(output.give(data).await),
                Part::Flowing(response) => streams::pump(response, output).await,
            };
            match sent {
                Ok(true) => {}
                Ok(false) => return,
                Err(reason) => log!("error", "HLSHandler", "Segment processing error: {reason}"),
            }
        }
    }
}

struct Reader {
    shared: Arc<Shared>,
    current: String,
    start: f64,
    skipped: f64,
    seen: HashSet<String>,
    order: VecDeque<String>,
    last_sequence: Option<i64>,
    highest: Option<i64>,
    stuck: u32,
    resynced: bool,
    reloads: u32,
    live: bool,
}

enum Then {
    Again,
    After(Duration),
    Finished,
}

impl Reader {
    fn new(shared: Arc<Shared>) -> Self {
        Self {
            current: shared.hls.url.clone(),
            start: shared.hls.start / 1000.0,
            shared,
            skipped: 0.0,
            seen: HashSet::new(),
            order: VecDeque::new(),
            last_sequence: None,
            highest: None,
            stuck: 0,
            resynced: false,
            reloads: 0,
            live: false,
        }
    }

    async fn run(mut self, output: &Output) -> Result<(), String> {
        loop {
            let loaded = self.load().await;
            output.starts_at(self.skipped * 1000.0);
            match loaded {
                Ok(Then::Again) => {}
                Ok(Then::After(delay)) => tokio::time::sleep(delay).await,
                Ok(Then::Finished) => return Ok(()),
                Err(reason) if self.live => {
                    log!("warn", "HLSHandler", "Playlist error (retrying): {reason}");
                    tokio::time::sleep(RETRY).await;
                }
                Err(reason) => {
                    log!("error", "HLSHandler", "Failed to start: {reason}");
                    return Err(reason);
                }
            }
        }
    }

    fn back_to_master(&mut self) -> bool {
        let moved = self.current != self.shared.hls.url;
        if moved {
            self.current.clone_from(&self.shared.hls.url);
            self.resynced = true;
        }
        moved
    }

    async fn load(&mut self) -> Result<Then, String> {
        let reply = self.shared.net.request(&self.shared.call(&self.current, &Value::Null)).await?;
        if reply.failed() {
            if matches!(reply.status, 403 | 410) && self.back_to_master() {
                return Ok(Then::Again);
            }
            return Err(format!("Playlist fetch failed: {}", reply.status));
        }
        match parse(reply.text(), &self.current) {
            Ok(Playlist::Master { variants, audio }) => {
                let best = choose(&variants).ok_or("No suitable variant found in master playlist")?;
                log!("debug", "HLSHandler", "Selected variant bandwidth: {}, codecs: {}", best.bandwidth, best.codecs);
                let group = best.audio.as_ref().and_then(|group| audio.get(group)).and_then(Value::as_array);
                let marked = |name: &str| group?.iter().find(|rendition| js::at(rendition, name) == "YES");
                let rendition = marked("default").or_else(|| marked("autoselect")).or_else(|| group?.first());
                let uri = rendition.and_then(|rendition| js::at(rendition, "uri").as_str());
                self.current = uri.map_or_else(|| best.url.clone(), str::to_owned);
                Ok(Then::Again)
            }
            Ok(Playlist::Media(media)) => Ok(self.take(&media)),
            Err(_) if self.back_to_master() => Ok(Then::Again),
            Err(reason) => Err(reason),
        }
    }

    fn remember(&mut self, segment: &Value) {
        let id = identity(segment);
        if self.seen.insert(id.clone()) {
            self.order.push_back(id);
            if self.order.len() > MOST_REMEMBERED
                && let Some(oldest) = self.order.pop_front()
            {
                self.seen.remove(&oldest);
            }
        }
        self.highest = self.highest.max(Some(sequence(segment)));
    }

    fn forget(&mut self) {
        self.seen.clear();
        self.order.clear();
        self.highest = None;
    }

    fn resync(&mut self) {
        self.shared.change(|waiting| waiting.segments.clear());
        self.forget();
        self.resynced = true;
    }

    fn skip_to_start(&mut self, media: &Media) {
        let mut elapsed = 0.0;
        let mut skipped = 0;
        for segment in &media.segments {
            let duration = js::at(segment, "duration").as_f64().unwrap_or(f64::NAN);
            if duration.is_nan() || elapsed + duration > self.start {
                break;
            }
            elapsed += duration;
            skipped += 1;
            self.remember(segment);
        }
        log!(
            "debug",
            "HLSHandler",
            "Skipped {skipped} segments. New elapsed: {}s, Target: {}s",
            js::number_to_string(elapsed),
            js::number_to_string(self.start)
        );
        self.start = 0.0;
        self.skipped = elapsed;
    }

    fn take(&mut self, media: &Media) -> Then {
        self.live = media.live;
        log!(
            "debug",
            "HLSHandler",
            "Processing playlist. Live: {}, Segments: {}, startTime: {}s",
            media.live,
            media.segments.len(),
            js::number_to_string(self.start)
        );
        if self.start > 0.0 && !media.live && self.seen.is_empty() {
            self.skip_to_start(media);
        }
        let jumped = self.last_sequence.filter(|last| media.sequence < *last || media.sequence > last + LARGEST_GAP);
        if let Some(last) = jumped.filter(|_| media.live) {
            log!(
                "warn",
                "HLSHandler",
                "Playlist sequence discontinuity ({last} -> {}). Resetting to live edge.",
                media.sequence
            );
            self.resync();
        }
        self.last_sequence = Some(media.sequence);
        if media.live {
            self.reloads += 1;
            if self.reloads >= RELOADS_PER_MASTER {
                self.reloads = 0;
                self.current.clone_from(&self.shared.hls.url);
                return Then::Again;
            }
            if self.seen.is_empty() || self.resynced {
                if self.resynced {
                    self.forget();
                }
                let old = media.segments.len().saturating_sub(LIVE_SEGMENTS);
                media.segments[..old].iter().for_each(|segment| self.remember(segment));
            }
        }
        self.resynced = false;
        let highest = self.highest;
        let fresh = media.segments.iter().filter(|segment| highest.is_none_or(|highest| sequence(segment) > highest));
        let fresh: Vec<&Value> = fresh.filter(|segment| !self.seen.contains(&identity(segment))).collect();
        if fresh.is_empty() && media.live {
            self.stuck += 1;
            if self.stuck >= STUCK_RELOADS {
                log!("warn", "HLSHandler", "No new segments for 10 reloads. Refreshing master playlist.");
                self.stuck = 0;
                self.current.clone_from(&self.shared.hls.url);
                self.resynced = true;
                return Then::Again;
            }
        }
        if !fresh.is_empty() {
            self.stuck = 0;
        }
        for segment in fresh {
            if media.live && js::at(segment, "discontinuity") == true {
                log!("debug", "HLSHandler", "Discontinuity detected in segment. Clearing queue and re-syncing.");
                self.resync();
                return Then::After(Duration::from_millis(1));
            }
            self.remember(segment);
            self.shared.change(|waiting| {
                if media.live && waiting.segments.len() >= MOST_WAITING {
                    waiting.segments.pop_front();
                }
                waiting.segments.push_back(segment.clone());
            });
        }
        if media.live { Then::After(js::pause((media.target * 500.0).max(500.0))) } else { Then::Finished }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn reader(start: f64) -> Reader {
        let planner = Arc::new(crate::route_planner::RoutePlanner::new(&Value::Null));
        let hls = Hls { url: String::from("http://a/master"), start, ..Hls::default() };
        let shared = Shared { net: Arc::new(Net::new(planner)), hls, waiting: Mutex::default(), added: Notify::new() };
        Reader::new(Arc::new(shared))
    }

    fn media(first: i64, count: i64, live: bool) -> Media {
        let segments = (first..first + count).map(|sequence| json!({"sequence": sequence, "duration": 4})).collect();
        Media { segments, live, target: 4.0, sequence: first }
    }

    fn waiting(reader: &Reader) -> Vec<i64> {
        reader.shared.change(|waiting| waiting.segments.drain(..).map(|segment| sequence(&segment)).collect())
    }

    #[test]
    fn a_recording_starts_at_the_wanted_time() {
        let mut reader = reader(9000.0);
        assert!(matches!(reader.take(&media(0, 5, false)), Then::Finished));
        assert_eq!(waiting(&reader), [2, 3, 4]);
    }

    #[test]
    fn a_live_stream_starts_near_the_end_and_only_adds_new_segments() {
        let mut reader = reader(0.0);
        assert!(matches!(reader.take(&media(100, 20, true)), Then::After(_)));
        assert_eq!(waiting(&reader), (108..120).collect::<Vec<_>>());
        reader.take(&media(102, 20, true));
        assert_eq!(waiting(&reader), [120, 121]);
        assert!(matches!(reader.take(&media(103, 20, true)), Then::Again));
        reader.take(&media(500, 3, true));
        assert_eq!(waiting(&reader), [500, 501, 502]);
    }

    #[test]
    fn a_paused_live_stream_does_not_collect_segments_forever() {
        let mut reader = reader(0.0);
        for first in (0..5000).step_by(10) {
            reader.take(&media(first, 20, true));
        }
        let left = waiting(&reader);
        assert_eq!((left.len(), left.last()), (MOST_WAITING, Some(&5009)));
        let endless = Media { target: f64::INFINITY, ..media(6000, 1, true) };
        let waits = [reader.take(&endless), reader.take(&endless)];
        assert!(waits.iter().any(|wait| matches!(wait, Then::After(Duration::MAX))));
    }

    #[test]
    fn encrypted_segments_use_their_number_when_no_vector_is_given() {
        assert_eq!(initial_vector(&Value::Null, 258)[14..], [1, 2]);
        assert_eq!(initial_vector(&json!({"iv": {"type": "Buffer", "data": [9, 8]}}), 1), [9, 8]);
        let key = [7; 16];
        assert_eq!(decrypt("AES-128", &key, &[0; 16], &[1; 32]).map(|plain| plain.len()), Ok(32));
        assert!(decrypt("AES-128", &key, &[0; 16], &[1; 5]).is_err());
    }
}
