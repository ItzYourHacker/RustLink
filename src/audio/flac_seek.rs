use std::io::{self, Read, Seek, SeekFrom};

const MAGIC: &[u8] = b"fLaC";
const STREAM_INFO: u8 = 0;
const SEEK_TABLE: u8 = 3;
const INFO_LENGTH: usize = 34;
const POINT_LENGTH: usize = 18;
const NO_POINT: u64 = u64::MAX;
const LONGEST_HEADER: usize = 16;
const PIECE: u64 = 32 * 1024;
const MARGIN: u64 = 32 * 1024;
const NEAR: u64 = 192 * 1024;
const LARGEST_FRAME: usize = 1024 * 1024;
const MOST_TRIES: u32 = 24;

#[derive(Debug, PartialEq)]
pub struct Landing {
    pub start: Vec<u8>,
    pub seconds: f64,
}

struct Info {
    block: u64,
    rate: u64,
    total: u64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Frame {
    sample: u64,
    length: u64,
}

impl Frame {
    fn end(self) -> u64 {
        self.sample + self.length
    }
}

#[derive(Clone, Copy)]
struct Point {
    at: u64,
    sample: u64,
}

fn failed(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what.to_owned())
}

fn number(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0, |number, byte| number << 8 | u64::from(*byte))
}

fn checksum(data: &[u8]) -> u8 {
    data.iter()
        .fold(0, |sum, byte| (0..8).fold(sum ^ byte, |sum, _| if sum & 0x80 == 0 { sum << 1 } else { sum << 1 ^ 0x07 }))
}

fn counted(data: &[u8]) -> Option<(u64, usize)> {
    let first = *data.first()?;
    let width = first.leading_ones() as usize;
    if width == 0 {
        return Some((u64::from(first), 1));
    }
    if !(2..=7).contains(&width) {
        return None;
    }
    let rest = data.get(1..width)?;
    let start = u64::from(first) & (0x7f >> width);
    let value = rest.iter().try_fold(start, |value, byte| (byte >> 6 == 2).then(|| value << 6 | u64::from(byte & 63)));
    Some((value?, width))
}

impl Info {
    fn read(raw: &[u8]) -> Option<Self> {
        let packed = number(raw.get(10..18)?);
        let info = Self { block: number(&raw[2..4]), rate: packed >> 44, total: packed & 0xf_ffff_ffff };
        (info.block > 0 && info.rate > 0).then_some(info)
    }

    fn frame(&self, data: &[u8]) -> Option<Frame> {
        let (head, rest) = data.split_first_chunk::<4>()?;
        let (size, rate) = (head[2] >> 4, head[2] & 15);
        let (channels, bits) = (head[3] >> 4, head[3] >> 1 & 7);
        if head[0] != 0xff || head[1] >> 1 != 0x7c || size == 0 || rate == 15 || channels > 10 || bits == 3 {
            return None;
        }
        if head[3] & 1 != 0 {
            return None;
        }
        let (counted, width) = counted(rest)?;
        let mut at = 4 + width;
        let length = match size {
            1 => 192,
            2..=5 => 576 << (size - 2),
            6 | 7 => {
                let width = usize::from(size) - 5;
                at += width;
                number(data.get(at - width..at)?) + 1
            }
            _ => 256 << (size - 8),
        };
        at += match rate {
            12 => 1,
            13 | 14 => 2,
            _ => 0,
        };
        let is_whole = checksum(data.get(..at)?) == *data.get(at)?;
        let sample = if head[1] & 1 == 0 { counted * self.block } else { counted };
        (is_whole && (self.total == 0 || sample < self.total)).then_some(Frame { sample, length })
    }
}

struct Reader<'a, S> {
    source: &'a mut S,
    info: &'a Info,
    data: Vec<u8>,
    ended: bool,
}

impl<S: Read> Reader<'_, S> {
    fn more(&mut self) -> io::Result<bool> {
        if !self.ended {
            self.ended = self.source.by_ref().take(PIECE).read_to_end(&mut self.data)? == 0;
        }
        Ok(!self.ended)
    }

    fn header(
        &mut self,
        mut from: usize,
        limit: usize,
        fits: impl Fn(Frame) -> bool,
    ) -> io::Result<Option<(usize, Frame)>> {
        let limit = from.saturating_add(limit);
        while from < limit {
            while self.data.len() < from + LONGEST_HEADER && self.more()? {}
            let ahead = self.data.get(from..).unwrap_or_default();
            let Some(skipped) = ahead.iter().position(|byte| *byte == 0xff) else {
                if self.ended {
                    return Ok(None);
                }
                from = self.data.len();
                continue;
            };
            from += skipped;
            while self.data.len() < from + LONGEST_HEADER && self.more()? {}
            if let Some(frame) = self.info.frame(&self.data[from..]).filter(|frame| fits(*frame)) {
                return Ok(Some((from, frame)));
            }
            from += 1;
        }
        Ok(None)
    }

    fn after(&mut self, at: usize, frame: Frame) -> io::Result<Option<(usize, Frame)>> {
        self.header(at + 4, LARGEST_FRAME, |next| next.sample == frame.end())
    }

    fn first(&mut self) -> io::Result<Option<(usize, Frame)>> {
        let mut from = 0;
        while let Some((at, frame)) = self.header(from, LARGEST_FRAME, |_| true)? {
            let is_last = self.info.total > 0 && frame.end() >= self.info.total;
            if is_last || self.after(at, frame)?.is_some() {
                return Ok(Some((at, frame)));
            }
            from = at + 1;
        }
        Ok(None)
    }
}

