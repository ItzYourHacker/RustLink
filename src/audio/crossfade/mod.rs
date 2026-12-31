mod analyzer;
mod blend;
mod incoming;
mod plan;
mod report;
#[cfg(test)]
mod tests;

use std::sync::Arc;
use std::time::{Duration, Instant};

use self::analyzer::Profile;
use self::blend::Blend;
use self::plan::{Archetype, Fingerprint, Plan, match_tempo, relate};
use self::report::Transition;
use super::{CHANNELS, RATE};
use crate::js;

pub use self::analyzer::Analyzer;
pub use self::incoming::Incoming;
pub use self::report::new_id;

pub const FRAME: usize = 960 * CHANNELS;
const PER_MS: f64 = (RATE as usize * CHANNELS / 1000) as f64;
const FRAMES_PER_MS: f64 = RATE as f64 / 1000.0;
const READY: usize = 2 * RATE as usize * CHANNELS;
const SAFETY_MS: f64 = 4000.0;
const LONGEST_WAIT: Duration = Duration::from_secs(5);

struct Source {
    incoming: Arc<Incoming>,
    heard: Analyzer,
}

impl Source {
    fn read(&mut self, count: usize) -> Vec<i16> {
        let samples = self.incoming.read(count);
        self.heard.push(&samples);
        samples
    }

    fn is_drained(&self) -> bool {
        self.incoming.is_ended() && self.incoming.len() == 0
    }
}

impl Drop for Source {
    fn drop(&mut self) {
        self.incoming.close();
    }
}

struct Next {
    source: Source,
    token: u64,
}

struct Armed {
    transition: Transition,
    matched: bool,
    waited: f64,
    minimum: f64,
    preferred: f64,
    maximum: f64,
    beat_wait: f64,
    available: f64,
    history: Vec<Archetype>,
    settled: bool,
}

struct Blending {
    transition: Transition,
    blend: Blend,
    entered: f64,
}

enum Stage {
    Idle,
    Armed(Box<Armed>),
    Blending(Box<Blending>),
}

pub enum Pumped {
    Audio(Vec<i16>),
    Waiting,
    Finished,
}

pub struct Crossfade {
    heard: Analyzer,
    next: Option<Next>,
    bridge: Option<Source>,
    stage: Stage,
    completed: Option<(u64, f64)>,
    starving: Option<Instant>,
}

impl Default for Crossfade {
    fn default() -> Self {
        let heard = Analyzer::default();
        Self { heard, next: None, bridge: None, stage: Stage::Idle, completed: None, starving: None }
    }
}

fn entry_gain(outgoing: &Profile, incoming: &Profile) -> f64 {
    if outgoing.loudness > -60.0 && incoming.loudness > -60.0 {
        let apart = (outgoing.loudness - incoming.loudness).clamp(-2.5, 2.5);
        return 10_f64.powf(apart / 20.0).clamp(0.8, 1.15);
    }
    (outgoing.energy.max(0.012) / incoming.energy.max(0.012)).sqrt().clamp(0.85, 1.15)
}

impl Armed {
    fn new(plan: Plan, outgoing: &Profile, incoming: &Profile, available: f64) -> Self {
        let tempo = match_tempo(outgoing.bpm(), incoming.bpm());
        let selection = (available - plan.duration - SAFETY_MS).max(0.0);
        let minimum = (selection * 0.25).min(6000.0);
        let preferred = (selection * 0.55).max(minimum).min(12_000.0);
        let doubled = outgoing.bpm().zip(incoming.bpm()).is_some_and(|(from, to)| from > to * 1.5);
        let beat = outgoing.bpm().map_or(500.0, |bpm| 60_000.0 / if doubled { bpm / 2.0 } else { bpm });
        let on_beat = !plan.dips() && outgoing.bpm().is_some() && outgoing.confidence() >= 0.15;
        let frames = |milliseconds: f64| js::round(milliseconds * FRAMES_PER_MS);
        Self {
            matched: tempo.is_some_and(|tempo| tempo.is_compatible()),
            waited: 0.0,
            minimum: frames(minimum),
            preferred: frames(preferred),
            maximum: frames(preferred.max(selection)),
            beat_wait: if on_beat { frames((beat * 1.25).min(1200.0)) } else { 0.0 },
            available,
            history: vec![plan.archetype],
            settled: false,
            transition: Transition::new(plan),
        }
    }

