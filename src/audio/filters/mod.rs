mod animate;
mod dsp;
mod modulation;
mod settings;
mod space;
mod timescale;
mod tone;

use std::sync::Arc;

use serde_json::{Map, Value, json};

use crate::js;
use crate::plugins::sound::Sound;

use self::animate::Animator;
use self::dsp::SAMPLE_RATE;
use self::modulation::{Chorus, Echo, Flanger, Phaser, Rotation, Spatial, Tremolo, Vibrato};
use self::settings::number;
use self::space::{Phonograph, Reverb, Tesseract};
use self::timescale::Timescale;
use self::tone::{Band, CHANNEL_DEFAULTS, CHANNEL_NAMES, ChannelMix, Compressor, Distortion, Equalizer, Karaoke, Pass};

const NAMES: [&str; 19] = [
    "tremolo",
    "vibrato",
    "lowpass",
    "highpass",
    "rotation",
    "karaoke",
    "distortion",
    "channelMix",
    "equalizer",
    "chorus",
    "compressor",
    "echo",
    "phaser",
    "timescale",
    "spatial",
    "reverb",
    "flanger",
    "phonograph",
    "tesseract",
];

enum Kind {
    Tremolo(Tremolo),
    Vibrato(Box<Vibrato>),
    Pass(Pass),
    Rotation(Rotation),
    Karaoke(Box<Karaoke>),
    Distortion(Distortion),
    ChannelMix(ChannelMix),
    Equalizer(Box<Equalizer>),
    Chorus(Box<Chorus>),
    Compressor(Compressor),
    Echo(Box<Echo>),
    Phaser(Box<Phaser>),
    Timescale(Box<Timescale>),
    Spatial(Box<Spatial>),
    Reverb(Box<Reverb>),
    Flanger(Box<Flanger>),
    Phonograph(Box<Phonograph>),
    Tesseract(Box<Tesseract>),
}

impl Kind {
    fn named(name: &str) -> Option<Self> {
        Some(match name {
            "tremolo" => Self::Tremolo(Tremolo::default()),
            "vibrato" => Self::Vibrato(Box::default()),
            "lowpass" => Self::Pass(Pass::new(Band::Low)),
            "highpass" => Self::Pass(Pass::new(Band::High)),
            "rotation" => Self::Rotation(Rotation::default()),
            "karaoke" => Self::Karaoke(Box::default()),
            "distortion" => Self::Distortion(Distortion::default()),
            "channelMix" => Self::ChannelMix(ChannelMix::default()),
            "equalizer" => Self::Equalizer(Box::default()),
            "chorus" => Self::Chorus(Box::default()),
            "compressor" => Self::Compressor(Compressor::default()),
            "echo" => Self::Echo(Box::default()),
            "phaser" => Self::Phaser(Box::default()),
            "timescale" => Self::Timescale(Box::default()),
            "spatial" => Self::Spatial(Box::default()),
            "reverb" => Self::Reverb(Box::default()),
            "flanger" => Self::Flanger(Box::default()),
            "phonograph" => Self::Phonograph(Box::default()),
            "tesseract" => Self::Tesseract(Box::default()),
            _ => return None,
        })
    }

    fn priority(&self) -> u8 {
        match self {
            Self::Timescale(_) => 1,
            Self::Equalizer(_) => 5,
            Self::Compressor(_) | Self::Tesseract(_) => 11,
            _ => 10,
        }
    }
}

struct Filter {
    name: &'static str,
    kind: Kind,
    animator: Animator,
}

impl Filter {
    fn animate(&mut self, raw: &Value, names: &[&str], defaults: &[f64]) {
        let values: Vec<Option<f64>> = names.iter().map(|name| number(raw, name)).collect();
        self.retarget(raw, &values, defaults);
    }

    fn retarget(&mut self, raw: &Value, values: &[Option<f64>], defaults: &[f64]) {
        if self.animator.update(raw, values, defaults) {
            self.changed();
        }
    }

    fn fade(&mut self, audible: bool, transition: Option<&Value>) {
        let mut raw = json!({"alpha": if audible { 1.0 } else { 0.0 }});
        if let Some(transition) = transition {
            raw["transition"] = transition.clone();
        }
        self.animate(&raw, &["alpha"], &[0.0]);
    }

