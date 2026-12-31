use serde_json::Value;

use super::demux::{Flv, Packet, WebmOpus};

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn bytes(text: &str) -> Vec<u8> {
    let digits: Vec<u8> = text.chars().filter_map(|c| c.to_digit(16)).map(|digit| digit as u8).collect();
    digits.as_chunks::<2>().0.iter().map(|pair| pair.iter().fold(0, |value, digit| (value << 4) | digit)).collect()
}

#[test]
fn demuxers_split_streams_like_the_original() -> Result<(), String> {
    for (number, line) in include_str!("../../tests/demux.jsonl").lines().enumerate() {
        let case: Value = serde_json::from_str(line).map_err(|error| error.to_string())?;
        let mut flv = Flv::default();
        let mut webm = WebmOpus::new(case["ring"].as_u64().unwrap_or_default() as usize);
        for (at, step) in case["steps"].as_array().into_iter().flatten().enumerate() {
            let chunk = bytes(step["in"].as_str().unwrap_or_default());
            let mut out = Vec::new();
            let mut error = None;
            if case["kind"] == "flv" {
                let mut audio = Vec::new();
                error = flv.push(&chunk, &mut audio).err();
                out.extend(audio.iter().map(|body| serde_json::json!(["audio", hex(body)])));
            } else {
                let mut packets = Vec::new();
                webm.push(&chunk, &mut packets);
                out.extend(packets.iter().map(|packet| match packet {
                    Packet::Head(body) => serde_json::json!(["head", hex(body)]),
                    Packet::Audio(body) => serde_json::json!(["audio", hex(body)]),
                }));
            }
            assert_eq!(Value::Array(out), step["out"], "case {number} step {at}");
            assert_eq!(error, step["error"].as_str(), "case {number} step {at}");
        }
    }
    Ok(())
}
