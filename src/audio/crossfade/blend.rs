use std::f64::consts::{FRAC_PI_2, PI};

use super::analyzer::low_pass;
use super::plan::{Archetype, Curve, Effects, Plan};
use crate::audio::{CHANNELS, RATE};
use crate::js;

const BASS_HZ: f64 = 200.0;
const MID_HZ: f64 = 3500.0;
const SAMPLE_RATE: f64 = RATE as f64;
const OPEN_HZ: f64 = 18_000.0;
const TILT_HZ: f64 = 4500.0;
const FLAT_HZ: f64 = 20_000.0;

fn smooth(progress: f64) -> f64 {
    progress * progress * (3.0 - 2.0 * progress)
}

fn decibels(value: f64) -> f64 {
    10_f64.powf(value / 20.0)
}

fn follow(state: &mut f64, input: f64, alpha: f64) -> f64 {
    *state = input + alpha * (*state - input);
    *state
}

struct Delay {
    line: Vec<f32>,
    position: usize,
}

impl Delay {
    fn new(length: usize) -> Self {
        Self { line: vec![0.0; length], position: 0 }
    }

    fn step(&mut self, write: impl FnOnce(f64) -> f64) -> f64 {
        let old = f64::from(self.line[self.position]);
        self.line[self.position] = write(old) as f32;
        self.position = (self.position + 1) % self.line.len();
        old
    }
}

struct Side {
    bass: f64,
    low_mid: f64,
    sweep: f64,
    incoming_bass: f64,
    tilt: f64,
    combs: [Delay; 2],
    allpass: Delay,
}

impl Side {
    fn new(combs: [usize; 2]) -> Self {
        let combs = combs.map(Delay::new);
        Self { bass: 0.0, low_mid: 0.0, sweep: 0.0, incoming_bass: 0.0, tilt: 0.0, combs, allpass: Delay::new(556) }
    }

    fn reverb(&mut self, input: f64, feedback: f64) -> f64 {
        let [first, second] = &mut self.combs;
        let comb = |delay: &mut Delay| delay.step(|old| input + old * feedback);
        let mixed = (comb(first) + comb(second)) * 0.5;
        self.allpass.step(|old| mixed + old * 0.5) - mixed
    }
}

#[derive(Clone, Copy)]
struct Ramp {
    value: f64,
    step: f64,
}

impl Ramp {
    fn new(from: f64, to: f64, frames: f64) -> Self {
        Self { value: from, step: (to - from) / frames.max(1.0) }
    }

    fn next(&mut self) -> f64 {
        let value = self.value;
        self.value += self.step;
        value
    }
}

struct Part {
    high: f64,
    mid: f64,
    bass: f64,
}

pub struct Blend {
    length: f64,
    elapsed: f64,
    dips: bool,
    effects: Effects,
    entry_gain: f64,
    handoff: f64,
    bed: f64,
    sides: [Side; CHANNELS],
    last_bass: f64,
    pumping: f64,
}

fn fade_gains(progress: f64, curve: Curve, dips: bool, handoff: f64, bed: f64) -> (f64, f64) {
    let progress = progress.clamp(0.0, 1.0);
    let mapped = if progress <= handoff {
        if handoff > 0.0 { bed * (progress / handoff) } else { 0.0 }
    } else {
        bed + (1.0 - bed) * ((progress - handoff) / (1.0 - handoff).max(1e-6))
    };
    let mapped = smooth(mapped);
    let (outgoing, incoming) = match curve {
        Curve::Linear => (1.0 - mapped, mapped),
        Curve::Steep => {
            let sigmoid = |value: f64| 1.0 / (1.0 + (-10.0 * (value - 0.5)).exp());
            let (low, high) = (sigmoid(0.0), sigmoid(1.0));
            let incoming = ((sigmoid(mapped) - low) / (high - low)).clamp(0.0, 1.0);
            (1.0 - incoming, incoming)
        }
        Curve::Exponential => {
            let rise = |value: f64| (2.5 * value).exp_m1() / 2.5_f64.exp_m1();
            (rise(1.0 - mapped), rise(mapped))
        }
        Curve::Sinusoidal => ((mapped * FRAC_PI_2).cos(), (mapped * FRAC_PI_2).sin()),
    };
    if dips { (outgoing.powf(1.15), incoming.powf(1.15)) } else { (outgoing, incoming) }
}

