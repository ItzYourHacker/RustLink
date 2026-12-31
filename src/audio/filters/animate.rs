use std::f64::consts::PI;

use serde_json::Value;

use super::settings::number;

#[derive(Clone, Copy)]
enum Curve {
    Linear,
    Exponential,
    Sinusoidal,
}

struct Running {
    elapsed: f64,
    duration: f64,
    curve: Curve,
}

#[derive(Default)]
pub struct Animator {
    running: Option<Running>,
    start: Vec<f64>,
    target: Vec<f64>,
    current: Vec<f64>,
}

impl Animator {
    pub fn current(&self) -> &[f64] {
        &self.current
    }

    pub fn is_running(&self) -> bool {
        self.running.is_some()
    }

    pub fn update(&mut self, raw: &Value, values: &[Option<f64>], defaults: &[f64]) -> bool {
        let disabled = raw.get("_disabled") == Some(&Value::Bool(true));
        let target: Vec<f64> = defaults
            .iter()
            .enumerate()
            .map(|(index, default)| {
                if disabled {
                    return *default;
                }
                values.get(index).copied().flatten().or_else(|| self.current.get(index).copied()).unwrap_or(*default)
            })
            .collect();
        let transition = raw.get("transition");
        let duration = transition.and_then(|transition| number(transition, "durationMs")).filter(|ms| *ms > 0.0);
        let Some(duration) = duration else {
            self.running = None;
            self.current.clone_from(&target);
            self.target = target;
            return true;
        };
        let curve = match transition.and_then(|transition| transition.get("curve")).and_then(Value::as_str) {
            Some("linear") => Curve::Linear,
            Some("exponential") => Curve::Exponential,
            _ => Curve::Sinusoidal,
        };
        self.running = Some(Running { elapsed: 0.0, duration, curve });
        if self.current.len() < defaults.len() {
            self.current = defaults.to_vec();
        }
        self.start.clone_from(&self.current);
        self.target = target;
        false
    }

    pub fn advance(&mut self, milliseconds: f64) -> bool {
        let Some(running) = &mut self.running else { return false };
        running.elapsed += milliseconds;
        if running.elapsed >= running.duration {
            self.running = None;
            self.current.clone_from(&self.target);
            return true;
        }
        let progress = running.elapsed / running.duration;
        let eased = match running.curve {
            Curve::Linear => progress,
            Curve::Exponential => progress * progress,
            Curve::Sinusoidal => (1.0 - libm::cos(progress * PI)) / 2.0,
        };
        for ((current, start), target) in self.current.iter_mut().zip(&self.start).zip(&self.target) {
            *current = start + (target - start) * eased;
        }
        true
    }
}
