use bytes::{Buf, Bytes, BytesMut};

pub const FLV_RING: usize = 2 * 1024 * 1024;
pub const WEBM_RING: usize = 512 * 1024;
const MAX_TAG_SIZE: u64 = 10 * 1024 * 1024;
const WRAP_AT: u64 = 1_000_000_000;

struct Ring {
    data: BytesMut,
    capacity: usize,
}

impl Ring {
    fn new(capacity: usize) -> Self {
        Self { data: BytesMut::new(), capacity }
    }

    fn write(&mut self, chunk: &[u8]) {
        let kept = chunk.get(..self.capacity).unwrap_or(chunk);
        self.data.extend_from_slice(kept);
        self.skip(self.data.len().saturating_sub(self.capacity));
    }

    fn skip(&mut self, count: usize) -> usize {
        let count = count.min(self.data.len());
        self.data.advance(count);
        count
    }

    fn read(&mut self, count: usize) -> Option<Bytes> {
        let count = count.min(self.data.len());
        (count > 0).then(|| self.data.split_to(count).freeze())
    }
}

enum FlvState {
    Header,
    TagHeader,
    TagBody { kind: u8, size: usize },
}

pub struct Flv {
    ring: Ring,
    state: FlvState,
}

impl Default for Flv {
    fn default() -> Self {
        Self { ring: Ring::new(FLV_RING), state: FlvState::Header }
    }
}

impl Flv {
    pub fn push(&mut self, chunk: &[u8], audio: &mut Vec<Bytes>) -> Result<(), &'static str> {
        self.ring.write(chunk);
        loop {
            let expected = match self.state {
                FlvState::Header => 9,
                FlvState::TagHeader => 11,
                FlvState::TagBody { size, .. } => size + 4,
            };
            if self.ring.data.len() < expected {
                return Ok(());
            }
            self.state = match self.state {
                FlvState::Header => {
                    if !self.ring.data.starts_with(b"FLV") {
                        return Err("Invalid FLV header");
                    }
                    self.ring.skip(13);
                    FlvState::TagHeader
                }
                FlvState::TagHeader => {
                    let header = self.ring.read(11).ok_or("Missing FLV tag header")?;
                    let &[kind, high, middle, low, ..] = header.as_ref() else {
                        return Err("Missing FLV tag header");
                    };
                    let size = u32::from_be_bytes([0, high, middle, low]) as usize;
                    FlvState::TagBody { kind, size }
                }
                FlvState::TagBody { kind, size } => {
                    let body = self.ring.read(size).ok_or("Missing FLV tag body")?;
                    self.ring.skip(4);
                    if kind == 8 {
                        audio.push(body);
                    }
                    FlvState::TagHeader
                }
            };
        }
    }
}

#[derive(Debug, PartialEq)]
pub enum Packet {
    Head(Bytes),
    Audio(Bytes),
}

enum Vint {
    Short,
    Invalid,
    Length(usize),
}

enum Step {
    Short,
    Advance(usize),
    SkipUntil(u64),
}

fn vint_length(data: &[u8], at: usize) -> Vint {
    match data.get(at) {
        None => Vint::Short,
        Some(0) => Vint::Invalid,
        Some(first) => {
            let length = first.leading_zeros() as usize + 1;
            if at + length > data.len() { Vint::Short } else { Vint::Length(length) }
        }
    }
}

fn vint_value(field: &[u8]) -> u64 {
    let mask = u8::MAX.checked_shr(field.len() as u32).unwrap_or(0);
    let mut bytes = field.iter();
    let first = bytes.next().map_or(0, |byte| u64::from(byte & mask));
    bytes.fold(first, |value, byte| (value << 8) | u64::from(*byte))
}

#[derive(Default)]
struct Track {
    number: Option<u8>,
    kind: Option<u8>,
    chosen: bool,
}

pub struct WebmOpus {
    ring: Ring,
    total: u64,
    processed: u64,
    skip_until: Option<u64>,
    track: Track,
    started: bool,
}

impl Default for WebmOpus {
    fn default() -> Self {
        Self::new(WEBM_RING)
    }
}