    fn update(&mut self, settings: &Value) {
        let disabled = settings.get("_disabled") == Some(&Value::Bool(true));
        let mut transition = settings.get("transition");
        let audible = match &mut self.kind {
            Kind::Tremolo(filter) => filter.configure(settings),
            Kind::Vibrato(filter) => filter.configure(settings),
            Kind::Rotation(filter) => filter.configure(settings),
            Kind::Distortion(filter) => filter.configure(settings),
            Kind::Chorus(filter) => filter.configure(settings),
            Kind::Echo(filter) => filter.configure(settings),
            Kind::Phaser(filter) => filter.configure(settings),
            Kind::Spatial(filter) => filter.configure(settings),
            Kind::Reverb(filter) => {
                transition = None;
                filter.configure(settings)
            }
            Kind::Flanger(filter) => {
                transition = None;
                filter.configure(settings)
            }
            Kind::Tesseract(filter) => {
                transition = None;
                filter.configure(settings)
            }
            Kind::Phonograph(filter) => {
                transition = None;
                filter.configure(settings);
                true
            }
            Kind::Karaoke(filter) => {
                filter.configure(settings);
                true
            }
            Kind::Compressor(filter) => {
                filter.configure(settings);
                true
            }
            Kind::Pass(filter) => {
                let mut raw = json!({"level": filter.target(settings)});
                if let Some(transition) = transition {
                    raw["transition"] = transition.clone();
                }
                return self.animate(&raw, &["level"], &[0.0]);
            }
            Kind::ChannelMix(_) => return self.animate(settings, &CHANNEL_NAMES, &CHANNEL_DEFAULTS),
            Kind::Equalizer(_) => {
                let (raw, values) = Equalizer::mapped(settings);
                return self.retarget(&raw, &values, &[1.0; 15]);
            }
            Kind::Timescale(_) => return self.animate(settings, &["speed", "pitch", "rate"], &[1.0; 3]),
        };
        self.fade(audible && !disabled, transition);
    }

    fn changed(&mut self) {
        let current = self.animator.current();
        let first = current.first().copied().unwrap_or_default();
        match &mut self.kind {
            Kind::Pass(filter) => filter.set(first),
            Kind::ChannelMix(filter) => filter.set(current),
            Kind::Equalizer(filter) => filter.set(current),
            Kind::Karaoke(filter) => filter.apply(),
            Kind::Phonograph(filter) => filter.apply(first),
            Kind::Timescale(filter) => {
                if let [speed, pitch, rate] = current {
                    filter.set(*speed, *pitch, *rate);
                }
            }
            _ => {}
        }
    }

    fn is_active(&self) -> bool {
        match &self.kind {
            Kind::ChannelMix(filter) => return self.animator.is_running() || filter.is_active(),
            Kind::Timescale(filter) => return self.animator.is_running() || !filter.bypass,
            _ => {}
        }
        if self.animator.is_running() {
            return true;
        }
        let current = self.animator.current();
        match &self.kind {
            Kind::Equalizer(_) => current.iter().any(|gain| (gain - 1.0).abs() > 0.001),
            _ => current.first().is_some_and(|value| *value > 0.001),
        }
    }

    fn process(&mut self, samples: &mut Vec<i16>) {
        let start = match &self.kind {
            Kind::Pass(filter) => filter.level,
            _ => 0.0,
        };
        let milliseconds = (samples.len() as f64 / 2.0) / SAMPLE_RATE * 1000.0;
        if self.animator.advance(milliseconds) {
            self.changed();
        }
        let alpha = self.animator.current().first().copied().unwrap_or_default();
        match &mut self.kind {
            Kind::Pass(filter) => filter.process(samples, start),
            Kind::ChannelMix(filter) => filter.process(samples),
            Kind::Equalizer(filter) => filter.process(samples),
            Kind::Timescale(filter) => filter.process(samples),
            _ if alpha <= 0.001 => {}
            Kind::Tremolo(filter) => filter.process(samples, alpha),
            Kind::Vibrato(filter) => filter.process(samples, alpha),
            Kind::Rotation(filter) => filter.process(samples, alpha),
            Kind::Karaoke(filter) => filter.process(samples, alpha),
            Kind::Distortion(filter) => filter.process(samples, alpha),
            Kind::Chorus(filter) => filter.process(samples, alpha),
            Kind::Compressor(filter) => filter.process(samples, alpha),
            Kind::Echo(filter) => filter.process(samples, alpha),
            Kind::Phaser(filter) => filter.process(samples, alpha),
            Kind::Spatial(filter) => filter.process(samples, alpha),
            Kind::Reverb(filter) => filter.process(samples, alpha),
            Kind::Flanger(filter) => filter.process(samples, alpha),
            Kind::Phonograph(filter) => filter.process(samples, alpha),
            Kind::Tesseract(filter) => filter.process(samples, alpha),
        }
    }

