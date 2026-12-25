//! What is on the terminal: everything that is said, and below it the line somebody is typing.
//!
//! With a terminal, a thread reads the keys and this module draws the line again after every text. Without one (a pipe, a
//! test) texts are lines and input is read when it is asked for.
use std::io::{BufRead, IsTerminal, Write};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use crossterm::cursor::{MoveToColumn, MoveUp};
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::terminal::{self, Clear, ClearType};
use crossterm::{cursor, execute, queue, terminal::EnterAlternateScreen, terminal::LeaveAlternateScreen};
use tokio::sync::mpsc;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// Prints one text above the line that is being typed.
#[macro_export]
macro_rules! say {
    ($($text:tt)*) => { $crate::screen::print(&format!($($text)*)) };
}

/// Lines that can be called back with the up key.
const REMEMBERED: usize = 200;
/// Who has just typed is looking at us, also in a terminal that does not report whether it is in front.
const LOOKING: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, PartialEq)]
pub enum Input {
    Line(String),
    /// The text has changed: tell the other person that we are typing.
    Typing,
    /// While a menu is open.
    Key(KeyCode),
    /// Ctrl+T, at any time.
    Microphone,
    End,
}

/// The line somebody is typing, and nothing about terminals.
#[derive(Default)]
struct Editor {
    text: Vec<char>,
    at: usize,
    history: Vec<String>,
    /// Which older line is shown, and what was typed before.
    recalled: Option<(usize, Vec<char>)>,
}

#[derive(Debug, PartialEq)]
enum Did {
    Nothing,
    Moved,
    Changed,
    Finished(String),
    End,
}

impl Editor {
    fn insert(&mut self, text: &str) -> Did {
        for c in text
            .replace("\r\n", "\n")
            .replace('\r', "\n")
            .chars()
            .filter(|c| *c == '\n' || *c == '\t' || !c.is_control())
        {
            self.text.insert(self.at, c);
            self.at += 1;
        }
        Did::Changed
    }

    fn word_before(&self) -> usize {
        let mut at = self.at;
        while at > 0 && self.text[at - 1].is_whitespace() {
            at -= 1;
        }
        while at > 0 && !self.text[at - 1].is_whitespace() {
            at -= 1;
        }
        at
    }

    fn word_after(&self) -> usize {
        let mut at = self.at;
        while at < self.text.len() && self.text[at].is_whitespace() {
            at += 1;
        }
        while at < self.text.len() && !self.text[at].is_whitespace() {
            at += 1;
        }
        at
    }

    fn cut(&mut self, from: usize, to: usize) -> Did {
        self.text.drain(from..to);
        self.at = from;
        Did::Changed
    }

    fn move_to(&mut self, at: usize) -> Did {
        self.at = at.min(self.text.len());
        Did::Moved
    }

    fn recall(&mut self, older: bool) -> Did {
        let position = self.recalled.as_ref().map_or(self.history.len(), |(position, _)| *position);
        let next = if older { position.checked_sub(1) } else { Some(position + 1) };
        let Some(next) = next.filter(|next| *next <= self.history.len()) else { return Did::Nothing };
        let (_, typed) = self.recalled.take().unwrap_or_else(|| (0, std::mem::take(&mut self.text)));
        if next == self.history.len() {
            self.text = typed;
        } else {
            self.text = self.history[next].chars().collect();
            self.recalled = Some((next, typed));
        }
        self.at = self.text.len();
        Did::Moved
    }

    fn finish(&mut self, remember: bool) -> Did {
        let line: String = std::mem::take(&mut self.text).into_iter().collect();
        (self.at, self.recalled) = (0, None);
        if remember && !line.trim().is_empty() && self.history.last() != Some(&line) {
            self.history.push(line.clone());
            let extra = self.history.len().saturating_sub(REMEMBERED);
            self.history.drain(..extra);
        }
        Did::Finished(line)
    }

