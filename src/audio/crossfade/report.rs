use rand::Rng;
use serde_json::{Value, json};

use super::analyzer::{Profile, hundredths};
use super::plan::{Archetype, Candidate, Effects, Fingerprint, Placement, Plan, match_tempo};
use super::{CHANNELS, FRAMES_PER_MS};
use crate::js::{self, inspect};
use crate::log;

pub fn new_id(prefix: &str) -> String {
    let tail: String = (0..4).map(|_| js::base36(f64::from(rand::rng().random_range(0..36)))).collect();
    format!("{prefix}_{}_{tail}", js::base36(js::now_ms() as f64))
}

fn tenths(value: f64) -> f64 {
    js::round(value * 10.0) / 10.0
}

fn thousandths(value: f64) -> f64 {
    js::round(value * 1000.0) / 1000.0
}

fn percent(difference: f64) -> String {
    format!("{:.1}%", difference * 100.0)
}

fn shown_bpm(profile: &Profile) -> String {
    profile.bpm().map_or_else(|| String::from("?"), |bpm| format!("{bpm:.1}"))
}

fn say(tag: &str, headline: &str, about: &Value) {
    log!("info", "AutoMix", "[AutoMix]{tag}{headline} {}", inspect(about));
}

fn evidence(profile: &Profile) -> Value {
    json!({
        "bpm": profile.bpm().map(tenths),
        "bpmConfidence": hundredths(profile.confidence()),
        "key": profile.key.map_or_else(|| String::from("unknown"), |key| key.to_string()),
        "keyConfidence": hundredths(profile.key_confidence),
        "loudnessLufs": profile.loudness,
        "energy": thousandths(profile.energy),
        "vocalActivity": profile.vocals
    })
}

impl Placement {
    fn candidate(&self, index: usize) -> Value {
        let Candidate { name, archetype, curve, leaves, entry, overlap, rhythm, structure, energy, total } =
            self.candidates[index];
        json!({
            "candidateId": format!("candidate_{}", index + 1),
            "name": name,
            "outgoingTargetMs": leaves,
            "incomingStartMs": entry,
            "overlapMs": overlap,
            "rhythmicScore": hundredths(rhythm),
            "structuralScore": hundredths(structure),
            "harmonicScore": hundredths(self.harmony),
            "energyScore": hundredths(energy),
            "totalScore": total,
            "archetype": archetype.to_string(),
            "curve": curve.to_string()
        })
    }

    pub fn report(&self) -> Value {
        json!({
            "outgoing": {
                "lastPhraseEndMs": js::round(self.outro),
                "finalBeatMs": js::round(self.length),
                "outroDecayStartMs": js::round(self.decay_start),
                "silenceStartMs": js::round(self.length)
            },
            "incoming": {
                "entryPointMs": js::round(self.silence_end),
                "firstBeatMs": js::round(self.first_beat),
                "vocalEntryMs": js::round(self.vocal_entry),
                "introBoundaryMs": js::round(self.boundary)
            },
            "candidatePlacements": (0..self.candidates.len()).map(|index| self.candidate(index)).collect::<Vec<_>>(),
            "selected": self.candidate(self.chosen)
        })
    }
}

impl Effects {
    pub fn report(&self, archetype: Archetype) -> Value {
        json!({
            "bassSwap": self.bass_swap,
            "sidechain": self.sidechain,
            "echoTail": self.echo_tail,
            "spectralTilt": self.tilt,
            "midDuckDb": self.mid_duck_db,
            "lpfSweep": archetype == Archetype::FilterSweepDip,
            "hpfSweep": self.high_pass,
            "tapeStop": self.tape_stop,
            "spinback": false,
            "washoutDelay": self.washout,
            "stutterBuild": false,
            "stereoMorph": self.stereo_morph,
            "energyLift": self.lift,
            "energyDrop": self.drop,
            "multiBand": self.multi_band,
            "curve": self.curve.to_string()
        })
    }
}