fn bass_gains(progress: f64, seconds: f64) -> (f64, f64) {
    let seconds = seconds.max(0.1);
    let swap_at = (seconds * 0.7).min(6.0);
    let ramp = (seconds * 0.5).clamp(0.05, 0.75);
    let handover = smooth(((progress.clamp(0.0, 1.0) * seconds - swap_at) / ramp + 0.5).clamp(0.0, 1.0));
    ((handover * FRAC_PI_2).cos(), (handover * FRAC_PI_2).sin())
}

fn rounded(sample: f64) -> i16 {
    js::round(sample).clamp(-32768.0, 32767.0) as i16
}

impl Blend {
    pub fn new(plan: &Plan, matched: bool, entry_gain: f64) -> Self {
        let cut = plan.archetype == Archetype::HardCut;
        let bed = if matched && plan.effects.bass_swap { 0.28 } else { 0.5 };
        Self {
            length: js::round(plan.duration / 1000.0 * SAMPLE_RATE).max(1.0),
            elapsed: 0.0,
            dips: plan.dips(),
            effects: plan.effects,
            entry_gain,
            handoff: if cut { 0.0 } else { 0.5 },
            bed: if cut { 0.0 } else { bed },
            sides: [Side::new([1116, 1277]), Side::new([1188, 1356])],
            last_bass: 0.0,
            pumping: 0.0,
        }
    }

    pub fn is_over(&self) -> bool {
        self.elapsed >= self.length
    }

    fn duck(&mut self, bass: f64, progress: f64) -> f64 {
        let rise = bass - self.last_bass;
        self.last_bass = bass;
        if rise > 3000.0 {
            self.pumping = (self.pumping + 0.35).min(1.0);
        } else {
            self.pumping *= 0.985;
        }
        let depth = 1.0 - decibels(self.effects.mid_duck_db);
        (1.0 - self.pumping * 0.45) * (1.0 - depth * (progress * 2.5).min(1.0))
    }

    fn outgoing_gains(&self, progress: f64, gain: f64, mid: f64, bass: f64) -> Part {
        let mut part = Part { high: gain, mid, bass: if self.effects.bass_swap { bass } else { gain } };
        if self.effects.high_pass {
            part.bass *= (1.0 - progress * 1.4).max(0.0).powi(2);
            part.mid *= (1.0 - progress * 0.75).max(0.1);
        }
        if self.effects.tape_stop {
            let slowed = (1.0 - (progress / 0.85).min(1.0).powi(2)).max(0.0);
            part.high *= slowed;
            part.mid *= slowed;
            part.bass *= slowed;
        }
        part
    }