    /// `secret` lines, like passwords, are not remembered.
    fn key(&mut self, key: KeyEvent, secret: bool) -> Did {
        let (control, alt) = (key.modifiers.contains(KeyModifiers::CONTROL), key.modifiers.contains(KeyModifiers::ALT));
        match key.code {
            // AltGr arrives as both.
            KeyCode::Char(c) if control == alt => self.insert(c.encode_utf8(&mut [0; 4])),
            KeyCode::Char('c') if control => Did::End,
            KeyCode::Char('d') if control && self.text.is_empty() => Did::End,
            KeyCode::Char('a') if control => self.move_to(0),
            KeyCode::Char('e') if control => self.move_to(self.text.len()),
            KeyCode::Char('b') if alt => self.move_to(self.word_before()),
            KeyCode::Char('f') if alt => self.move_to(self.word_after()),
            KeyCode::Char('u') if control => self.cut(0, self.at),
            KeyCode::Char('k') if control => self.cut(self.at, self.text.len()),
            KeyCode::Char('w' | 'h') if control => self.cut(self.word_before(), self.at),
            KeyCode::Backspace if control || alt => self.cut(self.word_before(), self.at),
            KeyCode::Backspace if self.at > 0 => self.cut(self.at - 1, self.at),
            KeyCode::Delete if self.at < self.text.len() => self.cut(self.at, self.at + 1),
            KeyCode::Left if control => self.move_to(self.word_before()),
            KeyCode::Right if control => self.move_to(self.word_after()),
            KeyCode::Left => self.move_to(self.at.saturating_sub(1)),
            KeyCode::Right => self.move_to(self.at + 1),
            KeyCode::Home => self.move_to(0),
            KeyCode::End => self.move_to(self.text.len()),
            KeyCode::Up if !secret => self.recall(true),
            KeyCode::Down if !secret => self.recall(false),
            KeyCode::Enter => self.finish(!secret),
            _ => Did::Nothing,
        }
    }
}

/// Breaks prompt and text into rows. Returns them with the row and column of the cursor.
fn rows(prompt: &str, text: &[char], at: usize, width: usize) -> (Vec<String>, (usize, usize)) {
    let (mut rows, mut column, mut cursor) = (vec![String::new()], 0, (0, 0));
    let shown = |c: char| match c {
        '\n' => '↵',
        '\t' => ' ',
        c => c,
    };
    for (index, c) in
        prompt.chars().map(|c| (None, c)).chain(text.iter().enumerate().map(|(i, c)| (Some(i), shown(*c))))
    {
        let wide = c.width().unwrap_or(0);
        if column + wide > width {
            rows.push(String::new());
            column = 0;
        }
        if index == Some(at) {
            cursor = (rows.len() - 1, column);
        }
        rows.last_mut().expect("there is always one").push(c);
        column += wide;
    }
    if at >= text.len() {
        if column >= width {
            rows.push(String::new());
            column = 0;
        }
        cursor = (rows.len() - 1, column);
    }
    (rows, cursor)
}

struct Screen {
    input: mpsc::UnboundedSender<Input>,
    editor: Editor,
    prompt: String,
    /// A question instead of the prompt, and whether the answer is secret.
    question: Option<(String, bool)>,
    /// Above the line: who is typing, who is speaking.
    status: String,
    /// Rows between the top of what we have drawn and the cursor.
    above: usize,
    /// What was said while a menu covers the screen.
    menu: Option<Vec<String>>,
    in_front: Option<bool>,
    typed: Instant,
}

static SCREEN: Mutex<Option<Screen>> = Mutex::new(None);

