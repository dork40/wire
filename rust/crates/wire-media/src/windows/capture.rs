//! Windows Graphics Capture for a monitor or one window, and what there is to capture. Pictures stay in the GPU.
//!
//! The `unsafe` here asks Windows about its own windows and monitors, by handles that may go stale at any time: Windows
//! answers with an error then, which is checked.
#![allow(unsafe_code)]
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use windows::Foundation::Metadata::ApiInformation;
use windows::Foundation::{TimeSpan, TypedEventHandler};
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureAccess, GraphicsCaptureAccessKind,
    GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Security::Authorization::AppCapabilityAccess::AppCapabilityAccessStatus;
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, RECT};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::{EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GWL_EXSTYLE, GetWindowLongPtrW, GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindowVisible,
    MONITORINFOF_PRIMARY, WS_EX_TOOLWINDOW,
};
use windows::core::{BOOL, Interface, PWSTR, Result as Win, factory, h};

use super::gpu::{self, Gpu, text};
use crate::desktop::{self, Target, Targets};
use crate::video::Result;

/// Pictures Windows can have on the way to us.
const BUFFERS: i32 = 3;

struct Monitor {
    handle: HMONITOR,
    name: String,
    size: (u32, u32),
    primary: bool,
}

fn wide(text: &[u16]) -> String {
    String::from_utf16_lossy(&text[..text.iter().position(|c| *c == 0).unwrap_or(text.len())])
}

fn size_of_rect(rect: RECT) -> (u32, u32) {
    ((rect.right - rect.left).max(0) as u32, (rect.bottom - rect.top).max(0) as u32)
}

/// The first one is the main monitor.
fn monitors() -> Vec<Monitor> {
    unsafe extern "system" fn add(handle: HMONITOR, _: HDC, _: *mut RECT, list: LPARAM) -> BOOL {
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        // SAFETY: `list` is the vector below, which EnumDisplayMonitors hands back while it runs. The size in
        // `info` tells Windows that it is the longer of the two structures.
        unsafe {
            if GetMonitorInfoW(handle, (&raw mut info).cast::<MONITORINFO>()).as_bool() {
                (*(list.0 as *mut Vec<Monitor>)).push(Monitor {
                    handle,
                    name: wide(&info.szDevice).trim_start_matches(r"\\.\").to_owned(),
                    size: size_of_rect(info.monitorInfo.rcMonitor),
                    primary: info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0,
                });
            }
        }
        true.into()
    }
    let mut list: Vec<Monitor> = Vec::new();
    // SAFETY: see above.
    let _ = unsafe { EnumDisplayMonitors(None, None, Some(add), LPARAM(&raw mut list as isize)) };
    list.sort_by_key(|monitor| (!monitor.primary, monitor.name.clone()));
    list
}

fn title(window: HWND) -> String {
    let mut text = [0; 512];
    // SAFETY: the call gets the buffer with its length.
    let length = unsafe { GetWindowTextW(window, &mut text) };
    String::from_utf16_lossy(&text[..length.max(0) as usize])
}

/// Windows a person would recognise as one.
fn windows() -> Vec<HWND> {
    unsafe extern "system" fn add(window: HWND, list: LPARAM) -> BOOL {
        // SAFETY: `list` is the vector below, which EnumWindows hands back while it runs.
        unsafe { (*(list.0 as *mut Vec<HWND>)).push(window) };
        true.into()
    }
    let mut list: Vec<HWND> = Vec::new();
    // SAFETY: see above.
    let _ = unsafe { EnumWindows(Some(add), LPARAM(&raw mut list as isize)) };
    list.retain(|window| {
        let mut cloaked = 0_u32;
        // SAFETY: the pointer is to a local of the size given.
        unsafe {
            // Programs asleep in the background have windows that are "cloaked".
            let _ = DwmGetWindowAttribute(*window, DWMWA_CLOAKED, (&raw mut cloaked).cast(), size_of::<u32>() as u32);
            let tool = GetWindowLongPtrW(*window, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW.0 != 0;
            IsWindowVisible(*window).as_bool() && cloaked == 0 && !tool
        }
    });
    list
}

/// The program's file name without its ending.
fn program(window: HWND) -> Option<String> {
    let (mut id, mut path) = (0, [0; 1024]);
    let mut length = path.len() as u32;
    // SAFETY: pointers are to locals, the length is that of the buffer, and the handle is closed again.
    unsafe {
        GetWindowThreadProcessId(window, Some(&mut id));
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, id).ok()?;
        let result = QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, PWSTR(path.as_mut_ptr()), &mut length);
        let _ = CloseHandle(process);
        result.ok()?;
    }
    let path = String::from_utf16_lossy(&path[..length as usize]);
    Some(path.rsplit('\\').next()?.trim_end_matches(".exe").to_owned())
}

