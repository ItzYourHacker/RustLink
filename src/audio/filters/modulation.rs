use std::f64::consts::PI;

use serde_json::Value;

use super::dsp::{Allpass, DelayLine, FineDelayLine, Lfo, SAMPLE_RATE, clamp16};
use super::settings::{clamped, coalesce, or};

fn samples_for(milliseconds: f64) -> usize {
    (SAMPLE_RATE * milliseconds / 1000.0).ceil() as usize
}

fn mixed(dry: i16, wet: f64, alpha: f64) -> i16 {
    let dry = f64::from(dry);
    clamp16(dry + alpha * (wet - dry))
}

#[derive(Default)]
pub struct Tremolo {
    lfo: Lfo,
}

impl Tremolo {
    pub fn configure(&mut self, settings: &Value) -> bool {
        let frequency = or(settings, "frequency", 0.0);
        let depth = clamped(or(settings, "depth", 0.0), 0.0, 1.0);
        let audible = frequency > 0.0 && depth > 0.0;
        if audible {
            self.lfo.update(frequency, depth);
        }
        audible
    }

    pub fn process(&mut self, samples: &mut [i16], alpha: f64) {
        for sample in samples {
            let blended = 1.0 + alpha * (self.lfo.gain() - 1.0);
            *sample = clamp16(f64::from(*sample) * blended);
        }
    }

    pub fn flush(&mut self) {
        self.lfo.phase = 0.0;
    }
}

pub struct Vibrato {
    lfo: Lfo,
    lines: [DelayLine; 2],
}

impl Default for Vibrato {
    fn default() -> Self {
        Self { lfo: Lfo::default(), lines: std::array::from_fn(|_| DelayLine::new(samples_for(20.0))) }
    }
}

impl Vibrato {
    pub fn configure(&mut self, settings: &Value) -> bool {
        let frequency = or(settings, "frequency", 0.0);
        let depth = clamped(coalesce(settings, "depth", 0.0), 0.0, 2.0);
        let audible = frequency > 0.0 && depth > 0.0;
        if audible {
            self.lfo.update(frequency, depth);
        }
        audible
    }

    pub fn process(&mut self, samples: &mut [i16], alpha: f64) {
        let width = self.lfo.depth * (SAMPLE_RATE * 0.005);
        for frame in samples.as_chunks_mut::<2>().0 {
            let delay = width + self.lfo.value() * width;
            for (sample, line) in frame.iter_mut().zip(&mut self.lines) {
                line.write(*sample);
                *sample = mixed(*sample, line.read(delay), alpha);
            }
        }
    }

    pub fn flush(&mut self) {
        self.lines.iter_mut().for_each(DelayLine::clear);
        self.lfo.phase = 0.0;
    }
}

#[derive(Default)]
pub struct Rotation {
    lfo: Lfo,
}

impl Rotation {
    pub fn configure(&mut self, settings: &Value) -> bool {
        let hertz = coalesce(settings, "rotationHz", 0.0);
        if hertz > 0.001 {
            self.lfo.update(hertz, 1.0);
        }
        hertz > 0.001
    }

    pub fn process(&mut self, samples: &mut [i16], alpha: f64) {
        for frame in samples.as_chunks_mut::<2>().0 {
            let value = self.lfo.value();
            for (sample, side) in frame.iter_mut().zip([1.0 - value, 1.0 + value]) {
                let factor = (side / 2.0).sqrt();
                *sample = clamp16(f64::from(*sample) * (1.0 - alpha + alpha * factor));
            }
        }
    }

    pub fn flush(&mut self) {
        self.lfo.phase = 0.0;
    }
}

const PHASES: [f64; 4] = [0.0, PI / 2.0, PI, 3.0 * PI / 2.0];

pub struct Chorus {
    lfos: [Lfo; 4],
    lines: [DelayLine; 4],
    depth: f64,
    delay: f64,
    mix: f64,
    feedback: f64,
}

impl Default for Chorus {
    fn default() -> Self {
        Self {
            lfos: PHASES.map(Lfo::at),
            lines: std::array::from_fn(|_| DelayLine::new(samples_for(50.0))),
            depth: 0.0,
            delay: 25.0,
            mix: 0.5,
            feedback: 0.0,
        }
    }
}

