//! What a viewer shows until the first picture is there. Drawn here, so it looks the same everywhere and needs no fonts.

const TEXT: &str = "connecting...";
/// Columns of a letter with the gap behind it, and its rows.
const LETTER: (usize, usize) = (6, 9);
/// Quieter than white: it is only there for a moment.
const COLOUR: u8 = 0xb4;

/// Pixels of 4 bytes, blue first, on black.
pub struct Card {
    pub pixels: Vec<u8>,
    pub width: usize,
    pub height: usize,
}

fn letter(c: char) -> [&'static str; LETTER.1] {
    match c {
        'c' => ["", "", " ####", "#", "#", "#", " ####", "", ""],
        'e' => ["", "", " ###", "#   #", "#####", "#", " ####", "", ""],
        'g' => ["", "", " ####", "#   #", "#   #", "#   #", " ####", "    #", " ###"],
        'i' => ["  #", "", " ##", "  #", "  #", "  #", " ###", "", ""],
        'n' => ["", "", "####", "#   #", "#   #", "#   #", "#   #", "", ""],
        'o' => ["", "", " ###", "#   #", "#   #", "#   #", " ###", "", ""],
        't' => [" #", " #", "####", " #", " #", " #", "  ###", "", ""],
        '.' => ["", "", "", "", "", "", "  #", "", ""],
        _ => [""; LETTER.1],
    }
}

/// How many pixels of the window a dot of the letters is wide.
pub fn dot(window: u32) -> usize {
    (window as usize / 420).clamp(1, 6)
}

/// Width and height with dots of this size.
pub fn size(dot: usize) -> (usize, usize) {
    (TEXT.len() * LETTER.0 * dot, LETTER.1 * dot)
}

pub fn connecting(dot: usize) -> Card {
    let (width, height) = size(dot);
    let mut pixels = vec![0; width * height * 4];
    for (at, c) in TEXT.chars().enumerate() {
        let letter = letter(c);
        for y in 0..height {
            for x in 0..LETTER.0 * dot {
                if letter[y / dot].as_bytes().get(x / dot) == Some(&b'#') {
                    let pixel = (y * width + at * LETTER.0 * dot + x) * 4;
                    pixels[pixel..pixel + 3].fill(COLOUR);
                }
            }
        }
    }
    Card { pixels, width, height }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_letter_is_drawn_and_grows_with_the_window() {
        for c in TEXT.chars() {
            assert!(letter(c).iter().any(|row| row.contains('#')), "{c}");
            assert!(letter(c).iter().all(|row| row.len() < LETTER.0), "{c}");
        }
        let lit = |card: &Card| card.pixels.chunks(4).filter(|pixel| pixel[0] == COLOUR).count();
        let (one, three) = (connecting(1), connecting(3));
        assert_eq!((one.width, one.height, one.pixels.len()), (78, 9, 78 * 9 * 4));
        assert_eq!(lit(&three), lit(&one) * 9);
        assert_eq!([dot(0), dot(1280), dot(9999)], [1, 3, 6]);
        // It fits into every window somebody can still use.
        assert!([100, 420, 1280, 3840].iter().all(|width| connecting(dot(*width)).width <= *width as usize));
    }
}
