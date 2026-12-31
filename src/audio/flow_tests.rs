use std::sync::{Arc, Mutex, MutexGuard};

use serde_json::{Value, json};
use sha1::{Digest, Sha1};

use super::ducking::{Config, Ducking, Order};
use super::fade::Fade;
use super::flow::Flow;
use super::mixer::Mixer;
use super::scratch::{Scratch, Style};
use super::tape::{Motion, Tape};
use super::volume::Volume;

fn pcm(spec: &Value) -> Vec<u8> {
    let number = |index: usize| spec[index].as_u64().unwrap_or_default();
    let mut value = number(0) as u32;
    let amplitude = number(2) as i32;
    let mut bytes: Vec<u8> = (0..number(1).div_ceil(2))
        .flat_map(|_| {
            value = value.wrapping_mul(1_103_515_245).wrapping_add(12345);
            ((((((value >> 8) & 0xffff) as i32 - 32768) * amplitude) >> 8) as i16).to_le_bytes()
        })
        .collect();
    bytes.truncate(number(1) as usize);
    bytes
}

fn digest(samples: &[i16]) -> String {
    let bytes: Vec<u8> = samples.iter().flat_map(|sample| sample.to_le_bytes()).collect();
    Sha1::digest(&bytes).iter().take(8).map(|byte| format!("{byte:02x}")).collect()
}

fn create(options: &Value) -> Flow {
    let number = |key: &str| options[key].as_f64();
    let volume = Volume::new(number("volume").unwrap_or(1.0), options["enableAGC"] != false, None, None);
    let mixer = Mixer::new(
        options["maxLayersMix"].as_u64().map(|max| max as usize),
        number("defaultVolume"),
        options["autoCleanup"] != false,
        true,
    );
    Flow::new(volume, Fade::default(), Tape::default(), Scratch::default(), Some(Arc::new(Mutex::new(mixer))))
}

fn change(flow: &mut Flow, op: &Value) {
    let number = |index: usize| op[index].as_f64().unwrap_or_default();
    let text = |index: usize| op[index].as_str().unwrap_or_default();
    match text(0) {
        "fade" => flow.fade.to(number(1), number(2), text(3)),
        "volume" => flow.volume.set(number(1)),
        "tape" => {
            let motion = if text(2) == "start" { Motion::Start } else { Motion::Stop };
            flow.tape.to(number(1), motion, Some(text(3)));
        }
        _ => flow.scratch.start_with(number(1), Style::named(text(2)), number(3)),
    }
}

fn held(flow: &Flow) -> Result<MutexGuard<'_, Mixer>, String> {
    let mixer = flow.mixer.as_ref().ok_or("no mixer")?;
    mixer.lock().map_err(|reason| reason.to_string())
}

#[test]
fn flow_and_mixer_sound_like_the_original() -> Result<(), String> {
    for (number, line) in include_str!("../../tests/flows.jsonl").lines().enumerate() {
        let case: Value = serde_json::from_str(line).map_err(|error| error.to_string())?;
        let mut flow = create(&case["options"]);
        let mut names: Vec<String> = Vec::new();
        for (index, step) in case["steps"].as_array().into_iter().flatten().enumerate() {
            let place = format!("case {number} step {index}");
            let which = |key: &str| {
                let at = step[key].as_u64().unwrap_or_default() as usize;
                names.get(at).cloned().unwrap_or_default()
            };
            if step.get("add").is_some() {
                let id = names.len().to_string();
                let mut mixer = held(&flow)?;
                match mixer.add(id.clone(), step["add"].as_f64(), 0) {
                    Ok(_) => names.push(id),
                    Err(error) => assert_eq!(step["failed"], json!(error), "{place}"),
                }
            } else if step.get("feed").is_some() {
                let id = which("feed");
                let paused = held(&flow)?.feed(&id, &pcm(&step["pcm"]));
                assert_eq!(step["paused"], json!(paused), "{place}");
            } else if step.get("finish").is_some() {
                let id = which("finish");
                held(&flow)?.finish(&id);
            } else if step.get("level").is_some() {
                let id = which("level");
                let volume = step["volume"].as_f64().unwrap_or_default();
                let ok = held(&flow)?.set_volume(&id, volume);
                assert_eq!(step["ok"], json!(ok), "{place}");
            } else if step.get("remove").is_some() {
                let id = which("remove");
                let ok = held(&flow)?.remove(&id, "REMOVED");
                assert_eq!(step["ok"], json!(ok), "{place}");
            } else if let Some(op) = step.get("op") {
                change(&mut flow, op);
            } else if step.get("main").is_some() {
                let out = flow.process(&pcm(&step["main"]));
                assert_eq!(step["out"], json!(digest(&out)), "{place}");
            } else {
                let out = flow.flush();
                assert_eq!(step["flush"], json!(digest(&out)), "{place}");
            }
            let ended: Vec<Value> = held(&flow)?
                .take_ended()
                .iter()
                .map(|ended| json!([ended.id.parse::<usize>().unwrap_or_default(), ended.reason]))
                .collect();
            assert_eq!(step["ended"], Value::from(ended), "{place}");
        }
    }
    Ok(())
}

fn config(value: &Value) -> Config {
    Config {
        enabled: value["enabled"] == true,
        target_volume: value["targetVolume"].as_f64().unwrap_or_default(),
        duration: value["duration"].as_f64().unwrap_or_default(),
        curve: value["curve"].as_str().unwrap_or_default().to_owned(),
    }
}

fn check(expected: &Value, orders: &[Order], place: &str) {
    let expected = expected.as_array().cloned().unwrap_or_default();
    assert_eq!(expected.len(), orders.len(), "{place}: {expected:?} {orders:?}");
    for (expected, order) in expected.iter().zip(orders) {
        assert_eq!(expected[0].as_f64(), Some(order.volume), "{place}");
        assert_eq!(expected[1].as_f64(), Some(order.duration), "{place}");
        assert_eq!(expected[2], json!(order.curve), "{place}");
    }
}

#[test]
fn ducking_orders_the_same_fades() -> Result<(), String> {
    for (number, line) in include_str!("../../tests/ducks.jsonl").lines().enumerate() {
        let case: Value = serde_json::from_str(line).map_err(|error| error.to_string())?;
        let mut ducking = Ducking::new(config(&case["options"]));
        for (index, step) in case["steps"].as_array().into_iter().flatten().enumerate() {
            let place = format!("case {number} step {index}");
            let now = step["now"].as_i64().unwrap_or_default();
            let mut expired = Vec::new();
            while let Some(until) = ducking.deadline().filter(|until| *until <= now) {
                expired.extend(ducking.expire(until));
            }
            check(&step["expired"], &expired, &place);
            let mut orders = Vec::new();
            if let Some(hear) = step.get("hear") {
                let level = hear[1].as_i64().unwrap_or_default() as i16;
                orders.extend(ducking.hear(hear[0].as_u64().unwrap_or_default() as u32, &[level; 32], now));
            } else if let Some(ssrc) = step.get("leave") {
                orders.extend(ducking.leave(ssrc.as_u64().unwrap_or_default() as u32));
            } else if let Some(update) = step.get("update") {
                orders.extend(ducking.update(config(update)));
            } else if step.get("detach").is_some() {
                orders.extend(ducking.detach());
            }
            check(&step["orders"], &orders, &place);
            assert_eq!(step["volume"].as_f64(), Some(ducking.volume(0.7)), "{place}");
        }
    }
    Ok(())
}
