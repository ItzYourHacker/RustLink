use std::io::{self, Read, Seek, SeekFrom};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};

use bytes::{Buf, Bytes};
use futures_util::future::BoxFuture;
use symphonia::core::io::MediaSource;
use tokio::runtime::Handle;
use tokio::sync::mpsc::{Receiver, Sender, channel};
use tokio_util::sync::{CancellationToken, DropGuard};

use crate::js;

const QUEUED_PIECES: usize = 8;
const PIECE: usize = 16 * 1024;
const SKIPPABLE: u64 = 256 * 1024;

pub type Chunk = Result<Bytes, String>;

#[derive(Clone)]
pub struct Output {
    sender: Sender<Chunk>,
    unwanted: Arc<AtomicU64>,
    starts_ms: Arc<AtomicU64>,
}

impl Output {
    pub async fn give(&self, mut chunk: Bytes) -> bool {
        let left = self.unwanted.load(Ordering::Relaxed);
        if left > 0 {
            let skipped = left.min(chunk.len() as u64);
            self.unwanted.store(left - skipped, Ordering::Relaxed);
            chunk = chunk.slice(skipped as usize..);
        }
        while !chunk.is_empty() {
            let piece = chunk.split_to(chunk.len().min(PIECE));
            if self.sender.send(Ok(piece)).await.is_err() {
                return false;
            }
        }
        true
    }

    pub fn starts_at(&self, milliseconds: f64) {
        self.starts_ms.store(milliseconds as u64, Ordering::Relaxed);
    }

    pub async fn fail(&self, reason: String) {
        let _ = self.sender.send(Err(reason)).await;
    }

    pub async fn closed(&self) {
        self.sender.closed().await;
    }
}

pub fn queue(unwanted: u64) -> (Output, Receiver<Chunk>) {
    let (sender, receiver) = channel(QUEUED_PIECES);
    (Output { sender, unwanted: Arc::new(unwanted.into()), starts_ms: Arc::default() }, receiver)
}

pub trait Reopen: Send + Sync {
    fn open(&self, offset: u64) -> BoxFuture<'_, Result<Receiver<Chunk>, String>>;
}

struct Remote {
    source: Arc<dyn Reopen>,
    length: u64,
    opened_at: u64,
}

#[derive(Default)]
pub struct Control {
    cancel: CancellationToken,
    received_at: AtomicI64,
    broken: AtomicBool,
}

impl Control {
    pub fn stop(&self) {
        self.cancel.cancel();
    }

    pub fn stop_when_dropped(&self) -> DropGuard {
        self.cancel.clone().drop_guard()
    }

    pub fn is_stopped(&self) -> bool {
        self.cancel.is_cancelled()
    }

    pub fn mark_broken(&self) {
        self.broken.store(true, Ordering::Relaxed);
    }

    pub fn is_broken(&self) -> bool {
        self.broken.load(Ordering::Relaxed)
    }

    pub fn received_at(&self) -> i64 {
        self.received_at.load(Ordering::Relaxed)
    }
}

pub struct Feed {
    receiver: Option<Receiver<Chunk>>,
    current: Bytes,
    position: u64,
    remote: Option<Remote>,
    runtime: Handle,
    control: Arc<Control>,
    starts_ms: Arc<AtomicU64>,
}

pub fn pipe(runtime: Handle) -> (Output, Feed) {
    let (output, receiver) = queue(0);
    let mut feed = Feed::new(Some(receiver), None, runtime);
    feed.starts_ms = Arc::clone(&output.starts_ms);
    (output, feed)
}

impl Feed {
    fn new(receiver: Option<Receiver<Chunk>>, remote: Option<Remote>, runtime: Handle) -> Self {
        Self {
            receiver,
            current: Bytes::new(),
            position: 0,
            remote,
            runtime,
            control: Arc::default(),
            starts_ms: Arc::default(),
        }
    }

    pub fn seekable(source: Arc<dyn Reopen>, first: Receiver<Chunk>, length: u64, runtime: Handle) -> Self {
        Self::new(Some(first), Some(Remote { source, length, opened_at: 0 }), runtime)
    }

    pub fn starts_ms(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.starts_ms)
    }

    pub fn length(&self) -> Option<u64> {
        self.remote.as_ref().map(|remote| remote.length)
    }

    pub fn control(&self) -> Arc<Control> {
        Arc::clone(&self.control)
    }

    pub fn next_chunk(&mut self) -> Option<Chunk> {
        let chunk = self.receive();
        if matches!(chunk, Some(Err(_))) {
            self.control.mark_broken();
        }
        chunk
    }

    fn receive(&mut self) -> Option<Chunk> {
        if self.current.has_remaining() {
            let chunk = std::mem::take(&mut self.current);
            self.position += chunk.len() as u64;
            return Some(Ok(chunk));
        }
        if self.receiver.is_none()
            && let Some(remote) = &mut self.remote
        {
            if self.position >= remote.length {
                return None;
            }
            remote.opened_at = self.position;
            let opened =
                self.runtime.block_on(self.control.cancel.run_until_cancelled(remote.source.open(self.position)))?;
            match opened {
                Ok(receiver) => self.receiver = Some(receiver),
                Err(reason) => return Some(Err(reason)),
            }
        }
        let receiver = self.receiver.as_mut()?;
        let chunk = match receiver.try_recv() {
            Ok(chunk) => Some(chunk),
            Err(_) => self.runtime.block_on(self.control.cancel.run_until_cancelled(receiver.recv())).flatten(),
        };
        if let Some(Ok(chunk)) = &chunk {
            self.position += chunk.len() as u64;
            self.control.received_at.store(js::now_ms(), Ordering::Relaxed);
        }
        let goes_on = |remote: &Remote| self.position > remote.opened_at && self.position < remote.length;
        if chunk.is_none() && !self.control.is_stopped() && self.remote.as_ref().is_some_and(goes_on) {
            self.receiver = None;
            return self.receive();
        }
        chunk
    }
}

impl Read for Feed {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        while !self.current.has_remaining() {
            match self.next_chunk() {
                Some(Ok(chunk)) => {
                    self.position -= chunk.len() as u64;
                    self.current = chunk;
                }
                Some(Err(reason)) => return Err(io::Error::other(reason)),
                None => return Ok(0),
            }
        }
        let length = buffer.len().min(self.current.len());
        self.current.copy_to_slice(&mut buffer[..length]);
        self.position += length as u64;
        Ok(length)
    }
}

impl Seek for Feed {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let Some(remote) = &self.remote else { return Err(io::ErrorKind::Unsupported.into()) };
        let target = match to {
            SeekFrom::Start(target) => Some(target),
            SeekFrom::End(offset) => remote.length.checked_add_signed(offset),
            SeekFrom::Current(offset) => self.position.checked_add_signed(offset),
        };
        let target = target.ok_or(io::ErrorKind::InvalidInput)?;
        let skipped = target.checked_sub(self.position).filter(|skipped| *skipped <= SKIPPABLE);
        if let Some(skipped) = skipped.filter(|skipped| *skipped == 0 || self.receiver.is_some()) {
            io::copy(&mut Read::by_ref(self).take(skipped), &mut io::sink())?;
        }
        if self.position != target {
            self.receiver = None;
            self.current = Bytes::new();
            self.position = target;
        }
        Ok(target)
    }
}

impl MediaSource for Feed {
    fn is_seekable(&self) -> bool {
        self.remote.is_some()
    }

    fn byte_len(&self) -> Option<u64> {
        self.length()
    }
}
