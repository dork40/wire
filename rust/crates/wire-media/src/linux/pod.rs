//! The few kinds of "pod" (PipeWire's binary form of parameters) that a screen capture needs. Numbers from the headers of
//! PipeWire 1.6; they are part of its stable interface since 0.3.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Id(u32),
    Int(i32),
    Long(i64),
    Rectangle(u32, u32),
    Fraction(u32, u32),
    /// The kind of choice, the usual value and then the others. Always at least one, all of the same type.
    Choice(u32, Vec<Value>),
}

/// Between the second and the third value.
pub const RANGE: u32 = 1;
pub const ENUM: u32 = 3;
/// Bits.
pub const FLAGS: u32 = 4;

/// One entry of an object: which, its flags, its value.
pub type Entry = (u32, u32, Value);
/// The other side has to understand this entry or refuse the whole format.
pub const MANDATORY: u32 = 1 << 3;
/// The other side may not simply take the first value: it has to try them.
pub const DONT_FIXATE: u32 = 1 << 4;

pub const ENUM_FORMAT: u32 = 3;
pub const FORMAT: u32 = 4;
const BUFFERS: u32 = 5;
const META: u32 = 6;
const OBJECT_FORMAT: u32 = 0x4_0003;
const OBJECT_BUFFERS: u32 = 0x4_0004;
const OBJECT_META: u32 = 0x4_0005;
const MEDIA_TYPE: u32 = 1;
const MEDIA_SUBTYPE: u32 = 2;
const VIDEO_FORMAT: u32 = 0x2_0001;
const MODIFIER: u32 = 0x2_0002;
const SIZE: u32 = 0x2_0003;
const FRAMERATE: u32 = 0x2_0004;
const MAX_FRAMERATE: u32 = 0x2_0005;
/// Blue, green, red, then nothing of use.
pub const BGRX: u32 = 8;
pub const BGRA: u32 = 12;

/// The type of a value, and what is in it.
fn body(value: &Value) -> (u32, Vec<u8>) {
    let pair = |a: u32, b: u32| [a.to_ne_bytes(), b.to_ne_bytes()].concat();
    match value {
        Value::Id(id) => (3, id.to_ne_bytes().to_vec()),
        Value::Int(number) => (4, number.to_ne_bytes().to_vec()),
        Value::Long(number) => (5, number.to_ne_bytes().to_vec()),
        Value::Rectangle(width, height) => (10, pair(*width, *height)),
        Value::Fraction(count, time) => (11, pair(*count, *time)),
        Value::Choice(kind, values) => {
            let values: Vec<(u32, Vec<u8>)> = values.iter().map(body).collect();
            let (child, size) = values.first().map_or((0, 0), |(child, bytes)| (*child, bytes.len() as u32));
            let mut all = [*kind, 0, size, child].map(u32::to_ne_bytes).concat();
            values.iter().for_each(|(_, bytes)| all.extend(bytes));
            (19, all)
        }
    }
}

/// An object as PipeWire reads it. 64-bit words, because it wants to find it at an address that 8 divides.
pub fn object(kind: u32, id: u32, entries: &[Entry]) -> Vec<u64> {
    let mut all = [kind, id].map(u32::to_ne_bytes).concat();
    for (key, flags, value) in entries {
        let (kind, bytes) = body(value);
        all.extend([*key, *flags, bytes.len() as u32, kind].map(u32::to_ne_bytes).concat());
        all.extend(bytes);
        all.resize(all.len().next_multiple_of(8), 0);
    }
    let whole = [[all.len() as u32, 15].map(u32::to_ne_bytes).concat(), all].concat();
    whole.as_chunks::<8>().0.iter().map(|word| u64::from_ne_bytes(*word)).collect()
}

/// What we can take. With `modifiers` only pictures inside the GPU, in one of these layouts.
pub fn wanted(format: u32, modifiers: &[u64], fps: u32) -> Vec<u64> {
    let mut entries =
        vec![(MEDIA_TYPE, 0, Value::Id(2)), (MEDIA_SUBTYPE, 0, Value::Id(1)), (VIDEO_FORMAT, 0, Value::Id(format))];
    if let Some(first) = modifiers.first() {
        let all = std::iter::once(first).chain(modifiers).map(|modifier| Value::Long(*modifier as i64));
        entries.push((MODIFIER, MANDATORY | DONT_FIXATE, Value::Choice(ENUM, all.collect())));
    }
    let sizes = [(1920, 1080), (1, 1), (8192, 8192)].map(|(width, height)| Value::Rectangle(width, height));
    let speeds = [fps, 1, fps].map(|fps| Value::Fraction(fps, 1));
    entries.extend([
        (SIZE, 0, Value::Choice(RANGE, sizes.into())),
        // Pictures come when something has changed.
        (FRAMERATE, 0, Value::Fraction(0, 1)),
        (MAX_FRAMERATE, 0, Value::Choice(RANGE, speeds.into())),
    ]);
    object(OBJECT_FORMAT, ENUM_FORMAT, &entries)
}

/// How many buffers, and of which kinds: a bit for each.
pub fn buffers(kinds: i32) -> Vec<u64> {
    let count = [4, 2, 8].map(Value::Int).to_vec();
    let entries = [(1, 0, Value::Choice(RANGE, count)), (6, 0, Value::Choice(FLAGS, vec![Value::Int(kinds)]))];
    object(OBJECT_BUFFERS, BUFFERS, &entries)
}

