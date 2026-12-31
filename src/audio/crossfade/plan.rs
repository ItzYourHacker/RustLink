use std::fmt;

use super::analyzer::{Key, Profile};
use crate::audio::{CHANNELS, RATE};
use crate::js;

const PER_MS: usize = RATE as usize * CHANNELS / 1000;
const WINDOW: usize = 50 * PER_MS;
const LONGEST_INTRO_MS: usize = 10_000;
const UNKNOWN_LENGTH_MS: f64 = 220_000.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Archetype {
    ContinuationHandoff,
    VocalHandoff,
    BassSwap,
    PhraseTransition,
    FilterSweepDip,
    NaturalDecay,
    InstrumentalBlend,
    HardCut,
    SilenceBreath,
    BeatmatchBlend,
    HpfSweep,
    TapeStop,
    WashoutDelay,
}

impl fmt::Display for Archetype {
    fn fmt(&self, out: &mut fmt::Formatter) -> fmt::Result {
        out.write_str(match self {
            Self::ContinuationHandoff => "continuation-handoff",
            Self::VocalHandoff => "vocal-handoff",
            Self::BassSwap => "bass-swap",
            Self::PhraseTransition => "phrase-transition",
            Self::FilterSweepDip => "filter-sweep-dip",
            Self::NaturalDecay => "natural-decay",
            Self::InstrumentalBlend => "instrumental-blend",
            Self::HardCut => "hard-cut",
            Self::SilenceBreath => "silence-breath",
            Self::BeatmatchBlend => "beatmatch-blend",
            Self::HpfSweep => "hpf-sweep",
            Self::TapeStop => "tape-stop",
            Self::WashoutDelay => "washout-delay",
        })
    }
}