fn id(window: HWND) -> String {
    format!("{:x}", window.0 as usize)
}

/// What can be shared right now.
pub fn targets() -> Result<Targets> {
    let windows = windows().into_iter().filter_map(|window| {
        let title = Some(title(window)).filter(|title| !title.is_empty())?;
        Some(desktop::Window { id: id(window), title, app: program(window).unwrap_or_default() })
    });
    let mut windows: Vec<desktop::Window> = windows.collect();
    windows.sort_by_key(|window| (window.title.to_lowercase(), window.id.clone()));
    Ok(Targets { monitors: monitors().into_iter().map(|monitor| monitor.name).collect(), windows })
}

fn monitor(name: &str) -> Result<Monitor> {
    monitors().into_iter().find(|monitor| monitor.name == name).ok_or("no such monitor".into())
}

fn window(wanted: &str) -> Result<HWND> {
    // Looked up again, so that a number from elsewhere never reaches Windows as a handle.
    windows().into_iter().find(|window| id(*window) == wanted).ok_or("the window is closed".into())
}

/// Size of a monitor or window. Nothing is captured yet.
pub fn size(target: &Target) -> Result<(u32, u32)> {
    let size = match target {
        Target::Monitor(name) => monitor(name)?.size,
        Target::Window(id) => {
            let (window, mut rect) = (window(id)?, RECT::default());
            // SAFETY: the pointer is to a local of the size given.
            unsafe {
                if IsIconic(window).as_bool() {
                    return Err("the window is minimised".into());
                }
                let bytes = size_of::<RECT>() as u32;
                DwmGetWindowAttribute(window, DWMWA_EXTENDED_FRAME_BOUNDS, (&raw mut rect).cast(), bytes)
                    .map_err(text)?;
            }
            size_of_rect(rect)
        }
    };
    if size.0 < 2 || size.1 < 2 { Err("the window is minimised".into()) } else { Ok(size) }
}

/// Whether Windows lets us choose if it draws its line around what is captured. It asks the user where it wants to know.
pub fn allow_outline(on: bool) -> Result<()> {
    if on {
        return Ok(());
    }
    gpu::start().map_err(text)?;
    let (session, border) = (h!("Windows.Graphics.Capture.GraphicsCaptureSession"), h!("IsBorderRequired"));
    if !ApiInformation::IsPropertyPresent(session, border).unwrap_or(false) {
        return Err(
            "this version of Windows always draws the outline (Windows 11 can leave it out); it stays on".into()
        );
    }
    let answer = GraphicsCaptureAccess::RequestAccessAsync(GraphicsCaptureAccessKind::Borderless);
    match answer.and_then(|answer| answer.join()) {
        Ok(AppCapabilityAccessStatus::Allowed) => Ok(()),
        Ok(AppCapabilityAccessStatus::DeniedByUser) => {
            Err("Windows' privacy settings do not allow sharing without the outline; it stays on".into())
        }
        Ok(_) => Err("this Windows does not allow sharing without the outline; it stays on".into()),
        Err(error) => Err(format!("Windows refused to leave the outline out, so it stays on: {error}")),
    }
}

#[derive(Default)]
struct Latest {
    frame: Option<Direct3D11CaptureFrame>,
    closed: bool,
}

#[derive(Default)]
struct Shared {
    latest: Mutex<Latest>,
    changed: Condvar,
}

