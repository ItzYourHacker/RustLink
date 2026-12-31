use std::sync::Arc;

use serde_json::Value;

use super::analyzer::{Key, Profile, Tempo};
use super::blend::Blend;
use super::plan::{Archetype, Curve, Effects, Intro, Plan, relate};
use super::{Crossfade, FRAME, Incoming, Stage};
use crate::audio::RATE;
use crate::audio::input::pipe;
use crate::js;

const EVERY: usize = 1999;

type Tested = Result<(), Box<dyn std::error::Error>>;

fn cases(kind: &str) -> Vec<Value> {
    let lines = include_str!("../../../tests/crossfade.jsonl").lines();
    lines.filter_map(|line| serde_json::from_str(line).ok()).filter(|case: &Value| case["kind"] == kind).collect()
}

fn number(value: &Value) -> f64 {
    value.as_f64().unwrap_or_default()
}

fn yes(value: &Value) -> bool {
    value.as_bool().unwrap_or_default()
}

fn triangle(phase: i64) -> i64 {
    let rate = i64::from(RATE);
    (2 * (phase % rate) - rate).abs() - rate / 2
}

fn song(spec: &Value) -> Vec<i16> {
    let part = |index: usize| spec[index].as_i64().unwrap_or_default();
    let (frames, silence, fade) = (part(0) * 48, part(6) * 48, part(7) * 48);
    let beat = i64::from(RATE) * 60 / part(1);
    let notes = [0, 4, 7].map(|step| js::round(261.63 * 2_f64.powf((part(2) + step) as f64 / 12.0)) as i64);
    let mut noise = part(8) as u32;
    let mut pcm = vec![0; frames as usize * 2];
    for (frame, pair) in (0..frames).zip(pcm.as_chunks_mut::<2>().0).skip(silence as usize) {
        let time = frame - silence;
        let place = time % beat;
        let thump = if place < 4800 { triangle(place * 60) * (4800 - place) / 4800 } else { 0 };
        noise = noise.wrapping_mul(1_103_515_245).wrapping_add(12345);
        let hiss = if place % (beat / 2) < 1200 { i64::from((noise >> 8) & 0xffff) - 32768 } else { 0 };
        let chord: i64 = notes.iter().map(|note| triangle(time * note)).sum();
        let left = frames - frame;
        let level = if fade > 0 && left < fade { left as f64 / fade as f64 } else { 1.0 };
        let mixed = (chord / 3 * part(3) + thump * part(4) + hiss * part(5)) >> 8;
        pair[0] = (mixed as f64 * level).trunc().clamp(-32768.0, 32767.0) as i16;
        pair[1] = ((mixed * 3) as f64 * level / 4.0).trunc().clamp(-32768.0, 32767.0) as i16;
    }
    pcm
}

fn sounds_like(heard: &[i16], expected: &Value) -> bool {
    let picked = expected[1].as_array().into_iter().flatten().map(number);
    heard.len() as f64 == number(&expected[0])
        && heard.iter().step_by(EVERY).zip(picked).all(|(sample, picked)| (f64::from(*sample) - picked).abs() <= 1.0)
}

fn summary(plan: &Plan) -> Value {
    serde_json::json!([plan.archetype.to_string(), plan.duration, plan.entry, plan.score, plan.reliability])
}

fn same_numbers(left: &Value, right: &Value) -> bool {
    let (Some(left), Some(right)) = (left.as_array(), right.as_array()) else { return false };
    left.len() == right.len()
        && left.iter().zip(right).all(|(left, right)| match (left.as_f64(), right.as_f64()) {
            (Some(left), Some(right)) => (left - right).abs() <= 1e-9 * right.abs().max(1.0),
            _ => left == right,
        })
}

fn curve(name: &Value) -> Curve {
    match name.as_str() {
        Some("linear") => Curve::Linear,
        Some("s-curve") => Curve::Steep,
        Some("exponential") => Curve::Exponential,
        _ => Curve::Sinusoidal,
    }
}