impl Plan {
    pub fn reason(&self) -> String {
        let apart = self.tempo.map(|tempo| tempo.difference);
        String::from(match self.archetype {
            Archetype::FilterSweepDip => match self.tempo.filter(|tempo| tempo.is_clashing()) {
                Some(tempo) => return format!("Tempo divergence ({})", percent(tempo.difference)),
                None => "Harmonic clash requires dual LPF progressive sweep",
            },
            Archetype::ContinuationHandoff => {
                "Strong structural continuity across key, tempo, and outro/intro placement"
            }
            Archetype::BassSwap => "Compatible tempo and active basslines enable 70% asymmetric bass swap",
            Archetype::NaturalDecay => "Outgoing track naturally decaying into incoming track",
            Archetype::VocalHandoff => "Vocal phrase handoff aligning outgoing lyrics end with incoming vocal entry",
            Archetype::BeatmatchBlend => {
                let apart = apart.map_or_else(|| String::from("0%"), percent);
                return format!("Grid-locked beatmatch blend ({apart} tempo diff)");
            }
            Archetype::TapeStop => "Turntable vinyl tape stop brake into incoming drop",
            Archetype::WashoutDelay => "Stereo filtered dub delay washout into incoming intro",
            Archetype::HardCut => "Downbeat impact cut with zero-crossing microfade",
            Archetype::SilenceBreath => "Organic acoustic silence breath between decaying sections",
            Archetype::PhraseTransition | Archetype::InstrumentalBlend | Archetype::HpfSweep => {
                "Standard equal-power crossfade blend"
            }
        })
    }

    fn scores(&self) -> Value {
        json!({"compatibility": self.score, "reliability": self.reliability, "stability": self.stability})
    }

    fn strategy(&self) -> &'static str {
        if self.dips() { "dip" } else { "mix" }
    }

    fn effect(&self, swap: &'static str, dip: &'static str, mix: &'static str) -> &'static str {
        match (self.effects.bass_swap, self.dips()) {
            (true, _) => swap,
            (false, true) => dip,
            (false, false) => mix,
        }
    }
}

pub struct Transition {
    id: String,
    first: Plan,
    pub plan: Plan,
    changes: u32,
}

impl Transition {
    pub fn new(plan: Plan) -> Self {
        Self { id: new_id("tm"), first: plan, plan, changes: 0 }
    }

    fn say(&self, tag: &str, headline: &str, about: Value) {
        let mut shown = json!({"transitionId": self.id});
        if let (Value::Object(shown), Value::Object(about)) = (&mut shown, about) {
            shown.extend(about);
        }
        say(&format!("[{}][{tag}]", self.id), headline, &shown);
    }

    pub fn announce(&self, outgoing: &Profile, incoming: &Profile) {
        let plan = &self.plan;
        let boundary = js::round(plan.placement.boundary);
        self.say("PlacementAnalysis", "", plan.placement.report());
        let mut entering = evidence(incoming);
        entering["introBoundaryMs"] = json!(boundary);
        let guessed = plan.harmony.score >= 0.85 && outgoing.key_confidence < 0.2;
        let certainty =
            if guessed { "structural-hypothesis (low-confidence-measurement)" } else { "confirmed-measurement" };
        self.say(
            "DecisionEvidence",
            "",
            json!({
                "outgoing": evidence(outgoing),
                "incoming": entering,
                "evidence": {
                    "harmonicRelation": plan.harmony.relation.to_string(),
                    "harmonicScore": plan.harmony.score,
                    "harmonicCertaintyType": certainty,
                    "tempoRatio": plan.tempo.map_or("unknown", |tempo| tempo.ratio),
                    "tempoDifference":
                        plan.tempo.map_or_else(|| String::from("unknown"), |tempo| percent(tempo.difference)),
                    "triad": {
                        "musicalCompatibility": plan.score,
                        "decisionReliability": plan.reliability,
                        "decisionStability": plan.stability
                    },
                    "independentSignals": plan.signals,
                    "strongSignals": plan.strong_signals
                }
            }),
        );
        let decision = json!({
            "archetype": plan.archetype.to_string(),
            "confidenceLevel": plan.confidence,
            "reason": plan.reason()
        });
        self.say("Decision", "", json!({"decision": decision}));
        self.say(
            "PLAN_CREATED",
            "",
            json!({
                "archetype": plan.archetype.to_string(),
                "crossfadeDurationMs": plan.duration,
                "entryPointMs": plan.entry,
                "introBoundaryMs": boundary,
                "introHoldMs": plan.hold,
                "effects": plan.effects.report(plan.archetype),
                "fingerprint": plan.fingerprint.to_string()
            }),
        );
    }

