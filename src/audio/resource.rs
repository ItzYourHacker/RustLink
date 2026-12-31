use std::collections::VecDeque;
use std::ops::Deref;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use bytes::Bytes;
use serde_json::Value;
use tokio::runtime::Handle;
use tokio::sync::Notify;
use tokio::sync::mpsc::{Receiver, channel};
use tokio::sync::oneshot;
use tokio_util::sync::DropGuard;

use super::crossfade::{Crossfade, Incoming, Pumped};
use super::decode::{self, Format, Quality, Window};
use super::fade::Fade;
use super::filters::Filters;
use super::flow::Flow;
use super::input::{Control, Feed};
use super::mixer::Mixer;
use super::scratch::{Scratch, Style};
use super::silence::SilenceDetector;
use super::tape::{Motion, Tape};
use super::volume::Volume;
use super::{CHANNELS, RATE};
use crate::log;
use crate::player::Player;
use crate::plugins::sound::Sound;

const QUEUED_PACKETS: usize = 16;
const FRAME: usize = 960 * CHANNELS;
const LARGEST_PACKET: usize = 1276 * 3;
const STACK: usize = 2 * 1024 * 1024;
const LAYER_WAIT: Duration = Duration::from_millis(20);
const BRIDGE_WAIT: Duration = Duration::from_millis(5);

pub type SharedMixer = Arc<Mutex<Mixer>>;

pub struct Settings {
    pub kind: String,
    pub filters: Value,
    pub volume: f64,
    pub normalize: bool,
    pub lookahead: Option<f64>,
    pub gate: Option<f64>,
    pub quality: Quality,
    pub silence: Option<f64>,
    pub mixer: Option<SharedMixer>,
    pub window: Window,
    pub crossfade: bool,
    pub player: Weak<Player>,
    pub sound: Option<Sound>,
}

struct Chain {
    crossfade: Option<Crossfade>,
    consumed: u64,
    silence: SilenceDetector,
    filters: Filters,
    flow: Flow,
}

#[derive(Default)]
struct Queue {
    packets: VecDeque<Bytes>,
    opened: Option<Result<(), String>>,
    ended: bool,
    destroyed: bool,
}

struct Shared {
    chain: Mutex<Chain>,
    queue: Mutex<Queue>,
    room: Condvar,
    readable: Notify,
    input: Arc<Control>,
    mixer: Option<SharedMixer>,
    player: Weak<Player>,
    sound: Option<Arc<Sound>>,
}

struct Held(Arc<Shared>);

impl Deref for Held {
    type Target = Arc<Shared>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        self.destroy();
    }
}

#[derive(Clone)]
pub struct Resource(Arc<Held>);

fn hold<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn bytes(samples: &[i16]) -> Vec<u8> {
    samples.iter().flat_map(|sample| sample.to_le_bytes()).collect()
}

impl Chain {
    fn receive(&mut self, samples: &mut [i16], out: &mut Vec<i16>) {
        if let Some(crossfade) = &mut self.crossfade {
            crossfade.process(samples);
        }
        self.process(samples, out);
    }

    fn is_bridging(&self) -> bool {
        self.crossfade.as_ref().is_some_and(Crossfade::is_bridging)
    }

    fn pump(&mut self, out: &mut Vec<i16>) -> Option<Duration> {
        match self.crossfade.as_mut().map_or(Pumped::Finished, Crossfade::pump) {
            Pumped::Audio(samples) => self.process(&samples, out),
            Pumped::Waiting => return Some(BRIDGE_WAIT),
            Pumped::Finished => return None,
        }
        Some(Duration::ZERO)
    }

    fn process(&mut self, samples: &[i16], out: &mut Vec<i16>) {
        self.consumed += (samples.len() / CHANNELS) as u64;
        self.silence.listen(samples);
        let mut samples = samples.to_vec();
        self.filters.process(&mut samples);
        out.extend(self.flow.process(&bytes(&samples)));
    }

    fn flush(&mut self, out: &mut Vec<i16>) {
        let rest = self.filters.flush();
        out.extend(self.flow.process(&bytes(&rest)));
        out.extend(self.flow.flush());
    }
}

