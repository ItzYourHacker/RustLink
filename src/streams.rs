use std::sync::Arc;
use std::sync::atomic::Ordering;

use bytes::Bytes;
use futures_util::FutureExt;
use futures_util::future::BoxFuture;
use serde_json::Value;
use tokio::runtime::Handle;
use tokio::sync::mpsc::{Receiver, UnboundedReceiver};

use crate::app::App;
use crate::audio::input::{Chunk, Feed, Output, Reopen, pipe, queue};
use crate::js;
use crate::log;
use crate::net::{Call, Net, Proxy};
use crate::track::TrackInfo;

const FIRST_RANGE: u64 = 64 * 1024;

pub type Notice = (&'static str, &'static str, Value);

pub struct AudioStream {
    pub feed: Feed,
    pub kind: Option<String>,
    pub notices: Option<UnboundedReceiver<Notice>>,
}

impl AudioStream {
    pub fn typed(mut self, kind: &str) -> Self {
        self.kind = Some(kind.to_owned());
        self
    }

    pub fn new(feed: Feed, kind: Option<String>) -> Self {
        Self { feed, kind, notices: None }
    }

    pub fn starting_at(self, milliseconds: f64) -> Self {
        self.feed.starts_ms().store(milliseconds as u64, Ordering::Relaxed);
        self
    }
}

pub struct StreamRequest<'a> {
    pub track: &'a TrackInfo,
    pub url: &'a str,
    pub protocol: &'a str,
    pub data: &'a Value,
    pub start: f64,
}

pub async fn pump(mut response: reqwest::Response, output: &Output) -> Result<bool, String> {
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                if !output.give(chunk).await {
                    return Ok(false);
                }
            }
            Ok(None) => return Ok(true),
            Err(reason) => return Err(reason.to_string()),
        }
    }
}

pub fn produce<F>(work: impl FnOnce(Output) -> F) -> Feed
where
    F: Future<Output = Result<(), String>> + Send + 'static,
{
    let (output, feed) = pipe(Handle::current());
    let failed = output.clone();
    let work = work(output);
    tokio::spawn(async move {
        if let Err(reason) = work.await {
            failed.fail(reason).await;
        }
    });
    feed
}

pub fn body(response: reqwest::Response) -> Feed {
    produce(|output| async move { pump(response, &output).await.map(drop) })
}

pub async fn fetch(app: &App, call: Call, refusal: impl Fn(u16) -> Option<String>) -> Result<AudioStream, String> {
    let response = app.net.stream(&call).await?;
    match refusal(response.status().as_u16()) {
        Some(reason) => Err(reason),
        None => Ok(AudioStream::new(body(response), None)),
    }
}

pub async fn fetch_typed(
    app: &App,
    call: Call,
    usual: &str,
    refusal: impl Fn(u16) -> Option<String>,
) -> Result<AudioStream, String> {
    let response = app.net.stream(&call).await?;
    if let Some(reason) = refusal(response.status().as_u16()) {
        return Err(reason);
    }
    let kind = response.headers().get("content-type").and_then(|kind| kind.to_str().ok()).unwrap_or(usual).to_owned();
    Ok(AudioStream::new(body(response), Some(kind)))
}

pub fn any(_status: u16) -> Option<String> {
    None
}

pub fn chain(app: &App, first: Option<Bytes>, calls: Vec<Call>, skips_failures: bool) -> Feed {
    let net = Arc::clone(&app.net);
    produce(|output| async move {
        if let Some(first) = first
            && !output.give(first).await
        {
            return Ok(());
        }
        for call in calls {
            let response = net.stream(&call).await;
            let refused = match &response {
                Ok(response) if response.status() == 200 => None,
                Ok(response) => Some(format!("HTTP {}", response.status().as_u16())),
                Err(reason) => Some(reason.clone()),
            };
            match (response, refused) {
                (Ok(response), None) => {
                    if !pump(response, &output).await? {
                        return Ok(());
                    }
                }
                (_, Some(reason)) if !skips_failures => return Err(format!("segment returned {reason}")),
                (_, reason) => {
                    log!("warn", "Sources", "Segment fetch failed: {}", reason.unwrap_or_default());
                }
            }
        }
        Ok(())
    })
}

pub fn extension(url: &str) -> String {
    let path = url.split(['?', '#']).next().unwrap_or_default();
    let name = path.rsplit('/').next().unwrap_or_default();
    name.rsplit_once('.').map(|(_, extension)| extension.to_lowercase()).unwrap_or_default()
}

type Transform = Arc<dyn Fn(reqwest::Response, u64, Output) -> BoxFuture<'static, Result<(), String>> + Send + Sync>;

pub struct Ranged {
    net: Arc<Net>,
    call: Call,
    unit: u64,
    transform: Transform,
}

impl Ranged {
    pub fn new(app: &App, call: Call) -> Self {
        let plain = |response, _, output: Output| async move { pump(response, &output).await.map(drop) }.boxed();
        Self { net: Arc::clone(&app.net), call, unit: 1, transform: Arc::new(plain) }
    }

    pub fn transformed<F>(
        mut self,
        unit: u64,
        transform: impl Fn(reqwest::Response, u64, Output) -> F + Send + Sync + 'static,
    ) -> Self
    where
        F: Future<Output = Result<(), String>> + Send + 'static,
    {
        self.unit = unit;
        self.transform = Arc::new(move |response, unit, output| transform(response, unit, output).boxed());
        self
    }

    async fn ask(&self, unit: u64, last: Option<u64>) -> Result<reqwest::Response, String> {
        let last = last.map(|last| last.to_string()).unwrap_or_default();
        let call = self.call.clone().header("Range", format!("bytes={}-{last}", unit * self.unit));
        let response = self.net.stream(&call).await?;
        match response.status().as_u16() {
            206 => Ok(response),
            status => Err(format!("HTTP {status}: no byte ranges")),
        }
    }

    fn listen(&self, response: reqwest::Response, unit: u64, skipped: u64) -> Receiver<Chunk> {
        let (output, receiver) = queue(skipped);
        let work = (self.transform)(response, unit, output.clone());
        tokio::spawn(async move {
            if let Err(reason) = work.await {
                output.fail(reason).await;
            }
        });
        receiver
    }

    pub async fn open(self) -> Result<Feed, String> {
        let response = self.ask(0, Some(FIRST_RANGE - 1)).await?;
        let total = response.headers().get("content-range").and_then(|range| range.to_str().ok());
        let total = total.and_then(|range| range.rsplit('/').next()).and_then(|total| total.parse().ok());
        let length: u64 = total.ok_or("HTTP 206: no length")?;
        let first = self.listen(response, 0, 0);
        Ok(Feed::seekable(Arc::new(self), first, length, Handle::current()))
    }
}

impl Reopen for Ranged {
    fn open(&self, offset: u64) -> BoxFuture<'_, Result<Receiver<Chunk>, String>> {
        async move {
            let unit = offset / self.unit;
            Ok(self.listen(self.ask(unit, None).await?, unit, offset % self.unit))
        }
        .boxed()
    }
}

pub async fn ranged(app: &App, data: &Value) -> Result<Feed, String> {
    let url = js::at(data, "url").as_str().unwrap_or_default();
    if !url.starts_with("http") {
        let protocol = url.split_inclusive(':').next().unwrap_or_default();
        return Err(format!("Unsupported protocol: {protocol}. Only http(s) and file:// are supported."));
    }
    let call = Call::get(url).via(Proxy::read(js::at(data, "additionalData.proxy"))).http1();
    Ranged::new(app, call).open().await
}
