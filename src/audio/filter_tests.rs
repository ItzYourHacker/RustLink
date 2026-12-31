use serde_json::Value;
use sha1::{Digest, Sha1};

use super::filters::Filters;

const AUDIO_LOST_BY_THE_ORIGINAL: [usize; 4] = [182, 183, 186, 284];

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

fn first_difference(number: usize, case: &Value) -> Option<String> {
    let mut filters = Filters::default();
    for (index, step) in case["steps"].as_array().into_iter().flatten().enumerate() {
        if let Some(settings) = step.get("update") {
            filters.update(settings);
            continue;
        }
        if step.get("reset").is_some() {
            filters.reset();
            continue;
        }
        let samples = if step.get("flush").is_some() {
            filters.flush()
        } else {
            let mut samples = pcm(step);
            filters.process(&mut samples);
            samples
        };
        let expected = &step["seen"];
        let length = expected[0].as_u64().unwrap_or_default() as usize;
        let same_rate = (filters.rate() - expected[2].as_f64().unwrap_or_default()).abs() < 1e-9;
        if samples.len() != length || expected[1] != digest(&samples) || !same_rate {
            let used: Vec<&Value> =
                case["steps"].as_array()?.iter().take(index).filter_map(|s| s.get("update")).collect();
            return Some(format!("case {number} step {index} length {} of {length} after {used:?}", samples.len()));
        }
    }
    None
}

#[test]
fn filters_sound_like_the_original() -> Result<(), String> {
    let mut different = Vec::new();
    for (number, line) in include_str!("../../tests/filters.jsonl").lines().enumerate() {
        let case: Value = serde_json::from_str(line).map_err(|error| error.to_string())?;
        different.extend(first_difference(number, &case).map(|difference| (number, difference)));
    }
    let numbers: Vec<usize> = different.iter().map(|(number, _)| *number).collect();
    let unexpected = different.iter().find(|(number, _)| !AUDIO_LOST_BY_THE_ORIGINAL.contains(number));
    assert_eq!(numbers, AUDIO_LOST_BY_THE_ORIGINAL, "{unexpected:?}");
    Ok(())
}

#[test]
fn speed_does_not_depend_on_the_size_of_the_pieces() {
    let step = serde_json::json!({"pcm": [7, 480_000, 90]});
    let samples = pcm(&step);
    for size in [1024, 1920, 9600, 96_000] {
        let mut filters = Filters::default();
        filters.update(&serde_json::json!({"timescale": {"speed": 2}}));
        let mut length = 0;
        for piece in samples.chunks(size) {
            let mut piece = piece.to_vec();
            filters.process(&mut piece);
            length += piece.len();
        }
        length += filters.flush().len();
        assert!((232_000..=248_000).contains(&length), "{length} samples from pieces of {size}");
    }
}