impl Shared {
    fn destroy(&self) {
        self.input.stop();
        let mut queue = hold(&self.queue);
        queue.destroyed = true;
        queue.packets.clear();
        drop(queue);
        self.room.notify_all();
    }

    fn push(&self, packet: Bytes) -> bool {
        let mut queue = hold(&self.queue);
        while queue.packets.len() >= QUEUED_PACKETS && !queue.destroyed {
            queue = self.room.wait(queue).unwrap_or_else(PoisonError::into_inner);
        }
        if queue.destroyed {
            return false;
        }
        queue.packets.push_back(packet);
        drop(queue);
        self.readable.notify_waiters();
        true
    }

    fn report_mixes(&self) {
        if self.mixer.as_ref().is_some_and(|mixer| hold(mixer).has_ended())
            && let Some(player) = self.player.upgrade()
        {
            player.run(|state| state.announce_ended_mixes());
        }
    }

    fn report_crossfade(&self) {
        let completed = hold(&self.chain).crossfade.as_mut().and_then(Crossfade::take_completed);
        if let (Some((token, consumed)), Some(player)) = (completed, self.player.upgrade()) {
            Player::finish_crossfade(&player, token, consumed);
        }
    }

    fn send(&self, encoder: &mut opus::Encoder, ready: &mut Vec<i16>) -> Result<bool, String> {
        self.report_mixes();
        self.report_crossfade();
        let whole = ready.len() - ready.len() % FRAME;
        for frame in ready[..whole].chunks(FRAME) {
            let packet = encoder.encode_vec(frame, LARGEST_PACKET).map_err(|reason| reason.to_string())?;
            if !self.push(packet.into()) {
                return Ok(false);
            }
        }
        ready.drain(..whole);
        Ok(true)
    }

    fn intercepted(&self, fresh: &mut Vec<i16>, ready: &mut Vec<i16>) -> Result<(), String> {
        let fresh = std::mem::take(fresh);
        ready.extend(match &self.sound {
            Some(sound) => sound.pass(fresh)?,
            None => fresh,
        });
        Ok(())
    }

    fn produce(&self, feed: Feed, kind: &str, quality: Quality, window: Window) -> Result<(), String> {
        let opened = decode::open(feed, kind, quality, window);
        hold(&self.queue).opened = Some(opened.as_ref().map(drop).map_err(Clone::clone));
        self.readable.notify_waiters();
        let mut decoder = opened?;
        let failed = |reason: opus::Error| reason.to_string();
        let mut encoder = opus::Encoder::new(RATE, opus::Channels::Stereo, opus::Application::Audio).map_err(failed)?;
        encoder.set_dtx(false).map_err(failed)?;
        let mut pcm = Vec::new();
        let mut fresh = Vec::new();
        let mut ready = Vec::new();
        while !hold(&self.chain).is_bridging() && decoder.next(&mut pcm)? {
            for chunk in pcm.chunks_mut(FRAME) {
                hold(&self.chain).receive(chunk, &mut fresh);
                self.intercepted(&mut fresh, &mut ready)?;
                if !self.send(&mut encoder, &mut ready)? {
                    return Ok(());
                }
            }
            pcm.clear();
        }
        drop(decoder);
        loop {
            let wait = hold(&self.chain).pump(&mut fresh);
            let Some(wait) = wait else { break };
            if !wait.is_zero() {
                std::thread::sleep(wait);
            }
            self.intercepted(&mut fresh, &mut ready)?;
            if hold(&self.queue).destroyed || !self.send(&mut encoder, &mut ready)? {
                return Ok(());
            }
        }
        hold(&self.chain).flush(&mut fresh);
        self.intercepted(&mut fresh, &mut ready)?;
        if let Some(sound) = &self.sound {
            ready.extend(sound.finish()?);
        }
        self.send(&mut encoder, &mut ready)?;
        hold(&self.queue).ended = true;
        self.readable.notify_waiters();
        Ok(())
    }
}

pub struct Raw {
    pub feed: Feed,
    pub kind: String,
    pub quality: Quality,
    pub window: Window,
    pub volume: f64,
    pub normalize: bool,
    pub filters: Value,
    pub sound: Option<Sound>,
}