    fn refresh(&mut self, outgoing: &Profile, incoming: &Profile) {
        let Plan { archetype, entry, duration, .. } = self.transition.plan;
        let current = Fingerprint::new(outgoing, incoming, archetype, entry, duration);
        if self.settled || current == self.transition.plan.fingerprint {
            return;
        }
        let mut plan = relate(outgoing, incoming, None, Some(self.available));
        self.history.push(plan.archetype);
        let recent = &self.history[self.history.len().saturating_sub(4)..];
        let agreeing = recent.iter().filter(|archetype| **archetype == plan.archetype).count();
        plan.stability = js::round(agreeing as f64 / recent.len() as f64 * 1000.0) / 1000.0;
        let vague = plan.reliability < 0.22
            && !matches!(plan.archetype, Archetype::InstrumentalBlend | Archetype::NaturalDecay);
        let better = plan.score - self.transition.plan.score >= 0.12;
        if vague || (plan.archetype != archetype && !better && archetype.is_lasting()) {
            self.transition.plan.fingerprint = current;
            return;
        }
        self.transition.change(plan, current);
        self.settled = (plan.stability >= 0.75 && plan.reliability >= 0.25) || plan.stability >= 1.0;
        if self.settled {
            self.transition.lock();
        }
    }

    fn trigger(&self, profile: &Profile) -> Option<&'static str> {
        if profile.energy <= 0.025 || (profile.fading_out >= 0.75 && profile.energy <= 0.06) {
            return Some("outro-energy-cliff");
        }
        if self.waited < self.minimum {
            return None;
        }
        let plan = &self.transition.plan;
        let locked = self.matched && plan.effects.bass_swap;
        let on_beat = profile.tempo.is_some_and(|tempo| {
            tempo.confidence >= if self.matched { 0.12 } else { 0.24 } && tempo.phase.min(1.0 - tempo.phase) <= 0.2
        });
        let preferred = self.waited >= self.preferred;
        let maximum = self.waited >= self.maximum;
        let outro =
            profile.fading_out >= 0.45 || profile.energy <= 0.035 || (profile.vocals < 0.28 && profile.energy <= 0.05);
        let climax = profile.fading_out >= 0.18 && profile.impact >= if locked { 4.5 } else { 5.5 };
        if climax && (!locked || preferred) {
            return Some("outgoing-climax-anchor");
        }
        if plan.dips() {
            return match (profile.fading_out >= 0.35 && preferred, maximum) {
                (true, _) => Some("quiet-outro-boundary"),
                (false, true) => Some("tempo-mismatch-window"),
                (false, false) => None,
            };
        }
        if on_beat && ((outro && preferred) || maximum) {
            return Some(match (self.matched, locked) {
                (true, true) => "compatible-phrase-boundary",
                (true, false) => "compatible-beat-boundary",
                (false, _) => "phrase-beat-boundary",
            });
        }
        if self.matched && !locked && outro && self.waited - self.minimum >= self.beat_wait {
            return Some("compatible-window-fallback");
        }
        if maximum {
            return Some("maximum-window-safety");
        }
        (preferred && outro && self.waited - self.preferred >= self.beat_wait).then_some("phrase-window-fallback")
    }
}

impl Next {
    fn is_ready(&self) -> bool {
        let length = self.source.incoming.len();
        length >= READY || (length > 0 && self.source.incoming.is_ended())
    }
}

impl Crossfade {
    pub fn prepare(&mut self, incoming: Arc<Incoming>, token: u64) {
        self.clear();
        self.next = Some(Next { source: Source { incoming, heard: Analyzer::default() }, token });
    }

    pub fn clear(&mut self) {
        self.stage = Stage::Idle;
        self.next = None;
    }

    pub fn is_active(&self) -> bool {
        !matches!(self.stage, Stage::Idle)
    }

    pub fn is_bridging(&self) -> bool {
        self.bridge.is_some()
    }

    pub fn received_at(&self) -> Option<i64> {
        self.bridge.as_ref().map(|bridge| bridge.incoming.received_at())
    }

