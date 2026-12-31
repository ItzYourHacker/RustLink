use std::io::{self, Read, Seek, SeekFrom};

const SEGMENT: u32 = 0x1853_8067;
const SEEK_HEAD: u32 = 0x114d_9b74;
const SEEK: u32 = 0x4dbb;
const SEEK_ID: u32 = 0x53ab;
const SEEK_POSITION: u32 = 0x53ac;
const INFO: u32 = 0x1549_a966;
const TIMESTAMP_SCALE: u32 = 0x2a_d7b1;
const CLUSTER: u32 = 0x1f43_b675;
const CUES: u32 = 0x1c53_bb6b;
const CUE_POINT: u32 = 0xbb;
const CUE_TIME: u32 = 0xb3;
const CUE_POSITIONS: u32 = 0xb7;
const CUE_CLUSTER: u32 = 0xf1;
const USUAL_SCALE: u64 = 1_000_000;
const LARGEST_ELEMENT: u64 = 8 * 1024 * 1024;

pub const MAGIC: [u8; 4] = [0x1a, 0x45, 0xdf, 0xa3];

#[derive(Debug, PartialEq)]
pub struct Landing {
    pub header: Vec<u8>,
    pub seconds: f64,
}

struct Element {
    id: u32,
    size: Option<u64>,
    head: Vec<u8>,
}

fn malformed(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what.to_owned())
}

fn element(source: &mut impl Read) -> io::Result<Element> {
    let mut head = vec![0; 1];
    source.read_exact(&mut head)?;
    let length = head[0].leading_zeros() as usize + 1;
    if length > 4 {
        return Err(malformed("Invalid EBML element id"));
    }
    head.resize(length + 1, 0);
    source.read_exact(&mut head[1..])?;
    let id = head[..length].iter().fold(0, |id, byte| id << 8 | u32::from(*byte));
    let first = head[length];
    let width = first.leading_zeros() as usize + 1;
    if width > 8 {
        return Err(malformed("Invalid EBML element size"));
    }
    head.resize(length + width, 0);
    source.read_exact(&mut head[length + 1..])?;
    let marker = 1_u64 << (7 * width);
    let raw = head[length..].iter().fold(0, |size, byte| size << 8 | u64::from(*byte));
    let size = raw & (marker - 1);
    Ok(Element { id, size: (size != marker - 1).then_some(size), head })
}

