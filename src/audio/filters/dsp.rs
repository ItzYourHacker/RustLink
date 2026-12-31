use std::f64::consts::PI;

use crate::audio::RATE;

pub const SAMPLE_RATE: f64 = RATE as f64;

pub fn clamp16(sample: f64) -> i16 {
    (sample + 0.5).floor().clamp(-32768.0, 32767.0) as i16
}

#[derive(Default, Clone)]
pub struct Lfo {
    pub phase: f64,
    pub frequency: f64,
    pub depth: f64,
}

impl Lfo {
    pub fn at(phase: f64) -> Self {
        Self { phase, ..Self::default() }
    }

    pub fn update(&mut self, frequency: f64, depth: f64) {
        self.frequency = frequency;
        self.depth = depth;
    }

    pub fn value(&mut self) -> f64 {
        if self.frequency == 0.0 {
            return 0.0;
        }
        let value = libm::sin(self.phase);
        self.phase += (2.0 * PI * self.frequency) / SAMPLE_RATE;
        if self.phase > 2.0 * PI {
            self.phase -= 2.0 * PI;
        }
        value
    }

    pub fn gain(&mut self) -> f64 {
        if self.depth == 0.0 || self.frequency == 0.0 {
            return 1.0;
        }
        let value = self.value();
        1.0 - self.depth * ((value + 1.0) / 2.0)
    }
}

pub struct DelayLine {
    buffer: Vec<i16>,
    write: usize,
}

impl DelayLine {
    pub fn new(size: usize) -> Self {
        Self { buffer: vec![0; size.max(1)], write: 0 }
    }

    pub fn write(&mut self, sample: i16) {
        if let Some(slot) = self.buffer.get_mut(self.write) {
            *slot = sample;
        }
        self.write = (self.write + 1) % self.buffer.len();
    }

    pub fn read(&self, delay: f64) -> f64 {
        let size = self.buffer.len();
        let delay = (delay.floor().max(0.0) as usize).min(size - 1);
        self.buffer.get((self.write + size - delay) % size).copied().map(f64::from).unwrap_or_default()
    }

    pub fn clear(&mut self) {
        self.buffer.fill(0);
    }
}

pub struct FineDelayLine {
    buffer: Vec<f64>,
    write: usize,
}

impl FineDelayLine {
    pub fn new(size: usize) -> Self {
        Self { buffer: vec![0.0; size.max(1)], write: 0 }
    }

    pub fn write(&mut self, sample: f64) {
        if let Some(slot) = self.buffer.get_mut(self.write) {
            *slot = sample;
        }
        self.write = (self.write + 1) % self.buffer.len();
    }

    fn at(&self, index: usize) -> f64 {
        self.buffer.get(index).copied().unwrap_or_default()
    }

    pub fn read(&self, delay: f64) -> f64 {
        let size = self.buffer.len();
        if delay <= 0.0 {
            return self.at((self.write + size - 1) % size);
        }
        let delay = delay.min((size - 1) as f64);
        let whole = delay.floor();
        let fraction = delay - whole;
        let first = (self.write + size * 2 - whole as usize - 1) % size;
        let second = (first + size - 1) % size;
        self.at(first) + fraction * (self.at(second) - self.at(first))
    }

    pub fn clear(&mut self) {
        self.buffer.fill(0.0);
    }
}

#[derive(Default, Clone, Copy)]
pub struct Allpass {
    x: f64,
    y: f64,
    a: f64,
}

impl Allpass {
    pub fn process(&mut self, coefficient: f64, sample: f64) -> f64 {
        self.a = coefficient.clamp(-0.999, 0.999);
        let output = self.a * sample + self.x - self.a * self.y;
        self.x = sample;
        self.y = output;
        output
    }

    pub fn reset(&mut self) {
        self.x = 0.0;
        self.y = 0.0;
    }
}