    pub fn take_completed(&mut self) -> Option<(u64, f64)> {
        self.completed.take()
    }

    fn outgoing(&mut self) -> Profile {
        self.bridge.as_mut().map_or(&mut self.heard, |bridge| &mut bridge.heard).profile()
    }

    pub fn start(&mut self, available: Option<f64>) -> bool {
        let outgoing = self.outgoing();
        let Some(next) = self.next.as_ref().filter(|next| !self.is_active() && next.is_ready()) else { return false };
        let incoming = next.source.incoming.profile();
        let plan = relate(&outgoing, &incoming, Some(&next.source.incoming.intro()), available);
        let available = available.map_or(plan.duration, |available| js::round(available).max(plan.duration));
        let armed = Armed::new(plan, &outgoing, &incoming, available);
        armed.transition.announce(&outgoing, &incoming);
        self.stage = Stage::Armed(Box::new(armed));
        true
    }

    fn promote(&mut self) {
        let outgoing = self.outgoing();
        let Some(next) = self.next.take() else { return };
        let entered = match std::mem::replace(&mut self.stage, Stage::Idle) {
            Stage::Idle => 0.0,
            Stage::Armed(armed) => {
                let reason = if self.bridge.is_some() { "outgoing bridge ended" } else { "outgoing source ended" };
                let incoming = next.source.incoming.profile();
                armed.transition.hand_over(reason, armed.matched, armed.waited, &outgoing, &incoming);
                0.0
            }
            Stage::Blending(blending) => {
                blending.transition.finish(blending.entered);
                blending.entered
            }
        };
        self.bridge = Some(next.source);
        self.completed = Some((next.token, entered / FRAMES_PER_MS));
    }

    fn advance(&mut self, frames: usize) {
        let outgoing = self.outgoing();
        let (Stage::Armed(armed), Some(next)) = (&mut self.stage, &self.next) else { return };
        armed.waited += frames as f64;
        let incoming = next.source.incoming.profile();
        armed.refresh(&outgoing, &incoming);
        let Some(reason) = armed.trigger(&outgoing) else { return };
        let matched = armed.matched;
        let Stage::Armed(armed) = std::mem::replace(&mut self.stage, Stage::Idle) else { return };
        let transition = armed.transition;
        let plan = &transition.plan;
        let skipped = (plan.entry / 1000.0 * PER_MS * 2.0) as usize / 4;
        let skipped = next.source.incoming.read(skipped * CHANNELS).len() / CHANNELS;
        let blend = Blend::new(plan, matched, entry_gain(&outgoing, &incoming));
        transition.begin(reason, matched, skipped, &outgoing, &incoming);
        self.stage = Stage::Blending(Box::new(Blending { transition, blend, entered: skipped as f64 }));
    }

    fn blend(&mut self, samples: &mut [i16]) {
        let (Stage::Blending(blending), Some(next)) = (&mut self.stage, &mut self.next) else { return };
        let mut incoming = next.source.read(samples.len());
        incoming.resize(samples.len(), 0);
        blending.entered += (samples.len() / CHANNELS) as f64;
        blending.blend.mix(samples, &incoming);
        if blending.blend.is_over() {
            self.promote();
        }
    }

    fn step(&mut self, samples: &mut [i16]) {
        self.advance(samples.len() / CHANNELS);
        self.blend(samples);
    }

    pub fn process(&mut self, samples: &mut [i16]) {
        self.heard.push(samples);
        self.step(samples);
    }

    pub fn pump(&mut self) -> Pumped {
        if let Some(bridge) = &mut self.bridge {
            let mut samples = bridge.read(FRAME);
            if !samples.is_empty() {
                self.starving = None;
                self.step(&mut samples);
                return Pumped::Audio(samples);
            }
        }
        if self.bridge.as_ref().is_none_or(Source::is_drained) {
            let Some(next) = &self.next else { return Pumped::Finished };
            if self.is_active() || next.is_ready() {
                self.start(None);
                self.promote();
                return self.pump();
            }
            if next.source.is_drained() {
                return Pumped::Finished;
            }
        }
        if self.starving.get_or_insert_with(Instant::now).elapsed() >= LONGEST_WAIT {
            return Pumped::Finished;
        }
        Pumped::Waiting
    }
}