    fn flush(&mut self) -> Vec<i16> {
        match &mut self.kind {
            Kind::Tremolo(filter) => filter.flush(),
            Kind::Vibrato(filter) => filter.flush(),
            Kind::Pass(filter) => filter.flush(),
            Kind::Rotation(filter) => filter.flush(),
            Kind::Karaoke(filter) => filter.flush(),
            Kind::Equalizer(filter) => filter.flush(),
            Kind::Chorus(filter) => filter.flush(),
            Kind::Compressor(filter) => filter.flush(),
            Kind::Echo(filter) => filter.flush(),
            Kind::Phaser(filter) => filter.flush(),
            Kind::Spatial(filter) => filter.flush(),
            Kind::Reverb(filter) => filter.flush(),
            Kind::Flanger(filter) => filter.flush(),
            Kind::Phonograph(filter) => filter.flush(),
            Kind::Tesseract(filter) => filter.flush(),
            Kind::Timescale(filter) => return filter.flush(),
            Kind::Distortion(_) | Kind::ChannelMix(_) => {}
        }
        Vec::new()
    }
}

#[derive(Default)]
pub struct Filters {
    instances: Vec<Filter>,
    active: Vec<usize>,
    plugged: Option<Arc<Sound>>,
    pub bypass: bool,
}

fn run_custom(plugged: &Sound, from: usize, before: f64, samples: &mut Vec<i16>) -> usize {
    let due = plugged.filters[from..].iter().take_while(|filter| filter.priority < before);
    due.map(|filter| plugged.process(&filter.name, samples)).count() + from
}

impl Filters {
    pub fn new(plugged: Option<Arc<Sound>>, filters: &Value) -> Self {
        let mut made = Self { plugged, ..Self::default() };
        made.update(filters);
        made
    }

    pub fn update(&mut self, filters: &Value) {
        let settings = match filters.get("filters") {
            Some(inner) => inner,
            None => filters,
        };
        if let Some(plugged) = &self.plugged {
            let named = |(name, config): (&String, &Value)| {
                let lower = name.to_lowercase();
                let known = NAMES.iter().find(|known| known.to_lowercase() == lower);
                (known.map_or(lower, |known| (*known).to_owned()), config.clone())
            };
            plugged.tune(&settings.as_object().into_iter().flatten().map(named).collect::<Map<_, _>>().into());
        }
        let mut normalized: Vec<(&'static str, &Value)> = Vec::new();
        for (name, config) in settings.as_object().into_iter().flatten() {
            let lower = name.to_lowercase();
            let Some(canonical) = NAMES.iter().find(|known| known.to_lowercase() == lower) else { continue };
            match normalized.iter_mut().find(|(seen, _)| seen == canonical) {
                Some(entry) => entry.1 = config,
                None => normalized.push((canonical, config)),
            }
        }
        let mut updated = Vec::new();
        for (name, config) in normalized {
            let replaced =
                self.plugged.as_ref().is_some_and(|plugged| plugged.filters.iter().any(|own| own.name == name));
            if !js::truthy(config) || replaced {
                continue;
            }
            updated.push(name);
            let index = match self.instances.iter().position(|filter| filter.name == name) {
                Some(index) => index,
                None => {
                    let Some(kind) = Kind::named(name) else { continue };
                    self.instances.push(Filter { name, kind, animator: Animator::default() });
                    self.instances.len() - 1
                }
            };
            if let Some(filter) = self.instances.get_mut(index) {
                filter.update(config);
            }
        }
        self.active = (0..self.instances.len())
            .filter(|index| updated.contains(&self.instances[*index].name) || self.instances[*index].is_active())
            .collect();
        self.active.sort_by_key(|index| self.instances[*index].kind.priority());
    }

    pub fn is_idle(&self) -> bool {
        self.bypass || self.active.is_empty()
    }

    pub fn process(&mut self, samples: &mut Vec<i16>) {
        if self.bypass {
            return;
        }
        let mut custom = 0;
        for &index in &self.active {
            let Some(filter) = self.instances.get_mut(index) else { continue };
            if let Some(plugged) = &self.plugged {
                custom = run_custom(plugged, custom, filter.kind.priority().into(), samples);
            }
            if filter.is_active() {
                filter.process(samples);
            }
        }
        if let Some(plugged) = &self.plugged {
            run_custom(plugged, custom, f64::INFINITY, samples);
        }
    }

    pub fn flush(&mut self) -> Vec<i16> {
        let mut output = Vec::new();
        for &index in &self.active {
            if let Some(filter) = self.instances.get_mut(index) {
                output.extend(filter.flush());
            }
        }
        if let Some(plugged) = &self.plugged {
            output.extend(plugged.filters.iter().flat_map(|filter| plugged.rest(&filter.name)));
        }
        output
    }

    pub fn rate(&self) -> f64 {
        if self.bypass {
            return 1.0;
        }
        self.instances
            .iter()
            .find_map(|filter| match &filter.kind {
                Kind::Timescale(timescale) => Some(timescale.playback_rate()),
                _ => None,
            })
            .unwrap_or(1.0)
    }

    pub fn reset(&mut self) {
        for filter in &mut self.instances {
            filter.flush();
        }
        self.instances.clear();
        self.active.clear();
    }
}