fn screen() -> MutexGuard<'static, Option<Screen>> {
    SCREEN.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Screen {
    fn erase(&mut self, out: &mut impl Write) -> std::io::Result<()> {
        if self.above > 0 {
            queue!(out, MoveUp(self.above as u16))?;
        }
        self.above = 0;
        queue!(out, MoveToColumn(0), Clear(ClearType::FromCursorDown))
    }

    fn draw(&mut self, out: &mut impl Write) -> std::io::Result<()> {
        let (width, height) = terminal::size().map_or((80, 24), |(width, height)| (width.max(8), height.max(4)));
        let (width, height) = (usize::from(width), usize::from(height));
        let (prompt, secret) =
            self.question.as_ref().map_or((self.prompt.as_str(), false), |(text, secret)| (text, *secret));
        let nothing = Vec::new();
        let (text, at) = if secret { (&nothing, 0) } else { (&self.editor.text, self.editor.at) };
        let (mut lines, (mut row, column)) = rows(prompt, text, at, width);
        // Of a very long text only the part around the cursor fits.
        let most = height - 2;
        if lines.len() > most {
            let first = row.saturating_sub(most - 1).min(lines.len() - most);
            lines = lines.drain(first..first + most).collect();
            row -= first;
        }
        if !self.status.is_empty() {
            let (status, _) = rows(&self.status, &[], 0, width);
            lines.insert(0, format!("\x1b[2m{}\x1b[0m", status[0]));
            row += 1;
        }
        write!(out, "{}", lines.join("\r\n"))?;
        let below = lines.len() - 1 - row;
        if below > 0 {
            queue!(out, MoveUp(below as u16))?;
        }
        self.above = row;
        queue!(out, MoveToColumn(column as u16))
    }

    /// Everything in one write, so that nothing flickers.
    fn show(&mut self, text: Option<&str>) {
        let mut out = Vec::new();
        let _ = self.erase(&mut out);
        if let Some(text) = text {
            let _ = write!(out, "{}\r\n", text.trim_end_matches('\n').replace('\n', "\r\n"));
        }
        let _ = self.draw(&mut out);
        let mut stdout = std::io::stdout().lock();
        let _ = stdout.write_all(&out).and_then(|()| stdout.flush());
    }

    fn key(&mut self, key: KeyEvent) {
        self.typed = Instant::now();
        if key.code == KeyCode::Char('t') && key.modifiers == KeyModifiers::CONTROL {
            let _ = self.input.send(Input::Microphone);
            return;
        }
        if self.menu.is_some() {
            let _ = self.input.send(Input::Key(key.code));
            return;
        }
        let secret = self.question.as_ref().is_some_and(|(_, secret)| *secret);
        let did = self.editor.key(key, secret);
        self.did(did, secret);
    }

    fn did(&mut self, did: Did, secret: bool) {
        match did {
            Did::Nothing => {}
            Did::Moved => self.show(None),
            Did::Changed => {
                self.show(None);
                if self.question.is_none() {
                    let _ = self.input.send(Input::Typing);
                }
            }
            Did::Finished(line) => {
                let prompt = self.question.take().map_or_else(|| self.prompt.clone(), |(text, _)| text);
                let said = if secret { prompt } else { prompt + &line };
                self.show(Some(&said));
                let _ = self.input.send(Input::Line(line));
            }
            Did::End => drop(self.input.send(Input::End)),
        }
    }
}

/// Text from other people has to go through `wire_core::printable` first.
pub fn print(text: &str) {
    match &mut *screen() {
        None => println!("{text}"),
        Some(Screen { menu: Some(waiting), .. }) => waiting.push(text.to_owned()),
        Some(screen) => screen.show(Some(text)),
    }
}

pub fn set_prompt(prompt: &str) {
    if let Some(screen) = &mut *screen() {
        screen.prompt = prompt.to_owned();
        if screen.menu.is_none() {
            screen.show(None);
        }
    }
}

/// The dim line above the prompt. Empty: none.
pub fn set_status(status: &str) {
    if let Some(screen) = &mut *screen()
        && screen.status != status
    {
        screen.status = status.to_owned();
        if screen.menu.is_none() {
            screen.show(None);
        }
    }
}

pub fn has_status() -> bool {
    screen().as_ref().is_some_and(|screen| !screen.status.is_empty())
}

/// The next line is the answer to this.
pub fn ask(question: &str, secret: bool) {
    match &mut *screen() {
        None => println!("{question}"),
        Some(screen) => {
            screen.question = Some((question.to_owned(), secret));
            screen.editor.text.clear();
            screen.editor.at = 0;
            screen.show(None);
        }
    }
}

pub fn is_terminal() -> bool {
    screen().is_some()
}

/// Whether the user is likely to see what is printed now.
pub fn looking() -> bool {
    screen().as_ref().is_some_and(|screen| screen.in_front.unwrap_or(screen.typed.elapsed() < LOOKING))
}

/// Columns and rows. Without a terminal there is no end to them.
pub fn size() -> (usize, usize) {
    if !is_terminal() {
        return (usize::MAX, usize::MAX);
    }
    terminal::size().map_or((80, 24), |(width, height)| (width.into(), height.into()))
}

