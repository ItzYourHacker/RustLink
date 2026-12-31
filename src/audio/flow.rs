use super::fade::Fade;
use std::sync::{Arc, Mutex};

use super::mixer::Mixer;
use super::scratch::Scratch;
use super::tape::Tape;
use super::volume::Volume;

const FRAME_BYTES: usize = 3840;
const DRAIN_FRAMES: u32 = 500;

pub struct Flow {
    pub volume: Volume,
    pub fade: Fade,
    pub tape: Tape,
    pub scratch: Scratch,
    pub mixer: Option<Arc<Mutex<Mixer>>>,
    pending: Vec<u8>,
}

fn samples(bytes: &[u8]) -> Vec<i16> {
    bytes.as_chunks::<2>().0.iter().map(|pair| i16::from_le_bytes(*pair)).collect()
}

impl Flow {
    pub fn new(volume: Volume, fade: Fade, tape: Tape, scratch: Scratch, mixer: Option<Arc<Mutex<Mixer>>>) -> Self {
        Self { volume, fade, tape, scratch, mixer, pending: Vec::with_capacity(FRAME_BYTES) }
    }

    pub fn rate(&self) -> f64 {
        self.tape.rate() * self.scratch.rate()
    }

    fn frame(&mut self, mut frame: Vec<i16>, out: &mut Vec<i16>) {
        self.tape.process(&mut frame);
        self.scratch.process(&mut frame);
        self.volume.process(&mut frame);
        self.fade.process(&mut frame);
        if let Some(Ok(mut mixer)) = self.mixer.as_ref().map(|mixer| mixer.lock())
            && mixer.enabled
            && mixer.is_busy()
        {
            let read = mixer.read(frame.len() * 2);
            mixer.mix(&mut frame, &read.chunks);
        }
        out.append(&mut frame);
    }

    pub fn process(&mut self, mut chunk: &[u8]) -> Vec<i16> {
        let mut out = Vec::with_capacity((self.pending.len() + chunk.len()) / 2);
        if !self.pending.is_empty() {
            let needed = (FRAME_BYTES - self.pending.len()).min(chunk.len());
            self.pending.extend_from_slice(&chunk[..needed]);
            chunk = &chunk[needed..];
            if self.pending.len() == FRAME_BYTES {
                let frame = samples(&self.pending);
                self.pending.clear();
                self.frame(frame, &mut out);
            }
        }
        let (frames, rest) = chunk.as_chunks::<FRAME_BYTES>();
        for frame in frames {
            self.frame(samples(frame), &mut out);
        }
        self.pending.extend_from_slice(rest);
        out
    }

    pub fn flush(&mut self) -> Vec<i16> {
        let mut out = Vec::new();
        let rest = std::mem::take(&mut self.pending);
        if !rest.is_empty() {
            self.frame(samples(&rest), &mut out);
            out.truncate(out.len() - out.len() % 2);
        }
        for _ in 0..DRAIN_FRAMES {
            if !self.scratch.is_active() && !self.tape.is_active() {
                break;
            }
            self.frame(vec![0; FRAME_BYTES / 2], &mut out);
        }
        out
    }
}
