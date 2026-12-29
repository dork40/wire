//! Screens and windows of an X server. The server copies the picture into memory of ours, and only when something was drawn
//! or the mouse has moved. The mouse is drawn into it here, since X keeps it apart.
use std::fs::File;
use std::os::fd::AsFd;
use std::os::unix::fs::FileExt;
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::composite::{self, ConnectionExt as _, Redirect};
use x11rb::protocol::damage::{self, ConnectionExt as _, ReportLevel};
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::shm::ConnectionExt as _;
use x11rb::protocol::xfixes::ConnectionExt as _;
use x11rb::protocol::xproto::{
    AtomEnum, ChangeWindowAttributesAux, ConnectionExt as _, EventMask, ImageFormat, ImageOrder, Window,
};
use x11rb::protocol::{Event, shm};
use x11rb::rust_connection::RustConnection;

use super::feed::{Feed, View};
use super::memory_file;
use super::screen::WindowInfo;
use crate::clock::now_us;
use crate::software::Pixels;
use crate::video::Result;

/// How often the mouse is looked at. X tells nobody that it moves.
const MOUSE: Duration = Duration::from_millis(15);
const CLOSED: &str = "the window is closed";

fn text(error: impl std::fmt::Display) -> String {
    format!("X11: {error}")
}

fn connect() -> Result<(RustConnection, Window)> {
    let (connection, screen) = x11rb::connect(None).map_err(text)?;
    let setup = connection.setup();
    let root = setup.roots.get(screen).ok_or("the X server has no screen")?;
    let bits = setup.pixmap_formats.iter().find(|format| format.depth == root.root_depth).map(|f| f.bits_per_pixel);
    if bits != Some(32) || root.root_depth != 24 || setup.image_byte_order != ImageOrder::LSB_FIRST {
        return Err("the X server uses colours that cannot be shared (24 bits are needed)".into());
    }
    let root = root.root;
    Ok((connection, root))
}

/// Name, place and size.
type Monitor = (String, (i16, i16), (u16, u16));

fn monitors(connection: &RustConnection, root: Window) -> Result<Vec<Monitor>> {
    connection.randr_query_version(1, 5).map_err(text)?.reply().map_err(text)?;
    let found = connection.randr_get_monitors(root, true).map_err(text)?.reply().map_err(text)?;
    let name = |atom| Some(connection.get_atom_name(atom).ok()?.reply().ok()?.name);
    let monitors = found.monitors.into_iter().map(|monitor| {
        let name = name(monitor.name).unwrap_or_default();
        (String::from_utf8_lossy(&name).into_owned(), (monitor.x, monitor.y), (monitor.width, monitor.height))
    });
    Ok(monitors.collect())
}

fn property(connection: &RustConnection, of: Window, name: &str) -> Option<Vec<u8>> {
    let atom = connection.intern_atom(true, name.as_bytes()).ok()?.reply().ok()?.atom;
    let reply = connection.get_property(false, of, atom, AtomEnum::ANY, 0, 4096).ok()?.reply().ok()?;
    (!reply.value.is_empty()).then_some(reply.value)
}

fn window(connection: &RustConnection, id: Window) -> WindowInfo {
    let words = |name| property(connection, id, name).map(|value| String::from_utf8_lossy(&value).into_owned());
    // Two texts with a zero after each: the instance and the class.
    let class = words("WM_CLASS").unwrap_or_default();
    WindowInfo {
        id: id.to_string(),
        title: words("_NET_WM_NAME").or_else(|| words("WM_NAME")).unwrap_or_default(),
        app: class.trim_end_matches('\0').rsplit('\0').next().unwrap_or_default().to_owned(),
    }
}

/// Names of the monitors, and the windows.
pub fn targets() -> Result<(Vec<String>, Vec<WindowInfo>)> {
    let (connection, root) = connect()?;
    let ids = property(&connection, root, "_NET_CLIENT_LIST").unwrap_or_default();
    let ids = ids.as_chunks::<4>().0.iter().map(|id| u32::from_ne_bytes(*id));
    let windows = ids.map(|id| window(&connection, id)).collect();
    let monitors = monitors(&connection, root)?.into_iter().map(|(name, ..)| name).collect();
    Ok((monitors, windows))
}

pub enum What {
    Monitor(String),
    /// Its number in X.
    Window(Window),
}

impl What {
    /// `id` as in `targets`.
    pub fn window(id: &str) -> Result<What> {
        Ok(What::Window(id.parse().map_err(|_| "no such window")?))
    }
}

pub fn size_of(what: &What) -> Result<(u32, u32)> {
    let (connection, root) = connect()?;
    let place = Place::of(&connection, root, what)?;
    Ok((place.size.0.into(), place.size.1.into()))
}

/// The part of the root window that is wanted.
#[derive(Clone, Copy, PartialEq)]
struct Place {
    at: (i16, i16),
    size: (u16, u16),
    border: u16,
}

