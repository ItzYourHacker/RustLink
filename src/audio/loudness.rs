use crate::js;

const TARGET: f64 = -14.0;
const ATTACK_SECONDS: f64 = 0.1;
const RELEASE_SECONDS: f64 = 5.0;
const WINDOW_SECONDS: f64 = 3.0;
const MIN_ENERGY: f64 = 1e-12;
const MAX_GAIN: f32 = 4.0;

#[derive(Clone, Copy)]
struct Biquad {
    b: [f32; 3],
    a: [f32; 2],
    x: [f32; 2],
    y: [f32; 2],
}

impl Biquad {
    fn new(b: [f64; 3], a: [f64; 2]) -> Self {
        Self { b: b.map(|value| value as f32), a: a.map(|value| value as f32), x: [0.0; 2], y: [0.0; 2] }
    }

    fn process(&mut self, sample: f32) -> f32 {
        let product = |a: f32, b: f32| f64::from(a) * f64::from(b);
        let output = product(self.b[0], sample) + product(self.b[1], self.x[0]) + product(self.b[2], self.x[1])
            - product(self.a[0], self.y[0])
            - product(self.a[1], self.y[1]);
        self.x = [sample, self.x[0]];
        self.y = [output as f32, self.y[0]];
        output as f32
    }
}

pub struct Loudness {
    weights: [[Biquad; 2]; 2],
    gate: f64,
    energy: f32,
    gain: f32,
    attack: f64,
    release: f64,
    window: f64,
}

impl Loudness {
    pub fn new(gate_threshold: f64) -> Self {
        let shelf =
            Biquad::new([1.53512485958697, -2.69169618940638, 1.19839281085285], [-1.69065929318241, 0.73248077421585]);
        let highpass = Biquad::new([1.0, -2.0, 1.0], [-1.99004745483398, 0.99007225036621]);
        let energy = |loudness: f64| 10_f64.powf((loudness + 0.691) / 10.0) as f32;
        let smoothing = |seconds: f64| f64::from((-1.0 / (seconds * f64::from(super::RATE))).exp() as f32);
        Self {
            weights: [[shelf, highpass]; 2],
            gate: f64::from(energy(gate_threshold)),
            energy: energy(TARGET),
            gain: 1.0,
            attack: smoothing(ATTACK_SECONDS),
            release: smoothing(RELEASE_SECONDS),
            window: smoothing(WINDOW_SECONDS),
        }
    }

    pub fn process(&mut self, samples: &mut [i16]) {
        for frame in samples.chunks_mut(super::CHANNELS) {
            let mut sum = 0.0;
            for (sample, weights) in frame.iter().zip(&mut self.weights) {
                let weighted =
                    weights.iter_mut().fold(f32::from(*sample) / 32768.0, |value, filter| filter.process(value));
                sum += f64::from(weighted) * f64::from(weighted);
            }
            let energy = f64::from((sum / super::CHANNELS as f64) as f32);
            if energy > self.gate {
                self.energy = (f64::from(self.energy) * self.window + (1.0 - self.window) * energy) as f32;
            }
            let loudness = -0.691 + 10.0 * f64::from(self.energy).max(MIN_ENERGY).log10();
            let wanted = 10_f64.powf((TARGET - loudness) / 20.0);
            let smoothing = if wanted < f64::from(self.gain) { self.attack } else { self.release };
            self.gain = ((smoothing * f64::from(self.gain) + (1.0 - smoothing) * wanted) as f32).min(MAX_GAIN);
            for sample in frame {
                *sample = js::round(f64::from(*sample) * f64::from(self.gain)).clamp(-32768.0, 32767.0) as i16;
            }
        }
    }
}
