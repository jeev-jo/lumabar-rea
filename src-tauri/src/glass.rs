//! Liquid glass: the picture behind the dock, for the page to refract.
//!
//! The page asks for a frame; this copies the strip of screen behind the bar
//! (plus a margin, so the rim can bend in light from just outside), scaled down
//! by 2, and returns the raw pixels. If nothing changed since the last frame it
//! returns only a header, so an idle desktop costs a small copy and a hash.
//!
//! The dock must not be in that picture, or it would refract itself. A `Lens` leaves it
//! out while it stays in everybody else's screenshots. Where that doesn't work, the dock
//! is excluded from all screen capture instead.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{mpsc, Mutex, OnceLock};
use std::time::Duration;

use tauri::ipc::Response;
use tauri::{AppHandle, Manager};
use windows::Win32::Foundation::{HWND, LPARAM, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, ReleaseDC, SelectObject,
    SetStretchBltMode, StretchBlt, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, COLORONCOLOR, DIB_RGB_COLORS,
    HGDIOBJ, SRCCOPY,
};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, PeekMessageW, PostThreadMessageW, MSG, PM_NOREMOVE, WM_APP,
    GetSystemMetrics, GetWindowRect, SetWindowDisplayAffinity, SM_CXVIRTUALSCREEN,
    SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, WDA_EXCLUDEFROMCAPTURE, WDA_NONE,
};

use crate::dock;
use crate::lens::Lens;

/// Physical px of screen around the bar that the rim can pull light from.
const MARGIN: i32 = 24;
/// Frames are captured at 1/SCALE size; the glass blurs them anyway.
const SCALE: i32 = 2;

static LAST_HASH: Mutex<u64> = Mutex::new(0);

/// Pictures the lens failed to take in a row. A few are normal (locked screen).
static MISSES: AtomicU32 = AtomicU32::new(0);
const GIVE_UP: u32 = 20;

type Picture = Option<(i32, i32, Vec<u8>)>;
struct Request {
    skip: isize,
    area: RECT,
    reply: mpsc::Sender<Picture>,
}

/// The lens's own thread, which has to handle window messages between pictures.
fn lens_thread() -> &'static (u32, Mutex<mpsc::Sender<Request>>) {
    static THREAD: OnceLock<(u32, Mutex<mpsc::Sender<Request>>)> = OnceLock::new();
    THREAD.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<Request>();
        let (id_tx, id_rx) = mpsc::channel();
        std::thread::spawn(move || unsafe {
            let mut msg = MSG::default();
            // Makes the message queue, so that nothing posted from here on is lost.
            let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
            let _ = id_tx.send(GetCurrentThreadId());
            let mut lens: Option<Lens> = None;
            while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                DispatchMessageW(&msg);
                while let Ok(r) = rx.try_recv() {
                    if lens.is_none() {
                        lens = Lens::new(HWND(r.skip as _)).ok();
                    }
                    let picture = lens.as_mut().and_then(|l| l.capture(r.area, SCALE));
                    if picture.is_none() {
                        lens = None; // start afresh next time
                    }
                    let _ = r.reply.send(picture);
                }
            }
        });
        (id_rx.recv().unwrap_or(0), Mutex::new(tx))
    })
}

fn through_lens(skip: HWND, area: RECT) -> Picture {
    let (id, tx) = lens_thread();
    let (reply, answer) = mpsc::channel();
    tx.lock().unwrap().send(Request { skip: skip.0 as isize, area, reply }).ok()?;
    unsafe { PostThreadMessageW(*id, WM_APP, WPARAM(0), LPARAM(0)).ok()? };
    answer.recv_timeout(Duration::from_secs(1)).ok()?
}

/// Called when the style changes: every style starts out visible to screen capture.
pub fn reset(app: &AppHandle) {
    MISSES.store(0, Ordering::SeqCst);
    set_excluded(app, false);
}

/// Exclude (or stop excluding) the dock from screen capture.
fn set_excluded(app: &AppHandle, on: bool) {
    let Some(w) = app.get_webview_window("main") else { return };
    let Ok(h) = w.hwnd() else { return };
    let affinity = if on { WDA_EXCLUDEFROMCAPTURE } else { WDA_NONE };
    if let Err(e) = unsafe { SetWindowDisplayAffinity(HWND(h.0 as _), affinity) } {
        eprintln!("[glass] display affinity: {e}");
    }
    *LAST_HASH.lock().unwrap() = 0;
}

