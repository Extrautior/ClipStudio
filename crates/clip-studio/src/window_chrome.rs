//! Integrated Windows title bar.
//!
//! The window keeps its normal `WS_OVERLAPPEDWINDOW` style, so Windows still
//! owns resizing, Snap, Aero Shake, the system menu (Alt+Space or right-click
//! on the caption), minimize/maximize animations, multi-monitor moves and DPI
//! changes. A window subclass only:
//!
//! - removes the caption from the non-client area (`WM_NCCALCSIZE`), keeping
//!   the invisible left/right/bottom resize borders;
//! - answers `WM_NCHITTEST` from the regions egui reports each frame: top
//!   resize edge, `HTCAPTION` for empty title-bar space (drag, double-click
//!   maximize, system menu) and `HTMAXBUTTON` for the maximize button so the
//!   Windows 11 Snap Layouts flyout appears on hover;
//! - performs the maximize button click itself, because `HTMAXBUTTON` input
//!   arrives as non-client messages that egui never sees.

use eframe::egui;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::mem::size_of;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Mutex, OnceLock};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONULL, MONITOR_DEFAULTTOPRIMARY, MONITORINFO,
    MonitorFromPoint, MonitorFromRect,
};
use windows::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    TME_LEAVE, TME_NONCLIENT, TRACKMOUSEEVENT, TrackMouseEvent,
};
use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::{
    GWL_STYLE, GetWindowLongW, GetWindowPlacement, HTCAPTION, HTCLIENT, HTMAXBUTTON, HTTOP,
    HTTOPLEFT, HTTOPRIGHT, IsZoomed, NCCALCSIZE_PARAMS, SM_CXFRAME, SM_CXPADDEDBORDER, SM_CYFRAME,
    SW_MAXIMIZE, SW_RESTORE, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
    SWP_NOZORDER, SetWindowPos, ShowWindow, WINDOWPLACEMENT, WINDOWPLACEMENT_FLAGS, WM_NCCALCSIZE,
    WM_NCDESTROY, WM_NCHITTEST, WM_NCLBUTTONDBLCLK, WM_NCLBUTTONDOWN, WM_NCLBUTTONUP,
    WM_NCMOUSELEAVE, WM_NCMOUSEMOVE, WS_CAPTION,
};

use crate::app::WindowPlacement;

/// Outer physical size used when no valid placement was saved.
const DEFAULT_WINDOW_WIDTH: i32 = 1240;
const DEFAULT_WINDOW_HEIGHT: i32 = 800;
/// Sanity floor for a restored rectangle; the real minimum is enforced by
/// winit's minimum inner size while the user resizes.
const MIN_RESTORE_WIDTH: i32 = 400;
const MIN_RESTORE_HEIGHT: i32 = 300;
const MAX_RESTORE_WIDTH: i32 = 16_384;
const MAX_RESTORE_HEIGHT: i32 = 16_384;

const SUBCLASS_ID: usize = 0x4E54_4353; // "NTCS"
const WM_NCMOUSELEAVE_ID: u32 = WM_NCMOUSELEAVE;

#[derive(Default)]
struct Layout {
    /// Title-bar band in client pixels.
    caption: Option<RECT>,
    /// Interactive egui controls inside the band (nav, buttons).
    holes: Vec<RECT>,
    /// The maximize button in client pixels.
    maximize: Option<RECT>,
}

static LAYOUT: Mutex<Layout> = Mutex::new(Layout {
    caption: None,
    holes: Vec::new(),
    maximize: None,
});
static WINDOW: AtomicIsize = AtomicIsize::new(0);
static MAX_HOVER: AtomicBool = AtomicBool::new(false);
static MAX_PRESSED: AtomicBool = AtomicBool::new(false);
static INSTALLED: AtomicBool = AtomicBool::new(false);
static CONTEXT: OnceLock<egui::Context> = OnceLock::new();

