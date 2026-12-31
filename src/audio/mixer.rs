use std::collections::VecDeque;

use indexmap::IndexMap;
use tokio_util::sync::DropGuard;

const CAPACITY: usize = 1024 * 1024;
const FRAME_BYTES: usize = 3840;

#[derive(Debug, PartialEq)]
pub struct Ended {
    pub id: String,
    pub reason: &'static str,
}

#[derive(Default)]
pub struct Layer {
    pub volume: f64,
    pub position: u64,
    pub start_time: i64,
    pub paused: bool,
    finished: bool,
    queue: VecDeque<u8>,
    pending: Vec<u8>,
    input: Option<DropGuard>,
}

impl Layer {
    fn take(&mut self, size: usize) -> Vec<i16> {
        let mut bytes = self.queue.drain(..size);
        std::iter::from_fn(|| Some(i16::from_le_bytes([bytes.next()?, bytes.next()?]))).collect()
    }
}

pub struct Chunk {
    pub samples: Vec<i16>,
    pub volume: f64,
}

pub struct Read {
    pub chunks: Vec<Chunk>,
    pub resumed: Vec<String>,
}

pub struct Mixer {
    pub enabled: bool,
    pub auto_cleanup: bool,
    max_layers: usize,
    default_volume: f64,
    layers: IndexMap<String, Layer>,
    ended: Vec<Ended>,
}

impl Mixer {
    pub fn new(max_layers: Option<usize>, default_volume: Option<f64>, auto_cleanup: bool, enabled: bool) -> Self {
        Self {
            enabled,
            auto_cleanup,
            max_layers: max_layers.filter(|max| *max != 0).unwrap_or(5),
            default_volume: default_volume.filter(|volume| *volume != 0.0 && !volume.is_nan()).unwrap_or(0.8),
            layers: IndexMap::new(),
            ended: Vec::new(),
        }
    }

    pub fn add(&mut self, id: String, volume: Option<f64>, start_time: i64) -> Result<f64, String> {
        if self.layers.len() >= self.max_layers {
            return Err(format!("Maximum mix layers ({}) reached", self.max_layers));
        }
        let volume = volume.unwrap_or(self.default_volume).clamp(0.0, 1.0);
        self.layers.insert(id, Layer { volume, start_time, ..Layer::default() });
        Ok(volume)
    }

    pub fn feed(&mut self, id: &str, chunk: &[u8]) -> bool {
        let Some(layer) = self.layers.get_mut(id) else { return false };
        let pause = layer.queue.len() as f64 > CAPACITY as f64 * 0.8;
        layer.paused |= pause;
        let mut data = std::mem::take(&mut layer.pending);
        data.extend_from_slice(chunk);
        layer.pending = data.split_off(data.len() - data.len() % 4);
        data.truncate(CAPACITY);
        layer.queue.extend(data);
        let excess = layer.queue.len().saturating_sub(CAPACITY);
        layer.queue.drain(..excess);
        pause
    }

    pub fn stop_with(&mut self, id: &str, input: DropGuard) {
        if let Some(layer) = self.layers.get_mut(id) {
            layer.input = Some(input);
        }
    }

    pub fn finish(&mut self, id: &str) {
        if let Some(layer) = self.layers.get_mut(id) {
            layer.finished = true;
        }
    }

    pub fn read(&mut self, size: usize) -> Read {
        let size = size - size % 4;
        let mut read = Read { chunks: Vec::new(), resumed: Vec::new() };
        let mut done = Vec::new();
        for (id, layer) in &mut self.layers {
            if layer.queue.len() < size {
                if layer.finished && layer.queue.is_empty() && self.auto_cleanup {
                    done.push(id.clone());
                }
                continue;
            }
            if size == 0 || layer.queue.is_empty() {
                continue;
            }
            read.chunks.push(Chunk { samples: layer.take(size), volume: layer.volume });
            layer.position += size as u64;
            if layer.paused && (layer.queue.len() as f64) < CAPACITY as f64 * 0.5 {
                layer.paused = false;
                read.resumed.push(id.clone());
            }
        }
        for id in done {
            self.remove(&id, "FINISHED");
        }
        read
    }

    pub fn mix(&self, samples: &mut [i16], chunks: &[Chunk]) {
        if chunks.is_empty() || !self.enabled {
            return;
        }
        for (index, sample) in samples.iter_mut().enumerate() {
            let mut sum = i32::from(*sample);
            for chunk in chunks {
                if let Some(layer) = chunk.samples.get(index) {
                    sum += (f64::from(*layer) * chunk.volume) as i32;
                }
            }
            *sample = sum.clamp(-32768, 32767) as i16;
        }
    }

    pub fn next_frame(&mut self) -> Vec<i16> {
        let mut frame = vec![0; FRAME_BYTES / 2];
        if !self.layers.is_empty() && self.enabled {
            let read = self.read(FRAME_BYTES);
            self.mix(&mut frame, &read.chunks);
        }
        frame
    }

    pub fn is_busy(&self) -> bool {
        !self.layers.is_empty()
    }

    pub fn remove(&mut self, id: &str, reason: &'static str) -> bool {
        let found = self.layers.shift_remove(id).is_some();
        if found {
            self.ended.push(Ended { id: id.to_owned(), reason });
        }
        found
    }

    pub fn set_volume(&mut self, id: &str, volume: f64) -> bool {
        let Some(layer) = self.layers.get_mut(id) else { return false };
        layer.volume = volume.clamp(0.0, 1.0);
        true
    }

    pub fn layers(&self) -> impl Iterator<Item = (&String, &Layer)> {
        self.layers.iter()
    }

    pub fn clear(&mut self, reason: &'static str) -> usize {
        let ids: Vec<String> = self.layers.keys().cloned().collect();
        for id in &ids {
            self.remove(id, reason);
        }
        ids.len()
    }

    pub fn wants_more(&self, id: &str) -> Option<bool> {
        self.layers.get(id).map(|layer| !layer.paused)
    }

    pub fn has_ended(&self) -> bool {
        !self.ended.is_empty()
    }

    pub fn take_ended(&mut self) -> Vec<Ended> {
        std::mem::take(&mut self.ended)
    }
}