fn fnv(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for chunk in bytes.chunks(8) {
        let mut v = [0u8; 8];
        v[..chunk.len()].copy_from_slice(chunk);
        h ^= u64::from_le_bytes(v);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Header (6 × u32, little endian): changed, width, height, bar x, bar y (in
/// frame px), scale. Then width × height BGRA pixels, top row first, if changed.
#[tauri::command]
pub async fn glass_frame(app: AppHandle, force: bool) -> Response {
    let header_only = |changed: u32| {
        let mut v = Vec::with_capacity(24);
        for x in [changed, 0, 0, 0, 0, SCALE as u32] {
            v.extend_from_slice(&x.to_le_bytes());
        }
        Response::new(v)
    };
    let Some(w) = app.get_webview_window("main") else { return header_only(0) };
    let Ok(h) = w.hwnd() else { return header_only(0) };
    let hwnd = HWND(h.0 as _);
    // Nobody sees the dock behind a fullscreen app; leave the computer to that.
    if dock::is_covered() {
        return header_only(0);
    }

    let mut bar = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut bar) }.is_err() {
        return header_only(0);
    }
    // Capture the bar plus a margin, kept on screen.
    let (vx, vy, vw, vh) = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    };
    let left = (bar.left - MARGIN).max(vx);
    let top = (bar.top - MARGIN).max(vy);
    let right = (bar.right + MARGIN).min(vx + vw);
    let bottom = (bar.bottom + MARGIN).min(vy + vh);
    let (cw, ch) = (right - left, bottom - top);
    if cw <= 0 || ch <= 0 {
        return header_only(0);
    }
    let (dw, dh) = ((cw / SCALE).max(1), (ch / SCALE).max(1));

    let picture = through_lens(hwnd, RECT { left, top, right, bottom }).filter(|p| (p.0, p.1) == (dw, dh));
    let pixels = if let Some((_, _, px)) = picture {
        if MISSES.swap(0, Ordering::SeqCst) >= GIVE_UP {
            set_excluded(&app, false);
        }
        px
    } else {
        let misses = MISSES.fetch_add(1, Ordering::SeqCst) + 1;
        if misses < GIVE_UP {
            return header_only(0);
        }
        if misses == GIVE_UP {
            eprintln!("[glass] no lens on this PC: hiding the dock from screen capture");
            set_excluded(&app, true);
        }
        unsafe {
        let screen = GetDC(None);
        let mem = CreateCompatibleDC(Some(screen));
        let bi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: dw,
                biHeight: -dh, // top row first
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let Ok(dib) = CreateDIBSection(Some(mem), &bi, DIB_RGB_COLORS, &mut bits, None, 0) else {
            let _ = DeleteDC(mem);
            ReleaseDC(None, screen);
            return header_only(0);
        };
        let old = SelectObject(mem, HGDIOBJ(dib.0));
        // Plain sampling is several times faster than HALFTONE; the shader blurs anyway.
        SetStretchBltMode(mem, COLORONCOLOR);
        let _ = StretchBlt(mem, 0, 0, dw, dh, Some(screen), left, top, cw, ch, SRCCOPY);
        let len = (dw * dh * 4) as usize;
        let copy = std::slice::from_raw_parts(bits as *const u8, len).to_vec();
        SelectObject(mem, old);
        let _ = DeleteObject(HGDIOBJ(dib.0));
        let _ = DeleteDC(mem);
        ReleaseDC(None, screen);
        copy
        }
    };

    let hash = fnv(&pixels);
    {
        let mut last = LAST_HASH.lock().unwrap();
        if !force && *last == hash {
            return header_only(0);
        }
        *last = hash;
    }

    let mut out = Vec::with_capacity(24 + pixels.len());
    for x in [
        1u32,
        dw as u32,
        dh as u32,
        ((bar.left - left) / SCALE) as u32,
        ((bar.top - top) / SCALE) as u32,
        SCALE as u32,
    ] {
        out.extend_from_slice(&x.to_le_bytes());
    }
    out.extend_from_slice(&pixels);
    Response::new(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `cargo test live_glass -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn live_glass() {
        let skip = crate::trayicons::real_taskbar().unwrap();
        let area = RECT { left: 100, top: 100, right: 1500, bottom: 200 };
        let end = std::time::Instant::now() + Duration::from_secs(3);
        let mut n = 0;
        while std::time::Instant::now() < end {
            let (w, h, px) = through_lens(skip, area).expect("a picture");
            assert_eq!((w, h, px.len()), (700, 50, 700 * 50 * 4));
            n += 1;
        }
        println!("{} pictures a second", n / 3);
    }
}
