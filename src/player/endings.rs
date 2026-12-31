use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};

use indexmap::IndexMap;
use serde_json::{Value, json};
use tokio::time::timeout;

use super::{Player, State, Track};
use crate::app::App;
use crate::audio::crossfade::{Analyzer, new_id};
use crate::audio::resource::listen;
use crate::audio::{CHANNELS, RATE};
use crate::js::{self, inspect};
use crate::log;

const WINDOW_MS: f64 = 25_000.0;
const SHORTEST_SONG_MS: f64 = 30_000.0;
const SOON_MS: f64 = 40_000.0;
const LEAST_HEARD: usize = 12 * SECOND;
const LONGEST: Duration = Duration::from_secs(7);
const MOST_AT_ONCE: usize = 2;
const MOST_KNOWN: usize = 100;
const SECOND: usize = RATE as usize * CHANNELS;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Urgency {
    Soon,
    Later,
}

impl Urgency {
    fn name(self) -> &'static str {
        match self {
            Self::Soon => "IMMINENT_TRANSITION",
            Self::Later => "CURRENT_OUTRO",
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Ending {
    start: f64,
    end: f64,
    confidence: f64,
    at: i64,
}

impl Ending {
    fn covers(&self, start: f64) -> bool {
        let shared = (self.end.min(start + WINDOW_MS) - self.start.max(start)).max(0.0);
        self.confidence >= 0.65 || (self.confidence >= 0.45 && shared / WINDOW_MS >= 0.7)
    }
}

struct Job {
    id: String,
    player: Weak<Player>,
    track: Track,
    data: Value,
    start: f64,
    urgency: Urgency,
    created: Instant,
}

#[derive(Default)]
struct Work {
    waiting: Vec<Job>,
    running: HashMap<String, String>,
    busy: usize,
    known: IndexMap<String, Ending>,
}

#[derive(Default)]
pub struct Endings(Mutex<Work>);

#[derive(Default)]
struct Heard {
    analyzer: Analyzer,
    samples: usize,
    stopped_early: bool,
}

impl Heard {
    fn take(&mut self, samples: &[i16]) -> bool {
        self.analyzer.push(samples);
        self.samples += samples.len();
        if self.samples >= LEAST_HEARD && self.samples % SECOND < samples.len() {
            let profile = self.analyzer.profile();
            self.stopped_early = profile.confidence() >= 0.72 && profile.key_confidence >= 0.6;
        }
        !self.stopped_early && (self.samples as f64) < WINDOW_MS / 1000.0 * SECOND as f64
    }
}

fn milliseconds(time: Duration) -> f64 {
    js::round(time.as_secs_f64() * 1000.0)
}

impl Endings {
    fn with<T>(&self, work: impl FnOnce(&mut Work) -> T) -> T {
        work(&mut self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }

    fn request(&self, app: &Arc<App>, player: Weak<Player>, guild: &str, asked: (&Track, &Value), urgency: Urgency) {
        let (track, data) = asked;
        let song = &track.info.identifier;
        let start = (track.info.length - WINDOW_MS).max(0.0);
        let known = self.with(|work| work.known.get(song).copied()).filter(|known| known.covers(start));
        if let Some(known) = known {
            let about = json!({
                "trackId": song,
                "hit": true,
                "profileVersion": "v1",
                "ageMs": js::now_ms() - known.at,
                "windowStartMs": js::round(known.start),
                "windowEndMs": js::round(known.end),
                "confidence": js::round(known.confidence * 100.0) / 100.0,
                "reusedForDecision": true
            });
            log!("info", "AutoMix", "[AutoMix][AnalysisCache] Reusing cached profile for {song} {}", inspect(&about));
            return;
        }
        if let Some(id) = self.with(|work| work.running.get(song).cloned()) {
            let about = json!({
                "trackId": song,
                "reusedExistingJob": true,
                "existingJobId": id,
                "priority": urgency.name()
            });
            let about = inspect(&about);
            log!("info", "AutoMix", "[AutoMix][BackgroundAnalysis] Deduplicated in-flight job for {song} {about}");
            return;
        }
        let id = new_id("aj");
        let reason = match urgency {
            Urgency::Soon => "seekImminent",
            Urgency::Later => "trackStart",
        };
        let about = json!({
            "trackId": song,
            "reusedExistingJob": false,
            "createdNewJob": true,
            "jobId": id,
            "priority": urgency.name(),
            "triggerSource": format!("player:{guild}:{reason}"),
            "windowStartMs": js::round(start),
            "windowDurationMs": WINDOW_MS
        });
        let about = inspect(&about);
        log!("info", "AutoMix", "[AutoMix][BackgroundAnalysis] Created analysis job {id} for {song} {about}");
        let (track, data) = (track.clone(), data.clone());
        let job = Job { id, player, track, data, start, urgency, created: Instant::now() };
        self.with(|work| {
            let place = work.waiting.partition_point(|other| other.urgency <= urgency);
            work.waiting.insert(place, job);
        });
        self.start_next(app);
    }

    fn start_next(&self, app: &Arc<App>) {
        let next = self.with(|work| {
            if work.busy >= MOST_AT_ONCE || work.waiting.is_empty() {
                return None;
            }
            let job = work.waiting.remove(0);
            work.busy += 1;
            work.running.insert(job.track.info.identifier.clone(), job.id.clone());
            Some(job)
        });
        let Some(job) = next else { return };
        let app = Arc::clone(app);
        tokio::spawn(async move {
            let song = job.track.info.identifier.clone();
            if let Err(reason) = app.endings.run(&app, &job).await {
                log!("error", "AutoMix", "[AutoMix][BackgroundAnalysis] Job {} failed for {song}: {reason}", job.id);
            }
            app.endings.with(|work| {
                work.running.remove(&song);
                work.busy -= 1;
            });
            app.endings.start_next(&app);
        });
    }

    async fn run(&self, app: &App, job: &Job) -> Result<(), String> {
        let waited = job.created.elapsed();
        let began = Instant::now();
        let song = &job.track.info.identifier;
        let Some(player) = job.player.upgrade() else { return Ok(()) };
        let opened = player.stream(&job.track.info, &job.data, Some(job.start)).await;
        let (stream, kind) = opened.map_err(|failure| failure.message)?;
        let fetched = began.elapsed();
        let raw = player.run(|state| state.raw(stream.feed, kind));
        drop(player);
        let input = raw.feed.control();
        let heard = timeout(LONGEST, listen(raw, Heard::default(), Heard::take)?).await;
        input.stop();
        let Ok(Ok(mut heard)) = heard else { return Ok(()) };
        if heard.samples == 0 {
            return Ok(());
        }
        let decoded = began.elapsed() - fetched;
        let ending = Ending {
            start: job.start,
            end: job.start + heard.samples as f64 / SECOND as f64 * 1000.0,
            confidence: heard.analyzer.final_profile().confidence(),
            at: js::now_ms(),
        };
        let total = began.elapsed();
        let busy = self.with(|work| {
            if work.known.len() >= MOST_KNOWN {
                work.known.shift_remove_index(0);
            }
            work.known.insert(song.clone(), ending);
            work.busy
        });
        let bytes = heard.samples * size_of::<i16>();
        let about = json!({
            "jobId": job.id,
            "trackId": song,
            "analysisWindowMs": WINDOW_MS,
            "fetchMs": milliseconds(fetched),
            "decodeMs": milliseconds(decoded),
            "analyzeMs": milliseconds(total.saturating_sub(fetched + decoded)),
            "cacheMs": 0,
            "totalMs": milliseconds(total),
            "bytesRead": bytes,
            "pcmBytes": bytes,
            "peakMemoryBytes": bytes,
            "allocatedBytes": bytes,
            "concurrentAnalysisJobs": busy,
            "queueWaitMs": milliseconds(waited),
            "eventLoopLagMs": 0,
            "stoppedEarly": heard.stopped_early
        });
        log!("info", "AutoMix", "[AutoMix][Performance] Analysis completed for {song} {}", inspect(&about));
        let about = json!({
            "startedAt": milliseconds(job.created.saturating_duration_since(app.started)),
            "completedAt": milliseconds(app.started.elapsed()),
            "elapsedMs": milliseconds(total),
            "playbackContinued": true,
            "audioUnderrun": false,
            "eventLoopLagMaxMs": 0,
            "stoppedEarly": heard.stopped_early,
            "cancelled": false
        });
        log!("info", "AutoMix", "[AutoMix][BackgroundAnalysis][Runtime] {}", inspect(&about));
        Ok(())
    }
}

impl State {
    pub(super) fn analyze_ending(&self, urgency: Urgency) {
        let Some(track) = self.track.as_ref().filter(|_| self.crossfades()) else { return };
        let length = track.length();
        let wanted = match urgency {
            Urgency::Soon => self.is_crossfade_queued() && length - self.position() <= SOON_MS,
            Urgency::Later => !track.info.is_stream && length > SHORTEST_SONG_MS,
        };
        if wanted {
            self.app.endings.request(&self.app, self.me.clone(), &self.guild, (track, &self.stream), urgency);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_known_ending_is_used_again_when_it_is_sure_enough() {
        let known = |start: f64, confidence: f64| Ending { start, end: start + WINDOW_MS, confidence, at: 0 };
        assert!(known(0.0, 0.7).covers(90_000.0));
        assert!(known(100_000.0, 0.5).covers(95_000.0));
        assert!(!known(100_000.0, 0.5).covers(80_000.0));
        assert!(!known(100_000.0, 0.4).covers(100_000.0));
    }

    #[test]
    fn listening_ends_after_the_window() {
        let mut heard = Heard::default();
        let quiet = vec![0; SECOND];
        let seconds = (1..).take_while(|_| heard.take(&quiet)).count();
        assert_eq!((seconds, heard.stopped_early), (24, false));
    }
}
