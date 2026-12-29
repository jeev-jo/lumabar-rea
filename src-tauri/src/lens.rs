//! Copies part of the screen as if one window weren't there.
//!
//! Liquid glass needs what is behind the dock. Hiding the dock from screen capture
//! would do it, but then it is missing from everyone's screenshots too. The Windows
//! magnifier can leave a window out of its own picture only.

use std::cell::Cell;

use windows::core::w;
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Gdi::HRGN;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Magnification::{
    MagInitialize, MagSetImageScalingCallback, MagSetWindowFilterList, MagSetWindowSource, MAGIMAGEHEADER,
    MW_FILTERMODE_EXCLUDE, WC_MAGNIFIER,
};
use windows::Win32::UI::WindowsAndMessaging::*;

thread_local! {
    /// Where the callback puts the picture: (step, width, height, pixels).
    static OUT: Cell<Option<(i32, i32, i32, Vec<u8>)>> = const { Cell::new(None) };
}

/// Belongs to the thread that made it.
pub struct Lens {
    host: HWND,
    view: HWND,
    size: (i32, i32),
}

impl Lens {
    /// A lens that sees everything but `skip`.
    pub fn new(skip: HWND) -> windows::core::Result<Self> {
        unsafe {
            MagInitialize().ok()?;
            let module = GetModuleHandleW(None)?;
            // Never shown; the magnifier has to live inside a layered window.
            let host = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                w!("STATIC"),
                None,
                WS_POPUP,
                0, 0, 1, 1,
                None, None, Some(module.into()), None,
            )?;
            let lens = |host| -> windows::core::Result<HWND> {
                let view = CreateWindowExW(Default::default(), WC_MAGNIFIER, None, WS_CHILD | WS_VISIBLE, 0, 0, 1, 1, Some(host), None, Some(module.into()), None)?;
                MagSetImageScalingCallback(view, Some(copy)).ok()?;
                let mut skip = skip;
                MagSetWindowFilterList(view, MW_FILTERMODE_EXCLUDE, 1, &mut skip).ok()?;
                Ok(view)
            };
            match lens(host) {
                Ok(view) => Ok(Lens { host, view, size: (1, 1) }),
                Err(e) => {
                    let _ = DestroyWindow(host);
                    Err(e)
                }
            }
        }
    }

    /// `area` of the screen at 1/`step` size, as BGRA rows from the top.
    pub fn capture(&mut self, area: RECT, step: i32) -> Option<(i32, i32, Vec<u8>)> {
        let (w, h) = (area.right - area.left, area.bottom - area.top);
        unsafe {
            if self.size != (w, h) {
                let _ = SetWindowPos(self.host, None, 0, 0, w, h, SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOMOVE);
                let _ = SetWindowPos(self.view, None, 0, 0, w, h, SWP_NOACTIVATE | SWP_NOZORDER);
                self.size = (w, h);
            }
            OUT.set(Some((step, 0, 0, Vec::new())));
            // Calls `copy` before it returns.
            let ok = MagSetWindowSource(self.view, area).as_bool();
            let (_, w, h, px) = OUT.take()?;
            (ok && !px.is_empty()).then_some((w, h, px))
        }
    }
}

impl Drop for Lens {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.host);
        }
    }
}

unsafe extern "system" fn copy(
    _view: HWND,
    src: *mut core::ffi::c_void,
    head: MAGIMAGEHEADER,
    _dst: *mut core::ffi::c_void,
    _dst_head: MAGIMAGEHEADER,
    _whole: RECT,
    _part: RECT,
    _dirty: HRGN,
) -> windows::core::BOOL {
    if let Some((step, ..)) = OUT.take() {
        let (w, h) = (head.width as usize, head.height as usize);
        let (stride, step_) = (head.stride as usize, step as usize);
        let fits = !src.is_null() && stride >= w * 4 && head.offset as usize + stride * h <= head.cbSize + head.offset as usize;
        let (dw, dh) = (w / step_, h / step_);
        let mut px = Vec::with_capacity(dw * dh * 4);
        if fits {
            let data = unsafe { std::slice::from_raw_parts((src as *const u8).add(head.offset as usize), stride * h) };
            for y in 0..dh {
                let row = &data[y * step_ * stride..];
                for x in 0..dw {
                    px.extend_from_slice(&row[x * step_ * 4..x * step_ * 4 + 4]);
                }
            }
        }
        OUT.set(Some((step, dw as i32, dh as i32, px)));
    }
    true.into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};
    use windows::Win32::Graphics::Gdi::{CreateSolidBrush, GetDC, GetPixel, ReleaseDC};
    use windows::Win32::Foundation::COLORREF;
    use windows::Win32::UI::HiDpi::{SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};

    /// Shows a small pink square in a corner for a moment: `cargo test live_lens -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn live_lens() {
        unsafe extern "system" fn plain(h: HWND, m: u32, w: windows::Win32::Foundation::WPARAM, l: windows::Win32::Foundation::LPARAM) -> windows::Win32::Foundation::LRESULT {
            unsafe { DefWindowProcW(h, m, w, l) }
        }
        unsafe {
            SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let pink = COLORREF(0x00FF00FF);
            let class = WNDCLASSW { lpfnWndProc: Some(plain), lpszClassName: w!("LumaLensTest"), hbrBackground: CreateSolidBrush(pink), ..Default::default() };
            RegisterClassW(&class);
            let h = CreateWindowExW(WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE, w!("LumaLensTest"), None, WS_POPUP, 4, 4, 60, 40, None, None, None, None).unwrap();
            let _ = ShowWindow(h, SW_SHOWNOACTIVATE);
            let end = Instant::now() + Duration::from_millis(400);
            let mut msg = MSG::default();
            while Instant::now() < end {
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    DispatchMessageW(&msg);
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            let dc = GetDC(None);
            let seen = GetPixel(dc, 30, 20);
            ReleaseDC(None, dc);
            let mut lens = Lens::new(h).unwrap();
            let got = lens.capture(RECT { left: 0, top: 0, right: 64, bottom: 44 }, 2);
            let t = Instant::now();
            let mut n = 0;
            while t.elapsed() < Duration::from_secs(1) {
                assert!(lens.capture(RECT { left: 0, top: 1000, right: 1600, bottom: 1100 }, 2).is_some());
                n += 1;
            }
            let _ = DestroyWindow(h);
            println!("{n} dock-sized pictures a second");
            assert_eq!(seen, pink, "an ordinary screenshot shows the window");
            let (w, hh, px) = got.expect("a picture");
            assert_eq!((w, hh, px.len()), (32, 22, 32 * 22 * 4));
            println!("pixel {:?}", &px[(10 * 32 + 15) * 4..][..4]);
            assert!(!px.chunks(4).any(|p| p[..3] == [255, 0, 255]), "the lens leaves it out");
            assert!(px.chunks(4).any(|p| p[..3] != [0, 0, 0]), "but does see something");
        }
    }
}
