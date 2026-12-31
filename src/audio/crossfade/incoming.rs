use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

use super::analyzer::{Analyzer, Profile};
use super::plan::{Intro, intro_of};
use crate::audio::input::Control;

struct Buffered {
    samples: VecDeque<i16>,
    analyzer: Analyzer,
    ended: bool,
    closed: bool,
}

pub struct Incoming {
    state: Mutex<Buffered>,
    room: Condvar,
    most: usize,
    input: Arc<Control>,
}

impl Incoming {
    pub fn new(most: usize, input: Arc<Control>) -> Self {
        let samples = VecDeque::with_capacity(most);
        let state = Mutex::new(Buffered { samples, analyzer: Analyzer::default(), ended: false, closed: false });
        Self { state, room: Condvar::new(), most, input }
    }

    fn hold(&self) -> MutexGuard<'_, Buffered> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn push(&self, samples: &[i16]) -> bool {
        let mut state = self.hold();
        while state.samples.len() >= self.most && !state.closed {
            state = self.room.wait(state).unwrap_or_else(PoisonError::into_inner);
        }
        state.samples.extend(samples);
        state.analyzer.push(samples);
        !state.closed
    }

    pub fn end(&self) {
        self.hold().ended = true;
    }

    pub fn close(&self) {
        self.input.stop();
        let mut state = self.hold();
        state.closed = true;
        state.samples = VecDeque::new();
        drop(state);
        self.room.notify_all();
    }

    pub fn received_at(&self) -> i64 {
        self.input.received_at()
    }

    pub fn len(&self) -> usize {
        self.hold().samples.len()
    }

    pub fn is_ended(&self) -> bool {
        self.hold().ended
    }

    pub fn profile(&self) -> Profile {
        self.hold().analyzer.profile()
    }

    pub fn intro(&self) -> Intro {
        intro_of(self.hold().samples.make_contiguous())
    }

    pub fn read(&self, count: usize) -> Vec<i16> {
        let mut state = self.hold();
        let count = count.min(state.samples.len());
        let samples = state.samples.drain(..count).collect();
        drop(state);
        self.room.notify_all();
        samples
    }
}