/// Weight only, so every terminal can do it and keeps its own colours. Without a terminal: nothing.
#[derive(Clone, Copy)]
pub struct Style(pub bool);

impl Style {
    pub fn bold(self, text: &str) -> String {
        self.with("1", text)
    }

    pub fn dim(self, text: &str) -> String {
        self.with("2", text)
    }

    fn with(self, code: &str, text: &str) -> String {
        if self.0 && !text.is_empty() { format!("\x1b[{code}m{text}\x1b[0m") } else { text.to_owned() }
    }
}

/// What fits into one row. Three dots in one column say that there is more.
pub fn cut(line: &str, width: usize) -> String {
    if line.width() <= width {
        return line.to_owned();
    }
    let mut left = width.saturating_sub(1);
    let fits = |c: &char| {
        let wide = c.width().unwrap_or(0);
        let fits = wide <= left;
        left = if fits { left - wide } else { 0 };
        fits
    };
    let mut text: String = line.chars().take_while(fits).collect();
    text.extend((width > 0).then_some('…'));
    text
}

/// `text` and spaces up to `width` columns.
pub fn pad(text: &str, width: usize) -> String {
    format!("{text}{}", " ".repeat(width.saturating_sub(text.width())))
}

/// Breaks a line between words. The rows after the first begin `hang` columns to the right.
pub fn fold(line: &str, width: usize, hang: usize) -> Vec<String> {
    let hang = hang.min(width / 2);
    let mut rows = vec![String::new()];
    let mut rest = line;
    while !rest.is_empty() {
        let word = rest.find(|c| c != ' ').unwrap_or(rest.len());
        let end = rest[word..].find(' ').map_or(rest.len(), |end| word + end);
        let (piece, after) = rest.split_at(end);
        rest = after;
        let row = rows.last_mut().expect("there is always one");
        if row.width() + piece.width() <= width {
            row.push_str(piece);
            continue;
        }
        if !row.trim().is_empty() {
            rows.push(" ".repeat(hang));
        }
        for c in piece.trim_start().chars() {
            let row = rows.last_mut().expect("there is always one");
            // Longer than a whole row.
            if row.width() + c.width().unwrap_or(0) > width && !row.trim().is_empty() {
                rows.push(" ".repeat(hang));
            }
            rows.last_mut().expect("there is always one").push(c);
        }
    }
    rows
}

/// Covers the screen. False without a terminal. Keys arrive as `Input::Key` until `close_menu`.
pub fn open_menu() -> bool {
    let Some(screen) = &mut *screen() else { return false };
    screen.menu = Some(Vec::new());
    let _ = execute!(std::io::stdout(), EnterAlternateScreen, cursor::Hide);
    true
}

pub fn draw_menu(text: &str) {
    if screen().is_some() {
        // Row by row over the old one, and in one write, so that nothing flickers.
        let mut out = Vec::new();
        let _ = queue!(out, cursor::MoveTo(0, 0));
        // A row is emptied before the text: behind a full one the cursor still stands on its last character.
        let (rows, last) = text.rsplit_once('\n').unwrap_or(("", text));
        for row in rows.lines() {
            let _ = queue!(out, Clear(ClearType::CurrentLine));
            let _ = write!(out, "{row}\r\n");
        }
        let _ = queue!(out, Clear(ClearType::FromCursorDown));
        let _ = write!(out, "{last}");
        let mut stdout = std::io::stdout().lock();
        let _ = stdout.write_all(&out).and_then(|()| stdout.flush());
    }
}

pub fn close_menu() {
    let Some(screen) = &mut *screen() else { return };
    let _ = execute!(std::io::stdout(), LeaveAlternateScreen, cursor::Show);
    for text in screen.menu.take().unwrap_or_default() {
        screen.show(Some(&text));
    }
    screen.show(None);
}

/// Where lines and keys come from.
pub struct Lines {
    ask: std::sync::mpsc::Sender<()>,
    lines: mpsc::UnboundedReceiver<Input>,
    asked: bool,
}

/// Leaves the terminal as it was.
pub struct Restore;