/// Installs the integrated title bar on the eframe window. Returns false when
/// the window could not be subclassed; the app then keeps the native caption
/// and should draw its own bar without window buttons.
pub fn install(window: &impl HasWindowHandle, context: &egui::Context) -> bool {
    let Ok(handle) = window.window_handle() else {
        return false;
    };
    let RawWindowHandle::Win32(handle) = handle.as_raw() else {
        return false;
    };
    let hwnd = HWND(handle.hwnd.get() as *mut _);
    let _ = CONTEXT.set(context.clone());
    let installed =
        unsafe { SetWindowSubclass(hwnd, Some(subclass_proc), SUBCLASS_ID, 0) }.as_bool();
    if installed {
        WINDOW.store(hwnd.0 as isize, Ordering::SeqCst);
        INSTALLED.store(true, Ordering::SeqCst);
        unsafe {
            let _ = SetWindowPos(
                hwnd,
                None,
                0,
                0,
                0,
                0,
                SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }
    installed
}

/// True when the custom title bar owns the window caption.
pub fn installed() -> bool {
    INSTALLED.load(Ordering::SeqCst)
}

fn to_px(rect: egui::Rect, ppp: f32) -> RECT {
    RECT {
        left: (rect.left() * ppp).floor() as i32,
        top: (rect.top() * ppp).floor() as i32,
        right: (rect.right() * ppp).ceil() as i32,
        bottom: (rect.bottom() * ppp).ceil() as i32,
    }
}

/// Publishes this frame's title-bar regions (egui points).
pub fn set_layout(
    caption: egui::Rect,
    holes: &[egui::Rect],
    maximize: Option<egui::Rect>,
    ppp: f32,
) {
    if let Ok(mut layout) = LAYOUT.lock() {
        layout.caption = Some(to_px(caption, ppp));
        layout.holes = holes.iter().map(|rect| to_px(*rect, ppp)).collect();
        layout.maximize = maximize.map(|rect| to_px(rect, ppp));
    }
}

/// Removes the caption regions (e.g. while the preview is fullscreen).
pub fn clear_layout() {
    if let Ok(mut layout) = LAYOUT.lock() {
        *layout = Layout::default();
    }
    MAX_HOVER.store(false, Ordering::SeqCst);
    MAX_PRESSED.store(false, Ordering::SeqCst);
}

pub fn maximize_hovered() -> bool {
    MAX_HOVER.load(Ordering::SeqCst)
}
pub fn maximize_pressed() -> bool {
    MAX_PRESSED.load(Ordering::SeqCst)
}

fn hwnd() -> Option<HWND> {
    let raw = WINDOW.load(Ordering::SeqCst);
    (raw != 0).then_some(HWND(raw as *mut _))
}

pub fn is_maximized() -> bool {
    hwnd().is_some_and(|hwnd| unsafe { IsZoomed(hwnd) }.as_bool())
}

/// Maximize or restore through the shell so Snap state stays consistent.
pub fn toggle_maximize() {
    if let Some(hwnd) = hwnd() {
        unsafe {
            let command = if IsZoomed(hwnd).as_bool() {
                SW_RESTORE
            } else {
                SW_MAXIMIZE
            };
            let _ = ShowWindow(hwnd, command);
        }
    }
}

/// Captures the restored rectangle and maximized state for the next launch.
///
/// `GetWindowPlacement` reports the normal position even while the window is
/// maximized or snapped, so restoring does not remember the full-screen rect.
pub fn current_placement() -> Option<WindowPlacement> {
    let hwnd = hwnd()?;
    let mut placement = WINDOWPLACEMENT {
        length: size_of::<WINDOWPLACEMENT>() as u32,
        flags: WINDOWPLACEMENT_FLAGS::default(),
        showCmd: 0,
        ptMinPosition: POINT::default(),
        ptMaxPosition: POINT::default(),
        rcNormalPosition: RECT::default(),
    };
    unsafe {
        GetWindowPlacement(hwnd, &mut placement).ok()?;
        let rect = placement.rcNormalPosition;
        let width = (rect.right - rect.left).max(0) as u32;
        let height = (rect.bottom - rect.top).max(0) as u32;
        if width == 0 || height == 0 {
            return None;
        }
        Some(WindowPlacement {
            left: rect.left,
            top: rect.top,
            width,
            height,
            maximized: IsZoomed(hwnd).as_bool(),
            saved: true,
        })
    }
}

/// Restores a saved placement, clamped to a currently visible work area.
///
/// A placement on a monitor that no longer exists (or a corrupt rectangle)
/// falls back to a centered window on the primary work area.
pub fn apply_placement(placement: &WindowPlacement) {
    let Some(hwnd) = hwnd() else {
        return;
    };
    let (left, top, width, height) = resolve_placement(placement);
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            None,
            left,
            top,
            width,
            height,
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
        if placement.saved && placement.maximized {
            let _ = ShowWindow(hwnd, SW_MAXIMIZE);
        }
    }
}

fn resolve_placement(placement: &WindowPlacement) -> (i32, i32, i32, i32) {
    let has_rect = placement.saved && placement.width > 0 && placement.height > 0;
    let saved = RECT {
        left: placement.left,
        top: placement.top,
        right: placement.left.saturating_add(placement.width as i32),
        bottom: placement.top.saturating_add(placement.height as i32),
    };
    let work = has_rect
        .then(|| monitor_work_area(saved))
        .flatten()
        .or_else(primary_work_area);
    let Some(work) = work else {
        return (
            100,
            100,
            (placement.width as i32).max(MIN_RESTORE_WIDTH),
            (placement.height as i32).max(MIN_RESTORE_HEIGHT),
        );
    };
    let work_width = (work.right - work.left).max(1);
    let work_height = (work.bottom - work.top).max(1);
    if !has_rect {
        let width = DEFAULT_WINDOW_WIDTH.min(work_width);
        let height = DEFAULT_WINDOW_HEIGHT.min(work_height);
        return (
            work.left + (work_width - width) / 2,
            work.top + (work_height - height) / 2,
            width,
            height,
        );
    }
    let width = (placement.width as i32).clamp(
        MIN_RESTORE_WIDTH.min(work_width),
        MAX_RESTORE_WIDTH.min(work_width),
    );
    let height = (placement.height as i32).clamp(
        MIN_RESTORE_HEIGHT.min(work_height),
        MAX_RESTORE_HEIGHT.min(work_height),
    );
    let left = placement
        .left
        .clamp(work.left, (work.right - width).max(work.left));
    let top = placement
        .top
        .clamp(work.top, (work.bottom - height).max(work.top));
    (left, top, width, height)
}

fn monitor_work_area(rect: RECT) -> Option<RECT> {
    unsafe {
        let monitor = MonitorFromRect(&rect, MONITOR_DEFAULTTONULL);
        if monitor.0.is_null() {
            return None;
        }
        work_area_of(monitor)
    }
}

fn primary_work_area() -> Option<RECT> {
    unsafe {
        let monitor = MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY);
        if monitor.0.is_null() {
            return None;
        }
        work_area_of(monitor)
    }
}