impl Raw {
    fn check(&self) -> Result<(), String> {
        let known = self.window.start > 0.0 || Format::of(&self.kind).is_some();
        if known { Ok(()) } else { Err(decode::unsupported(&self.kind)) }
    }

    fn decode(self, mut take: impl FnMut(&[i16]) -> bool) -> Result<(), String> {
        let mut volume = Volume::new(self.volume, self.normalize, None, None);
        let mut filters = Filters::new(self.sound.map(Arc::new), &self.filters);
        let mut decoder = decode::open(self.feed, &self.kind, self.quality, self.window)?;
        let mut pcm = Vec::new();
        while decoder.next(&mut pcm)? {
            volume.process(&mut pcm);
            filters.process(&mut pcm);
            if !pcm.is_empty() && !take(&pcm) {
                return Ok(());
            }
            pcm.clear();
        }
        take(&filters.flush());
        Ok(())
    }
}

pub fn play_layer(raw: Raw, mixer: &SharedMixer, id: &str) -> Result<(), String> {
    raw.check()?;
    hold(mixer).stop_with(id, raw.feed.control().stop_when_dropped());
    let (id, mixer) = (id.to_owned(), Arc::downgrade(mixer));
    spawn_audio(move || {
        let played = raw.decode(|pcm| {
            loop {
                let Some(mixer) = mixer.upgrade() else { return false };
                let wants_more = hold(&mixer).wants_more(&id);
                match wants_more {
                    Some(true) => {
                        hold(&mixer).feed(&id, &bytes(pcm));
                        return true;
                    }
                    Some(false) => {}
                    None => return false,
                }
                drop(mixer);
                std::thread::sleep(LAYER_WAIT);
            }
        });
        let Some(mixer) = mixer.upgrade() else { return };
        match played {
            Ok(()) => hold(&mixer).finish(&id),
            Err(reason) => {
                log!("error", "Player", "Mix error for {id}: {reason}");
                hold(&mixer).remove(&id, "ERROR");
            }
        }
    })
}

pub fn buffered(raw: Raw, milliseconds: f64) -> Result<Arc<Incoming>, String> {
    raw.check()?;
    let most = (milliseconds * f64::from(RATE) / 1000.0) as usize * CHANNELS;
    let incoming = Arc::new(Incoming::new(most, raw.feed.control()));
    let filled = Arc::clone(&incoming);
    spawn_audio(move || {
        if let Err(reason) = raw.decode(|pcm| filled.push(pcm)) {
            log!("debug", "StreamProcessor", "Audio stream stopped: {reason}");
        }
        filled.end();
    })?;
    Ok(incoming)
}

pub fn raw_pcm(raw: Raw) -> Result<(Receiver<Result<Bytes, String>>, DropGuard), String> {
    raw.check()?;
    let input = raw.feed.control().stop_when_dropped();
    let (sender, receiver) = channel(QUEUED_PACKETS);
    spawn_audio(move || {
        let played = raw.decode(|pcm| sender.blocking_send(Ok(bytes(pcm).into())).is_ok());
        if let Err(reason) = played {
            let _ = sender.blocking_send(Err(reason));
        }
    })?;
    Ok((receiver, input))
}

pub fn listen<T: Send + 'static>(
    raw: Raw,
    mut listener: T,
    take: fn(&mut T, &[i16]) -> bool,
) -> Result<oneshot::Receiver<T>, String> {
    raw.check()?;
    let (sender, receiver) = oneshot::channel();
    spawn_audio(move || {
        if raw.decode(|pcm| take(&mut listener, pcm)).is_ok() {
            let _ = sender.send(listener);
        }
    })?;
    Ok(receiver)
}

fn spawn_audio(work: impl FnOnce() + Send + 'static) -> Result<(), String> {
    let thread = std::thread::Builder::new().name(String::from("audio")).stack_size(STACK);
    let runtime = Handle::try_current().map_err(|reason| reason.to_string())?;
    let work = move || {
        let _context = runtime.enter();
        work();
    };
    thread.spawn(work).map(drop).map_err(|reason| reason.to_string())
}

