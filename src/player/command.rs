use std::sync::Arc;

use serde_json::{Value, json};

use super::playback::Sought;
use super::{Play, Player, State, Track, VoiceUpdate};
use crate::js;

const TRACK_FIELDS: [&str; 6] = ["encoded", "info", "pluginInfo", "endTime", "userData", "audioTrackId"];

pub fn voice_update(voice: &Value) -> Option<VoiceUpdate> {
    let filled = |name: &str| js::at(voice, name).as_str().filter(|text| !text.is_empty()).map(str::to_owned);
    Some(VoiceUpdate {
        session: filled("sessionId")?,
        token: filled("token")?,
        endpoint: filled("endpoint")?,
        channel: js::at(voice, "channelId").as_str().map(str::to_owned),
    })
}

fn with_defaults(payload: &Value) -> Value {
    let mut filled = json!({"pluginInfo": {}, "endTime": 0, "userData": {}});
    for (name, value) in payload.as_object().into_iter().flatten().filter(|(_, value)| !value.is_null()) {
        filled[name] = value.clone();
    }
    filled
}

fn track_in(payload: &Value) -> Track {
    let kept = TRACK_FIELDS.iter().filter_map(|name| Some(((*name).to_owned(), payload.get(*name)?.clone())));
    Track::new(Value::Object(kept.collect()))
}

impl Player {
    pub async fn command(self: &Arc<Self>, name: &str, args: &Value) -> Option<Value> {
        let first = js::at(args, "0");
        let flag = js::truthy(first);
        let done = match name {
            "play" => self.play(Play {
                track: track_in(&with_defaults(first)),
                no_replace: js::at(first, "noReplace") == true,
                start: js::at(first, "startTime").as_f64(),
            }),
            "preload" => self.preload(track_in(first)).await,
            "seek" => self.seek(first.as_f64(), args.get(1).map(Value::as_f64), false).await == Sought::Done,
            "addMix" => {
                let added = self.add_mix(Track::new(first.clone()), js::at(args, "1").as_f64()).await;
                return Some(added.unwrap_or_else(|reason| json!({"error": reason})));
            }
            _ => return self.run(|state| state.command(name, first, js::at(args, "1"), flag)),
        };
        Some(done.into())
    }
}

impl State {
    fn command(&mut self, name: &str, first: &Value, second: &Value, flag: bool) -> Option<Value> {
        let text = first.as_str().unwrap_or_default();
        let done = match name {
            "clearNextTrack" => self.clear_next(),
            "stop" => self.stop(),
            "pause" => self.pause(flag),
            "volume" => self.set_volume(first.as_f64().unwrap_or_default()),
            "setFilters" => self.set_filters(first),
            "removeMix" => self.remove_mix(text),
            "updateMix" => self.update_mix(text, second.as_f64().unwrap_or(1.0)),
            "toJSON" => return Some(self.json()),
            "getMixes" => return Some(self.mixes().into()),
            "getSponsorBlock" => return Some(self.sponsor()),
            _ => {
                match name {
                    "setFading" => self.set_fading(first.clone()),
                    "setCrossfade" => self.set_crossfade(first.clone()),
                    "setLoudnessNormalizer" => self.set_normalizer(flag),
                    "setDucking" => self.set_ducking(flag),
                    "updateVoice" => self.update_voice(voice_update(first)?),
                    "subscribeLyrics" => self.subscribe_lyrics(flag),
                    "unsubscribeLyrics" => self.unsubscribe_lyrics(),
                    "updateSponsorBlock" => self.update_sponsor(first),
                    "setSponsorBlockSegments" => self.set_segments(first.as_array().cloned().unwrap_or_default()),
                    "clearSponsorBlock" => self.clear_sponsor(),
                    "forceUpdate" => {
                        self.send_update();
                        return Some(json!({"updated": true}));
                    }
                    _ => return None,
                }
                return Some(Value::Null);
            }
        };
        Some(done.into())
    }
}
