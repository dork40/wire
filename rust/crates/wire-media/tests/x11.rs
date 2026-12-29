//! Sharing from an X server without a screen. It draws and moves the mouse, so it only runs on one that is made for it:
//! `scripts/desktop-test.sh x11 <this test> --include-ignored`.
#![cfg(target_os = "linux")]
use std::time::Duration;

use wire_media::linux::feed::{Feed, View};
use wire_media::linux::x11::{Screen, What, size_of, targets};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ConfigureWindowAux, ConnectionExt as _, CreateWindowAux, PropMode, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

const RED: u32 = 0x00ff_0000;
const BLUE: u32 = 0x0000_00ff;
const SOON: Duration = Duration::from_millis(500);

fn window(x: &RustConnection, root: u32, at: (i16, i16), size: (u16, u16), colour: u32) -> u32 {
    let id = x.generate_id().unwrap();
    // Without a window manager in between, so everything is where it is put.
    let look = CreateWindowAux::new().background_pixel(colour).override_redirect(1);
    x.create_window(0, id, root, at.0, at.1, size.0, size.1, 0, WindowClass::COPY_FROM_PARENT, 0, &look).unwrap();
    x.map_window(id).unwrap();
    x.sync().unwrap();
    id
}

/// Red, green, blue of one pixel of the newest picture. Waits until it is the expected one.
fn expect(feed: &mut Screen, at: (usize, usize), colour: u32) {
    let mut found = 0;
    for _ in 0..20 {
        let _ = feed.next(Duration::from_millis(50)).unwrap();
        let Some(View::Memory(picture)) = feed.view() else { continue };
        let start = at.1 * picture.stride + at.0 * 4;
        found = u32::from_le_bytes(picture.data[start..start + 4].try_into().unwrap()) & 0xff_ffff;
        if found == colour {
            return;
        }
    }
    panic!("{found:06x} instead of {colour:06x} at {at:?}");
}

#[test]
#[ignore = "needs an X server of its own"]
fn windows_and_screens_are_shared_as_they_are() {
    if std::env::var("WIRE_DESKTOP_LAB").as_deref() != Ok("1") {
        // Never on the desktop of whoever runs all tests.
        eprintln!("skipped: only inside desktop-test.sh");
        return;
    }
    let (x, screen) = x11rb::connect(None).unwrap();
    let shape = &x.setup().roots[screen];
    let (root, real) = (shape.root, (shape.width_in_pixels.into(), shape.height_in_pixels.into()));
    let mouse = |to: (i16, i16)| {
        x.warp_pointer(x11rb::NONE, root, 0, 0, 0, 0, to.0, to.1).unwrap();
        x.sync().unwrap();
    };
    mouse((1000, 900));
    let red = window(&x, root, (100, 100), (300, 200), RED);
    x.change_property8(PropMode::REPLACE, red, AtomEnum::WM_NAME, AtomEnum::STRING, b"red one").unwrap();
    x.change_property8(PropMode::REPLACE, red, AtomEnum::WM_CLASS, AtomEnum::STRING, b"one\0Painter\0").unwrap();
    let list = x.intern_atom(false, b"_NET_CLIENT_LIST").unwrap().reply().unwrap().atom;
    x.change_property32(PropMode::REPLACE, root, list, AtomEnum::WINDOW, &[red]).unwrap();
    x.sync().unwrap();

    let (monitors, windows) = targets().unwrap();
    assert_eq!(monitors.len(), 1);
    assert_eq!((windows[0].title.as_str(), windows[0].app.as_str()), ("red one", "Painter"));
    let whole = What::Monitor(monitors[0].clone());
    assert_eq!(size_of(&whole).unwrap(), real);
    assert!(size_of(&What::Window(1)).is_err());

    let mut screen = Screen::open(whole).unwrap();
    let mut one = Screen::open(What::window(&windows[0].id).unwrap()).unwrap();
    expect(&mut screen, (150, 150), RED);
    expect(&mut one, (50, 50), RED);
    while one.next(SOON).unwrap().is_some() {}
    assert!(one.next(SOON).unwrap().is_none(), "nothing has changed");

    // Something private in front of it is on the screen but not in the window.
    let blue = window(&x, root, (120, 120), (200, 100), BLUE);
    expect(&mut screen, (150, 150), BLUE);
    x.clear_area(false, red, 0, 0, 0, 0).unwrap();
    x.sync().unwrap();
    expect(&mut one, (50, 50), RED);

    // Partly outside the screen, and another size.
    x.configure_window(red, &ConfigureWindowAux::new().x(-50).width(500).height(333)).unwrap();
    x.sync().unwrap();
    expect(&mut one, (450, 300), RED);
    expect(&mut one, (10, 10), RED);
    assert_eq!(one.size(), (500, 333));

    // Hidden and back.
    x.unmap_window(red).unwrap();
    x.sync().unwrap();
    let _ = one.next(SOON).unwrap();
    x.map_window(red).unwrap();
    x.sync().unwrap();
    expect(&mut one, (450, 300), RED);

    // The mouse is seen where it is, and gone when it has left.
    x.destroy_window(blue).unwrap();
    let differs = |feed: &Screen| match feed.view() {
        Some(View::Memory(picture)) => {
            picture.data.as_chunks::<4>().0.iter().filter(|pixel| pixel[..3] != [0, 0, 255]).count()
        }
        _ => 0,
    };
    while one.next(SOON).unwrap().is_some() {}
    assert_eq!(differs(&one), 0);
    mouse((200, 200));
    assert!(one.next(SOON).unwrap().is_some());
    assert!((5..2000).contains(&differs(&one)), "{} pixels of a mouse", differs(&one));
    mouse((1000, 900));
    assert!(one.next(SOON).unwrap().is_some());
    assert_eq!(differs(&one), 0);

    x.destroy_window(red).unwrap();
    x.sync().unwrap();
    let end = (0..20).find_map(|_| one.next(Duration::from_millis(50)).err());
    assert_eq!(end.as_deref(), Some("the window is closed"));
    assert!(screen.next(SOON).is_ok(), "the screen goes on");
}
