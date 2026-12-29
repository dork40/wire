//! A plain window, and pictures in it: from the GPU through a swap chain, or from memory.
//!
//! The window lives on a thread of its own. Windows stops the thread of a window while it is moved or resized, and the
//! pictures have to go on meanwhile.
#![allow(unsafe_code)]
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, mpsc};
use std::thread::JoinHandle;

use windows::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, HWND, LPARAM, LRESULT, RECT, WAIT_OBJECT_0, WPARAM};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Graphics::Dwm::{
    DWM_TIMING_INFO, DWMWA_USE_IMMERSIVE_DARK_MODE, DwmFlush, DwmGetCompositionTimingInfo, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    DXGI_MWA_NO_ALT_ENTER, DXGI_PRESENT, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG,
    DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT, DXGI_SWAP_EFFECT_FLIP_DISCARD, DXGI_USAGE_RENDER_TARGET_OUTPUT,
    IDXGIDevice, IDXGIFactory2, IDXGISwapChain2,
};
use windows::Win32::Graphics::Gdi::{
    BITMAPINFO, BITMAPINFOHEADER, BLACK_BRUSH, BLACKNESS, BeginPaint, COLORONCOLOR, DEVMODEW, DIB_RGB_COLORS,
    ENUM_CURRENT_SETTINGS, EndPaint, EnumDisplaySettingsW, GetDC, GetMonitorInfoW, GetStockObject, HBRUSH, HDC,
    MONITOR_DEFAULTTONEAREST, MONITORINFO, MONITORINFOEXW, MonitorFromWindow, PAINTSTRUCT, PatBlt, ReleaseDC, SRCCOPY,
    SetStretchBltMode, StretchDIBits,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::Power::{ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, SetThreadExecutionState};
use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes, WaitForSingleObject};
use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext};
use windows::Win32::UI::WindowsAndMessaging::{
    AdjustWindowRect, CREATESTRUCTW, CS_HREDRAW, CS_VREDRAW, CW_USEDEFAULT, CreateWindowExW, DefWindowProcW,
    DestroyWindow, DispatchMessageW, GWLP_USERDATA, GetMessageW, GetWindowLongPtrW, IDC_ARROW, LoadCursorW, MSG,
    PostMessageW, PostQuitMessage, RegisterClassW, SW_SHOWNOACTIVATE, SetWindowLongPtrW, ShowWindow, TranslateMessage,
    WINDOW_STYLE, WM_APP, WM_CLOSE, WM_DESTROY, WM_ERASEBKGND, WM_NCCREATE, WM_PAINT, WM_SIZE, WNDCLASSW,
    WS_EX_APPWINDOW, WS_OVERLAPPEDWINDOW, WS_POPUP,
};
use windows::core::{BOOL, Interface, PCWSTR, Result as Win, w};

use super::gpu::{Converter, Gpu, Picture, middle, text};
use crate::card;
use crate::software::Decoded;
use crate::video::{Result, Shown};

const END: u32 = WM_APP + 1;
const FLAGS: DXGI_SWAP_CHAIN_FLAG = DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT;

/// Microseconds of the clock Windows marks pictures with.
pub fn now_us() -> i64 {
    let mut ticks = 0;
    // SAFETY: the pointer is to a local.
    let _ = unsafe { QueryPerformanceCounter(&mut ticks) };
    micros(ticks)
}

fn micros(ticks: i64) -> i64 {
    static FREQUENCY: OnceLock<i64> = OnceLock::new();
    let frequency = *FREQUENCY.get_or_init(|| {
        let mut frequency = 0;
        // SAFETY: the pointer is to a local.
        let _ = unsafe { QueryPerformanceFrequency(&mut frequency) };
        frequency.max(1)
    });
    ticks / frequency * 1_000_000 + ticks % frequency * 1_000_000 / frequency
}