impl Place {
    fn of(connection: &RustConnection, root: Window, what: &What) -> Result<Place> {
        match what {
            What::Monitor(name) => {
                let found = monitors(connection, root)?.into_iter().find(|(known, ..)| known == name);
                let (_, at, size) = found.ok_or("no such display")?;
                Ok(Place { at, size, border: 0 })
            }
            What::Window(id) => {
                let shape = connection.get_geometry(*id).map_err(text)?.reply().map_err(|_| CLOSED)?;
                let at =
                    connection.translate_coordinates(*id, root, 0, 0).map_err(text)?.reply().map_err(|_| CLOSED)?;
                let size = (shape.width, shape.height);
                Ok(Place { at: (at.dst_x, at.dst_y), size, border: shape.border_width })
            }
        }
    }
}

struct Mouse {
    /// From the corner of the picture to the corner of the arrow.
    at: (i32, i32),
    size: (usize, usize),
    /// Alpha, red, green, blue, the colours already multiplied by alpha.
    pixels: Vec<u32>,
}

/// Puts the mouse over a picture of `size`.
fn draw(mouse: &Mouse, picture: &mut [u8], size: (usize, usize)) {
    if mouse.size.0 == 0 {
        return;
    }
    for (y, row) in mouse.pixels.chunks_exact(mouse.size.0).take(mouse.size.1).enumerate() {
        for (x, pixel) in row.iter().enumerate() {
            let (x, y) = (mouse.at.0 + x as i32, mouse.at.1 + y as i32);
            if x < 0 || y < 0 || x as usize >= size.0 || y as usize >= size.1 {
                continue;
            }
            let start = (y as usize * size.0 + x as usize) * 4;
            let Some(under) = picture.get_mut(start..start + 4) else { continue };
            let over = pixel.to_le_bytes();
            let rest = 255 - u32::from(over[3]);
            for (under, over) in under.iter_mut().zip(over) {
                *under = (u32::from(over) + u32::from(*under) * rest / 255).min(255) as u8;
            }
        }
    }
}

pub struct Screen {
    connection: RustConnection,
    root: Window,
    what: What,
    place: Place,
    segment: shm::Seg,
    memory: File,
    pixels: Vec<u8>,
    mouse: Option<(i16, i16)>,
    /// Drawn since the last picture. Also true before the first.
    changed: bool,
    seen: bool,
}

impl Screen {
    pub fn open(what: What) -> Result<Screen> {
        let (connection, root) = connect()?;
        for name in [damage::X11_EXTENSION_NAME, composite::X11_EXTENSION_NAME, shm::X11_EXTENSION_NAME] {
            connection
                .extension_information(name)
                .map_err(text)?
                .ok_or_else(|| format!("the X server lacks the extension {name}, which sharing needs"))?;
        }
        connection.damage_query_version(1, 1).map_err(text)?.reply().map_err(text)?;
        connection.composite_query_version(0, 4).map_err(text)?.reply().map_err(text)?;
        connection.xfixes_query_version(5, 0).map_err(text)?.reply().map_err(text)?;
        let place = Place::of(&connection, root, &what)?;
        let drawn = match what {
            What::Monitor(_) => root,
            What::Window(id) => {
                // The window gets a picture of its own, so nothing in front of it is shared. It ends with our connection.
                connection.composite_redirect_window(id, Redirect::AUTOMATIC).map_err(text)?.check().map_err(text)?;
                let events = ChangeWindowAttributesAux::new().event_mask(EventMask::STRUCTURE_NOTIFY);
                connection.change_window_attributes(id, &events).map_err(text)?.check().map_err(text)?;
                id
            }
        };
        let damage = connection.generate_id().map_err(text)?;
        let level = ReportLevel::NON_EMPTY;
        connection.damage_create(damage, drawn, level).map_err(text)?.check().map_err(text)?;
        let segment = connection.generate_id().map_err(text)?;
        let memory = memory_file("wire-share", 4)?;
        let mut screen = Screen {
            connection,
            root,
            what,
            place,
            segment,
            memory,
            pixels: Vec::new(),
            mouse: None,
            changed: true,
            seen: false,
        };
        screen.attach()?;
        Ok(screen)
    }

    /// Memory for a picture of the size it has now.
    fn attach(&mut self) -> Result<()> {
        self.memory = memory_file("wire-share", self.length())?;
        let copy = self.memory.try_clone().map_err(text)?;
        let far = "the X server cannot share memory with us; it has to run on this computer";
        let request = self.connection.shm_attach_fd(self.segment, copy, false).map_err(text)?;
        request.check().map_err(|_| far.into())
    }

    fn length(&self) -> usize {
        usize::from(self.place.size.0) * usize::from(self.place.size.1) * 4
    }

    /// Reads what the server has said since.
    fn listen(&mut self) -> Result<()> {
        let mut moved = false;
        while let Some(event) = self.connection.poll_for_event().map_err(text)? {
            match event {
                Event::DamageNotify(event) => {
                    self.connection.damage_subtract(event.damage, x11rb::NONE, x11rb::NONE).map_err(text)?;
                    self.changed = true;
                }
                Event::ConfigureNotify(_) | Event::MapNotify(_) | Event::ReparentNotify(_) => moved = true,
                Event::DestroyNotify(_) => return Err(CLOSED.into()),
                _ => {}
            }
        }
        if moved {
            let place = Place::of(&self.connection, self.root, &self.what)?;
            let other_size = place.size != self.place.size;
            self.place = place;
            self.changed = true;
            if other_size {
                self.connection.shm_detach(self.segment).map_err(text)?;
                self.attach()?;
            }
        }
        Ok(())
    }