impl Resource {
    pub fn new(feed: Feed, settings: Settings) -> Result<Self, String> {
        if settings.window.start == 0.0 {
            Format::of(&settings.kind).ok_or_else(|| decode::unsupported(&settings.kind))?;
        }
        let sound = settings.sound.map(|mut sound| {
            sound.attach();
            Arc::new(sound)
        });
        let filters = Filters::new(sound.clone(), &settings.filters);
        let volume = Volume::new(settings.volume, settings.normalize, settings.lookahead, settings.gate);
        let flow = Flow::new(volume, Fade::default(), Tape::default(), Scratch::default(), settings.mixer.clone());
        let shared = Arc::new(Shared {
            chain: Mutex::new(Chain {
                crossfade: settings.crossfade.then(Crossfade::default),
                consumed: 0,
                silence: SilenceDetector::new(settings.silence),
                filters,
                flow,
            }),
            queue: Mutex::default(),
            room: Condvar::new(),
            readable: Notify::new(),
            input: feed.control(),
            mixer: settings.mixer,
            player: settings.player,
            sound,
        });
        let worker = Arc::clone(&shared);
        let work = move || {
            if let Err(reason) = worker.produce(feed, &settings.kind, settings.quality, settings.window)
                && !worker.input.is_stopped()
            {
                log!("debug", "StreamProcessor", "Audio stream stopped: {reason}");
                worker.input.mark_broken();
                hold(&worker.queue).ended = true;
                worker.readable.notify_waiters();
            }
        };
        spawn_audio(work)?;
        Ok(Self(Arc::new(Held(shared))))
    }

    async fn when<T>(&self, check: impl Fn(&Queue) -> Option<T>) -> T {
        loop {
            let mut notified = std::pin::pin!(self.0.readable.notified());
            notified.as_mut().enable();
            let found = check(&hold(&self.0.queue));
            if let Some(found) = found {
                return found;
            }
            notified.await;
        }
    }

    pub async fn readable(&self) {
        self.when(|queue| (queue.ended || !queue.packets.is_empty()).then_some(())).await;
    }

    pub async fn opened(&self) -> Result<(), String> {
        self.when(|queue| queue.opened.clone()).await
    }

    pub fn read(&self) -> Option<Bytes> {
        let packet = hold(&self.0.queue).packets.pop_front();
        self.0.room.notify_one();
        packet
    }

    pub fn is_finished(&self) -> bool {
        let queue = hold(&self.0.queue);
        queue.ended && queue.packets.is_empty()
    }

    pub fn is_broken(&self) -> bool {
        self.0.input.is_broken()
    }

    pub fn is_decoded(&self) -> bool {
        let queue = hold(&self.0.queue);
        queue.ended || queue.destroyed
    }

    pub fn received_at(&self) -> i64 {
        let bridged = hold(&self.0.chain).crossfade.as_ref().and_then(Crossfade::received_at);
        bridged.unwrap_or_default().max(self.0.input.received_at())
    }

    pub fn prepare_crossfade(&self, incoming: &Arc<Incoming>, token: u64) -> bool {
        let mut chain = hold(&self.0.chain);
        let crossfade = chain.crossfade.as_mut().filter(|_| !self.is_decoded());
        crossfade.map(|crossfade| crossfade.prepare(Arc::clone(incoming), token)).is_some()
    }

    pub fn start_crossfade(&self, available: f64) -> bool {
        hold(&self.0.chain).crossfade.as_mut().is_some_and(|crossfade| crossfade.start(Some(available)))
    }

    pub fn is_crossfading(&self) -> bool {
        hold(&self.0.chain).crossfade.as_ref().is_some_and(Crossfade::is_active)
    }

    pub fn clear_crossfade(&self) {
        if let Some(crossfade) = &mut hold(&self.0.chain).crossfade {
            crossfade.clear();
        }
    }