fn effects(list: &Value) -> Effects {
    Effects {
        bass_swap: yes(&list[0]),
        sidechain: yes(&list[1]),
        echo_tail: yes(&list[2]),
        tilt: yes(&list[3]),
        mid_duck_db: number(&list[4]),
        high_pass: yes(&list[5]),
        tape_stop: yes(&list[6]),
        washout: yes(&list[7]),
        stereo_morph: yes(&list[8]),
        lift: yes(&list[9]),
        drop: yes(&list[10]),
        multi_band: yes(&list[12]),
        curve: curve(&list[11]),
    }
}

fn profile(list: &Value) -> Profile {
    let part = |index: usize| number(&list[index]);
    let tempo = list[0].as_f64().map(|bpm| Tempo { bpm, confidence: part(1), phase: 0.0 });
    Profile {
        tempo,
        energy: part(2),
        fading_out: part(3),
        impact: 0.0,
        low: part(4),
        high: list[10].as_f64().unwrap_or(0.03),
        duration: part(5),
        vocals: part(6),
        loudness: -14.0,
        key: list[7].as_str().and_then(Key::on_wheel),
        key_confidence: part(8),
        brightness: part(9),
    }
}

fn planned(case: &Value) -> Plan {
    let intro = case["intro"].as_array().map(|intro| Intro {
        silence_end: number(&intro[0]),
        first_beat: number(&intro[1]),
        vocal_entry: number(&intro[2]),
        is_structured: intro.get(3).is_some_and(yes),
    });
    let (outgoing, incoming) = (profile(&case["outgoing"]), profile(&case["incoming"]));
    relate(&outgoing, &incoming, intro.as_ref(), case["available"].as_f64())
}

fn same(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Object(left), Value::Object(right)) => {
            left.len() == right.len()
                && left.iter().all(|(name, value)| right.get(name).is_some_and(|other| same(value, other)))
        }
        (Value::Array(left), Value::Array(right)) => {
            left.len() == right.len() && left.iter().zip(right).all(|(left, right)| same(left, right))
        }
        (Value::Number(_), Value::Number(_)) => {
            (number(left) - number(right)).abs() <= 1e-9 * number(right).abs().max(1.0)
        }
        _ => left == right,
    }
}

#[test]
fn reports_match_the_original() {
    let cases = cases("reports");
    assert_eq!(cases.len(), 60);
    for case in &cases {
        let plan = planned(case);
        let placement = plan.placement.report();
        assert!(same(&placement, &case["placement"]), "{placement} instead of {}", case["placement"]);
        let effects = plan.effects.report(plan.archetype);
        assert!(same(&effects, &case["effects"]), "{effects} instead of {}", case["effects"]);
        let judged = serde_json::json!([
            plan.confidence,
            plan.reason(),
            plan.signals,
            plan.strong_signals,
            plan.hold,
            plan.fingerprint.to_string(),
            plan.harmony.relation.to_string(),
            plan.tempo.map_or("unknown", |tempo| tempo.ratio)
        ]);
        assert!(same(&judged, &case["judged"]), "{judged} instead of {}", case["judged"]);
    }
}

#[test]
fn plans_match_the_original() {
    let cases = cases("plans");
    assert_eq!(cases.len(), 400);
    for case in &cases {
        let plan = planned(case);
        assert!(same_numbers(&summary(&plan), &case["plan"]), "{} for {case}", summary(&plan));
        assert_eq!(format!("{:?}", plan.effects), format!("{:?}", effects(&case["effects"])), "{case}");
    }
}

