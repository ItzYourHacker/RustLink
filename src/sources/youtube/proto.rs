use bytes::{Buf, Bytes};

#[derive(Default)]
pub struct Writer(Vec<u8>);

impl Writer {
    fn varint(&mut self, mut value: u64) {
        while value > 127 {
            self.0.push(value as u8 | 128);
            value >>= 7;
        }
        self.0.push(value as u8);
    }

    fn tag(&mut self, field: u32, wire: u32) {
        self.varint(u64::from(field << 3 | wire));
    }

    pub fn number(mut self, field: u32, value: u64) -> Self {
        if value > 0 {
            self.tag(field, 0);
            self.varint(value);
        }
        self
    }

    pub fn float(mut self, field: u32, value: f32) -> Self {
        self.tag(field, 5);
        self.0.extend_from_slice(&value.to_le_bytes());
        self
    }

    pub fn bytes(mut self, field: u32, value: &[u8]) -> Self {
        if !value.is_empty() {
            self.tag(field, 2);
            self.varint(value.len() as u64);
            self.0.extend_from_slice(value);
        }
        self
    }

    pub fn message(self, field: u32, value: Self) -> Self {
        self.bytes(field, &value.0)
    }

    pub fn finish(self) -> Bytes {
        self.0.into()
    }
}

pub enum Value {
    Number(u64),
    Bytes(Bytes),
}

impl Value {
    pub fn number(&self) -> u64 {
        if let Self::Number(value) = self { *value } else { 0 }
    }

    pub fn bytes(self) -> Bytes {
        if let Self::Bytes(value) = self { value } else { Bytes::new() }
    }

    pub fn text(self) -> String {
        String::from_utf8_lossy(&self.bytes()).into_owned()
    }
}

pub struct Fields(pub Bytes);

fn varint(data: &mut Bytes) -> Option<u64> {
    let mut value = 0;
    for shift in (0..64).step_by(7) {
        let byte = data.try_get_u8().ok()?;
        value |= u64::from(byte & 127) << shift;
        if byte < 128 {
            return Some(value);
        }
    }
    None
}

impl Iterator for Fields {
    type Item = (u64, Value);

    fn next(&mut self) -> Option<Self::Item> {
        let tag = varint(&mut self.0)?;
        let fixed = |data: &mut Bytes, length: usize| (data.len() >= length).then(|| data.split_to(length));
        let value = match tag & 7 {
            0 => Value::Number(varint(&mut self.0)?),
            1 => Value::Bytes(fixed(&mut self.0, 8)?),
            2 => {
                let length = usize::try_from(varint(&mut self.0)?).ok()?;
                Value::Bytes(fixed(&mut self.0, length)?)
            }
            5 => Value::Bytes(fixed(&mut self.0, 4)?),
            _ => return None,
        };
        Some((tag >> 3, value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_survive_a_round_trip() {
        let inner = Writer::default().number(3, 300).bytes(5, b"");
        let message = Writer::default().number(1, 0).number(16, 1080).message(2, inner).float(35, 1.0).finish();
        assert_eq!(message.as_ref(), [0x80, 1, 0xb8, 8, 0x12, 3, 0x18, 0xac, 2, 0x9d, 2, 0, 0, 0x80, 0x3f]);
        let fields: Vec<(u64, Value)> = Fields(message).collect();
        assert_eq!(fields.iter().map(|(field, _)| *field).collect::<Vec<_>>(), [16, 2, 35]);
        assert_eq!(fields[0].1.number(), 1080);
    }
}
