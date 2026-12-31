use std::f64::consts::PI;

use super::loudness::Loudness;
use super::{CHANNELS, RATE};
use crate::js;

const FADE_SECONDS: f64 = 1.0;
const FADE_FRAMES: f64 = FADE_SECONDS * RATE as f64;
const THRESHOLD: f64 = 0.95 * 32767.0;
const HEADROOM: f64 = 32767.0 - THRESHOLD;
const SOFTNESS: f64 = 0.4;
const DEFAULT_GATE: f64 = -60.0;

pub struct Volume {
    delay: Vec<i16>,
    position: usize,
    current: f64,
    target: f64,
    start: f64,
    faded: f64,
    fading: bool,
    loudness: Option<Loudness>,
}

fn limited(value: f64) -> f64 {
    let size = value.abs();
    if size <= THRESHOLD {
        return value;
    }
    let softened = 1.0 - (-((size - THRESHOLD) / HEADROOM) * SOFTNESS).exp();
    value.signum() * (THRESHOLD + HEADROOM * softened).min(32767.0)
}

fn eased(progress: f64) -> f64 {
    0.5 - 0.5 * (progress.clamp(0.0, 1.0) * PI).cos()
}

impl Volume {
    pub fn new(volume: f64, normalize: bool, lookahead_ms: Option<f64>, gate: Option<f64>) -> Self {
        let delay = js::round(lookahead_ms.unwrap_or(5.0) / 1000.0 * f64::from(RATE)).max(0.0) as usize * CHANNELS;
        let volume = if volume.is_finite() { volume } else { 1.0 };
        Self {
            delay: vec![0; delay],
            position: 0,
            current: volume,
            target: volume,
            start: volume,
            faded: FADE_FRAMES,
            fading: false,
            loudness: normalize.then(|| Loudness::new(gate.unwrap_or(DEFAULT_GATE))),
        }
    }

    pub fn normalize(&mut self, enabled: bool) {
        if !enabled {
            self.loudness = None;
        } else if self.loudness.is_none() {
            self.loudness = Some(Loudness::new(DEFAULT_GATE));
        }
    }

    pub fn set(&mut self, volume: f64) {
        if !volume.is_finite() || volume == self.target {
            return;
        }
        self.start = self.current;
        self.target = volume;
        self.faded = 0.0;
        self.fading = true;
    }

    fn gains(&mut self, samples: usize) -> (f64, f64) {
        if !self.fading {
            self.current = self.target;
            return (self.target, self.target);
        }
        let next = (self.faded + samples as f64 / CHANNELS as f64).min(FADE_FRAMES);
        let range = self.target - self.start;
        let from = self.start + range * eased(self.faded / FADE_FRAMES);
        let to = self.start + range * eased(next / FADE_FRAMES);
        self.faded = next;
        if next >= FADE_FRAMES {
            self.fading = false;
            self.current = self.target;
            self.start = self.target;
        } else {
            self.current = to;
        }
        (from, to)
    }

    pub fn process(&mut self, samples: &mut [i16]) {
        if samples.is_empty() {
            return;
        }
        if let Some(loudness) = &mut self.loudness {
            loudness.process(samples);
        }
        let (mut gain, to) = self.gains(samples.len());
        let step = if samples.len() > 1 { (to - gain) / (samples.len() - 1) as f64 } else { 0.0 };
        for sample in samples {
            let value = limited(f64::from(*sample) * gain);
            gain += step;
            if self.delay.is_empty() {
                *sample = js::round(value).clamp(-32768.0, 32767.0) as i16;
                continue;
            }
            *sample = std::mem::replace(&mut self.delay[self.position], value as i16);
            self.position = (self.position + 1) % self.delay.len();
        }
    }
}