impl Shared {
    fn latest(&self) -> MutexGuard<'_, Latest> {
        self.latest.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A running capture. Windows draws a coloured line around the original, unless `desktop::set_outline` says otherwise.
pub struct Capture {
    shared: Arc<Shared>,
    device: IDirect3DDevice,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    outline: bool,
    size: SizeInt32,
}

/// One picture. Windows gets its memory back when this is dropped.
pub struct Captured {
    pub texture: ID3D11Texture2D,
    pub size: (u32, u32),
    /// See `clock`.
    pub taken: i64,
    _frame: Direct3D11CaptureFrame,
}

impl Capture {
    pub fn open(gpu: &Gpu, target: &Target) -> Result<Capture> {
        let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>().map_err(text)?;
        // SAFETY: plain calls; a stale handle is an error.
        let item = unsafe {
            match target {
                Target::Monitor(name) => interop.CreateForMonitor(monitor(name)?.handle),
                Target::Window(id) => interop.CreateForWindow(window(id)?),
            }
        };
        item.and_then(|item| Capture::start(gpu, &item))
            .map_err(|error| format!("Windows does not allow the capture: {error}"))
    }

    fn start(gpu: &Gpu, item: &GraphicsCaptureItem) -> Win<Capture> {
        // SAFETY: plain call.
        let device = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&gpu.device.cast::<IDXGIDevice>()?)? };
        let device: IDirect3DDevice = device.cast()?;
        let size = item.Size()?;
        let format = DirectXPixelFormat::B8G8R8A8UIntNormalized;
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&device, format, BUFFERS, size)?;
        let shared = Arc::new(Shared::default());
        let inside = shared.clone();
        pool.FrameArrived(&TypedEventHandler::new(
            move |pool: windows::core::Ref<'_, Direct3D11CaptureFramePool>, _| {
                if let Ok(frame) = pool.ok()?.TryGetNextFrame() {
                    // The older one goes back to Windows, so there is always room for a newer one.
                    inside.latest().frame = Some(frame);
                    inside.changed.notify_one();
                }
                Ok(())
            },
        ))?;
        let inside = shared.clone();
        item.Closed(&TypedEventHandler::new(move |_, _| {
            inside.latest().closed = true;
            inside.changed.notify_one();
            Ok(())
        }))?;
        let session = pool.CreateCaptureSession(item)?;
        // Windows 11 sends at most 60 per second otherwise. Older versions have no limit and no such setting.
        let _ = session.SetMinUpdateInterval(TimeSpan { Duration: 10_000 });
        let mut capture = Capture { shared, device, pool, session, outline: true, size };
        capture.follow_outline();
        capture.session.StartCapture()?;
        Ok(capture)
    }

    /// Windows changes the line of a running capture at once.
    fn follow_outline(&mut self) {
        let wanted = desktop::outline();
        if wanted == self.outline {
            return;
        }
        match self.session.SetIsBorderRequired(wanted) {
            Ok(()) => self.outline = wanted,
            Err(error) => {
                crate::note(&format!("the outline stays on: {error}"));
                desktop::outline_stays_on();
            }
        }
    }

    /// The newest picture that was not taken yet. `None` when nothing has changed within the limit.
    pub fn next(&mut self, limit: Duration) -> Result<Option<Captured>> {
        self.follow_outline();
        let waiting = |latest: &mut Latest| latest.frame.is_none() && !latest.closed;
        let waited = self.shared.changed.wait_timeout_while(self.shared.latest(), limit, waiting);
        let (mut latest, _) = waited.unwrap_or_else(PoisonError::into_inner);
        if latest.closed {
            return Err("the window is closed".into());
        }
        let Some(frame) = latest.frame.take() else { return Ok(None) };
        drop(latest);
        self.unpack(frame).map(Some).map_err(text)
    }

    fn unpack(&mut self, frame: Direct3D11CaptureFrame) -> Win<Captured> {
        let content = frame.ContentSize()?;
        if (content.Width, content.Height) != (self.size.Width, self.size.Height) && content.Width > 0 {
            self.size = content;
            self.pool.Recreate(&self.device, DirectXPixelFormat::B8G8R8A8UIntNormalized, BUFFERS, content)?;
        }
        let access: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
        // SAFETY: plain call.
        let texture = unsafe { access.GetInterface()? };
        let size = (content.Width.max(0) as u32, content.Height.max(0) as u32);
        Ok(Captured { texture, size, taken: frame.SystemRelativeTime()?.Duration / 10, _frame: frame })
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
        self.shared.latest().frame = None;
    }
}