impl WebmOpus {
    pub fn new(capacity: usize) -> Self {
        Self {
            ring: Ring::new(capacity),
            total: 0,
            processed: 0,
            skip_until: None,
            track: Track::default(),
            started: false,
        }
    }

    pub fn push(&mut self, chunk: &[u8], packets: &mut Vec<Packet>) {
        if chunk.is_empty() {
            return;
        }
        self.ring.write(chunk);
        self.total = self.total.saturating_add(chunk.len() as u64);
        if let Some(until) = self.skip_until {
            let wanted = usize::try_from(until.saturating_sub(self.processed)).unwrap_or(usize::MAX);
            self.processed += self.ring.skip(wanted) as u64;
            if self.processed < until {
                return;
            }
            self.skip_until = None;
        }
        while !self.ring.data.is_empty() {
            match self.tag(packets) {
                Step::Short => break,
                Step::Advance(count) => {
                    self.ring.skip(count);
                    self.processed = self.processed.saturating_add(count as u64);
                }
                Step::SkipUntil(until) => {
                    self.skip_until = Some(until);
                    self.processed += self.ring.skip(self.ring.data.len()) as u64;
                    break;
                }
            }
        }
        if self.total > WRAP_AT && self.skip_until.is_none() {
            self.total = 0;
            self.processed = 0;
        }
    }

    fn tag(&mut self, packets: &mut Vec<Packet>) -> Step {
        let data: &[u8] = &self.ring.data;
        let id_length = match vint_length(data, 0) {
            Vint::Short => return Step::Short,
            Vint::Invalid => return Step::Advance(1),
            Vint::Length(length) => length,
        };
        let id = data.get(..id_length).unwrap_or_default();
        if !self.started {
            if !matches!(id, [0x1a, 0x45, 0xdf, 0xa3] | [0x1f, 0x43, 0xb6, 0x75]) {
                return Step::Advance(1);
            }
            self.started = true;
        }
        let size_length = match vint_length(data, id_length) {
            Vint::Short => return Step::Short,
            Vint::Invalid => return Step::Advance(1),
            Vint::Length(length) => length,
        };
        let start = id_length + size_length;
        let size = vint_value(data.get(id_length..start).unwrap_or_default());
        let unbounded = size == (1u64 << (7 * size_length)) - 1;
        let segment = matches!(id, [0x18, 0x53, 0x80, 0x67]);
        if !segment && size > MAX_TAG_SIZE && !unbounded {
            return Step::Advance(1);
        }
        let parent = segment
            || matches!(
                id,
                [0x1a, 0x45, 0xdf, 0xa3] | [0x1f, 0x43, 0xb6, 0x75] | [0x16, 0x54, 0xae, 0x6b] | [0xae] | [0xa0]
            );
        if parent {
            return Step::Advance(start);
        }
        let end = usize::try_from(size).ok().and_then(|size| start.checked_add(size)).unwrap_or(usize::MAX);
        let leaf = matches!(
            id,
            [0x1c, 0x53, 0xbb, 0x6b]
                | [0x12, 0x54, 0xc3, 0x67]
                | [0xd7]
                | [0x83]
                | [0xa3]
                | [0x63, 0xa2]
                | [0xe7]
                | [0xa1]
        );
        if !leaf {
            if unbounded {
                return Step::Advance(1);
            }
            if data.len() > end {
                return Step::Advance(end);
            }
            return Step::SkipUntil(self.processed.saturating_add(end as u64));
        }
        let Some(body) = data.get(start..end) else { return Step::Short };
        if !self.track.chosen {
            if id == [0xd7] {
                self.track.number = body.first().copied();
            }
            if id == [0x83] {
                self.track.kind = body.first().copied();
            }
            self.track.chosen = self.track.kind == Some(2) && self.track.number.is_some();
        }
        if id == [0x63, 0xa2] && body.starts_with(b"OpusHead") {
            packets.push(Packet::Head(Bytes::copy_from_slice(body)));
        }
        if id == [0xa3] && self.track.chosen && body.first().is_some_and(|first| self.track.number == Some(first & 0xf))
        {
            packets.push(Packet::Audio(Bytes::copy_from_slice(body.get(4..).unwrap_or_default())));
        }
        Step::Advance(end)
    }
}