fn points(table: &[u8], first: u64) -> impl Iterator<Item = Point> {
    let entries = table.as_chunks::<POINT_LENGTH>().0.iter();
    let points = entries
        .map(move |entry| Point { sample: number(&entry[..8]), at: first.saturating_add(number(&entry[8..16])) });
    points.filter(|point| point.sample != NO_POINT)
}

pub fn land(source: &mut (impl Read + Seek), length: u64, seconds: f64) -> io::Result<Landing> {
    let mut magic = [0; 4];
    source.read_exact(&mut magic)?;
    if magic != MAGIC {
        return Err(failed("Missing FLAC marker"));
    }
    let mut first = 4;
    let (mut raw, mut table) = (Vec::new(), Vec::new());
    loop {
        let mut head = [0; 4];
        source.read_exact(&mut head)?;
        let size = number(&head[1..]);
        let kept = match head[0] & 0x7f {
            STREAM_INFO => Some(&mut raw),
            SEEK_TABLE => Some(&mut table),
            _ => None,
        };
        match kept {
            Some(kept) => {
                source.by_ref().take(size).read_to_end(kept)?;
            }
            None => {
                source.seek(SeekFrom::Start(first + 4 + size))?;
            }
        }
        first += 4 + size;
        if head[0] & 0x80 != 0 {
            break;
        }
    }
    let info = Info::read(&raw).filter(|_| raw.len() == INFO_LENGTH).ok_or_else(|| failed("Broken FLAC header"))?;
    let target = (seconds * info.rate as f64) as u64;
    if info.total > 0 && target >= info.total {
        return Err(failed("The position is past the end"));
    }
    let mut low = Point { at: first, sample: 0 };
    let mut high = Point { at: length, sample: info.total };
    for point in points(&table, first).filter(|point| point.at < length) {
        if point.sample <= target && point.sample >= low.sample {
            low = point;
        } else if point.sample > target && (high.sample == 0 || point.sample < high.sample) {
            high = point;
        }
    }
    let mut margin = MARGIN;
    for _ in 0..MOST_TRIES {
        let gap = high.at.saturating_sub(low.at);
        let share = match high.sample.checked_sub(low.sample).filter(|samples| *samples > 0) {
            Some(samples) => (target - low.sample) as f64 / samples as f64,
            None => 0.5,
        };
        let guess = if gap <= NEAR { low.at } else { low.at + ((gap as f64 * share) as u64).saturating_sub(margin) };
        source.seek(SeekFrom::Start(guess))?;
        let mut reader = Reader { source: &mut *source, info: &info, data: Vec::new(), ended: false };
        let found = reader.first()?;
        let Some((mut at, mut frame)) = found.filter(|(_, frame)| frame.sample <= target) else {
            if guess == low.at {
                break;
            }
            high = found.map_or(Point { at: guess, ..high }, |(at, frame)| Point {
                at: guess + at as u64,
                sample: frame.sample,
            });
            margin *= 2;
            continue;
        };
        let begun = at;
        loop {
            if target < frame.end() {
                let mut start = MAGIC.to_vec();
                start.extend([0x80 | STREAM_INFO, 0, 0, INFO_LENGTH as u8]);
                start.extend_from_slice(&raw);
                start.extend_from_slice(&reader.data[at..]);
                return Ok(Landing { start, seconds: frame.sample as f64 / info.rate as f64 });
            }
            let known = length.saturating_sub(first) as f64 / info.total.max(1) as f64;
            if info.total > 0 && (target - frame.sample) as f64 * known > (NEAR * 2) as f64
                || (at - begun) as u64 > NEAR * 4
            {
                low = Point { at: guess + at as u64, sample: frame.sample };
                break;
            }
            let Some(next) = reader.after(at, frame)? else {
                return Err(failed("The file ends before the position"));
            };
            (at, frame) = next;
        }
    }
    Err(failed("No frame at the position"))
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    const RATE: u64 = 44_100;
    const BLOCK: u64 = 4096;

    struct Counting {
        inner: Cursor<Vec<u8>>,
        jumps: usize,
        read: usize,
    }

    impl Read for Counting {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let length = self.inner.read(buffer)?;
            self.read += length;
            Ok(length)
        }
    }

    impl Seek for Counting {
        fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
            self.jumps += 1;
            self.inner.seek(to)
        }
    }

    fn coded(value: u64) -> Vec<u8> {
        if value < 0x80 {
            return vec![value as u8];
        }
        let width = (2..=7).find(|width| value < 1 << (width * 5 + 1)).unwrap_or(7);
        let first = (0xff00_u16 >> width) as u8 | (value >> (6 * (width - 1))) as u8;
        let rest = (0..width - 1).rev().map(|index| 0x80 | (value >> (6 * index)) as u8 & 63);
        [first].into_iter().chain(rest).collect()
    }

    fn header(frame: u64) -> Vec<u8> {
        let mut header = [vec![0xff, 0xf8, 0xc9, 0x18], coded(frame)].concat();
        header.push(checksum(&header));
        header
    }

    fn song(frames: u64, points: &[u64]) -> (Vec<u8>, Vec<usize>) {
        let mut state = 9_u32;
        let mut noise = |length: usize| -> Vec<u8> {
            let next = |_| {
                state = state.wrapping_mul(1_103_515_245).wrapping_add(12345);
                (state >> 16) as u8
            };
            (0..length).map(next).collect()
        };
        let mut body = Vec::new();
        let mut starts = Vec::new();
        for frame in 0..frames {
            starts.push(body.len());
            body.extend(header(frame));
            body.extend(noise(3000 + (frame * 37 % 9000) as usize));
            body.extend([0xff, 0xf8, 0xc9, 0x18, 5, 0, 0xff]);
        }
        let mut info = [&(BLOCK as u16).to_be_bytes()[..], &(BLOCK as u16).to_be_bytes(), &[0; 6]].concat();
        info.extend((RATE << 44 | 1 << 41 | 15 << 36 | (frames * BLOCK)).to_be_bytes());
        info.extend([0; 16]);
        let mut table = Vec::new();
        for point in points {
            table.extend((point * BLOCK).to_be_bytes());
            table.extend((starts[*point as usize] as u64).to_be_bytes());
            table.extend((BLOCK as u16).to_be_bytes());
        }
        table.extend([0xff; 8].into_iter().chain([0; 10]));
        let block = |kind: u8, data: &[u8]| [&[kind], &(data.len() as u32).to_be_bytes()[1..], data].concat();
        let front = [MAGIC, &block(0, &info), &block(6, &[7; 300_000]), &block(0x83, &table)].concat();
        starts.iter_mut().for_each(|start| *start += front.len());
        ([front, body].concat(), starts)
    }

    #[test]
    fn every_position_lands_on_its_frame_with_few_requests() -> io::Result<()> {
        for points in [&[][..], &[0, 700, 1400, 2100]] {
            let (data, starts) = song(2500, points);
            let length = data.len() as u64;
            for frame in [0, 1, 2, 699, 700, 1234, 2498, 2499] {
                let seconds = (frame * BLOCK + BLOCK / 2) as f64 / RATE as f64;
                let mut source = Counting { inner: Cursor::new(data.clone()), jumps: 0, read: 0 };
                let landing = land(&mut source, length, seconds)?;
                assert_eq!(landing.seconds, (frame * BLOCK) as f64 / RATE as f64);
                let mut rest = landing.start[8 + INFO_LENGTH..].to_vec();
                source.inner.read_to_end(&mut rest)?;
                assert!(rest == data[starts[frame as usize]..], "{frame}");
                println!("{} points, frame {frame}: {} jumps, {} read", points.len(), source.jumps, source.read);
                assert!(source.jumps <= 5 && source.read < 1_500_000);
            }
        }
        Ok(())
    }

    #[test]
    fn positions_past_the_end_and_other_files_are_refused() {
        let (data, _) = song(50, &[]);
        let length = data.len() as u64;
        assert!(land(&mut Cursor::new(&data), length, 9.0).is_err());
        assert!(land(&mut Cursor::new(b"RIFFxxxxWAVE"), 12, 1.0).is_err());
        assert!(land(&mut Cursor::new(&data[..320_000]), length, 4.0).is_err());
    }

    #[test]
    fn damaged_files_are_refused_without_a_crash() {
        let (data, _) = song(60, &[0, 20, 40]);
        let mut state = 3_u32;
        let mut next = |limit: usize| {
            state = state.wrapping_mul(1_103_515_245).wrapping_add(12345);
            (state >> 8) as usize % limit
        };
        for turn in 0..400 {
            let mut data = data.clone();
            for _ in 0..1 + next(6) {
                let at = if turn % 2 == 0 { next(60) } else { data.len() - 1 - next(200_000) };
                data[at] = next(256) as u8;
            }
            data.truncate(data.len() - next(1000));
            let length = data.len() as u64 - next(50) as u64;
            let _ = land(&mut Cursor::new(data), length, next(600) as f64 / 100.0);
        }
    }

    #[test]
    fn frame_headers_are_checked() {
        let info = Info { block: 4096, rate: 44_100, total: 0 };
        for frame in [0, 127, 128, 2047, 2048, 65_535, 65_536, 3_000_000] {
            let mut data = header(frame);
            data.resize(LONGEST_HEADER, 0);
            assert_eq!(info.frame(&data), Some(Frame { sample: frame * 4096, length: 4096 }));
            data[2] ^= 0x10;
            assert_eq!(info.frame(&data), None);
        }
    }
}