    pub fn mix(&mut self, outgoing: &mut [i16], incoming: &[i16]) {
        let frames = (outgoing.len() / CHANNELS) as f64;
        let seconds = self.length / SAMPLE_RATE;
        let start = (self.elapsed / self.length).min(1.0);
        let end = ((self.elapsed + frames) / self.length).min(1.0);
        let effects = self.effects;
        let gains = |progress| fade_gains(progress, effects.curve, self.dips, self.handoff, self.bed);
        let ((out_from, in_from), (out_to, in_to)) = (gains(start), gains(end));
        let ((low_out_from, low_in_from), (low_out_to, low_in_to)) =
            (bass_gains(start, seconds), bass_gains(end, seconds));
        let entry = |progress| self.entry_gain + (1.0 - self.entry_gain) * smooth(progress);
        let ducked = |out: f64, incoming: f64| out * decibels(effects.mid_duck_db * incoming * incoming);
        let depth = if self.dips {
            1.0
        } else if effects.bass_swap {
            0.0
        } else {
            0.35
        };
        let closed_hz: f64 = if self.dips { 800.0 } else { 2500.0 };
        let sweep = |progress: f64| {
            let hertz = (OPEN_HZ.ln() + (closed_hz.ln() - OPEN_HZ.ln()) * smooth(progress) * depth).exp();
            low_pass(hertz, SAMPLE_RATE)
        };
        let mut out_gain = Ramp::new(out_from, out_to, frames);
        let mut in_gain = Ramp::new(in_from, in_to, frames);
        let mut mid_gain = Ramp::new(ducked(out_from, in_from), ducked(out_to, in_to), frames);
        let mut entry_gain = Ramp::new(entry(start), entry(end), frames);
        let mut low_out = Ramp::new(low_out_from, low_out_to, frames);
        let mut low_in = Ramp::new(low_in_from, low_in_to, frames);
        let mut sweeping = Ramp::new(sweep(start), sweep(end), frames);
        let tilt = low_pass(TILT_HZ + (FLAT_HZ - TILT_HZ) * start, SAMPLE_RATE);
        let (bass_alpha, mid_alpha) = (low_pass(BASS_HZ, SAMPLE_RATE), low_pass(MID_HZ, SAMPLE_RATE));
        let wet = (start * PI).sin() * if effects.washout { 0.75 } else { 0.45 };
        let feedback = if effects.washout { 0.94 } else { 0.82 };
        let energy = if effects.lift {
            1.0 + ((start - 0.7) / 0.3).max(0.0).powi(2) * 0.1
        } else if effects.drop {
            1.0 - (1.0 - (start * 1.4).min(1.0)) * 0.1
        } else {
            1.0
        };
        let widths = effects.stereo_morph.then(|| ((1.0 - start * 1.3).max(0.0), (start * 1.3).min(1.0)));

        for (frame, next) in outgoing.as_chunks_mut::<CHANNELS>().0.iter_mut().zip(incoming.as_chunks::<CHANNELS>().0) {
            let (gain, incoming_gain, mid) = (out_gain.next(), in_gain.next(), mid_gain.next());
            let (entry, bass, incoming_bass) = (entry_gain.next(), low_out.next(), low_in.next());
            let alpha = sweeping.next();
            let out_gains = self.outgoing_gains(start, gain, mid, bass);
            let deep_gain = if effects.bass_swap { incoming_bass } else { incoming_gain };
            let mut parts = [(0.0, 0.0, 0.0); CHANNELS];
            let mut entering = [0.0; CHANNELS];
            for (index, side) in self.sides.iter_mut().enumerate() {
                let (old, new) = (f64::from(frame[index]), f64::from(next[index]));
                let bass = follow(&mut side.bass, old, bass_alpha);
                let low_mid = follow(&mut side.low_mid, old, mid_alpha);
                let deep = follow(&mut side.incoming_bass, new, bass_alpha);
                let mut high = old - low_mid;
                if depth > 0.0 {
                    high = follow(&mut side.sweep, high, alpha);
                }
                let mut upper = new - deep;
                if effects.tilt {
                    upper = follow(&mut side.tilt, upper, tilt);
                }
                parts[index] = (high, low_mid - bass, bass);
                entering[index] = (upper * incoming_gain + deep * deep_gain) * entry * energy;
            }
            let duck = if effects.sidechain {
                let bass = self.sides.iter().map(|side| side.incoming_bass.abs()).sum();
                self.duck(bass, start)
            } else {
                1.0
            };
            let mut leaving = [0.0; CHANNELS];
            for ((left, (high, mid, bass)), side) in leaving.iter_mut().zip(parts).zip(&mut self.sides) {
                *left = high * out_gains.high + mid * out_gains.mid * duck + bass * out_gains.bass * duck;
                if effects.echo_tail || effects.washout {
                    *left += side.reverb((high + mid) * (1.0 - start), feedback) * wet;
                }
            }
            if let Some((narrowing, widening)) = widths {
                for (pair, width) in [(&mut leaving, narrowing), (&mut entering, widening)] {
                    let (middle, side) = ((pair[0] + pair[1]) * 0.5, (pair[0] - pair[1]) * 0.5 * width);
                    *pair = [middle + side, middle - side];
                }
            }
            for (sample, (old, new)) in frame.iter_mut().zip(leaving.into_iter().zip(entering)) {
                *sample = rounded(old + new);
            }
        }
        self.elapsed = (self.elapsed + frames).min(self.length);
    }
}
