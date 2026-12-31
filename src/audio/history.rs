use super::CHANNELS;
use crate::js;

pub struct History {
    samples: Vec<f32>,
    written: usize,
    capacity: usize,
    pub position: f64,
}

pub fn whole(position: f64) -> f64 {
    (position / CHANNELS as f64).floor() * CHANNELS as f64
}

impl History {
    pub fn new(capacity: usize) -> Self {
        Self { samples: Vec::new(), written: 0, capacity, position: 0.0 }
    }

    pub fn len(&self) -> usize {
        self.written
    }

    pub fn drained(&self) -> bool {
        self.written as f64 <= self.position + CHANNELS as f64
    }

    pub fn push(&mut self, samples: &[i16]) {
        for sample in samples {
            let value = (f64::from(*sample) / 32767.0) as f32;
            if self.written < self.capacity {
                match self.samples.get_mut(self.written) {
                    Some(slot) => *slot = value,
                    None => self.samples.push(value),
                }
            }
            self.written += 1;
        }
    }

    pub fn forget(&mut self, samples: usize) {
        let end = self.written.min(self.samples.len());
        if samples < end {
            self.samples.copy_within(samples..end, 0);
        }
        self.written = self.written.saturating_sub(samples);
        self.position -= samples as f64;
    }

    fn at(&self, index: usize) -> f64 {
        self.samples.get(index).copied().map(f64::from).unwrap_or_default()
    }

    pub fn between(&self, frame: usize, channel: usize, fraction: f64) -> i16 {
        let now = self.at(frame + channel);
        let before = if frame >= CHANNELS { self.at(frame - CHANNELS + channel) } else { now };
        let next = self.at(frame + CHANNELS + channel);
        let after = self.at(frame + CHANNELS * 2 + channel);
        let value = 0.5
            * (2.0 * now
                + (-before + next) * fraction
                + (2.0 * before - 5.0 * now + 4.0 * next - after) * fraction * fraction
                + (-before + 3.0 * now - 3.0 * next + after) * fraction * fraction * fraction);
        js::round(value * 32767.0).clamp(-32768.0, 32767.0) as i16
    }
}