#[test]
fn mixes_sound_like_the_original() {
    let base = relate(&profile(&Value::Null), &profile(&Value::Null), None, None);
    let songs = [[1500, 120, 0, 90, 200, 40, 0, 0, 7], [1500, 96, 5, 120, 160, 60, 0, 0, 9]];
    let [outgoing, incoming] = songs.map(|spec| song(&serde_json::json!(spec)));
    for case in cases("mixes") {
        let archetype = match (yes(&case["dips"]), yes(&case["cut"])) {
            (true, _) => Archetype::FilterSweepDip,
            (_, true) => Archetype::HardCut,
            _ => Archetype::NaturalDecay,
        };
        let plan = Plan { archetype, duration: number(&case["duration"]), effects: effects(&case["effects"]), ..base };
        let mut blend = Blend::new(&plan, yes(&case["matched"]), number(&case["gain"]));
        let mut mixed = outgoing.clone();
        for (old, new) in mixed.chunks_mut(FRAME).zip(incoming.chunks(FRAME)) {
            blend.mix(old, new);
        }
        assert!(sounds_like(&mixed, &case["heard"]), "{}", case["effects"]);
    }
}

fn details(profile: &Profile) -> Value {
    serde_json::json!([
        profile.bpm(),
        profile.confidence(),
        profile.tempo.map_or(0.0, |tempo| tempo.phase),
        profile.energy,
        profile.fading_out,
        profile.impact,
        profile.low,
        profile.duration,
        profile.vocals,
        profile.loudness,
        profile.key.map(|key| key.to_string()),
        profile.key_confidence,
        profile.brightness
    ])
}

#[tokio::test]
async fn whole_transitions_match_the_original() -> Tested {
    for case in cases("fades") {
        let (outgoing, incoming) = (song(&case["from"]), song(&case["to"]));
        let (_, feed) = pipe(tokio::runtime::Handle::current());
        let buffered = Arc::new(Incoming::new(incoming.len() + 1, feed.control()));
        buffered.push(&incoming);
        buffered.end();
        let mut crossfade = Crossfade::default();
        crossfade.prepare(buffered, 9);
        let start = number(&case["startAt"]) as usize * 96;
        let mut heard = Vec::new();
        let mut completed = Value::Null;
        for (index, chunk) in outgoing.chunks(FRAME).enumerate() {
            if index * FRAME == start {
                let next = crossfade.next.as_ref().map(|next| next.source.incoming.profile()).ok_or("nothing next")?;
                let profiles = [details(&crossfade.outgoing()), details(&next)];
                for (profile, expected) in profiles.iter().zip(case["profiles"].as_array().into_iter().flatten()) {
                    assert!(same_numbers(profile, expected), "{profile} instead of {expected}");
                }
                assert!(crossfade.start(case["remaining"].as_f64()));
                let Stage::Armed(armed) = &crossfade.stage else { return Err("not armed".into()) };
                assert!(
                    same_numbers(&summary(&armed.transition.plan), &case["plan"]),
                    "{} for {case}",
                    summary(&armed.transition.plan)
                );
            }
            let mut chunk = chunk.to_vec();
            crossfade.process(&mut chunk);
            heard.append(&mut chunk);
            if let Some((token, consumed)) = crossfade.take_completed() {
                assert_eq!(token, 9);
                completed = serde_json::json!([index + 1, consumed]);
                break;
            }
        }
        assert!(same_numbers(&completed, &case["completed"]), "{completed} instead of {}", case["completed"]);
        assert!(sounds_like(&heard, &case["heard"]), "sound of {}", case["plan"]);
    }
    Ok(())
}

#[tokio::test]
async fn the_next_song_follows_when_the_current_one_runs_out() {
    let (_, feed) = pipe(tokio::runtime::Handle::current());
    let next = Arc::new(Incoming::new(FRAME * 4, feed.control()));
    next.push(&[7; FRAME * 2]);
    next.end();
    let mut crossfade = Crossfade::default();
    assert!(matches!(crossfade.pump(), super::Pumped::Finished));
    crossfade.prepare(next, 1);
    for _ in 0..2 {
        assert!(matches!(crossfade.pump(), super::Pumped::Audio(samples) if samples == [7; FRAME]));
    }
    assert_eq!(crossfade.take_completed(), Some((1, 0.0)));
    assert!(crossfade.is_bridging());
    assert!(matches!(crossfade.pump(), super::Pumped::Finished));
}
