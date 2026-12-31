use std::f64::consts::PI;

use super::history::{History, whole};
use super::{CHANNELS, RATE};

const FRAME_MS: f64 = 1000.0 / RATE as f64;
const SLOWEST: f64 = 0.01;
const LATENCY: f64 = (1024 * CHANNELS) as f64;
const LIMIT: usize = RATE as usize * CHANNELS * 10;
const COMPACT_AFTER: f64 = (RATE as usize * CHANNELS * 2) as f64;

#[derive(Clone, Copy, PartialEq)]
pub enum Motion {
    Start,
    Stop,
}

struct Ramp {
    from: f64,
    to: f64,
    duration: f64,
    elapsed: f64,
    curve: fn(f64) -> f64,
}

pub struct Tape {
    rate: f64,
    ramp: Option<Ramp>,
    completed: bool,
    history: History,
}

impl Default for Tape {
    fn default() -> Self {
        Self { rate: 1.0, ramp: None, completed: false, history: History::new(LIMIT) }
    }
}

impl Tape {
    pub fn to(&mut self, duration: f64, motion: Motion, curve: Option<&str>) {
        self.completed = false;
        if motion == Motion::Start && self.history.len() > 0 {
            self.history.position = (self.history.len() as f64 - LATENCY).max(0.0);
        }
        let to = if motion == Motion::Start { 1.0 } else { SLOWEST };
        if !duration.is_finite() || duration <= 0.0 {
            self.rate = to;
            self.ramp = None;
            return;
        }
        let curve: fn(f64) -> f64 = match curve {
            Some("linear") => |progress| progress,
            Some("exponential") => |progress| progress * progress,
            _ => |progress| (1.0 - (progress * PI).cos()) / 2.0,
        };
        self.ramp = Some(Ramp { from: self.rate, to, duration, elapsed: 0.0, curve });
    }

    pub fn rate(&self) -> f64 {
        self.rate
    }

    pub fn is_active(&self) -> bool {
        self.ramp.is_some() || (self.rate - 1.0).abs() > 0.001 || !self.history.drained()
    }

    pub fn take_completed(&mut self) -> bool {
        std::mem::take(&mut self.completed)
    }

    fn compact(&mut self) {
        self.history.forget(whole(self.history.position) as usize);
    }

    fn advance(&mut self) {
        let Some(ramp) = &mut self.ramp else { return };
        ramp.elapsed += FRAME_MS;
        let progress = (ramp.elapsed / ramp.duration).min(1.0);
        self.rate = ramp.from + (ramp.to - ramp.from) * (ramp.curve)(progress);
        if progress >= 1.0 {
            self.rate = ramp.to;
            self.ramp = None;
            self.completed = true;
        }
    }

    pub fn process(&mut self, samples: &mut [i16]) {
        if samples.is_empty() || !self.is_active() {
            return;
        }
        if self.history.len() + samples.len() > LIMIT {
            self.compact();
            if self.history.len() + samples.len() > LIMIT {
                self.history.position += samples.len().next_multiple_of(CHANNELS) as f64;
                self.compact();
            }
        }
        self.history.push(samples);
        samples.fill(0);
        for frame in samples.chunks_mut(CHANNELS) {
            self.advance();
            let start = whole(self.history.position);
            if start as usize + CHANNELS * 3 >= self.history.len() {
                break;
            }
            let fraction = (self.history.position - start) / CHANNELS as f64;
            for (channel, sample) in frame.iter_mut().enumerate() {
                *sample = self.history.between(start as usize, channel, fraction);
            }
            self.history.position += self.rate * CHANNELS as f64;
        }
        if self.history.position > COMPACT_AFTER {
            self.compact();
        }
    }
}
