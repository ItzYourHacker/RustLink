use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use futures_util::FutureExt;
use futures_util::future::BoxFuture;

use crate::app::App;
use crate::audio::input::{Feed, Output};
use crate::js;
use crate::log;
use crate::net::{Call, Net};
use crate::sources::Want;
use crate::streams;
use crate::track::TrackInfo;

const ID3_HEADER: usize = 10;
const LARGEST_ID3: usize = 16 * 1024 * 1024;

struct Id3 {
    pending: Vec<u8>,
    skipped: usize,
    read: bool,
}

impl Id3 {
    fn new(expected: bool) -> Self {
        Self { pending: Vec::new(), skipped: 0, read: !expected }
    }

    fn strip(&mut self, mut chunk: Bytes) -> Bytes {
        if !self.read {
            self.pending.extend_from_slice(&chunk);
            if self.pending.len() < ID3_HEADER {
                return Bytes::new();
            }
            chunk = std::mem::take(&mut self.pending).into();
            self.read = true;
            if chunk.starts_with(b"ID3") {
                let size = chunk[6..ID3_HEADER].iter().fold(0, |size, byte| size << 7 | usize::from(*byte));
                self.skipped = (ID3_HEADER + size).min(LARGEST_ID3);
            }
        }
        let skipped = self.skipped.min(chunk.len());
        self.skipped -= skipped;
        chunk.slice(skipped..)
    }
}

pub struct Resuming {
    net: Arc<Net>,
    call: Call,
    id3: Id3,
    refresh: Option<BoxedRefresh>,
}

type BoxedRefresh = Box<dyn Fn() -> BoxFuture<'static, Option<String>> + Send + Sync>;

pub fn fresh_url(app: &App, track: &TrackInfo) -> BoxedRefresh {
    let (app, track) = (app.handle(), track.clone());
    Box::new(move || {
        let (app, track) = (app.clone(), track.clone());
        async move {
            let app = app.upgrade()?;
            let found = app.sources.track_url(&app, &track, Want::default(), false).await.ok()?;
            js::at(&found, "url").as_str().filter(|url| !url.is_empty()).map(str::to_owned)
        }
        .boxed()
    })
}

impl Resuming {
    pub fn new(app: &App, call: Call) -> Self {
        Self { net: Arc::clone(&app.net), call, id3: Id3::new(false), refresh: None }
    }

    pub fn without_id3(mut self, kind: &str, url: &str) -> Self {
        let mp3 = kind.contains("mpeg") || kind == "mp3" || kind.contains("/mp3");
        self.id3 = Id3::new(mp3 || streams::extension(url) == "mp3");
        self
    }

    pub fn refreshing(mut self, app: &App, track: &TrackInfo) -> Self {
        self.refresh = Some(fresh_url(app, track));
        self
    }

    pub fn start(self, response: reqwest::Response) -> Feed {
        streams::produce(|output| self.run(response, output))
    }

    async fn run(mut self, mut response: reqwest::Response, output: Output) -> Result<(), String> {
        let mut read = 0;
        let mut streak = 0;
        loop {
            let reason = loop {
                match response.chunk().await {
                    Ok(Some(chunk)) => {
                        read += chunk.len() as u64;
                        streak = 0;
                        let chunk = self.id3.strip(chunk);
                        if !chunk.is_empty() && !output.give(chunk).await {
                            return Ok(());
                        }
                    }
                    Ok(None) => {
                        if !self.id3.pending.is_empty() {
                            output.give(std::mem::take(&mut self.id3.pending).into()).await;
                        }
                        return Ok(());
                    }
                    Err(reason) => break reason.to_string(),
                }
            };
            let reopened = tokio::select! {
                reopened = self.reopen(read, &mut streak, &reason) => reopened,
                () = output.closed() => None,
            };
            match reopened {
                Some(reopened) => response = reopened,
                None => return Ok(()),
            }
        }
    }

    async fn reopen(&mut self, read: u64, streak: &mut u32, reason: &str) -> Option<reqwest::Response> {
        loop {
            let delay = (300 * 2_u64.pow((*streak).min(5))).min(5000);
            *streak += 1;
            log!(
                "debug",
                "HTTP Source",
                "disconnected reason={reason} retry={streak} offset={read} delayMs={delay} url={}",
                self.call.url
            );
            tokio::time::sleep(Duration::from_millis(delay)).await;
            let call = self.call.clone().header("Range", format!("bytes={read}-"));
            let shown = match self.net.stream(&call).await {
                Ok(response) => match response.status().as_u16() {
                    200 | 206 => return Some(response),
                    416 => return None,
                    status => {
                        if matches!(status, 403 | 404 | 410)
                            && let Some(refresh) = &self.refresh
                            && let Some(url) = refresh().await
                        {
                            self.call.url = url;
                        }
                        status.to_string()
                    }
                },
                Err(reason) => reason,
            };
            log!("debug", "HTTP Source", "reconnect failed url={} statusOrError={shown}", self.call.url);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cover_art_before_an_mp3_is_dropped() {
        let song = [b"ID3\x04\0\0\0\0\0\x05cover".as_slice(), b"music"].concat();
        for size in [1, 4, 12, 100] {
            let mut id3 = Id3::new(true);
            let kept: Vec<Bytes> = song.chunks(size).map(|chunk| id3.strip(Bytes::copy_from_slice(chunk))).collect();
            assert_eq!(kept.concat(), b"music");
        }
        assert_eq!(Id3::new(false).strip(Bytes::from_static(b"ID3")), "ID3");
    }
}