/// CPU time used by this process so far, in microseconds.
pub fn cpu_us() -> i64 {
    let [mut created, mut ended, mut kernel, mut user] = [FILETIME::default(); 4];
    // SAFETY: the pointers are to locals, and the handle stands for this process.
    let _ = unsafe { GetProcessTimes(GetCurrentProcess(), &mut created, &mut ended, &mut kernel, &mut user) };
    [kernel, user].iter().map(|time| (i64::from(time.dwHighDateTime) << 32 | i64::from(time.dwLowDateTime)) / 10).sum()
}

#[derive(Default)]
struct State {
    closed: AtomicBool,
    /// Width and height of the inside.
    size: AtomicU64,
    /// Somebody shows pictures now. Until then the window says that they are coming.
    pictures: AtomicBool,
}

impl State {
    /// Of the inside. Nothing while it is minimised.
    fn size(&self) -> Option<(u32, u32)> {
        let size = self.size.load(Ordering::Relaxed) as u32;
        let size = (size & 0xffff, size >> 16);
        (size.0 > 0 && size.1 > 0).then_some(size)
    }
}

pub struct Window {
    handle: HWND,
    state: Arc<State>,
    thread: Option<JoinHandle<()>>,
}

unsafe extern "system" fn handle(window: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    // SAFETY: the pointer stored at WM_NCCREATE is the State that the window's thread owns until its last message.
    unsafe {
        if message == WM_NCCREATE {
            SetWindowLongPtrW(window, GWLP_USERDATA, (*(l.0 as *const CREATESTRUCTW)).lpCreateParams as isize);
        }
        let state = (GetWindowLongPtrW(window, GWLP_USERDATA) as *const State).as_ref();
        match (message, state) {
            (WM_SIZE, Some(state)) => state.size.store(u64::from(l.0 as u32), Ordering::Relaxed),
            // The one who shows pictures in it takes notice and lets go of it.
            (WM_CLOSE, Some(state)) => state.closed.store(true, Ordering::Relaxed),
            (WM_PAINT, Some(state)) if !state.pictures.load(Ordering::Relaxed) => {
                let mut paint = PAINTSTRUCT::default();
                let context = BeginPaint(window, &mut paint);
                if let Some(inside) = state.size() {
                    say_connecting(context, inside);
                }
                let _ = EndPaint(window, &paint);
            }
            // A picture covers everything, and black before it would flicker.
            (WM_ERASEBKGND, Some(state)) if state.pictures.load(Ordering::Relaxed) => return LRESULT(1),
            (END, _) => drop(DestroyWindow(window)),
            (WM_DESTROY, _) => PostQuitMessage(0),
            _ => return DefWindowProcW(window, message, w, l),
        }
    }
    LRESULT(0)
}

/// How `StretchDIBits` has to read pixels of 4 bytes, the top row first.
fn pixels_of(width: usize, height: usize) -> BITMAPINFO {
    BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width as i32,
            // Negative: the first row is the top one.
            biHeight: -(height as i32),
            biPlanes: 1,
            biBitCount: 32,
            ..Default::default()
        },
        ..Default::default()
    }
}

/// The background is black already.
fn say_connecting(context: HDC, inside: (u32, u32)) {
    let card = card::connecting(card::dot(inside.0));
    let (width, height) = (card.width as i32, card.height as i32);
    let (left, top) = ((inside.0 as i32 - width) / 2, (inside.1 as i32 - height) / 2);
    let info = pixels_of(card.width, card.height);
    let data = Some(card.pixels.as_ptr().cast());
    // SAFETY: the header describes exactly the bytes of the card.
    unsafe {
        StretchDIBits(context, left, top, width, height, 0, 0, width, height, data, &info, DIB_RGB_COLORS, SRCCOPY)
    };
}