/// Every picture with a header that says when it was drawn.
pub fn header(size: usize) -> Vec<u64> {
    object(OBJECT_META, META, &[(1, 0, Value::Id(1)), (2, 0, Value::Int(size as i32))])
}

/// What both sides have agreed on.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Format {
    pub size: (u32, u32),
    /// Pictures inside the GPU, and how they lie there.
    pub modifier: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Answer {
    Settled(Format),
    /// The other side still has to choose a layout. It comes again.
    Open,
}

/// Reads a whole pod with its head. `None` when it is no format that we could use.
pub fn format(pod: &[u8]) -> Option<Answer> {
    let number = |at: usize| Some(u32::from_ne_bytes(pod.get(at..at + 4)?.try_into().ok()?));
    let length = number(0)? as usize;
    if number(4)? != 15 || number(8)? != OBJECT_FORMAT || pod.len() < length.checked_add(8)? {
        return None;
    }
    let (mut format, mut at) = (Format { size: (0, 0), modifier: None }, 16);
    while at + 16 <= length + 8 {
        let (key, flags, mut size, mut kind) =
            (number(at)?, number(at + 4)?, number(at + 8)? as usize, number(at + 12)?);
        let mut value = at + 16;
        at = value.checked_add(size)?.checked_next_multiple_of(8)?;
        if kind == 19 {
            if key == MODIFIER && flags & DONT_FIXATE != 0 {
                return Some(Answer::Open);
            }
            // Settled values may come as a choice of one.
            (size, kind) = (number(value + 8)? as usize, number(value + 12)?);
            value += 16;
        }
        match (key, kind, size) {
            (SIZE, 10, 8) => format.size = (number(value)?, number(value + 4)?),
            (MODIFIER, 5, 8) => format.modifier = Some(u64::from_ne_bytes(pod.get(value..value + 8)?.try_into().ok()?)),
            (VIDEO_FORMAT, 3, 4) if ![BGRX, BGRA].contains(&number(value)?) => return None,
            _ => {}
        }
    }
    (format.size.0 > 0 && format.size.1 > 0).then_some(Answer::Settled(format))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(words: &[u64]) -> String {
        words.iter().flat_map(|word| word.to_ne_bytes()).map(|byte| format!("{byte:02x}")).collect()
    }

    /// Made with spa_pod_builder from PipeWire 1.6.12.
    const FORMAT_POD: &str = "100100000f00000003000400030000000100000000000000040000000300000002000000000000000200000000000000040000000300000001000000000000000100020000000000040000000300000008000000000000000200020018000000280000001300000003000000000000000800000005000000070000000000000007000000000000000100000000000002030002000000000028000000130000000100000000000000080000000a0000008007000038040000010000000100000000200000002000000400020000000000080000000b0000000000000001000000050002000000000028000000130000000100000000000000080000000b0000003c0000000100000001000000010000003c00000001000000";
    const BUFFERS_POD: &str = "600000000f000000040004000500000001000000000000001c00000013000000010000000000000004000000040000000400000002000000080000000000000006000000000000001400000013000000040000000000000004000000040000000800000000000000";
    const HEADER_POD: &str = "380000000f0000000500040006000000010000000000000004000000030000000100000000000000020000000000000004000000040000002000000000000000";

    #[test]
    fn parameters_are_the_same_bytes_as_pipewire_makes() {
        assert_eq!(hex(&wanted(BGRX, &[7, 0x0200_0000_0000_0001], 60)), FORMAT_POD);
        assert_eq!(hex(&buffers(1 << 3)), BUFFERS_POD);
        assert_eq!(hex(&header(32)), HEADER_POD);
    }

    fn bytes(words: &[u64]) -> Vec<u8> {
        words.iter().flat_map(|word| word.to_ne_bytes()).collect()
    }

    #[test]
    fn a_settled_format_is_read_and_everything_else_refused() {
        let settled = |modifier: Option<Value>| {
            let mut entries = vec![(VIDEO_FORMAT, 0, Value::Id(BGRX)), (SIZE, 0, Value::Rectangle(1280, 720))];
            entries.extend(modifier.map(|modifier| (MODIFIER, 0, modifier)));
            bytes(&object(OBJECT_FORMAT, FORMAT, &entries))
        };
        assert_eq!(format(&settled(None)), Some(Answer::Settled(Format { size: (1280, 720), modifier: None })));
        let wanted_format = Some(Answer::Settled(Format { size: (1280, 720), modifier: Some(9) }));
        assert_eq!(format(&settled(Some(Value::Long(9)))), wanted_format);
        assert_eq!(format(&settled(Some(Value::Choice(0, vec![Value::Long(9)])))), wanted_format);
        assert_eq!(format(&bytes(&wanted(BGRX, &[7], 60))), Some(Answer::Open));
        let red_first =
            object(OBJECT_FORMAT, FORMAT, &[(VIDEO_FORMAT, 0, Value::Id(7)), (SIZE, 0, Value::Rectangle(9, 9))]);
        assert_eq!(format(&bytes(&red_first)), None);
        let whole = settled(Some(Value::Long(9)));
        for length in 0..whole.len() {
            assert_eq!(format(&whole[..length]), None, "{length}");
        }
    }

    proptest::proptest! {
        #[test]
        fn nonsense_does_no_harm(mut pod: Vec<u8>, length: u32) {
            let _ = format(&pod);
            let head = [length % 300, 15, OBJECT_FORMAT, FORMAT].map(u32::to_ne_bytes).concat();
            pod.splice(..0, head);
            let _ = format(&pod);
        }
    }
}