fn body(source: &mut impl Read, size: Option<u64>) -> io::Result<Vec<u8>> {
    let size = size.filter(|size| *size <= LARGEST_ELEMENT).ok_or_else(|| malformed("Unexpected element size"))?;
    let mut data = Vec::new();
    if source.take(size).read_to_end(&mut data)? as u64 != size {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(data)
}

fn children(data: &[u8]) -> Vec<(u32, &[u8])> {
    let mut rest = data;
    let mut found = Vec::new();
    while let Ok(child) = element(&mut rest) {
        let size = child.size.and_then(|size| usize::try_from(size).ok()).unwrap_or(rest.len()).min(rest.len());
        let (inner, after) = rest.split_at(size);
        found.push((child.id, inner));
        rest = after;
    }
    found
}

fn number(data: &[u8]) -> u64 {
    data.iter().fold(0, |number, byte| number << 8 | u64::from(*byte))
}

fn child(data: &[u8], wanted: u32) -> Option<&[u8]> {
    children(data).into_iter().find(|(id, _)| *id == wanted).map(|(_, inner)| inner)
}

fn index_position(seek_head: &[u8]) -> Option<u64> {
    let entries = children(seek_head).into_iter().filter(|(id, _)| *id == SEEK).map(|(_, entry)| entry);
    entries
        .filter(|entry| child(entry, SEEK_ID).is_some_and(|id| number(id) == u64::from(CUES)))
        .find_map(|entry| child(entry, SEEK_POSITION).map(number))
}

fn nearest(cues: &[u8], ticks: u64) -> Option<(u64, u64)> {
    let points = children(cues).into_iter().filter(|(id, _)| *id == CUE_POINT).filter_map(|(_, point)| {
        let position = child(child(point, CUE_POSITIONS)?, CUE_CLUSTER)?;
        Some((number(child(point, CUE_TIME)?), number(position)))
    });
    points.take_while(|(time, _)| *time <= ticks).last()
}

pub fn land(source: &mut (impl Read + Seek), seconds: f64) -> io::Result<Landing> {
    let mut header = Vec::new();
    let mut origin = None;
    let mut index = None;
    let mut cues = None;
    let mut scale = USUAL_SCALE;
    loop {
        let found = element(source)?;
        if found.id == CLUSTER {
            break;
        }
        header.extend_from_slice(&found.head);
        if found.id == SEGMENT {
            origin = Some(header.len() as u64);
            continue;
        }
        let data = body(source, found.size)?;
        match found.id {
            SEEK_HEAD => index = index_position(&data),
            INFO => scale = child(&data, TIMESTAMP_SCALE).map_or(USUAL_SCALE, number).max(1),
            CUES => cues = Some(data.clone()),
            _ => {}
        }
        header.extend(data);
    }
    let origin = origin.ok_or_else(|| malformed("Missing segment"))?;
    if cues.is_none()
        && let Some(index) = index
    {
        source.seek(SeekFrom::Start(origin + index))?;
        let found = element(source)?;
        if found.id == CUES {
            cues = Some(body(source, found.size)?);
        }
    }
    let ticks = (seconds * 1e9 / scale as f64) as u64;
    let (time, position) = cues.as_deref().and_then(|cues| nearest(cues, ticks)).unwrap_or_default();
    let start = if position == 0 { header.len() as u64 } else { origin + position };
    source.seek(SeekFrom::Start(start))?;
    Ok(Landing { header, seconds: (time * scale) as f64 / 1e9 })
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    fn wrap(id: u32, data: &[u8]) -> Vec<u8> {
        let id: Vec<u8> = id.to_be_bytes().into_iter().skip_while(|byte| *byte == 0).collect();
        [&id[..], &[0x10 | (data.len() >> 24) as u8], &(data.len() as u32).to_be_bytes()[1..], data].concat()
    }

    fn cue(time: u8, position: usize) -> Vec<u8> {
        let position = wrap(CUE_POSITIONS, &wrap(CUE_CLUSTER, &(position as u16).to_be_bytes()));
        wrap(CUE_POINT, &[wrap(CUE_TIME, &[time]), position].concat())
    }

    fn song(index_first: bool) -> (Vec<u8>, usize) {
        let clusters: Vec<Vec<u8>> = (0..3).map(|number| wrap(CLUSTER, &[number; 40])).collect();
        let info = wrap(INFO, &wrap(TIMESTAMP_SCALE, &1_000_000_000_u32.to_be_bytes()));
        let make = |first: usize| {
            let at = |number: usize| first + number * clusters[0].len();
            wrap(CUES, &[cue(0, at(0)), cue(10, at(1)), cue(20, at(2))].concat())
        };
        let pointer = |position: usize| {
            let id = wrap(SEEK_ID, &CUES.to_be_bytes());
            wrap(SEEK_HEAD, &wrap(SEEK, &[id, wrap(SEEK_POSITION, &(position as u16).to_be_bytes())].concat()))
        };
        let inner = if index_first {
            let first = info.len() + make(0).len();
            [info.clone(), make(first), clusters.concat()].concat()
        } else {
            let first = pointer(0).len() + info.len();
            let end = first + clusters.concat().len();
            [pointer(end), info.clone(), clusters.concat(), make(first)].concat()
        };
        let start = wrap(0x1a45_dfa3, b"webm");
        let origin = start.len() + 8;
        ([start, wrap(SEGMENT, &inner)].concat(), origin)
    }

    #[test]
    fn the_index_leads_to_the_right_cluster() -> io::Result<()> {
        for index_first in [true, false] {
            let (data, _) = song(index_first);
            for (seconds, expected, number) in [(0.5, 0.0, 0), (10.0, 10.0, 1), (19.9, 10.0, 1), (99.0, 20.0, 2)] {
                let mut source = Cursor::new(&data);
                let landing = land(&mut source, seconds)?;
                assert_eq!(landing.seconds, expected);
                let found = element(&mut source)?;
                assert_eq!((found.id, body(&mut source, found.size)?), (CLUSTER, vec![number; 40]));
                assert!(landing.header.starts_with(&MAGIC));
            }
        }
        Ok(())
    }
}