impl Archetype {
    pub fn is_lasting(self) -> bool {
        !matches!(self, Self::BassSwap | Self::PhraseTransition | Self::FilterSweepDip | Self::InstrumentalBlend)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Curve {
    Linear,
    Steep,
    Exponential,
    Sinusoidal,
}

impl fmt::Display for Curve {
    fn fmt(&self, out: &mut fmt::Formatter) -> fmt::Result {
        out.write_str(match self {
            Self::Linear => "linear",
            Self::Steep => "s-curve",
            Self::Exponential => "exponential",
            Self::Sinusoidal => "sinusoidal",
        })
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Effects {
    pub bass_swap: bool,
    pub sidechain: bool,
    pub echo_tail: bool,
    pub tilt: bool,
    pub mid_duck_db: f64,
    pub high_pass: bool,
    pub tape_stop: bool,
    pub washout: bool,
    pub stereo_morph: bool,
    pub lift: bool,
    pub drop: bool,
    pub multi_band: bool,
    pub curve: Curve,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Fingerprint {
    keys: (Option<Key>, Option<Key>),
    tempos: (f64, f64),
    archetype: Archetype,
    entry: f64,
    duration: f64,
}

impl Fingerprint {
    pub fn new(outgoing: &Profile, incoming: &Profile, archetype: Archetype, entry: f64, duration: f64) -> Self {
        let near = |value: f64, step: f64| js::round(value / step) * step;
        let tempo = |profile: &Profile| profile.bpm().map_or(0.0, |bpm| near(bpm, 5.0));
        Self {
            keys: (outgoing.key, incoming.key),
            tempos: (tempo(outgoing), tempo(incoming)),
            archetype,
            entry: near(entry, 50.0),
            duration: near(duration, 200.0),
        }
    }
}

impl fmt::Display for Fingerprint {
    fn fmt(&self, out: &mut fmt::Formatter) -> fmt::Result {
        let Self { keys, tempos, archetype, entry, duration } = self;
        let [from, to] = [keys.0, keys.1].map(|key| key.map_or_else(|| String::from("none"), |key| key.to_string()));
        write!(out, "{from}:{to}:{}:{}:{archetype}:{entry}:{duration}", tempos.0, tempos.1)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Plan {
    pub placement: Placement,
    pub harmony: Harmony,
    pub tempo: Option<TempoMatch>,
    pub signals: u8,
    pub strong_signals: u8,
    pub stability: f64,
    pub hold: f64,
    pub confidence: &'static str,
    pub archetype: Archetype,
    pub score: f64,
    pub reliability: f64,
    pub duration: f64,
    pub entry: f64,
    pub effects: Effects,
    pub fingerprint: Fingerprint,
}

impl Plan {
    pub fn dips(&self) -> bool {
        self.archetype == Archetype::FilterSweepDip
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Intro {
    pub silence_end: f64,
    pub first_beat: f64,
    pub vocal_entry: f64,
    pub is_structured: bool,
}

fn loudness(pcm: &[i16], start: usize) -> f64 {
    let window = &pcm[start.min(pcm.len())..(start + WINDOW).min(pcm.len())];
    let steps = window.chunks(4 * CHANNELS).filter(|step| step.len() >= CHANNELS);
    let (mut sum, mut count) = (0.0, 0.0);
    for step in steps {
        sum += (f64::from(step[0]).powi(2) + f64::from(step[1]).powi(2)) * 0.5;
        count += 1.0;
    }
    if count > 0.0 { f64::sqrt(sum / count) / 32768.0 } else { 0.0 }
}

pub fn intro_of(pcm: &[i16]) -> Intro {
    let (mut start, mut beat, mut vocals) = (None, None, None);
    let (mut previous, mut sung) = (0.0, 0_u32);
    let mut loudest = (0.0, 0.0);
    let length = pcm.len().min(LONGEST_INTRO_MS * PER_MS);
    for offset in (0..length).step_by(25 * PER_MS) {
        let at = (offset / PER_MS) as f64;
        let energy = loudness(pcm, offset);
        if energy >= 0.004 {
            start.get_or_insert(at);
        }
        if start.is_some() && energy - previous > 0.01 {
            beat.get_or_insert(at);
        }
        if start.is_some() && (0.018..=0.3).contains(&energy) {
            sung += 1;
            if sung >= 10 {
                vocals.get_or_insert(f64::max(start.unwrap_or_default(), at - 225.0));
            }
        } else {
            sung = sung.saturating_sub(1);
        }
        if energy > loudest.0 {
            loudest = (energy, at);
        }
        previous = energy;
    }
    let silence_end = start.unwrap_or_default();
    Intro {
        silence_end,
        first_beat: beat.unwrap_or_default(),
        vocal_entry: vocals.unwrap_or_default(),
        is_structured: beat.is_some_and(|beat| loudest.1 - silence_end > 500.0 && loudest.1 > beat),
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Relation {
    Same,
    Relative,
    Neighbour,
    Boost,
    Clash,
    Unknown,
}

impl fmt::Display for Relation {
    fn fmt(&self, out: &mut fmt::Formatter) -> fmt::Result {
        out.write_str(match self {
            Self::Same => "exact-key-match",
            Self::Relative => "relative-major-minor",
            Self::Neighbour => "fifth-neighbor",
            Self::Boost => "energy-boost",
            Self::Clash => "harmonic-clash",
            Self::Unknown => "unknown",
        })
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Harmony {
    pub relation: Relation,
    pub score: f64,
    confidence: f64,
}

fn harmony(outgoing: &Profile, incoming: &Profile) -> Harmony {
    let (Some(from), Some(to)) = (outgoing.key, incoming.key) else {
        return Harmony { relation: Relation::Unknown, score: 0.5, confidence: 0.0 };
    };
    let ((from, from_minor), (to, to_minor)) = (from.wheel(), to.wheel());
    let apart = from.abs_diff(to).min(12 - from.abs_diff(to));
    let (relation, score) = match (apart, from_minor == to_minor) {
        (0, true) => (Relation::Same, 1.0),
        (0, false) => (Relation::Relative, 0.92),
        (1, true) => (Relation::Neighbour, 0.85),
        (2, true) => (Relation::Boost, 0.72),
        _ => (Relation::Clash, 0.2),
    };
    Harmony { relation, score, confidence: outgoing.key_confidence.min(incoming.key_confidence) }
}

#[derive(Clone, Copy, Debug)]
pub struct TempoMatch {
    pub difference: f64,
    pub ratio: &'static str,
    score: f64,
}

impl TempoMatch {
    pub fn is_compatible(&self) -> bool {
        self.difference <= 0.08
    }

    pub fn is_clashing(&self) -> bool {
        self.difference > 0.22
    }
}

pub fn match_tempo(outgoing: Option<f64>, incoming: Option<f64>) -> Option<TempoMatch> {
    let (outgoing, mut aligned) = (outgoing?, incoming?);
    while aligned / outgoing > 1.5 {
        aligned /= 2.0;
    }
    while aligned / outgoing < 0.67 {
        aligned *= 2.0;
    }
    let apart = |bpm: f64| (bpm - outgoing).abs() / outgoing;
    let doubled = [(apart(aligned * 2.0), "2:1"), (apart(aligned / 2.0), "1:2")];
    let closer = |best: (f64, &'static str), next: (f64, &'static str)| if next.0 < best.0 { next } else { best };
    let (difference, ratio) = doubled.into_iter().fold((apart(aligned), "1:1"), closer);
    Some(TempoMatch { difference, ratio, score: (1.0 - difference * 3.5).max(0.0) })
}

#[derive(Clone, Copy, Debug)]
pub struct Candidate {
    pub name: &'static str,
    pub archetype: Archetype,
    pub curve: Curve,
    pub leaves: f64,
    pub entry: f64,
    pub overlap: f64,
    pub rhythm: f64,
    pub structure: f64,
    pub energy: f64,
    pub total: f64,
}

#[derive(Clone, Copy, Debug)]
pub struct Placement {
    pub candidates: [Candidate; 11],
    pub chosen: usize,
    pub harmony: f64,
    pub length: f64,
    pub decay_start: f64,
    pub outro: f64,
    pub silence_end: f64,
    pub first_beat: f64,
    pub vocal_entry: f64,
    pub boundary: f64,
}

fn placement(
    outgoing: &Profile,
    incoming: &Profile,
    intro: Option<&Intro>,
    available: Option<f64>,
    harmony: &Harmony,
    tempo: Option<TempoMatch>,
) -> Placement {
    use Archetype as A;
    let pick = |yes: bool, one: f64, other: f64| if yes { one } else { other };
    let within = |usual: f64, overlap: f64| overlap.min(available.unwrap_or(usual));
    let length = if outgoing.duration > 0.0 { outgoing.duration } else { UNKNOWN_LENGTH_MS };
    let silence_end = intro.map_or(0.0, |intro| intro.silence_end);
    let first_beat = intro.map_or(silence_end, |intro| intro.first_beat);
    let boundary = intro.map_or(1500.0, |intro| pick(intro.first_beat > 0.0, first_beat.max(silence_end), silence_end));
    let vocal_entry = intro.map_or(boundary, |intro| intro.vocal_entry);
    let on_beat = pick(first_beat > 0.0, first_beat, silence_end);
    let outro = (length - 6000.0).max(0.0);
    let decay_start = (length - 12_000.0).max(0.0);
    let decaying = outgoing.energy <= 0.05;
    let in_key = harmony.score >= 0.85;
    let rhythm = tempo.map_or(0.45, |tempo| tempo.score);
    let clashing_tempo = tempo.is_some_and(|tempo| tempo.is_clashing());
    let compatible = tempo.is_some_and(|tempo| tempo.is_compatible());
    let trust = pick(harmony.confidence >= 0.2, 1.0, (harmony.confidence / 0.2).max(0.5));
    let key = harmony.score * trust;
    let beat = 60_000.0 / outgoing.bpm().unwrap_or(120.0);
    let bars = js::round(beat * 8.0);
    let vocals = pick(outgoing.vocals >= 0.35 && incoming.vocals >= 0.35, 0.35, 0.9);
    let both_low = outgoing.low > 0.02 && incoming.low > 0.02;
    let impact = first_beat <= 250.0 && incoming.energy >= 0.35;
    let runway = vocal_entry >= 400.0;
    let quiet = outgoing.energy <= 0.15 && incoming.energy <= 0.2;
    let tight = tempo.is_some_and(|tempo| tempo.difference <= 0.045);
    let energetic = incoming.energy >= outgoing.energy * 1.25 || incoming.energy >= 0.35;
    let brakes = (clashing_tempo || !in_key) && outgoing.energy >= 0.15 && first_beat <= 300.0;
    let continuity = if silence_end < 200.0 && decaying { 0.95 } else { pick(silence_end < 500.0, 0.8, 0.5) };
    let cut = if (impact || decaying) && !in_key { 0.9 } else { pick(impact, 0.75, 0.4) };
    let before_end = |overlap: f64| (length - overlap).max(0.0);
    let both = |yes: f64, no: f64| pick(both_low, yes, no);
    let candidates = [
        {
            let structure = pick(in_key && (decaying || silence_end < 200.0), 0.95, 0.7);
            Candidate {
                name: "seamless-outro-handoff",
                archetype: A::ContinuationHandoff,
                curve: Curve::Sinusoidal,
                leaves: decay_start,
                entry: silence_end,
                overlap: within(8000.0, bars.clamp(3500.0, 8000.0)),
                rhythm,
                structure,
                energy: continuity,
                total: structure * 0.3 + rhythm * 0.3 + continuity * 0.25 + key * 0.1 + vocals * 0.05,
            }
        },
        {
            let overlap = within(12_000.0, bars.max(3500.0));
            let (structure, energy) = (pick(compatible, 0.85, 0.6), both(0.9, 0.6));
            Candidate {
                name: "phrase-aligned-bridge",
                archetype: if compatible && both_low { A::BassSwap } else { A::PhraseTransition },
                curve: Curve::Sinusoidal,
                leaves: before_end(overlap + 2000.0),
                entry: on_beat,
                overlap,
                rhythm,
                structure,
                energy,
                total: rhythm * 0.35 + energy * 0.25 + structure * 0.2 + key * 0.15 + vocals * 0.05,
            }
        },
        {
            let energy = pick(decaying, 0.95, 0.5);
            Candidate {
                name: "natural-decay-fade",
                archetype: A::NaturalDecay,
                curve: Curve::Exponential,
                leaves: outro,
                entry: silence_end,
                overlap: within(6000.0, js::round(length - outro + 2000.0).max(2000.0)),
                rhythm,
                structure: 0.8,
                energy,
                total: energy * 0.4
                    + 0.8 * 0.25
                    + rhythm * 0.2
                    + key * 0.1
                    + pick(silence_end < 300.0, 0.9, 0.6) * 0.05,
            }
        },
        {
            let overlap = within(8000.0, 8000.0);
            Candidate {
                name: "equal-power-blend",
                archetype: A::InstrumentalBlend,
                curve: Curve::Sinusoidal,
                leaves: before_end(overlap),
                entry: silence_end,
                overlap,
                rhythm,
                structure: 0.6,
                energy: 0.6,
                total: key * 0.3
                    + rhythm * 0.3
                    + 0.6 * 0.2
                    + pick(silence_end < 300.0, 0.85, 0.6) * 0.15
                    + pick(decaying, 0.8, 0.5) * 0.05,
            }
        },
        {
            let energy = pick(impact, 0.9, 0.5);
            Candidate {
                name: "downbeat-hard-cut",
                archetype: A::HardCut,
                curve: Curve::Linear,
                leaves: length,
                entry: on_beat,
                overlap: 50.0,
                rhythm,
                structure: cut,
                energy,
                total: cut * 0.4 + rhythm * 0.3 + energy * 0.2 + (1.0 - key) * 0.1,
            }
        },
        {
            let usual = pick(vocal_entry > 0.0, js::round(vocal_entry + 1800.0), bars);
            let (structure, energy) = (pick(runway, 0.88, 0.55), pick(runway && outgoing.vocals > 0.0, 0.95, 0.5));
            Candidate {
                name: "vocal-phrase-handoff",
                archetype: A::VocalHandoff,
                curve: Curve::Sinusoidal,
                leaves: outro,
                entry: silence_end,
                overlap: within(6000.0, usual.clamp(3500.0, 6000.0)),
                rhythm,
                structure,
                energy,
                total: energy * 0.4 + structure * 0.3 + rhythm * 0.15 + key * 0.15,
            }
        },
        {
            let energy = pick(decaying && quiet, 0.95, 0.4);
            Candidate {
                name: "silence-breath-transition",
                archetype: A::SilenceBreath,
                curve: Curve::Exponential,
                leaves: length,
                entry: silence_end,
                overlap: 300.0,
                rhythm,
                structure: 0.7,
                energy,
                total: energy * 0.4 + pick(quiet, 0.9, 0.4) * 0.35 + 0.7 * 0.15 + key * 0.1,
            }
        },
        {
            let overlap = within(16_000.0, js::round(beat * 16.0).clamp(4000.0, 16_000.0));
            let (rhythm, structure) = (pick(tight, 0.95, rhythm), pick(tight && both_low, 0.9, 0.5));
            let energy = both(0.9, 0.5);
            Candidate {
                name: "beatmatch-grid-blend",
                archetype: A::BeatmatchBlend,
                curve: Curve::Steep,
                leaves: before_end(overlap),
                entry: on_beat,
                overlap,
                rhythm,
                structure,
                energy,
                total: rhythm * 0.4 + energy * 0.25 + structure * 0.2 + key * 0.15,
            }
        },
        {
            let overlap = within(8000.0, bars.max(3000.0));
            let structure = pick(energetic && first_beat <= 300.0, 0.88, 0.55);
            let energy = pick(energetic, 0.92, 0.5);
            Candidate {
                name: "hpf-buildup-drop",
                archetype: A::HpfSweep,
                curve: Curve::Steep,
                leaves: before_end(overlap),
                entry: on_beat,
                overlap,
                rhythm,
                structure,
                energy,
                total: structure * 0.35 + energy * 0.35 + rhythm * 0.2 + key * 0.1,
            }
        },
        {
            let (structure, energy) = (pick(brakes, 0.9, 0.4), pick(impact, 0.92, 0.5));
            Candidate {
                name: "vinyl-tape-stop-brake",
                archetype: A::TapeStop,
                curve: Curve::Steep,
                leaves: length,
                entry: on_beat,
                overlap: within(1500.0, 1200.0),
                rhythm,
                structure,
                energy,
                total: structure * 0.35 + energy * 0.35 + (1.0 - key) * 0.2 + rhythm * 0.1,
            }
        },
        {
            let overlap = within(5000.0, bars.max(2500.0));
            let energy = pick(outgoing.energy >= 0.2 && decaying, 0.92, 0.45);
            Candidate {
                name: "washout-dub-delay",
                archetype: A::WashoutDelay,
                curve: Curve::Exponential,
                leaves: before_end(overlap),
                entry: silence_end,
                overlap,
                rhythm,
                structure: 0.75,
                energy,
                total: energy * 0.35 + 0.75 * 0.3 + rhythm * 0.2 + key * 0.15,
            }
        },
    ]
    .map(|candidate| Candidate { total: js::round(candidate.total * 1000.0) / 1000.0, ..candidate });
    let mut chosen = 0;
    for (index, candidate) in candidates.iter().enumerate() {
        if candidate.total > candidates[chosen].total {
            chosen = index;
        }
    }
    Placement {
        candidates,
        chosen,
        harmony: key,
        length,
        decay_start,
        outro,
        silence_end,
        first_beat,
        vocal_entry,
        boundary,
    }
}

pub fn relate(outgoing: &Profile, incoming: &Profile, intro: Option<&Intro>, available: Option<f64>) -> Plan {
    use Archetype as A;
    let harmony = harmony(outgoing, incoming);
    let tempo = match_tempo(outgoing.bpm(), incoming.bpm());
    let placement = placement(outgoing, incoming, intro, available, &harmony, tempo);
    let chosen = placement.candidates[placement.chosen];
    let decaying = outgoing.fading_out >= 0.4;
    let clashing_tempo = tempo.is_some_and(|tempo| tempo.is_clashing());
    let clashing_key = harmony.relation == Relation::Clash && !decaying && chosen.archetype != A::HardCut;
    let archetype = if clashing_tempo || clashing_key { A::FilterSweepDip } else { chosen.archetype };
    let reliability = harmony.confidence * 0.3
        + outgoing.confidence().min(incoming.confidence()) * 0.4
        + 0.05
        + if intro.is_some() { 0.15 } else { 0.05 };
    let handoff = matches!(archetype, A::ContinuationHandoff | A::VocalHandoff);
    let swaps = matches!(archetype, A::BassSwap | A::BeatmatchBlend);
    let deep = incoming.low > 0.035;
    let ducked = if outgoing.vocals >= 0.35 && incoming.vocals >= 0.35 { -10.0 } else { -6.0 };
    let effects = Effects {
        bass_swap: swaps || (handoff && deep),
        sidechain: (swaps || handoff) && deep,
        echo_tail: matches!(archetype, A::FilterSweepDip | A::NaturalDecay | A::SilenceBreath | A::WashoutDelay)
            || (archetype == A::HardCut && decaying),
        tilt: incoming.brightness > outgoing.brightness * 1.35
            || matches!(archetype, A::VocalHandoff | A::BeatmatchBlend),
        mid_duck_db: if archetype == A::VocalHandoff { -12.0 } else { ducked },
        high_pass: archetype == A::HpfSweep,
        tape_stop: archetype == A::TapeStop,
        washout: archetype == A::WashoutDelay,
        stereo_morph: handoff || matches!(archetype, A::InstrumentalBlend | A::BeatmatchBlend),
        lift: incoming.energy >= outgoing.energy * 1.35,
        drop: incoming.energy <= outgoing.energy * 0.65,
        multi_band: matches!(archetype, A::BeatmatchBlend | A::InstrumentalBlend)
            || (archetype == A::BassSwap && outgoing.high > 0.03 && incoming.high > 0.03),
        curve: chosen.curve,
    };
    let is_structured = intro.is_some_and(|intro| intro.is_structured);
    let near = |most: f64| tempo.is_some_and(|tempo| tempo.difference <= most);
    let signals = [
        (harmony.relation != Relation::Clash, harmony.score >= 0.85),
        (near(0.15), near(0.05)),
        (is_structured || intro.is_some_and(|intro| intro.silence_end < 300.0), is_structured),
        (decaying, decaying),
    ];
    Plan {
        placement,
        harmony,
        tempo,
        signals: signals.iter().map(|(heard, _)| u8::from(*heard)).sum(),
        strong_signals: signals.iter().map(|(_, strong)| u8::from(*strong)).sum(),
        stability: 1.0,
        confidence: match reliability {
            sure if sure >= 0.4 => "strong",
            likely if likely >= 0.22 => "likely",
            _ => "uncertain",
        },
        hold: if is_structured { (placement.boundary - chosen.overlap).max(0.0) } else { 0.0 },
        archetype,
        score: chosen.total,
        reliability: js::round(reliability * 1000.0) / 1000.0,
        duration: chosen.overlap,
        entry: chosen.entry,
        effects,
        fingerprint: Fingerprint::new(outgoing, incoming, archetype, chosen.entry, chosen.overlap),
    }
}