    /// Where the mouse is on the root window, if it is over what we share.
    fn mouse(&self) -> Result<Option<(i16, i16)>> {
        let mouse = self.connection.query_pointer(self.root).map_err(text)?.reply().map_err(text)?;
        let inside = |at: i16, from: i16, size: u16| (0..i32::from(size)).contains(&(i32::from(at) - i32::from(from)));
        let over = inside(mouse.root_x, self.place.at.0, self.place.size.0)
            && inside(mouse.root_y, self.place.at.1, self.place.size.1);
        Ok(over.then_some((mouse.root_x, mouse.root_y)))
    }

    fn take(&mut self) -> Result<bool> {
        let Place { at, size, border } = self.place;
        let format = ImageFormat::Z_PIXMAP.into();
        let get = |drawable, x: i16, y: i16| {
            let request =
                self.connection.shm_get_image(drawable, x, y, size.0, size.1, u32::MAX, format, self.segment, 0);
            Ok::<_, String>(request.map_err(text)?.reply())
        };
        let answer = match self.what {
            What::Monitor(_) => get(self.root, at.0, at.1)?,
            What::Window(id) => {
                let pixmap = self.connection.generate_id().map_err(text)?;
                let named = self.connection.composite_name_window_pixmap(id, pixmap).map_err(text)?;
                if named.check().is_err() {
                    // Minimised: there is nothing to see until it comes back.
                    return Ok(false);
                }
                let answer = get(pixmap, border as i16, border as i16);
                self.connection.free_pixmap(pixmap).map_err(text)?;
                answer?
            }
        };
        if answer.is_err() {
            // It has just got another size or another place; the server tells us in a moment.
            return Ok(false);
        }
        self.pixels.resize(self.length(), 0);
        self.memory.read_exact_at(&mut self.pixels, 0).map_err(text)?;
        if self.mouse.is_some() {
            let image = self.connection.xfixes_get_cursor_image().map_err(text)?.reply().map_err(text)?;
            let corner = |at: i16, hot: u16, from: i16| i32::from(at) - i32::from(hot) - i32::from(from);
            let mouse = Mouse {
                at: (corner(image.x, image.xhot, at.0), corner(image.y, image.yhot, at.1)),
                size: (image.width.into(), image.height.into()),
                pixels: image.cursor_image,
            };
            draw(&mouse, &mut self.pixels, (size.0.into(), size.1.into()));
        }
        Ok(true)
    }
}

impl Feed for Screen {
    fn next(&mut self, limit: Duration) -> Result<Option<i64>> {
        let deadline = Instant::now() + limit;
        loop {
            self.listen()?;
            let mouse = self.mouse()?;
            if self.changed || mouse != self.mouse {
                self.mouse = mouse;
                self.changed = false;
                let taken = now_us();
                if self.take()? {
                    self.seen = true;
                    return Ok(Some(taken));
                }
            }
            let left = deadline.saturating_duration_since(Instant::now()).min(MOUSE);
            if left.is_zero() {
                return Ok(None);
            }
            // An event may have been read together with the last answer.
            self.listen()?;
            if !self.changed {
                self.connection.flush().map_err(text)?;
                let wait = Timespec { tv_sec: 0, tv_nsec: left.subsec_nanos().into() };
                let _ = poll(&mut [PollFd::new(&self.connection.stream().as_fd(), PollFlags::IN)], Some(&wait));
            }
        }
    }

    fn view(&self) -> Option<View<'_>> {
        let (width, height) = (self.place.size.0.into(), self.place.size.1.into());
        let whole = self.seen && self.pixels.len() == self.length();
        whole.then(|| View::Memory(Pixels { data: &self.pixels, stride: width * 4, width, height }))
    }

    fn size(&self) -> (u32, u32) {
        (self.place.size.0.into(), self.place.size.1.into())
    }

    fn through_memory(&mut self) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_mouse_is_blended_and_stays_inside_the_picture() {
        let half_white = 0x8080_8080;
        let mouse = |at| Mouse { at, size: (2, 2), pixels: vec![0xffff_0000, 0, half_white, 0xff00_00ff] };
        let mut picture = vec![100; 3 * 2 * 4];
        draw(&mouse((1, 0)), &mut picture, (3, 2));
        assert_eq!(picture[4..8], [0, 0, 255, 255], "red covers all");
        assert_eq!(picture[8..12], [100; 4], "transparent changes nothing");
        assert_eq!(picture[16..20], [177; 4], "half of each");
        for at in [(-1, -1), (2, 1), (-9, 0), (i32::MAX - 1, 0)] {
            draw(&mouse(at), &mut picture, (3, 2));
        }
        let broken = Mouse { at: (0, 0), size: (50, 50), pixels: vec![0; 60] };
        draw(&broken, &mut picture, (3, 2));
    }
}