impl Chorus {
    pub fn configure(&mut self, settings: &Value) -> bool {
        let rate = or(settings, "rate", 0.0);
        self.depth = clamped(or(settings, "depth", 0.0), 0.0, 1.0);
        self.delay = clamped(or(settings, "delay", 25.0), 1.0, 45.0);
        self.mix = clamped(coalesce(settings, "mix", 0.5), 0.0, 1.0);
        self.feedback = clamped(or(settings, "feedback", 0.0), 0.0, 0.95);
        for (index, lfo) in self.lfos.iter_mut().enumerate() {
            lfo.update(if index < 2 { rate } else { rate * 1.1 }, self.depth);
        }
        rate > 0.0 && self.depth > 0.0 && self.mix > 0.0
    }

    pub fn process(&mut self, samples: &mut [i16], alpha: f64) {
        let width = self.depth * (SAMPLE_RATE * 0.004);
        let first = self.delay * (SAMPLE_RATE / 1000.0);
        let second = first * 1.2;
        for frame in samples.as_chunks_mut::<2>().0 {
            let mut delayed = [0.0; 4];
            for (index, value) in delayed.iter_mut().enumerate() {
                let center = if index < 2 { first } else { second };
                *value = self.lines[index].read(center + self.lfos[index].value() * width);
            }
            let dry = [f64::from(frame[0]), f64::from(frame[1])];
            for (index, line) in self.lines.iter_mut().enumerate() {
                line.write(clamp16(dry[index % 2] + delayed[index] * self.feedback));
            }
            for (side, sample) in frame.iter_mut().enumerate() {
                let wet = (delayed[side] + delayed[side + 2]) * 0.5;
                let chorus = dry[side] * (1.0 - self.mix) + wet * self.mix;
                *sample = mixed(*sample, chorus, alpha);
            }
        }
    }

    pub fn flush(&mut self) {
        self.lines.iter_mut().for_each(DelayLine::clear);
        for (lfo, phase) in self.lfos.iter_mut().zip(PHASES) {
            lfo.phase = phase;
        }
    }
}

pub struct Flanger {
    lfo: Lfo,
    line: DelayLine,
    depth: f64,
    feedback: f64,
}

impl Default for Flanger {
    fn default() -> Self {
        Self { lfo: Lfo::default(), line: DelayLine::new(samples_for(10.0)), depth: 0.0, feedback: 0.0 }
    }
}

impl Flanger {
    pub fn configure(&mut self, settings: &Value) -> bool {
        let rate = or(settings, "rate", 0.0);
        self.depth = clamped(or(settings, "depth", 0.0), 0.0, 1.0);
        self.feedback = clamped(or(settings, "feedback", 0.0), 0.0, 0.95);
        self.lfo.update(rate, self.depth);
        rate > 0.0 && self.depth > 0.0
    }

    pub fn process(&mut self, samples: &mut [i16], alpha: f64) {
        let width = self.depth * (SAMPLE_RATE * 0.005);
        for sample in samples {
            let delayed = self.line.read(width + self.lfo.value() * width);
            self.line.write(clamp16(f64::from(*sample) + delayed * self.feedback));
            *sample = mixed(*sample, f64::from(*sample) + delayed, alpha);
        }
    }

    pub fn flush(&mut self) {
        self.line.clear();
        self.lfo.phase = 0.0;
    }
}

pub struct Spatial {
    lfo: Lfo,
    lines: [DelayLine; 2],
    depth: f64,
}

impl Default for Spatial {
    fn default() -> Self {
        Self { lfo: Lfo::default(), lines: std::array::from_fn(|_| DelayLine::new(samples_for(30.0))), depth: 0.0 }
    }
}

impl Spatial {
    pub fn configure(&mut self, settings: &Value) -> bool {
        self.depth = clamped(or(settings, "depth", 0.0), 0.0, 1.0);
        self.lfo.update(or(settings, "rate", 0.0), 1.0);
        self.depth > 0.0
    }

    pub fn process(&mut self, samples: &mut [i16], alpha: f64) {
        let wet = self.depth * 0.5;
        let dry = 1.0 - wet;
        for frame in samples.as_chunks_mut::<2>().0 {
            let value = self.lfo.value();
            let times = [(5.0 + value * 2.0) * (SAMPLE_RATE / 1000.0), (5.0 - value * 2.0) * (SAMPLE_RATE / 1000.0)];
            let delayed = [self.lines[0].read(times[0]), self.lines[1].read(times[1])];
            for (side, sample) in frame.iter_mut().enumerate() {
                self.lines[side].write(clamp16(f64::from(*sample) + delayed[side] * -0.3));
                let spatial = f64::from(*sample) * dry + delayed[1 - side] * wet;
                *sample = mixed(*sample, spatial, alpha);
            }
        }
    }

    pub fn flush(&mut self) {
        self.lines.iter_mut().for_each(DelayLine::clear);
    }
}