/// Makes the window. Its size is that of the inside, in pixels of the monitor.
fn create(title: &str, size: (u32, u32), style: WINDOW_STYLE, place: (i32, i32), state: &State) -> Win<HWND> {
    let title: Vec<u16> = title.encode_utf16().chain([0]).collect();
    let mut outside = RECT { left: 0, top: 0, right: size.0 as i32, bottom: size.1 as i32 };
    // SAFETY: strings end with 0 and outlive the calls; `state` outlives the window, see `open`.
    unsafe {
        SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let instance = GetModuleHandleW(None)?.into();
        let class = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(handle),
            hInstance: instance,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            hbrBackground: HBRUSH(GetStockObject(BLACK_BRUSH).0),
            lpszClassName: w!("wire-share"),
            ..Default::default()
        };
        // Fails for the second window, because the class exists already.
        RegisterClassW(&class);
        AdjustWindowRect(&mut outside, style, false)?;
        let window = CreateWindowExW(
            WS_EX_APPWINDOW,
            w!("wire-share"),
            PCWSTR(title.as_ptr()),
            style,
            place.0,
            place.1,
            outside.right - outside.left,
            outside.bottom - outside.top,
            None,
            None,
            Some(instance),
            Some(std::ptr::from_ref(state).cast::<c_void>()),
        )?;
        // The title bar as dark as the rest. Windows 10 before 2020 does not know it, and it stays as it was.
        let dark = BOOL(1);
        let _ = DwmSetWindowAttribute(
            window,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            (&raw const dark).cast(),
            size_of::<BOOL>() as u32,
        );
        // The keyboard stays where the user is typing.
        let _ = ShowWindow(window, SW_SHOWNOACTIVATE);
        Ok(window)
    }
}

impl Window {
    pub fn open(title: &str, size: (u32, u32)) -> Result<Window> {
        Window::with_style(title, size, WS_OVERLAPPEDWINDOW, (CW_USEDEFAULT, CW_USEDEFAULT))
    }

    /// Without a title bar and borders, at this place. For test pictures.
    pub fn open_bare(title: &str, place: (i32, i32), size: (u32, u32)) -> Result<Window> {
        let window = Window::with_style(title, size, WS_POPUP, place)?;
        window.pictures_begin();
        Ok(window)
    }

