use super::{CHANNELS, RATE};

#[derive(Clone, Copy)]
enum Curve {
    Linear,
    Exponential,
    Logarithmic,
    Smooth,
}

impl Curve {
    fn named(name: &str) -> Self {
        match name {
            "exponential" => Self::Exponential,
            "logarithmic" => Self::Logarithmic,
            "s-curve" => Self::Smooth,
            _ => Self::Linear,
        }
    }

    fn at(self, progress: f64) -> f64 {
        let progress = progress.clamp(0.0, 1.0);
        match self {
            Self::Linear => progress,
            Self::Exponential => progress.powi(2),
            Self::Logarithmic => (1.0 + 9.0 * progress).log10(),
            Self::Smooth => progress * progress * (3.0 - 2.0 * progress),
        }
    }
}

struct Ramp {
    from: f64,
    to: f64,
    duration: f64,
    elapsed: f64,
    curve: Curve,
}

pub struct Fade {
    gain: f64,
    ramp: Option<Ramp>,
}

impl Default for Fade {
    fn default() -> Self {
        Self { gain: 1.0, ramp: None }
    }
}

impl Fade {
    pub fn set(&mut self, gain: f64) {
        self.gain = gain.clamp(0.0, 1.0);
        self.ramp = None;
    }

    pub fn to(&mut self, gain: f64, duration: f64, curve: &str) {
        if !duration.is_finite() || duration <= 0.0 {
            self.set(gain);
            return;
        }
        let ramp =
            Ramp { from: self.gain, to: gain.clamp(0.0, 1.0), duration, elapsed: 0.0, curve: Curve::named(curve) };
        self.ramp = Some(ramp);
    }

    pub fn process(&mut self, samples: &mut [i16]) {
        if samples.is_empty() {
            return;
        }
        let (mut from, mut to) = (self.gain, self.gain);
        if let Some(ramp) = &mut self.ramp {
            let length = samples.len() as f64 / CHANNELS as f64 / f64::from(RATE) * 1000.0;
            let next = (ramp.elapsed + length).min(ramp.duration);
            from = ramp.from + (ramp.to - ramp.from) * ramp.curve.at(ramp.elapsed / ramp.duration);
            to = ramp.from + (ramp.to - ramp.from) * ramp.curve.at(next / ramp.duration);
            ramp.elapsed = next;
            self.gain = to;
            if next >= ramp.duration {
                self.gain = ramp.to;
                self.ramp = None;
            }
        }
        if from == 1.0 && to == 1.0 {
            return;
        }
        let step = if samples.len() > 1 { (to - from) / (samples.len() - 1) as f64 } else { 0.0 };
        for (index, sample) in samples.iter_mut().enumerate() {
            *sample = (f64::from(*sample) * (from + step * index as f64)) as i16;
        }
    }
}
