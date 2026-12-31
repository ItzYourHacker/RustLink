use std::sync::{Arc, Mutex, PoisonError};

use rand::Rng;
use serde_json::{Value, json};

use super::{Player, State, Track};
use crate::audio::decode::Window;
use crate::audio::mixer::Mixer;
use crate::audio::resource::{Raw, SharedMixer, play_layer};
use crate::js;
use crate::log;
use crate::plugins::sound::Sound;
use crate::track::number;

const DEFAULT_LAYERS: u64 = 5;
const DEFAULT_VOLUME: f64 = 0.8;

pub struct Mix {
    id: String,
    track: Value,
}

fn with<R>(mixer: &SharedMixer, act: impl FnOnce(&mut Mixer) -> R) -> R {
    act(&mut mixer.lock().unwrap_or_else(PoisonError::into_inner))
}

fn new_id() -> String {
    format!("{:016x}", rand::rng().random::<u64>())
}

impl Player {
    pub async fn add_mix(&self, track: Track, volume: Option<f64>) -> Result<Value, String> {
        log!("debug", "Player", "[Action: addMix] Method invoked for guild {}", self.guild);
        let (mixer, volume, quality) = self.run(|state| {
            if !state.is_playing() {
                return Err(String::from("Cannot add mix without an active stream"));
            }
            let limit = js::at(state.setting("playback.mix"), "maxLayersMix").as_u64().unwrap_or(DEFAULT_LAYERS);
            let mixer = state.mixer();
            if with(&mixer, |mixer| mixer.layers().count() as u64 >= limit) {
                return Err(format!("Maximum number of mix layers({limit}) reached"));
            }
            let otherwise = js::at(state.setting("playback.mix"), "defaultVolume").as_f64().unwrap_or(DEFAULT_VOLUME);
            Ok((mixer, volume.unwrap_or(otherwise), state.quality()))
        })?;
        let data = self.find_stream(&track.info, false).await.map_err(|failure| failure.message)?;
        if !js::truthy(js::at(&data, "url")) {
            return Err(String::from("Failed to get stream URL for mix track"));
        }
        let stream = self.load(&track.info, &data, None).await.map_err(|failure| failure.message)?;
        let known = js::at(&data, "format").as_str().filter(|format| !format.is_empty()).unwrap_or("unknown");
        let kind = stream.kind.filter(|kind| !kind.is_empty()).unwrap_or_else(|| known.to_owned());
        let id = new_id();
        self.run(|state| {
            if !state.mixer.as_ref().is_some_and(|current| Arc::ptr_eq(current, &mixer)) {
                return Err(String::from("Cannot add mix without an active stream"));
            }
            let layer = with(&mixer, |mixer| mixer.add(id.clone(), Some(volume), js::now_ms()))?;
            state.mixes.push(Mix { id: id.clone(), track: track.json.clone() });
            state.emit("MixStartedEvent", json!({"mixId": id, "track": track.json, "volume": number(layer)}));
            Ok::<_, String>(())
        })?;
        let raw = Raw {
            sound: Sound::open(&self.app),
            feed: stream.feed,
            kind,
            quality,
            window: Window::default(),
            volume,
            normalize: true,
            filters: Value::Null,
        };
        play_layer(raw, &mixer, &id)?;
        Ok(json!({"id": id, "track": track.json, "volume": number(volume)}))
    }
}

impl State {
    fn mixer(&mut self) -> SharedMixer {
        if let Some(mixer) = &self.mixer {
            return Arc::clone(mixer);
        }
        let config = self.setting("playback.mix");
        let mixer = Mixer::new(
            js::at(config, "maxLayersMix").as_u64().and_then(|layers| usize::try_from(layers).ok()),
            js::at(config, "defaultVolume").as_f64(),
            js::at(config, "autoCleanup") != &Value::Bool(false),
            js::at(config, "enabled") != &Value::Bool(false),
        );
        let mixer = Arc::new(Mutex::new(mixer));
        self.mixer = Some(Arc::clone(&mixer));
        mixer
    }

    pub(super) fn shared_mixer(&mut self) -> Option<SharedMixer> {
        (self.setting("playback.mix.enabled") != &Value::Bool(false)).then(|| self.mixer())
    }

    pub fn announce_ended_mixes(&mut self) {
        let Some(mixer) = &self.mixer else { return };
        for ended in with(mixer, Mixer::take_ended) {
            self.mixes.retain(|mix| mix.id != ended.id);
            self.emit("MixEndedEvent", json!({"mixId": ended.id, "reason": ended.reason}));
        }
    }

    pub(super) fn clear_finished_mixes(&mut self) {
        if let Some(mixer) = &self.mixer {
            with(mixer, |mixer| if mixer.auto_cleanup { mixer.clear("MAIN_ENDED") } else { 0 });
        }
        self.announce_ended_mixes();
    }

    pub(super) fn close_mixer(&mut self) {
        if let Some(mixer) = &self.mixer {
            with(mixer, |mixer| mixer.clear("DESTROYED"));
        }
        self.announce_ended_mixes();
        self.mixer = None;
    }

    pub fn remove_mix(&mut self, id: &str) -> bool {
        log!("debug", "Player", "[Action: removeMix] Method invoked for guild {} mixId={id}", self.guild);
        let removed = self.mixer.as_ref().is_some_and(|mixer| with(mixer, |mixer| mixer.remove(id, "REMOVED")));
        self.announce_ended_mixes();
        removed
    }

    pub fn update_mix(&mut self, id: &str, volume: f64) -> bool {
        log!(
            "debug",
            "Player",
            "[Action: updateMix] Method invoked for guild {} mixId={id} volume={}",
            self.guild,
            js::number_to_string(volume)
        );
        self.mixer.as_ref().is_some_and(|mixer| with(mixer, |mixer| mixer.set_volume(id, volume)))
    }

    pub fn mixes(&self) -> Vec<Value> {
        log!("debug", "Player", "[Action: getMixes] Method invoked for guild {}", self.guild);
        let Some(mixer) = &self.mixer else { return Vec::new() };
        with(mixer, |mixer| {
            let shown = |(id, layer): (&String, &crate::audio::mixer::Layer)| {
                json!({
                    "id": id,
                    "track": self.mixes.iter().find(|mix| mix.id == *id).map(|mix| &mix.track),
                    "volume": number(layer.volume),
                    "position": layer.position,
                    "startTime": layer.start_time
                })
            };
            mixer.layers().map(shown).collect()
        })
    }
}
