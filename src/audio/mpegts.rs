const SYNC: u8 = 0x47;
const PACKET: usize = 188;
const AAC: u8 = 0x0f;
const MP3: [u8; 2] = [0x03, 0x04];

#[derive(Default)]
pub struct TransportStream {
    pending: Vec<u8>,
    program: Option<u16>,
    audio: Option<(u16, u8)>,
    pes: Vec<u8>,
}

fn id(packet: &[u8], at: usize) -> u16 {
    let byte = |index: usize| packet.get(index).copied().unwrap_or_default();
    u16::from_be_bytes([byte(at) & 0x1f, byte(at + 1)])
}

fn length(packet: &[u8], at: usize) -> usize {
    let byte = |index: usize| packet.get(index).copied().unwrap_or_default();
    usize::from(u16::from_be_bytes([byte(at) & 0x0f, byte(at + 1)]))
}

fn payload_start(packet: &[u8]) -> Option<usize> {
    let adaptation = (packet[3] & 0x30) >> 4;
    let start = if adaptation > 1 { 5 + usize::from(packet[4]) } else { 4 };
    Some(start).filter(|start| *start < PACKET)
}

impl TransportStream {
    pub fn is_mp3(&self) -> Option<bool> {
        self.audio.map(|(_, kind)| MP3.contains(&kind))
    }

    pub fn push(&mut self, chunk: &[u8], audio: &mut Vec<u8>) {
        self.pending.extend_from_slice(chunk);
        let pending = std::mem::take(&mut self.pending);
        let mut rest = pending.as_slice();
        while rest.len() >= PACKET {
            if rest[0] != SYNC {
                rest = &rest[1..];
                continue;
            }
            let (packet, after) = rest.split_at(PACKET);
            self.packet(packet, audio);
            rest = after;
        }
        self.pending = rest.to_vec();
    }

    pub fn finish(&mut self, audio: &mut Vec<u8>) {
        self.release(audio);
        self.pending.clear();
    }

    fn packet(&mut self, packet: &[u8], audio: &mut Vec<u8>) {
        let Some(start) = payload_start(packet) else { return };
        let starts_unit = packet[1] & 0x40 != 0;
        let packet_id = id(packet, 1);
        if packet_id == 0 && starts_unit {
            let table = start + usize::from(packet[start]) + 1;
            if table + 11 < PACKET {
                self.program = Some(id(packet, table + 10));
            }
        } else if starts_unit && self.program.is_some_and(|program| program != 0 && program == packet_id) {
            self.read_program(packet, start);
        } else if self.audio.is_some_and(|(known, _)| known != 0 && known == packet_id) {
            if starts_unit {
                self.release(audio);
            }
            self.pes.extend_from_slice(&packet[start..]);
        }
    }

    fn read_program(&mut self, packet: &[u8], start: usize) {
        if self.audio.is_some() {
            return;
        }
        let table = start + usize::from(packet[start]) + 1;
        let end = (table + 3 + length(packet, table + 1)).saturating_sub(4).min(PACKET);
        let mut at = table + 12 + length(packet, table + 10);
        while at < end {
            let kind = packet[at];
            if kind == AAC || MP3.contains(&kind) {
                self.audio = Some((id(packet, at + 1), kind));
                return;
            }
            at += 5 + length(packet, at + 3);
        }
    }

    fn release(&mut self, audio: &mut Vec<u8>) {
        if self.pes.starts_with(&[0, 0, 1])
            && let Some(header) = self.pes.get(8)
        {
            audio.extend_from_slice(self.pes.get(9 + usize::from(*header)..).unwrap_or_default());
        }
        self.pes.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(id: u16, starts_unit: bool, payload: &[u8]) -> Vec<u8> {
        let [high, low] = id.to_be_bytes();
        let stuffing = PACKET - 5 - payload.len();
        let mut packet = vec![SYNC, high | if starts_unit { 0x40 } else { 0 }, low, 0x30, stuffing as u8];
        packet.resize(5 + stuffing, 0xff);
        packet.extend_from_slice(payload);
        packet
    }

    #[test]
    fn audio_is_taken_out_of_the_transport_stream() {
        let association = [0, 0, 0xb0, 13, 0, 1, 0xc1, 0, 0, 0, 1, 0xe1, 0, 9, 9, 9, 9];
        let program = [0, 2, 0xb0, 18, 0, 1, 0xc1, 0, 0, 0xe1, 1, 0xf0, 0, AAC, 0xe1, 1, 0xf0, 0, 9, 9, 9, 9];
        let first = [&[0, 0, 1, 0xc0, 0, 0, 0x80, 0, 0][..], b"one"].concat();
        let second = [&[0, 0, 1, 0xc0, 0, 0, 0x80, 0, 1, 7][..], b"two"].concat();
        let stream = [
            packet(0, true, &association),
            packet(0x100, true, &program),
            packet(0x101, true, &first),
            packet(0x101, false, b"-more-"),
            packet(0x101, true, &second),
        ]
        .concat();
        let mut demuxer = TransportStream::default();
        let mut audio = Vec::new();
        for chunk in stream.chunks(100) {
            demuxer.push(chunk, &mut audio);
        }
        assert_eq!(audio, b"one-more-");
        assert_eq!(demuxer.is_mp3(), Some(false));
        demuxer.finish(&mut audio);
        assert_eq!(audio, b"one-more-two");
    }
}