fn work_area_of(monitor: windows::Win32::Graphics::Gdi::HMONITOR) -> Option<RECT> {
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        rcMonitor: RECT::default(),
        rcWork: RECT::default(),
        dwFlags: 0,
    };
    unsafe {
        if GetMonitorInfoW(monitor, &mut info).as_bool() {
            Some(info.rcWork)
        } else {
            None
        }
    }
}

fn contains(rect: &RECT, point: POINT) -> bool {
    point.x >= rect.left && point.x < rect.right && point.y >= rect.top && point.y < rect.bottom
}

fn repaint() {
    if let Some(context) = CONTEXT.get() {
        context.request_repaint();
    }
}

fn has_caption_style(hwnd: HWND) -> bool {
    let style = unsafe { GetWindowLongW(hwnd, GWL_STYLE) } as u32;
    style & WS_CAPTION.0 == WS_CAPTION.0
}

fn frame_metrics(hwnd: HWND) -> (i32, i32) {
    unsafe {
        let dpi = GetDpiForWindow(hwnd);
        let padded = GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi);
        (
            GetSystemMetricsForDpi(SM_CXFRAME, dpi) + padded,
            GetSystemMetricsForDpi(SM_CYFRAME, dpi) + padded,
        )
    }
}

unsafe extern "system" fn subclass_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    unsafe {
        match message {
            WM_NCCALCSIZE if wparam.0 != 0 && has_caption_style(hwnd) => {
                let params = &mut *(lparam.0 as *mut NCCALCSIZE_PARAMS);
                let top = params.rgrc[0].top;
                let result = DefSubclassProc(hwnd, message, wparam, lparam);
                // Keep the default left/right/bottom resize borders, drop the
                // caption. A maximized window overhangs the monitor by the
                // frame thickness, so inset the top by the same amount.
                params.rgrc[0].top = top;
                if IsZoomed(hwnd).as_bool() {
                    params.rgrc[0].top += frame_metrics(hwnd).1;
                }
                result
            }
            WM_NCHITTEST => {
                let hit = DefSubclassProc(hwnd, message, wparam, lparam);
                if hit.0 != HTCLIENT as isize || !has_caption_style(hwnd) {
                    return hit;
                }
                let mut point = POINT {
                    x: (lparam.0 & 0xFFFF) as u16 as i16 as i32,
                    y: ((lparam.0 >> 16) & 0xFFFF) as u16 as i16 as i32,
                };
                let _ = ScreenToClient(hwnd, &mut point);
                let maximized = IsZoomed(hwnd).as_bool();
                if !maximized {
                    let (frame_x, frame_y) = frame_metrics(hwnd);
                    if point.y < frame_y {
                        let mut client = RECT::default();
                        let _ = windows::Win32::UI::WindowsAndMessaging::GetClientRect(
                            hwnd,
                            &mut client,
                        );
                        return LRESULT(if point.x < frame_x * 2 {
                            HTTOPLEFT
                        } else if point.x >= client.right - frame_x * 2 {
                            HTTOPRIGHT
                        } else {
                            HTTOP
                        } as isize);
                    }
                }
                let Ok(layout) = LAYOUT.lock() else {
                    return hit;
                };
                if layout
                    .maximize
                    .as_ref()
                    .is_some_and(|rect| contains(rect, point))
                {
                    return LRESULT(HTMAXBUTTON as isize);
                }
                if layout.holes.iter().any(|rect| contains(rect, point)) {
                    return hit;
                }
                if layout
                    .caption
                    .as_ref()
                    .is_some_and(|rect| contains(rect, point))
                {
                    return LRESULT(HTCAPTION as isize);
                }
                hit
            }
            WM_NCMOUSEMOVE => {
                let over = wparam.0 == HTMAXBUTTON as usize;
                if over != MAX_HOVER.swap(over, Ordering::SeqCst) {
                    repaint();
                }
                if over {
                    let mut track = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE | TME_NONCLIENT,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    let _ = TrackMouseEvent(&mut track);
                } else {
                    MAX_PRESSED.store(false, Ordering::SeqCst);
                }
                DefSubclassProc(hwnd, message, wparam, lparam)
            }
            WM_NCMOUSELEAVE_ID => {
                MAX_HOVER.store(false, Ordering::SeqCst);
                MAX_PRESSED.store(false, Ordering::SeqCst);
                repaint();
                DefSubclassProc(hwnd, message, wparam, lparam)
            }
            WM_NCLBUTTONDOWN | WM_NCLBUTTONDBLCLK if wparam.0 == HTMAXBUTTON as usize => {
                MAX_PRESSED.store(true, Ordering::SeqCst);
                repaint();
                LRESULT(0)
            }
            WM_NCLBUTTONUP if wparam.0 == HTMAXBUTTON as usize => {
                if MAX_PRESSED.swap(false, Ordering::SeqCst) {
                    toggle_maximize();
                }
                repaint();
                LRESULT(0)
            }
            WM_NCDESTROY => {
                let _ = RemoveWindowSubclass(hwnd, Some(subclass_proc), SUBCLASS_ID);
                WINDOW.store(0, Ordering::SeqCst);
                DefSubclassProc(hwnd, message, wparam, lparam)
            }
            _ => DefSubclassProc(hwnd, message, wparam, lparam),
        }
    }
}