    fn with_style(title: &str, size: (u32, u32), style: WINDOW_STYLE, place: (i32, i32)) -> Result<Window> {
        let state = Arc::new(State::default());
        let (inside, title) = (state.clone(), title.to_owned());
        let (tell, answer) = mpsc::channel();
        let thread = std::thread::spawn(move || {
            // Nobody touches the keyboard while watching. Ends with this thread.
            // SAFETY: plain call.
            unsafe { SetThreadExecutionState(ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED) };
            let window = create(&title, size, style, place, &inside);
            let opened = window.is_ok();
            // The handle travels as a number: it only names the window.
            let _ = tell.send(window.map(|window| window.0 as usize).map_err(text));
            let mut message = MSG::default();
            // SAFETY: the pointer is to a local. The loop ends after WM_DESTROY, the last message that uses `inside`.
            unsafe {
                while opened && GetMessageW(&mut message, None, 0, 0).0 > 0 {
                    let _ = TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
            }
        });
        let handle = answer.recv().map_err(text)??;
        Ok(Window { handle: HWND(handle as *mut c_void), state, thread: Some(thread) })
    }

    fn pictures_begin(&self) {
        self.state.pictures.store(true, Ordering::Relaxed);
    }

    pub fn closed(&self) -> bool {
        self.state.closed.load(Ordering::Relaxed)
    }

    /// Of the inside. Nothing while it is minimised.
    pub fn size(&self) -> Option<(u32, u32)> {
        self.state.size()
    }

    /// Microseconds between two pictures of the monitor it is on.
    pub fn refresh(&self) -> i64 {
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        let mut mode = DEVMODEW { dmSize: size_of::<DEVMODEW>() as u16, ..Default::default() };
        // SAFETY: both structures say how long they are.
        let known = unsafe {
            let monitor = MonitorFromWindow(self.handle, MONITOR_DEFAULTTONEAREST);
            GetMonitorInfoW(monitor, (&raw mut info).cast::<MONITORINFO>()).as_bool()
                && EnumDisplaySettingsW(PCWSTR(info.szDevice.as_ptr()), ENUM_CURRENT_SETTINGS, &mut mode).as_bool()
        };
        // 0 and 1 stand for "the usual".
        if known && mode.dmDisplayFrequency > 1 { 1_000_000 / i64::from(mode.dmDisplayFrequency) } else { 16_667 }
    }

    /// Draws a picture from memory. Returns when it will be on the screen.
    pub fn draw(&self, picture: &Decoded) -> Result<i64> {
        let Some(inside) = self.size() else { return Ok(now_us()) };
        if picture.data.len() < picture.width * picture.height * 4 {
            return Err("the picture is incomplete".into());
        }
        let info = pixels_of(picture.width, picture.height);
        let place = middle((picture.width as u32, picture.height as u32), inside);
        let (width, height) = (inside.0 as i32, inside.1 as i32);
        let borders = [
            (0, 0, place.left, height),
            (place.right, 0, width - place.right, height),
            (0, 0, width, place.top),
            (0, place.bottom, width, height - place.bottom),
        ];
        self.pictures_begin();
        // SAFETY: the header describes exactly the bytes checked above, and the device context is given back.
        unsafe {
            let context = GetDC(Some(self.handle));
            if context.is_invalid() {
                return Err("the window is gone".into());
            }
            SetStretchBltMode(context, COLORONCOLOR);
            for (x, y, width, height) in borders.into_iter().filter(|border| border.2 > 0 && border.3 > 0) {
                let _ = PatBlt(context, x, y, width, height, BLACKNESS);
            }
            StretchDIBits(
                context,
                place.left,
                place.top,
                place.right - place.left,
                place.bottom - place.top,
                0,
                0,
                picture.width as i32,
                picture.height as i32,
                Some(picture.data.as_ptr().cast()),
                &info,
                DIB_RGB_COLORS,
                SRCCOPY,
            );
            ReleaseDC(Some(self.handle), context);
        }
        Ok(next_refresh())
    }
}

/// The desktop is put together once per refresh. What is drawn now is on the screen from this time on.
fn next_refresh() -> i64 {
    let mut timing = DWM_TIMING_INFO { cbSize: size_of::<DWM_TIMING_INFO>() as u32, ..Default::default() };
    let now = now_us();
    // SAFETY: the structure says how long it is.
    if unsafe { DwmGetCompositionTimingInfo(HWND::default(), &mut timing) }.is_err() {
        return now;
    }
    let (last, period) = (micros(timing.qpcVBlank as i64), micros(timing.qpcRefreshPeriod as i64).max(1));
    last + ((now - last).div_euclid(period) + 1) * period
}

/// Waits until the desktop has been put together once more. For measuring.
pub fn wait_for_desktop() -> bool {
    // SAFETY: plain call.
    unsafe { DwmFlush() }.is_ok()
}

impl Drop for Window {
    fn drop(&mut self) {
        // SAFETY: plain call; the window is destroyed by its own thread.
        let _ = unsafe { PostMessageW(Some(self.handle), END, WPARAM(0), LPARAM(0)) };
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Shows pictures of the GPU in a window and learns from Windows when the desktop has taken each of them.
pub struct Screen {
    chain: IDXGISwapChain2,
    /// Windows signals it once for every picture it has taken. Ours to close.
    taken: HANDLE,
    size: (u32, u32),
    converter: Option<Converter>,
    /// Handed over and not taken yet. Never more than one, so none is replaced without having been seen.
    waiting: Option<(u64, i64)>,
}

/// Nobody composes a minimised window. A picture for it counts as gone after this time.
const NEVER_TAKEN: i64 = 500_000;

impl Screen {
    pub fn new(gpu: &Gpu, window: &Window) -> Result<Screen> {
        let size = window.size().unwrap_or((1280, 720));
        let (chain, taken) = Screen::create(gpu, window, size).map_err(text)?;
        Ok(Screen { chain, taken, size, converter: None, waiting: None })
    }

    fn create(gpu: &Gpu, window: &Window, size: (u32, u32)) -> Win<(IDXGISwapChain2, HANDLE)> {
        let description = DXGI_SWAP_CHAIN_DESC1 {
            Width: size.0,
            Height: size.1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 3,
            Scaling: DXGI_SCALING_STRETCH,
            // The only way to have pictures shown without a further copy.
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            AlphaMode: DXGI_ALPHA_MODE_IGNORE,
            Flags: FLAGS.0 as u32,
            ..Default::default()
        };
        // SAFETY: the description is a local; the window lives as long as the viewer that owns both.
        unsafe {
            let factory: IDXGIFactory2 = gpu.device.cast::<IDXGIDevice>()?.GetAdapter()?.GetParent()?;
            let chain = factory.CreateSwapChainForHwnd(&gpu.device, window.handle, &description, None, None)?;
            factory.MakeWindowAssociation(window.handle, DXGI_MWA_NO_ALT_ENTER)?;
            let chain: IDXGISwapChain2 = chain.cast()?;
            chain.SetMaximumFrameLatency(1)?;
            let taken = chain.GetFrameLatencyWaitableObject();
            // It begins as if one had been taken.
            WaitForSingleObject(taken, 0);
            Ok((chain, taken))
        }
    }

    /// Whether the desktop has room for another picture.
    pub fn ready(&self) -> bool {
        self.waiting.is_none()
    }

    /// The picture to draw into next, of the size of the window. `None` while there is nothing to see of it.
    pub fn buffer(&mut self, window: &Window) -> Result<Option<(ID3D11Texture2D, (u32, u32))>> {
        let Some(size) = window.size() else { return Ok(None) };
        // SAFETY: nobody keeps a buffer, they are only borrowed for one picture. So they can be made anew.
        unsafe {
            if size != self.size {
                self.size = size;
                self.converter = None;
                self.chain.ResizeBuffers(0, size.0, size.1, DXGI_FORMAT_B8G8R8A8_UNORM, FLAGS).map_err(text)?;
            }
            self.chain.GetBuffer(0).map(|buffer| Some((buffer, size))).map_err(text)
        }
    }

    /// Shows what was drawn, with the next refresh of the monitor. Only when `ready`, otherwise this waits.
    pub fn present(&mut self, number: u64) -> Result<()> {
        // SAFETY: plain call.
        unsafe { self.chain.Present(1, DXGI_PRESENT(0)) }.ok().map_err(text)?;
        self.waiting = Some((number, now_us()));
        Ok(())
    }

    pub fn show(&mut self, gpu: &Gpu, window: &Window, picture: &Picture, number: u64) -> Result<()> {
        let Some((buffer, size)) = self.buffer(window)? else { return Ok(()) };
        if self.converter.as_ref().is_none_or(|converter| (converter.from, converter.to) != (picture.size, size)) {
            self.converter = Some(Converter::new(gpu, picture.size, size)?);
        }
        if let Some(converter) = &self.converter {
            converter.to_window(picture, &buffer)?;
        }
        drop(buffer);
        window.pictures_begin();
        self.present(number)
    }

    /// The picture the desktop has taken since the last call. It is on the monitor with that refresh or the next one.
    /// The time is that of this call, so call it often while a picture waits.
    pub fn shown(&mut self) -> Option<Shown> {
        let (picture, presented) = self.waiting?;
        // SAFETY: the handle is open as long as this value exists.
        if unsafe { WaitForSingleObject(self.taken, 0) } == WAIT_OBJECT_0 {
            self.waiting = None;
            return Some(Shown { picture, at: now_us() });
        }
        if now_us() - presented > NEVER_TAKEN {
            self.waiting = None;
        }
        None
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        // SAFETY: the handle is ours and not used again.
        let _ = unsafe { CloseHandle(self.taken) };
    }
}
