//! A number drawn into the top left corner of a test picture, so a measurement can tell which picture
//! is on the screen and how old it is. It survives scaling and compression.

const SYNC: u64 = 0b1011_0010;
const BITS: usize = 8 + 32 + 8;
/// Side of one square in a picture 1920 wide. Scales with the picture.
const SQUARE: usize = 16;
/// Rows a reader needs, at full size.
pub const ROWS: usize = SQUARE;
/// Columns it takes, at full size.
pub const WIDTH: usize = BITS * SQUARE;

fn word(value: u32) -> u64 {
    let check = value.to_be_bytes().iter().fold(0x5a_u8, |sum, byte| sum.rotate_left(1) ^ byte);
    SYNC << 40 | u64::from(value) << 8 | u64::from(check)
}

/// Draws into 4-byte pixels of a picture that is 1920 wide.
pub fn draw(pixels: &mut [u8], stride: usize, value: u32) {
    draw_in(pixels, stride, 1920, value);
}

/// The same for a picture `width` pixels wide.
pub fn draw_in(pixels: &mut [u8], stride: usize, width: usize, value: u32) {
    let word = word(value);
    for row in pixels.chunks_mut(stride).take(SQUARE * width / 1920) {
        for (x, pixel) in row.chunks_mut(4).take(WIDTH * width / 1920).enumerate() {
            let bit = x * 1920 / width / SQUARE;
            pixel.fill(if word >> (BITS - 1 - bit) & 1 == 1 { 255 } else { 0 });
        }
    }
}

/// Reads from a brightness plane of a picture `width` pixels wide.
pub fn read(brightness: &[u8], stride: usize, width: usize) -> Option<u32> {
    let mut word_read = 0;
    for bit in 0..BITS {
        let centre = |index: usize| (index * SQUARE + SQUARE / 2) * width / 1920;
        word_read = word_read << 1 | u64::from(*brightness.get(centre(0) * stride + centre(bit))? > 127);
    }
    let value = (word_read >> 8) as u32;
    (word(value) == word_read).then_some(value)
}

/// The same from the top rows of a picture with 4 bytes per pixel.
pub fn read_pixels(pixels: &[u8], stride: usize, width: usize) -> Option<u32> {
    let green: Vec<u8> = pixels.iter().take(stride * ROWS).skip(1).step_by(4).copied().collect();
    read(&green, stride / 4, width)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stamp_is_read_back_and_a_damaged_one_is_not() {
        let mut pixels = vec![90; 1920 * 4 * 20];
        draw(&mut pixels, 1920 * 4, 0xdead_beef);
        let mut brightness: Vec<u8> = pixels.iter().step_by(4).copied().collect();
        assert_eq!(read(&brightness, 1920, 1920), Some(0xdead_beef));
        let mut wide = vec![90; 2560 * 4 * 30];
        draw_in(&mut wide, 2560 * 4, 2560, 77);
        let wide: Vec<u8> = wide.iter().step_by(4).copied().collect();
        assert_eq!(read(&wide, 2560, 2560), Some(77));
        let half: Vec<u8> = brightness.chunks(1920).step_by(2).flat_map(|row| row.iter().step_by(2)).copied().collect();
        assert_eq!(read(&half, 960, 960), Some(0xdead_beef));
        for row in brightness.chunks_mut(1920) {
            row[20 * SQUARE..21 * SQUARE].iter_mut().for_each(|p| *p = 255 - *p);
        }
        assert_eq!(read(&brightness, 1920, 1920), None);
        assert_eq!(read(&[], 1920, 1920), None);
    }
}
