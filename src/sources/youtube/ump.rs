use bytes::{Buf, Bytes, BytesMut};

pub const MEDIA: u32 = 21;

#[derive(Debug, PartialEq)]
pub enum Part {
    Whole(u32, Bytes),
    Media(u8, Bytes),
}

#[derive(Default)]
pub struct Reader {
    data: BytesMut,
    media: Option<(Option<u8>, usize)>,
}

fn varint(data: &[u8]) -> Option<(u32, usize)> {
    let first = *data.first()?;
    let length = (first.leading_ones() as usize + 1).min(5);
    let rest = data.get(1..length)?;
    let mut value = if length == 5 { 0 } else { u32::from(first) & (0xff >> length) };
    let base = if length == 5 { 0 } else { 8 - length };
    for (index, byte) in rest.iter().enumerate() {
        value |= u32::from(*byte) << (base + index * 8);
    }
    Some((value, length))
}

impl Reader {
    pub fn push(&mut self, chunk: &[u8]) {
        self.data.extend_from_slice(chunk);
    }

    fn media(&mut self) -> Option<Part> {
        let (id, left) = self.media.as_mut()?;
        let id = match id {
            Some(id) => *id,
            None => {
                let first = self.data.try_get_u8().ok()?;
                *left -= 1;
                *id.insert(first)
            }
        };
        let length = (*left).min(self.data.len());
        *left -= length;
        if *left == 0 {
            self.media = None;
        }
        (length > 0).then(|| Part::Media(id, self.data.split_to(length).freeze()))
    }
}

impl Iterator for Reader {
    type Item = Part;

    fn next(&mut self) -> Option<Part> {
        loop {
            if self.media.is_some() {
                if let Some(part) = self.media() {
                    return Some(part);
                }
                if self.media.is_some() {
                    return None;
                }
            }
            let (kind, first) = varint(&self.data)?;
            let (size, second) = varint(&self.data[first..])?;
            let size = size as usize;
            if kind == MEDIA && size > 0 {
                self.data.advance(first + second);
                self.media = Some((None, size));
                continue;
            }
            if self.data.len() < first + second + size {
                return None;
            }
            self.data.advance(first + second);
            return Some(Part::Whole(kind, self.data.split_to(size).freeze()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_use_the_shortest_form() {
        assert_eq!(varint(&[5]), Some((5, 1)));
        assert_eq!(varint(&[0x80 | 44, 4]), Some((300, 2)));
        assert_eq!(varint(&[0xc0 | 0x10, 0xaa, 2]), Some((0x10 | 0xaa << 5 | 2 << 13, 3)));
        assert_eq!(varint(&[0xf0, 1, 2, 3, 4]), Some((0x0403_0201, 5)));
        assert_eq!(varint(&[0x80]), None);
    }

    #[test]
    fn media_is_passed_on_before_it_is_complete() {
        let mut reader = Reader::default();
        reader.push(&[35, 2, 9, 9, 21]);
        assert_eq!(reader.next(), Some(Part::Whole(35, Bytes::from_static(&[9, 9]))));
        assert_eq!(reader.next(), None);
        reader.push(&[4, 7, 1]);
        assert_eq!(reader.next(), Some(Part::Media(7, Bytes::from_static(&[1]))));
        assert_eq!(reader.next(), None);
        reader.push(&[2, 3, 22, 1, 7]);
        assert_eq!(reader.next(), Some(Part::Media(7, Bytes::from_static(&[2, 3]))));
        assert_eq!(reader.next(), Some(Part::Whole(22, Bytes::from_static(&[7]))));
    }
}