impl Drop for Restore {
    fn drop(&mut self) {
        restore();
    }
}

fn restore() {
    if let Some(mut screen) = screen().take() {
        let mut out = std::io::stdout();
        if screen.menu.is_some() {
            let _ = execute!(out, LeaveAlternateScreen, cursor::Show);
        } else {
            let _ = screen.erase(&mut out);
        }
        let _ = execute!(out, event::DisableBracketedPaste, event::DisableFocusChange);
        let _ = terminal::disable_raw_mode();
    }
}

fn read_keys() {
    while let Ok(event) = event::read() {
        let mut screen = screen();
        let Some(screen) = &mut *screen else { return };
        match event {
            // Windows also reports when a key goes up.
            Event::Key(key) if key.kind != KeyEventKind::Release => screen.key(key),
            Event::Paste(text) if screen.menu.is_none() => {
                let secret = screen.question.as_ref().is_some_and(|(_, secret)| *secret);
                let did = screen.editor.insert(text.trim_end_matches(['\r', '\n']));
                screen.did(did, secret);
            }
            Event::Resize(..) if screen.menu.is_none() => screen.show(None),
            // Draws the menu again.
            Event::Resize(..) => drop(screen.input.send(Input::Key(KeyCode::Null))),
            Event::FocusGained => screen.in_front = Some(true),
            Event::FocusLost => screen.in_front = Some(false),
            _ => {}
        }
    }
    // The terminal is gone.
    if let Some(screen) = &*screen() {
        let _ = screen.input.send(Input::End);
    }
}

/// Reads one line per request. Without a request the thread does not touch the input.
fn read_lines(asked: std::sync::mpsc::Receiver<()>, sender: mpsc::UnboundedSender<Input>) {
    while asked.recv().is_ok() {
        let mut line = String::new();
        let input = match std::io::stdin().lock().read_line(&mut line) {
            Ok(1..) => Input::Line(line.trim_end_matches(['\r', '\n']).to_owned()),
            _ => Input::End,
        };
        if sender.send(input).is_err() {
            return;
        }
    }
}

impl Lines {
    pub fn new() -> (Lines, Restore) {
        let (ask, asked) = std::sync::mpsc::channel();
        let (input, lines) = mpsc::unbounded_channel();
        let dumb = std::env::var_os("TERM").is_some_and(|term| term == "dumb");
        let terminal = !dumb && std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
        if terminal && terminal::enable_raw_mode().is_ok() {
            let _ = execute!(std::io::stdout(), event::EnableBracketedPaste, event::EnableFocusChange);
            *screen() = Some(Screen {
                input,
                editor: Editor::default(),
                prompt: "wire > ".into(),
                question: None,
                status: String::new(),
                above: 0,
                menu: None,
                in_front: None,
                typed: Instant::now(),
            });
            let default = std::panic::take_hook();
            std::panic::set_hook(Box::new(move |panic| {
                // Only when the whole program ends; the lock may be held by the thread that panics.
                if std::thread::current().name() == Some("main") {
                    let _ = terminal::disable_raw_mode();
                }
                default(panic);
            }));
            std::thread::spawn(read_keys);
        } else {
            std::thread::spawn(move || read_lines(asked, input));
        }
        (Lines { ask, lines, asked: false }, Restore)
    }

