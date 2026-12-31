use bytes::Bytes;

enum Part {
    Audio(usize),
    Length,
    Title(usize),
}

pub struct Icy {
    interval: usize,
    part: Part,
}

impl Icy {
    pub fn new(interval: usize) -> Self {
        Self { interval, part: Part::Audio(interval) }
    }

    pub fn push(&mut self, mut chunk: Bytes, audio: &mut Vec<Bytes>) {
        while !chunk.is_empty() {
            self.part = match self.part {
                Part::Audio(left) => {
                    let taken = chunk.split_to(left.min(chunk.len()));
                    let left = left - taken.len();
                    audio.push(taken);
                    if left == 0 { Part::Length } else { Part::Audio(left) }
                }
                Part::Length => match usize::from(chunk.split_to(1)[0]) * 16 {
                    0 => Part::Audio(self.interval),
                    length => Part::Title(length),
                },
                Part::Title(length) => match length - chunk.split_to(length.min(chunk.len())).len() {
                    0 => Part::Audio(self.interval),
                    left => Part::Title(left),
                },
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn titles_are_taken_out_of_the_audio() {
        let mut title = b"StreamTitle='A - B';StreamUrl='';".to_vec();
        title.resize(48, 0);
        let stream = [b"abcd".as_slice(), &[3], &title, b"efgh", &[0], b"ijkl", &[3], &title, b"mn"].concat();
        for size in [1, 7, 200] {
            let mut icy = Icy::new(4);
            let mut audio = Vec::new();
            for chunk in stream.chunks(size) {
                icy.push(Bytes::copy_from_slice(chunk), &mut audio);
            }
            assert_eq!(audio.concat(), b"abcdefghijklmn");
        }
    }
}