pub struct Phaser {
    lfos: [Lfo; 2],
    filters: [[Allpass; 12]; 2],
    last: [f64; 2],
    stages: f64,
    feedback: f64,
    mix: f64,
    low: f64,
    high: f64,
}

impl Default for Phaser {
    fn default() -> Self {
        Self {
            lfos: [Lfo::at(0.0), Lfo::at(PI / 2.0)],
            filters: [[Allpass::default(); 12]; 2],
            last: [0.0; 2],
            stages: 4.0,
            feedback: 0.0,
            mix: 0.5,
            low: 100.0,
            high: 2500.0,
        }
    }
}

impl Phaser {
    pub fn configure(&mut self, settings: &Value) -> bool {
        self.stages = clamped(or(settings, "stages", 4.0), 2.0, 12.0);
        let rate = or(settings, "rate", 0.0);
        let depth = clamped(coalesce(settings, "depth", 1.0), 0.0, 1.0);
        self.feedback = clamped(or(settings, "feedback", 0.0), 0.0, 0.9);
        self.mix = clamped(coalesce(settings, "mix", 0.5), 0.0, 1.0);
        self.low = or(settings, "minFrequency", 100.0);
        self.high = or(settings, "maxFrequency", 2500.0);
        self.lfos.iter_mut().for_each(|lfo| lfo.update(rate, depth));
        rate > 0.0 && depth > 0.0 && self.mix > 0.0
    }

    pub fn process(&mut self, samples: &mut [i16], alpha: f64) {
        let range = self.high - self.low;
        let stages = self.stages.ceil() as usize;
        for frame in samples.as_chunks_mut::<2>().0 {
            let sweep = [(self.lfos[0].value() + 1.0) / 2.0, (self.lfos[1].value() + 1.0) / 2.0];
            for (side, sample) in frame.iter_mut().enumerate() {
                let frequency = self.low + range * sweep[side];
                let tangent = libm::tan((PI * frequency) / SAMPLE_RATE);
                let coefficient = (1.0 - tangent) / (1.0 + tangent);
                let dry = f64::from(*sample);
                let mut wet = dry + self.last[side] * self.feedback;
                for filter in self.filters[side].iter_mut().take(stages) {
                    wet = filter.process(coefficient, wet);
                }
                self.last[side] = wet;
                *sample = mixed(*sample, dry * (1.0 - self.mix) + wet * self.mix, alpha);
            }
        }
    }

    pub fn flush(&mut self) {
        self.filters.iter_mut().flatten().for_each(Allpass::reset);
        self.last = [0.0; 2];
        self.lfos[0].phase = 0.0;
        self.lfos[1].phase = PI / 2.0;
    }
}

pub struct Echo {
    lines: [FineDelayLine; 2],
    delay: f64,
    feedback: f64,
    mix: f64,
}

impl Default for Echo {
    fn default() -> Self {
        Self {
            lines: std::array::from_fn(|_| FineDelayLine::new(samples_for(2000.0))),
            delay: 0.0,
            feedback: 0.0,
            mix: 0.0,
        }
    }
}

fn softened(value: f64) -> f64 {
    if value.abs() <= 28000.0 {
        return value;
    }
    let over = (value.abs() - 28000.0) / 4767.0;
    value.signum() * (28000.0 + 4767.0 * (over / (1.0 + over)))
}

impl Echo {
    pub fn configure(&mut self, settings: &Value) -> bool {
        self.delay = clamped(or(settings, "delay", 0.0), 0.0, 2000.0);
        self.feedback = clamped(or(settings, "feedback", 0.0), 0.0, 1.0);
        self.mix = clamped(or(settings, "mix", 0.0), 0.0, 1.0);
        self.delay > 0.0 && self.mix > 0.0
    }

    pub fn process(&mut self, samples: &mut [i16], alpha: f64) {
        let delay = (self.delay * SAMPLE_RATE) / 1000.0;
        let dry = 1.0 - self.mix;
        for frame in samples.as_chunks_mut::<2>().0 {
            for (sample, line) in frame.iter_mut().zip(&mut self.lines) {
                let input = f64::from(*sample);
                let delayed = line.read(delay);
                line.write((input + delayed * self.feedback).clamp(-65534.0, 65534.0));
                let echo = input * dry + delayed * self.mix;
                let output = softened(input + alpha * (echo - input));
                *sample = if output < -32768.0 {
                    i16::MIN
                } else if output > 32767.0 {
                    i16::MAX
                } else {
                    (output + 0.5) as i16
                };
            }
        }
    }

    pub fn flush(&mut self) {
        self.lines.iter_mut().for_each(FineDelayLine::clear);
    }
}