    pub fn change(&mut self, plan: Plan, current: Fingerprint) {
        let old = std::mem::replace(&mut self.plan, plan);
        self.changes += 1;
        self.say(
            "PlanChange",
            "",
            json!({
                "reclassificationCount": self.changes,
                "previousFingerprint": old.fingerprint.to_string(),
                "newFingerprint": current.to_string(),
                "previousArchetype": old.archetype.to_string(),
                "newArchetype": plan.archetype.to_string(),
                "previousScores": old.scores(),
                "newScores": plan.scores(),
                "reasonForChange": plan.reason(),
                "resolvedDurationMs": plan.duration
            }),
        );
    }

    pub fn lock(&self) {
        self.say(
            "PLAN_LOCKED",
            "",
            json!({
                "state": "early-frozen",
                "archetype": self.plan.archetype.to_string(),
                "musicalCompatibilityScore": self.plan.score,
                "decisionReliability": self.plan.reliability,
                "decisionStability": self.plan.stability,
                "reclassificationCount": self.changes
            }),
        );
    }

    pub fn begin(&self, reason: &str, matched: bool, skipped: usize, outgoing: &Profile, incoming: &Profile) {
        let plan = &self.plan;
        self.say(
            "TRIGGER_SELECTED",
            &format!(" reason: {reason}"),
            json!({
                "triggerReason": reason,
                "entryPointMs": plan.entry,
                "skippedBytes": skipped * CHANNELS * size_of::<i16>()
            }),
        );
        let effect = plan.effect("asymmetric-bass-swap (70% handover)", "progressive-lpf-sweep", "equal-power-mix");
        let (from, to, length) = (shown_bpm(outgoing), shown_bpm(incoming), js::round(plan.duration));
        self.say(
            "EXECUTION_STARTED",
            &format!(" {from} BPM -> {to} BPM for {length}ms"),
            json!({
                "reason": reason,
                "archetype": plan.archetype.to_string(),
                "strategy": plan.strategy(),
                "effect": effect,
                "echoTail": plan.effects.echo_tail,
                "sidechainPumping": plan.effects.sidechain,
                "spectralTiltSmoothing": plan.effects.tilt,
                "midDucking": format!("{} dB", plan.effects.mid_duck_db),
                "bedPreRoll": if matched && plan.effects.bass_swap { "active (-8 dB)" } else { "symmetric" },
                "tempoDifference":
                    match_tempo(outgoing.bpm(), incoming.bpm()).map(|tempo| percent(tempo.difference)),
                "mainBpm": outgoing.bpm().map(tenths),
                "mainConfidence": hundredths(outgoing.confidence()),
                "nextBpm": incoming.bpm().map(tenths),
                "nextConfidence": hundredths(incoming.confidence()),
                "entryPointMs": plan.entry,
                "introHoldMs": plan.hold,
                "reclassificationCount": self.changes,
                "forced": false
            }),
        );
    }

    pub fn finish(&self, entered: f64) {
        let consumed = js::round(entered / FRAMES_PER_MS);
        self.say(
            "PROMOTED",
            "",
            json!({"consumedMs": consumed, "incomingPushedFrames": entered, "lifecycle": "completed"}),
        );
        self.say(
            "TransitionSummary",
            "",
            json!({
                "finalArchetype": self.first.archetype.to_string(),
                "musicalCompatibilityScore": self.first.score,
                "decisionReliability": self.first.reliability,
                "confidenceLevel": self.first.confidence,
                "crossfadeDurationMs": js::round(self.plan.duration),
                "introHoldMs": self.first.hold,
                "consumedMs": consumed,
                "reclassificationCount": self.changes,
                "audioUnderrun": false
            }),
        );
    }

    pub fn hand_over(&self, reason: &str, matched: bool, waited: f64, outgoing: &Profile, incoming: &Profile) {
        let tempo = match_tempo(outgoing.bpm(), incoming.bpm());
        self.say(
            "Gapless",
            &format!(" {} BPM -> {} BPM", shown_bpm(outgoing), shown_bpm(incoming)),
            json!({
                "tempoDifference": tempo.map(|tempo| js::round(tempo.difference * 1000.0) / 10.0),
                "reason": reason,
                "archetype": self.plan.archetype.to_string(),
                "selectedStrategy": self.plan.strategy(),
                "selectedEffect": self.plan.effect("bass-swap", "dip", "mix"),
                "earlyBeatMatch": matched,
                "mainConfidence": thousandths(outgoing.confidence()),
                "nextConfidence": thousandths(incoming.confidence()),
                "selectionWaitedMs": js::round(waited / FRAMES_PER_MS)
            }),
        );
    }
}
