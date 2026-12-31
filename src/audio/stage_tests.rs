use serde_json::Value;
use sha1::{Digest, Sha1};

use super::fade::Fade;
use super::scratch::{Scratch, Style};
use super::silence::SilenceDetector;
use super::tape::{Motion, Tape};
use super::volume::Volume;

fn pcm(step: &Value) -> Vec<i16> {
    let number = |index: usize| step["pcm"][index].as_u64().unwrap_or_default();
    let mut value = number(0) as u32;
    let amplitude = number(2) as i32;
    (0..number(1))
        .map(|_| {
            value = value.wrapping_mul(1_103_515_245).wrapping_add(12345);
            (((((value >> 8) & 0xffff) as i32 - 32768) * amplitude) >> 8) as i16
        })
        .collect()
}

fn digest(samples: &[i16]) -> String {
    let bytes: Vec<u8> = samples.iter().flat_map(|sample| sample.to_le_bytes()).collect();
    Sha1::digest(&bytes).iter().take(8).map(|byte| format!("{byte:02x}")).collect()
}

enum Stage {
    Fade(Fade),
    Silence(SilenceDetector),
    Volume(Box<Volume>),
    Scratch(Box<Scratch>),
    Tape(Box<Tape>),
}

fn create(kind: &str, options: &Value) -> Stage {
    match kind {
        "fade" => {
            let mut fade = Fade::default();
            fade.set(options["volume"].as_f64().unwrap_or(1.0));
            Stage::Fade(fade)
        }
        "silence" => Stage::Silence(SilenceDetector::new(options["thresholdDb"].as_f64())),
        "volume" => Stage::Volume(Box::new(Volume::new(
            options["volume"].as_f64().unwrap_or(1.0),
            options["enableAGC"].as_bool().unwrap_or(true),
            options["lookaheadMs"].as_f64(),
            options["gateThresholdLUFS"].as_f64(),
        ))),
        "scratch" => Stage::Scratch(Box::default()),
        _ => Stage::Tape(Box::default()),
    }
}

fn apply(stage: &mut Stage, op: &Value) {
    let number = |index: usize| op[index].as_f64().unwrap_or_default();
    let text = |index: usize| op[index].as_str().unwrap_or_default();
    match stage {
        Stage::Fade(fade) if text(0) == "set" => fade.set(number(1)),
        Stage::Fade(fade) => fade.to(number(1), number(2), text(3)),
        Stage::Volume(volume) if text(0) == "set" => volume.set(number(1)),
        Stage::Volume(volume) => volume.normalize(op[1] == true),
        Stage::Scratch(scratch) => scratch.start_with(number(1), Style::named(text(2)), number(3)),
        Stage::Tape(tape) => {
            let motion = if text(2) == "start" { Motion::Start } else { Motion::Stop };
            tape.to(number(1), motion, Some(text(3)));
        }
        Stage::Silence(_) => {}
    }
}

#[test]
fn stages_sound_like_the_original() -> Result<(), String> {
    for (number, line) in include_str!("../../tests/stages.jsonl").lines().enumerate() {
        let case: Value = serde_json::from_str(line).map_err(|error| error.to_string())?;
        let kind = case["kind"].as_str().unwrap_or_default();
        let mut stage = create(kind, &case["options"]);
        for (index, step) in case["steps"].as_array().into_iter().flatten().enumerate() {
            if let Some(op) = step.get("op") {
                apply(&mut stage, op);
                continue;
            }
            let mut samples = pcm(step);
            let state = match &mut stage {
                Stage::Fade(fade) => {
                    fade.process(&mut samples);
                    vec![]
                }
                Stage::Silence(silence) => {
                    silence.listen(&samples);
                    vec![silence.is_silent().into(), silence.level().into()]
                }
                Stage::Volume(volume) => {
                    volume.process(&mut samples);
                    vec![]
                }
                Stage::Scratch(scratch) => {
                    scratch.process(&mut samples);
                    vec![scratch.rate().into(), scratch.is_active().into(), scratch.take_completed().into()]
                }
                Stage::Tape(tape) => {
                    tape.process(&mut samples);
                    vec![tape.rate().into(), tape.is_active().into(), tape.take_completed().into()]
                }
            };
            let expected = step["seen"].as_array().cloned().unwrap_or_default();
            let mut seen = vec![Value::from(digest(&samples))];
            seen.extend(state);
            assert_eq!(seen.len(), expected.len(), "case {number} {kind} step {index}");
            for (seen, expected) in seen.iter().zip(&expected) {
                let close = match (seen.as_f64(), expected.as_f64()) {
                    (Some(seen), Some(expected)) => (seen - expected).abs() < 1e-9,
                    _ => seen == expected,
                };
                assert!(close, "case {number} {kind} step {index}: {seen} != {expected}");
            }
        }
    }
    Ok(())
}