    /// Can be cancelled without losing anything.
    pub async fn next(&mut self) -> Input {
        if !self.asked && !is_terminal() {
            let _ = self.ask.send(());
            self.asked = true;
        }
        let input = self.lines.recv().await;
        self.asked = false;
        input.unwrap_or(Input::End)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(editor: &mut Editor, keys: &str) -> Did {
        let mut did = Did::Nothing;
        for key in keys.split(' ') {
            let (modifiers, name) = match key.split_once('-') {
                Some(("C", name)) => (KeyModifiers::CONTROL, name),
                Some(("A", name)) => (KeyModifiers::ALT, name),
                _ => (KeyModifiers::NONE, key),
            };
            let code = match name {
                "left" => KeyCode::Left,
                "right" => KeyCode::Right,
                "up" => KeyCode::Up,
                "down" => KeyCode::Down,
                "home" => KeyCode::Home,
                "end" => KeyCode::End,
                "back" => KeyCode::Backspace,
                "del" => KeyCode::Delete,
                "enter" => KeyCode::Enter,
                letter => KeyCode::Char(letter.chars().next().unwrap()),
            };
            did = editor.key(KeyEvent::new(code, modifiers), false);
        }
        did
    }

    fn text(editor: &Editor) -> (String, usize) {
        (editor.text.iter().collect(), editor.at)
    }

    #[test]
    fn a_line_can_be_edited_anywhere() {
        let mut editor = Editor::default();
        editor.insert("one twö three");
        press(&mut editor, "C-w");
        assert_eq!(text(&editor), ("one twö ".into(), 8));
        press(&mut editor, "left left back x home del right");
        assert_eq!(text(&editor), ("ne txö ".into(), 1));
        press(&mut editor, "C-right C-k");
        assert_eq!(text(&editor), ("ne".into(), 2));
        press(&mut editor, "C-left C-u end !");
        assert_eq!(press(&mut editor, "enter"), Did::Finished("ne!".into()));
        assert_eq!(text(&editor), (String::new(), 0));
        assert_eq!(press(&mut editor, "back"), Did::Nothing);
        assert_eq!(press(&mut editor, "C-d"), Did::End);
    }

    #[test]
    fn older_lines_come_back_and_the_unfinished_one_is_kept() {
        let mut editor = Editor::default();
        for line in ["first", "second", "second", " "] {
            editor.insert(line);
            press(&mut editor, "enter");
        }
        editor.insert("dr");
        press(&mut editor, "up");
        assert_eq!(text(&editor).0, "second");
        press(&mut editor, "up up up");
        assert_eq!(text(&editor).0, "first");
        press(&mut editor, "down down down");
        assert_eq!(text(&editor), ("dr".into(), 2));
        editor.text.clear();
        editor.at = 0;
        editor.insert("secret");
        editor.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), true);
        assert!(!editor.history.contains(&"secret".into()));
    }

    #[test]
    fn pasted_text_keeps_its_lines_and_loses_escapes() {
        let mut editor = Editor::default();
        editor.insert("a\r\nb\x1b[31mc");
        assert_eq!(text(&editor).0, "a\nb[31mc");
        assert_eq!(rows("> ", &editor.text, 0, 80).0, ["> a↵b[31mc"]);
    }

    #[test]
    fn rows_break_where_the_terminal_does() {
        let chars: Vec<char> = "abcdef".chars().collect();
        assert_eq!(rows("> ", &chars, 6, 4), (vec!["> ab".into(), "cdef".into(), String::new()], (2, 0)));
        assert_eq!(rows("> ", &chars, 2, 4).1, (1, 0));
        assert_eq!(rows("> ", &[], 0, 4), (vec!["> ".into()], (0, 2)));
        // A wide character does not fit into the last column.
        let wide: Vec<char> = "a你你".chars().collect();
        assert_eq!(rows("> ", &wide, 3, 4), (vec!["> a".into(), "你你".into(), String::new()], (2, 0)));
    }

    #[test]
    fn long_lines_are_cut_with_a_sign_or_folded_between_words() {
        assert_eq!((cut("four", 4), cut("fours", 4), cut("你你你", 4), cut("x", 0)).0, "four");
        assert_eq!([cut("fours", 4), cut("你你你", 4), cut("x", 0)], ["fou…", "你…", ""]);
        assert_eq!((pad("你", 4), pad("long", 2)), ("你  ".into(), "long".into()));
        assert_eq!(fold("all of it fits", 14, 4), ["all of it fits"]);
        assert_eq!(fold("  a  bb cc dd", 9, 5), ["  a  bb", "    cc dd"], "no deeper than half");
        assert_eq!(fold("  a  bb cc dd", 10, 5), ["  a  bb cc", "     dd"]);
        assert_eq!(fold("go /home/somewhere", 8, 2), ["go", "  /home/", "  somewh", "  ere"]);
    }

    #[test]
    fn without_a_terminal_there_are_no_escapes() {
        assert_eq!((Style(false).bold("a"), Style(true).bold("a")), ("a".into(), "\x1b[1ma\x1b[0m".into()));
        assert_eq!(Style(true).dim(""), "");
    }
}
