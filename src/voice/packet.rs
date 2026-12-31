use aes_gcm::aead::{AeadInPlace, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};

pub const HEADER: usize = 12;
const COUNTER: usize = 4;
const VERSION: u8 = 0x80;
const PAYLOAD_TYPE: u8 = 0x78;

pub enum Cipher {
    Aes(Box<Aes256Gcm>),
    ChaCha(XChaCha20Poly1305),
}

impl Cipher {
    pub fn new(mode: &str, key: &[u8]) -> Option<Self> {
        match mode {
            "aead_aes256_gcm_rtpsize" => Aes256Gcm::new_from_slice(key).ok().map(|cipher| Self::Aes(Box::new(cipher))),
            "aead_xchacha20_poly1305_rtpsize" => XChaCha20Poly1305::new_from_slice(key).ok().map(Self::ChaCha),
            _ => None,
        }
    }

    fn seal(&self, counter: [u8; COUNTER], header: &[u8], body: &mut Vec<u8>) -> bool {
        let mut nonce = [0; 24];
        nonce[..COUNTER].copy_from_slice(&counter);
        match self {
            Self::Aes(cipher) => cipher.encrypt_in_place(Nonce::from_slice(&nonce[..12]), header, body).is_ok(),
            Self::ChaCha(cipher) => cipher.encrypt_in_place(XNonce::from_slice(&nonce), header, body).is_ok(),
        }
    }

    fn open(&self, counter: [u8; COUNTER], header: &[u8], body: &mut Vec<u8>) -> bool {
        let mut nonce = [0; 24];
        nonce[..COUNTER].copy_from_slice(&counter);
        match self {
            Self::Aes(cipher) => cipher.decrypt_in_place(Nonce::from_slice(&nonce[..12]), header, body).is_ok(),
            Self::ChaCha(cipher) => cipher.decrypt_in_place(XNonce::from_slice(&nonce), header, body).is_ok(),
        }
    }

    pub fn pack(&self, sequence: u16, timestamp: u32, ssrc: u32, counter: u32, frame: &[u8]) -> Option<Vec<u8>> {
        let mut header = [0; HEADER];
        header[0] = VERSION;
        header[1] = PAYLOAD_TYPE;
        header[2..4].copy_from_slice(&sequence.to_be_bytes());
        header[4..8].copy_from_slice(&timestamp.to_be_bytes());
        header[8..12].copy_from_slice(&ssrc.to_be_bytes());
        let counter = counter.to_be_bytes();
        let mut body = frame.to_vec();
        self.seal(counter, &header, &mut body).then(|| [header.as_slice(), &body, &counter].concat())
    }

    pub fn unpack(&self, packet: &[u8]) -> Result<Option<Vec<u8>>, ()> {
        let (rest, counter) = packet.split_last_chunk::<COUNTER>().ok_or(())?;
        let has_extension = packet[0] & 0x10 != 0;
        let mut header = HEADER + usize::from(packet[0] & 0x0f) * 4;
        let mut extension = 0;
        if has_extension {
            let words = rest.get(header + 2..header + 4).ok_or(())?;
            extension = usize::from(u16::from_be_bytes([words[0], words[1]])) * 4;
            header += 4;
        }
        let (header, sealed) = rest.split_at_checked(header).ok_or(())?;
        let mut body = sealed.to_vec();
        if !self.open(*counter, header, &mut body) {
            return Err(());
        }
        if packet[0] & 0x20 != 0 {
            let padding = usize::from(*body.last().ok_or(())?);
            if padding >= body.len() {
                return Ok(None);
            }
            body.truncate(body.len() - padding);
        }
        Ok((extension <= body.len() && !body.is_empty()).then(|| body.split_off(extension)))
    }
}

pub fn ssrc_of(packet: &[u8]) -> Option<u32> {
    if packet.len() <= HEADER || packet[0] >> 6 != 2 || packet[1] & 0x7f != PAYLOAD_TYPE {
        return None;
    }
    Some(u32::from_be_bytes([packet[8], packet[9], packet[10], packet[11]]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packets_survive_both_modes() {
        for mode in ["aead_aes256_gcm_rtpsize", "aead_xchacha20_poly1305_rtpsize"] {
            let cipher = Cipher::new(mode, &[7; 32]);
            let packet = cipher.as_ref().and_then(|cipher| cipher.pack(1, 960, 42, 9, b"opus")).unwrap_or_default();
            assert_eq!(packet.len(), HEADER + 4 + 16 + 4);
            assert_eq!(&packet[packet.len() - 4..], [0, 0, 0, 9]);
            assert_eq!(ssrc_of(&packet), Some(42));
            assert_eq!(cipher.map(|cipher| cipher.unpack(&packet)), Some(Ok(Some(b"opus".to_vec()))));
        }
        assert!(Cipher::new("xsalsa20_poly1305", &[7; 32]).is_none());
    }

    #[test]
    fn extensions_and_padding_are_removed() {
        let Some(cipher) = Cipher::new("aead_aes256_gcm_rtpsize", &[1; 32]) else { return };
        let header = [0xb0, PAYLOAD_TYPE, 0, 1, 0, 0, 0, 1, 0, 0, 0, 5, 0xbe, 0xde, 0, 1];
        let mut body = [&[1, 2, 3, 4][..], b"voice", &[0, 2]].concat();
        assert!(cipher.seal([0, 0, 0, 1], &header, &mut body));
        let packet = [&header[..], &body, &[0, 0, 0, 1]].concat();
        assert_eq!(cipher.unpack(&packet), Ok(Some(b"voice".to_vec())));
    }
}
