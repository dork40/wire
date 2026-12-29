//! The plaintext of an `audio` frame (PROTOCOL.md, section 10).
use crate::{FRAME, SILENCE, Sound};

const MAGIC: [u8; 3] = [0xa5, b'W', b'2'];
const HEADER: usize = 10;
/// Raw sound of clients from before Opus, without any header.
pub const LEGACY: usize = FRAME * 2;

pub const SPEECH: u8 = 1;
/// The last one before a pause. What does not follow is not lost.
pub const END: u8 = 2;

#[derive(Clone, Debug, PartialEq)]
pub struct Packet {
    pub number: u16,
    /// Counts frames of 20 ms, also those that are not sent.
    pub time: u32,
    pub flags: u8,
    pub opus: Vec<u8>,
}

#[derive(Debug, PartialEq)]
pub enum Received {
    Opus(Packet),
    Legacy(Box<Sound>),
}

impl Packet {
    pub fn write(&self) -> Vec<u8> {
        let mut data = Vec::with_capacity(HEADER + self.opus.len());
        data.extend(MAGIC);
        data.extend(self.number.to_be_bytes());
        data.extend(self.time.to_be_bytes());
        data.push(self.flags);
        data.extend(&self.opus);
        data
    }
}

pub fn read(data: &[u8]) -> Option<Received> {
    if data.len() == LEGACY {
        let mut sound = SILENCE;
        for (sample, bytes) in sound.iter_mut().zip(data.as_chunks::<2>().0) {
            *sample = i16::from_le_bytes(*bytes);
        }
        return Some(Received::Legacy(Box::new(sound)));
    }
    let (header, opus) = data.split_first_chunk::<HEADER>()?;
    let [a, b, c, n0, n1, t0, t1, t2, t3, flags] = *header;
    ([a, b, c] == MAGIC).then(|| {
        let (number, time) = (u16::from_be_bytes([n0, n1]), u32::from_be_bytes([t0, t1, t2, t3]));
        Received::Opus(Packet { number, time, flags, opus: opus.to_vec() })
    })
}

pub fn legacy(sound: &Sound) -> Vec<u8> {
    sound.iter().flat_map(|sample| sample.to_le_bytes()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packets_have_the_layout_of_the_python_client() {
        let packet = Packet { number: 0x1234, time: 0x0102_0304, flags: SPEECH, opus: vec![9, 8] };
        let data = packet.write();
        assert_eq!(data, [0xa5, 0x57, 0x32, 0x12, 0x34, 1, 2, 3, 4, 1, 9, 8]);
        assert_eq!(read(&data), Some(Received::Opus(packet)));
    }

    #[test]
    fn raw_sound_is_recognised_by_its_length_alone_and_nonsense_is_refused() {
        let mut sound = SILENCE;
        sound[..2].copy_from_slice(&[0x57a5, -2]);
        assert_eq!(read(&legacy(&sound)), Some(Received::Legacy(Box::new(sound))));
        assert_eq!((read(b""), read(b"\xa5W2"), read(&[0; 50])), (None, None, None));
    }
}