    pub fn is(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    pub fn destroy(&self) {
        self.0.destroy();
    }

    pub fn set_volume(&self, volume: f64) {
        hold(&self.0.chain).flow.volume.set(volume);
    }

    pub fn set_filters(&self, filters: &Value) {
        hold(&self.0.chain).filters.update(filters);
    }

    pub fn set_normalizer(&self, enabled: bool) {
        hold(&self.0.chain).flow.volume.normalize(enabled);
    }

    pub fn set_fade(&self, gain: f64) {
        hold(&self.0.chain).flow.fade.set(gain);
    }

    pub fn fade_to(&self, gain: f64, duration: f64, curve: &str) {
        hold(&self.0.chain).flow.fade.to(gain, duration, curve);
    }

    pub fn tape_to(&self, duration: f64, motion: Motion, curve: Option<&str>) {
        hold(&self.0.chain).flow.tape.to(duration, motion, curve);
    }

    pub fn scratch_to(&self, duration: f64, style: Style) {
        hold(&self.0.chain).flow.scratch.start(duration, style);
    }

    pub fn tape_done(&self) -> bool {
        hold(&self.0.chain).flow.tape.take_completed()
    }

    pub fn scratch_done(&self) -> bool {
        hold(&self.0.chain).flow.scratch.take_completed()
    }

    pub fn rate(&self) -> f64 {
        let chain = hold(&self.0.chain);
        chain.filters.rate() * chain.flow.rate()
    }

    pub fn consumed_ms(&self) -> f64 {
        hold(&self.0.chain).consumed as f64 / f64::from(RATE) * 1000.0
    }
}

#[cfg(test)]
mod tests {
    use tokio::time::timeout;

    use super::*;
    use crate::audio::input::{Output, pipe};

    async fn is_let_go(output: &Output) -> bool {
        timeout(Duration::from_secs(5), output.closed()).await.is_ok()
    }

    fn raw(feed: Feed) -> Raw {
        Raw {
            feed,
            kind: String::from("audio/mpeg"),
            quality: Quality::named("fastest"),
            window: Window::default(),
            volume: 1.0,
            normalize: false,
            filters: Value::Null,
            sound: None,
        }
    }

    fn settings() -> Settings {
        Settings {
            kind: String::from("audio/mpeg"),
            filters: Value::Null,
            volume: 1.0,
            normalize: false,
            lookahead: None,
            gate: None,
            quality: Quality::named("fastest"),
            silence: None,
            mixer: None,
            window: Window::default(),
            crossfade: false,
            player: Weak::new(),
            sound: None,
        }
    }

    #[tokio::test]
    async fn a_forgotten_song_stops_reading() -> Result<(), String> {
        let (output, feed) = pipe(Handle::current());
        let song = Resource::new(feed, settings())?;
        let copy = song.clone();
        drop(song);
        assert!(output.give(Bytes::from_static(b"not music")).await);
        drop(copy);
        assert!(is_let_go(&output).await);
        Ok(())
    }

    #[tokio::test]
    async fn a_dropped_stream_is_told_from_an_ended_one() -> Result<(), String> {
        let music = include_bytes!("../../tests/seek.flac").as_slice();
        for drops in [true, false] {
            let (output, feed) = pipe(Handle::current());
            let song = Resource::new(feed, Settings { kind: String::from("audio/flac"), ..settings() })?;
            tokio::spawn(async move {
                let sent = if drops { music.len() / 2 } else { music.len() };
                output.give(Bytes::from_static(&music[..sent])).await;
                if drops {
                    output.fail(String::from("connection reset")).await;
                }
            });
            let drained = timeout(Duration::from_secs(10), async {
                while !song.is_finished() {
                    song.readable().await;
                    song.read();
                }
            });
            assert!(drained.await.is_ok());
            assert_eq!(song.is_broken(), drops);
        }
        Ok(())
    }

    #[tokio::test]
    async fn an_abandoned_download_stops_reading() -> Result<(), String> {
        let (output, feed) = pipe(Handle::current());
        let (chunks, input) = raw_pcm(raw(feed))?;
        assert!(output.give(Bytes::from_static(b"not music")).await);
        drop((chunks, input));
        assert!(is_let_go(&output).await);
        Ok(())
    }

    #[tokio::test]
    async fn a_removed_layer_stops_reading() -> Result<(), String> {
        let (output, feed) = pipe(Handle::current());
        let mixer = SharedMixer::new(Mutex::new(Mixer::new(None, None, true, true)));
        hold(&mixer).add(String::from("a"), None, 0)?;
        play_layer(raw(feed), &mixer, "a")?;
        assert!(output.give(Bytes::from_static(b"not music")).await);
        assert!(hold(&mixer).remove("a", "REMOVED"));
        assert!(is_let_go(&output).await);
        Ok(())
    }
}
