//! Other apps' tray icons (OneDrive, antivirus, VPNs...), shown by the dock's ^ button.
//!
//! Windows has no API for reading them. An app adds an icon by sending a message to
//! the first window of class `Shell_TrayWnd`, normally Explorer's taskbar. We keep a
//! hidden window of that class in front of Explorer's: every message is passed on to
//! Explorer unchanged and answered with Explorer's answer, and icon messages are noted
//! down on the way through.
//!
//! Safety:
//! - Explorer still gets everything, so its own tray stays complete. If the dock ends
//!   for any reason the window goes with it and Windows carries on by itself.
//! - While Explorer is away (restarting) our window is taken down too, so a starting
//!   Explorer never finds another taskbar in its place.
//! - The window carries a property, so our own taskbar code can tell it from the real one.

use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::Serialize;
use tauri::{AppHandle, Emitter};
use windows::core::{w, BOOL, PCWSTR};
use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GdiFlush, GetObjectW, SelectObject,
    BITMAP, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBRUSH, HGDIOBJ,
};
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{SHAllocShared, SHFreeShared, SHLockShared, SHUnlockShared};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::apps;

const CLASS: PCWSTR = w!("Shell_TrayWnd");
const MARK: PCWSTR = w!("LumaAiBar.TrayListener");
const WM_STOP: u32 = WM_APP + 0x4C1;
const TICK: usize = 1;
const EMIT: usize = 2;

// ---------------------------------------------------------------------------
// The message apps send (Shell_NotifyIcon's wire format)
// ---------------------------------------------------------------------------

const SIGNATURE: u32 = 0x3475_3423;
const NIM_ADD: u32 = 0;
const NIM_MODIFY: u32 = 1;
const NIM_DELETE: u32 = 2;
const NIM_SETVERSION: u32 = 4;
const NIF_MESSAGE: u32 = 0x01;
const NIF_ICON: u32 = 0x02;
const NIF_TIP: u32 = 0x04;
const NIF_STATE: u32 = 0x08;
const NIF_GUID: u32 = 0x20;
const NIS_HIDDEN: u32 = 1;

#[derive(Debug, Default, Clone, PartialEq)]
struct Notice {
    op: u32,
    hwnd: u32,
    uid: u32,
    flags: u32,
    callback: u32,
    icon: u32,
    tip: String,
    state: u32,
    state_mask: u32,
    version: u32,
    guid: Option<[u8; 16]>,
}

/// Handles are 32 bits wide on the wire whatever the sender is, so the layout is fixed.
/// Older apps send a shorter structure; what is missing reads as zero.
fn parse(data: &[u8]) -> Option<Notice> {
    let u = |at: usize| data.get(at..at + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap()));
    if u(0)? != SIGNATURE {
        return None;
    }
    let op = u(4)?;
    // NOTIFYICONDATA starts at 8, and says itself how much of it is filled in.
    let size = u(8)? as usize;
    let end = data.len().min(8 + size);
    let f = |at: usize| if 8 + at + 4 <= end { u(8 + at).unwrap_or(0) } else { 0 };
    // The first version's tooltip was 64 characters, later ones 128.
    let tip_len = if size < 280 { 64 } else { 128 };
    let tip: Vec<u16> = data
        .get(32..end.min(32 + tip_len * 2))
        .unwrap_or(&[])
        .chunks_exact(2)
        .map(|b| u16::from_le_bytes([b[0], b[1]]))
        .take_while(|&c| c != 0)
        .collect();
    let flags = f(12);
    let guid = (flags & NIF_GUID != 0 && 8 + 952 <= end)
        .then(|| data[8 + 936..8 + 952].try_into().unwrap());
    Some(Notice {
        op,
        hwnd: f(4),
        uid: f(8),
        flags,
        callback: f(16),
        icon: f(20),
        tip: String::from_utf16_lossy(&tip).trim().to_string(),
        state: f(280),
        state_mask: f(284),
        version: f(800),
        guid,
    })
}

// ---------------------------------------------------------------------------
// The list
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
struct Icon {
    id: u64,
    hwnd: u32,
    uid: u32,
    guid: Option<[u8; 16]>,
    callback: u32,
    version: u32,
    /// The app was seen asking for `version`. If not, the message may have been missed.
    version_known: bool,
    tip: String,
    hidden: bool,
    /// Its app has been told once that the icon is missing (see `should_add_again`).
    prompted: bool,
    image: Option<String>,
    tone: &'static str,
}

static ICONS: Mutex<Vec<Icon>> = Mutex::new(Vec::new());
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// Volume, network and battery: the dock has its own for these.
/// 7820AE73/74/75-23E3-4229-82C1-E41CB67D5B9C, first field little-endian.
fn is_system_icon(guid: &Option<[u8; 16]>) -> bool {
    guid.is_some_and(|g| {
        matches!(g[0], 0x73..=0x75) && g[1..] == [0xAE, 0x20, 0x78, 0xE3, 0x23, 0x29, 0x42, 0x82, 0xC1, 0xE4, 0x1C, 0xB6, 0x7D, 0x5B, 0x9C]
    })
}

/// Take in one message. `accepted` is Explorer's answer to it. True if the list changed.
fn apply(icons: &mut Vec<Icon>, n: &Notice, accepted: bool, draw: impl Fn(u32) -> Option<(String, &'static str)>) -> bool {
    let at = icons.iter().position(|i| match (&i.guid, &n.guid) {
        (Some(a), Some(b)) => a == b,
        _ => i.hwnd == n.hwnd && i.uid == n.uid,
    });
    match n.op {
        NIM_DELETE => return at.map(|i| icons.remove(i)).is_some(),
        NIM_ADD | NIM_MODIFY | NIM_SETVERSION => {}
        _ => return false,
    }
    let at = match at {
        Some(i) => i,
        // Changing an icon Explorer doesn't have either: the app will add it next.
        None if n.op != NIM_ADD && !accepted => return false,
        None => {
            icons.push(Icon {
                id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
                hwnd: n.hwnd,
                uid: n.uid,
                guid: n.guid,
                ..Default::default()
            });
            icons.len() - 1
        }
    };
    let i = &mut icons[at];
    if n.op == NIM_SETVERSION {
        i.version = n.version;
        i.version_known = true;
        return false;
    }
    // Many apps fill the version in on every message, which helps if theirs was missed.
    // (The same field can hold a time in milliseconds, so only these two count.)
    if !i.version_known && matches!(n.version, 3 | 4) {
        i.version = n.version;
    }
    if n.hwnd != 0 {
        i.hwnd = n.hwnd; // the same guid, from a restarted app
    }
    if n.flags & NIF_MESSAGE != 0 {
        i.callback = n.callback;
    }
    // An icon added again can start out blank; keep what it said before.
    if n.flags & NIF_TIP != 0 && !(n.op == NIM_ADD && n.tip.is_empty()) {
        i.tip = n.tip.clone();
    }
    if n.flags & NIF_STATE != 0 && n.state_mask & NIS_HIDDEN != 0 {
        i.hidden = n.state & NIS_HIDDEN != 0;
    }
    if n.flags & NIF_ICON != 0 {
        match draw(n.icon) {
            Some((image, tone)) => (i.image, i.tone) = (Some(image), tone),
            None => i.image = None,
        }
    }
    true
}

/// Some apps (Windows Security) answer `ask_for_icons` by updating the icon they already
/// have, without saying where its clicks go. Told that the icon is missing, they add it
/// again in full. Once per icon, in case an app doesn't.
fn should_add_again(icons: &mut [Icon], n: &Notice) -> bool {
    if n.op != NIM_MODIFY {
        return false;
    }
    let found = icons.iter_mut().find(|i| match (&i.guid, &n.guid) {
        (Some(a), Some(b)) => a == b,
        _ => i.hwnd == n.hwnd && i.uid == n.uid,
    });
    found.is_some_and(|i| i.callback == 0 && !std::mem::replace(&mut i.prompted, true))
}

/// An app's icon handle as a PNG data URL, and whether it is a plain "light" or "dark"
/// symbol that could vanish on a background of the same shade.
fn draw_icon(handle: u32) -> Option<(String, &'static str)> {
    if handle == 0 {
        return None;
    }
    let icon = HICON(handle as i32 as isize as _);
    unsafe {
        let mut info = ICONINFO::default();
        GetIconInfo(icon, &mut info).ok()?;
        let mut bm = BITMAP::default();
        let source = if info.hbmColor.is_invalid() { info.hbmMask } else { info.hbmColor };
        GetObjectW(HGDIOBJ(source.0), size_of::<BITMAP>() as i32, Some(&mut bm as *mut _ as *mut _));
        // A mask on its own holds two pictures, one above the other.
        let (w, h) = (bm.bmWidth, if info.hbmColor.is_invalid() { bm.bmHeight / 2 } else { bm.bmHeight });
        let _ = DeleteObject(HGDIOBJ(info.hbmColor.0));
        let _ = DeleteObject(HGDIOBJ(info.hbmMask.0));
        if !(1..=256).contains(&w) || !(1..=256).contains(&h) {
            return None;
        }
        // Drawn on black and on white: what differs is how see-through it is. Works for
        // icons with and without transparency of their own.
        let black = paint(icon, w, h, 0)?;
        let white = paint(icon, w, h, 255)?;
        let mut px = black;
        let (mut seen, mut light, mut dark) = (0u32, 0u32, 0u32);
        for (p, q) in px.chunks_exact_mut(4).zip(white.chunks_exact(4)) {
            let clear = (0..3).map(|c| q[c].saturating_sub(p[c])).min().unwrap_or(0);
            p[3] = 255 - clear;
            for c in 0..3 {
                p[c] = p[c].min(p[3]);
            }
            if p[3] > 128 {
                seen += 1;
                let (lo, hi) = (*p[..3].iter().min().unwrap() as u32, *p[..3].iter().max().unwrap() as u32);
                let (lo, hi) = (lo * 255 / p[3] as u32, hi * 255 / p[3] as u32);
                light += (lo > 200) as u32;
                dark += (hi < 70) as u32;
            }
        }
        if px.chunks_exact(4).all(|p| p[3] == 0) {
            return None;
        }
        let tone = if seen > 0 && light * 100 >= seen * 95 {
            "light"
        } else if seen > 0 && dark * 100 >= seen * 95 {
            "dark"
        } else {
            ""
        };
        Some((apps::encode_png(&mut px, w as u32, h as u32)?, tone))
    }
}

unsafe fn paint(icon: HICON, w: i32, h: i32, background: u8) -> Option<Vec<u8>> {
    unsafe {
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        let dib = CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut bits, None, 0).ok()?;
        let len = (w * h * 4) as usize;
        std::ptr::write_bytes(bits as *mut u8, background, len);
        let dc = CreateCompatibleDC(None);
        let old = SelectObject(dc, HGDIOBJ(dib.0));
        let ok = DrawIconEx(dc, 0, 0, icon, w, h, 0, Some(HBRUSH::default()), DI_NORMAL).is_ok();
        let _ = GdiFlush();
        let out = ok.then(|| std::slice::from_raw_parts(bits as *const u8, len).to_vec());
        SelectObject(dc, old);
        let _ = DeleteDC(dc);
        let _ = DeleteObject(HGDIOBJ(dib.0));
        out
    }
}

// ---------------------------------------------------------------------------
// The window
// ---------------------------------------------------------------------------

static WANTED: AtomicBool = AtomicBool::new(false);
static RUNNING: AtomicBool = AtomicBool::new(false);
static WINDOW: AtomicIsize = AtomicIsize::new(0);
static REAL: AtomicIsize = AtomicIsize::new(0);
static ASKING: Mutex<Asking> = Mutex::new(Asking::new());

/// When to ask apps for their icons. Explorer's taskbar can come in front of us for a
/// moment, and what apps send meanwhile is lost: an icon, or the version that decides how
/// it is clicked. If that happens while they are answering, ask again.
struct Asking {
    since: Option<Instant>,
    asked: u32,
    last: Duration,
    missed: bool,
}

impl Asking {
    const ANSWERS: Duration = Duration::from_secs(3);
    const MOST: u32 = 5;
    /// Apps start, and Explorer moves about, mostly in the first minute.
    const BUSY: Duration = Duration::from_secs(60);

    const fn new() -> Self {
        Asking { since: None, asked: 0, last: Duration::ZERO, missed: false }
    }

    /// Called on every tick, `now` after the window was made. True to ask now.
    fn tick(&mut self, now: Duration, in_front: bool) -> bool {
        let answering = self.asked > 0 && now - self.last < Self::ANSWERS;
        if !in_front {
            self.missed |= answering;
            return false;
        }
        let ask = self.asked == 0 || (self.missed && !answering && self.asked < Self::MOST);
        if ask {
            self.asked += 1;
            self.last = now;
            self.missed = false;
        }
        ask
    }
}
/// What to do when the list changes. A callback, so the tests don't pull in Tauri.
static ON_CHANGE: Mutex<Option<Box<dyn Fn() + Send>>> = Mutex::new(None);

/// Is this the dock's stand-in rather than Explorer's taskbar? Works from any process.
pub fn is_ours(hwnd: HWND) -> bool {
    unsafe { !GetPropW(hwnd, MARK).is_invalid() }
}

/// Explorer's own main taskbar window.
pub fn real_taskbar() -> Option<HWND> {
    let mut after = None;
    loop {
        let h = unsafe { FindWindowExW(None, after, CLASS, None) }.ok()?;
        if !is_ours(h) {
            return Some(h);
        }
        after = Some(h);
    }
}

/// Start or stop listening, to match the setting.
pub fn set_enabled(app: &AppHandle, on: bool) {
    let app = app.clone();
    *ON_CHANGE.lock().unwrap() = Some(Box::new(move || {
        let _ = app.emit("tray-changed", ());
    }));
    WANTED.store(on, Ordering::SeqCst);
    if on {
        start();
    } else {
        stop();
    }
}

fn start() {
    if RUNNING.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(|| {
        while WANTED.load(Ordering::SeqCst) {
            if real_taskbar().is_some() {
                if let Err(e) = listen() {
                    eprintln!("[tray] cannot listen for tray icons: {e}");
                    std::thread::sleep(Duration::from_secs(10));
                }
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        ICONS.lock().unwrap().clear();
        RUNNING.store(false, Ordering::SeqCst);
        // Switched back on while this was winding down.
        if WANTED.load(Ordering::SeqCst) {
            start();
        }
    });
}

pub fn stop() {
    WANTED.store(false, Ordering::SeqCst);
    let h = WINDOW.load(Ordering::SeqCst);
    if h != 0 {
        unsafe {
            let _ = PostMessageW(Some(HWND(h as _)), WM_STOP, WPARAM(0), LPARAM(0));
        }
    }
}

/// Stand in front of Explorer's taskbar until told to stop or Explorer goes away.
fn listen() -> windows::core::Result<()> {
    unsafe {
        let module = GetModuleHandleW(None)?;
        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: module.into(),
            lpszClassName: CLASS,
            ..Default::default()
        };
        RegisterClassW(&class); // fails harmlessly when already registered
        let real = real_taskbar().unwrap_or_default();
        REAL.store(real.0 as isize, Ordering::SeqCst);
        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST,
            CLASS,
            None,
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(module.into()),
            None,
        )?;
        if let Err(e) = SetPropW(hwnd, MARK, Some(HANDLE(1 as _))) {
            let _ = DestroyWindow(hwnd);
            return Err(e);
        }
        // Apps with fewer rights may talk to the taskbar; let them talk to us too.
        let _ = ChangeWindowMessageFilterEx(hwnd, WM_COPYDATA, MSGFLT_ALLOW, None);
        WINDOW.store(hwnd.0 as isize, Ordering::SeqCst);
        *ASKING.lock().unwrap() = Asking { since: Some(Instant::now()), ..Asking::new() };
        keep_in_front(hwnd, real);
        SetTimer(Some(hwnd), TICK, 10, None);
        // Stopped while this was being set up.
        if !WANTED.load(Ordering::SeqCst) {
            let _ = DestroyWindow(hwnd);
        }

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            DispatchMessageW(&msg);
        }
    }
    Ok(())
}

/// Apps find the taskbar by looking for the first window of its class. Ours is never
/// shown; it has the real one's rectangle, for apps that measure it.
/// True if it was already in front.
fn keep_in_front(hwnd: HWND, real: HWND) -> bool {
    unsafe {
        let first = FindWindowW(CLASS, None).unwrap_or_default();
        let (mut a, mut b) = (RECT::default(), RECT::default());
        let _ = GetWindowRect(real, &mut a);
        let _ = GetWindowRect(hwnd, &mut b);
        if first != hwnd || a != b {
            let _ = SetWindowPos(
                hwnd,
                Some(HWND_TOPMOST),
                a.left,
                a.top,
                a.right - a.left,
                a.bottom - a.top,
                SWP_NOACTIVATE | SWP_NOSENDCHANGING,
            );
        }
        first == hwnd
    }
}

/// Tell apps the taskbar is new, as Explorer does when it starts: they add their icons
/// again. Not Explorer itself, and not the dock (it would register its space twice).
fn ask_for_icons() {
    unsafe extern "system" fn tell(hwnd: HWND, l: LPARAM) -> BOOL {
        let (msg, skip) = unsafe { &mut *(l.0 as *mut (u32, std::collections::HashMap<u32, bool>)) };
        let pid = apps::window_pid(hwnd);
        let skipped = *skip.entry(pid).or_insert_with(|| {
            let exe = apps::process_exe(pid).unwrap_or_default().to_lowercase();
            exe.ends_with("\\explorer.exe") || exe.ends_with("\\luma-ai-bar.exe") || pid == std::process::id()
        });
        if !skipped {
            unsafe {
                let _ = SendNotifyMessageW(hwnd, *msg, WPARAM(0), LPARAM(0));
            }
        }
        BOOL(1)
    }
    unsafe {
        let mut ctx = (RegisterWindowMessageW(w!("TaskbarCreated")), std::collections::HashMap::<u32, bool>::new());
        let _ = EnumWindows(Some(tell), LPARAM(&mut ctx as *mut _ as isize));
    }
}

/// Pass a message on to Explorer and bring back its answer.
fn forward(msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let real = HWND(REAL.load(Ordering::SeqCst) as _);
    let mut result = 0usize;
    unsafe {
        SendMessageTimeoutW(real, msg, w, l, SMTO_ABORTIFHUNG, 4000, Some(&mut result));
    }
    LRESULT(result as isize)
}

/// A question about screen space (SHAppBarMessage). Explorer answers some of them through
/// shared memory made for the process that owns the taskbar window, which it takes to be
/// us. Swap it for memory made for Explorer, and copy the answer back.
fn forward_appbar(w: WPARAM, l: LPARAM) -> LRESULT {
    // 40 bytes of APPBARDATA, the question, the memory handle at 48, its process at 56.
    const DATA: usize = 40;
    const HANDLE_AT: usize = 48;
    const PID_AT: usize = 56;
    unsafe {
        let cd = &*(l.0 as *const COPYDATASTRUCT);
        if cd.lpData.is_null() || cd.cbData as usize != 64 {
            return forward(WM_COPYDATA, w, l);
        }
        let mut msg: [u8; 64] = std::ptr::read_unaligned(cd.lpData as *const [u8; 64]);
        let theirs = HANDLE(usize::from_le_bytes(msg[HANDLE_AT..PID_AT].try_into().unwrap()) as _);
        let their_pid = u32::from_le_bytes(msg[PID_AT..PID_AT + 4].try_into().unwrap());
        if theirs.is_invalid() {
            return forward(WM_COPYDATA, w, l);
        }
        let shared = SHLockShared(theirs, their_pid) as *mut u8;
        if shared.is_null() {
            return forward(WM_COPYDATA, w, l);
        }
        let explorer = apps::window_pid(HWND(REAL.load(Ordering::SeqCst) as _));
        let ours = SHAllocShared(Some(shared as *const _), DATA as u32, explorer);
        let mut answer = LRESULT(0);
        if !ours.is_invalid() {
            msg[HANDLE_AT..PID_AT].copy_from_slice(&(ours.0 as usize).to_le_bytes());
            msg[PID_AT..PID_AT + 4].copy_from_slice(&explorer.to_le_bytes());
            let copy = COPYDATASTRUCT { dwData: cd.dwData, cbData: 64, lpData: msg.as_mut_ptr() as *mut _ };
            answer = forward(WM_COPYDATA, w, LPARAM(&copy as *const _ as isize));
            let back = SHLockShared(ours, explorer) as *const u8;
            if !back.is_null() {
                std::ptr::copy_nonoverlapping(back, shared, DATA);
                let _ = SHUnlockShared(back as *const _);
            }
            let _ = SHFreeShared(ours, explorer);
        }
        let _ = SHUnlockShared(shared as *const _);
        answer
    }
}

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_COPYDATA if l.0 != 0 => {
                let cd = &*(l.0 as *const COPYDATASTRUCT);
                if cd.dwData == 0 {
                    return forward_appbar(w, l);
                }
                let answer = forward(msg, w, l);
                // 1 = an icon; the rest (such as where an icon is) is Explorer's business.
                if cd.dwData == 1 && !cd.lpData.is_null() {
                    let data = std::slice::from_raw_parts(cd.lpData as *const u8, cd.cbData as usize);
                    if let Some(n) = parse(data) {
                        if apply(&mut ICONS.lock().unwrap(), &n, answer.0 != 0, draw_icon) {
                            SetTimer(Some(hwnd), EMIT, 150, None);
                        }
                        // Explorer refuses an icon it already has, which is what happens after
                        // `ask_for_icons`. The icon is there, so don't let the app think it failed.
                        if n.op == NIM_ADD {
                            return LRESULT(1);
                        }
                        if should_add_again(&mut ICONS.lock().unwrap(), &n) {
                            return LRESULT(0);
                        }
                    }
                }
                answer
            }
            WM_TIMER if w.0 == TICK => {
                let real = HWND(REAL.load(Ordering::SeqCst) as _);
                if !IsWindow(Some(real)).as_bool() {
                    let _ = DestroyWindow(hwnd);
                    return LRESULT(0);
                }
                // Windows can take a moment to bring us forward. Asking any sooner would
                // send the answers to Explorer.
                let in_front = keep_in_front(hwnd, real);
                let (ask, settled) = {
                    let mut a = ASKING.lock().unwrap();
                    let now = a.since.map_or(Duration::ZERO, |s| s.elapsed());
                    let settled = now > Asking::BUSY && !cfg!(test);
                    if settled {
                        a.since = None;
                    }
                    (a.since.is_some() && a.tick(now, in_front), settled)
                };
                if ask {
                    ask_for_icons();
                }
                if settled {
                    SetTimer(Some(hwnd), TICK, 100, None);
                }
                // Icons of apps that ended without removing them.
                let gone = {
                    let mut icons = ICONS.lock().unwrap();
                    let before = icons.len();
                    icons.retain(|i| IsWindow(Some(window_of(i.hwnd))).as_bool());
                    icons.len() != before
                };
                if gone {
                    changed();
                }
                LRESULT(0)
            }
            // Apps that animate their icon would otherwise cause a redraw each time.
            WM_TIMER if w.0 == EMIT => {
                let _ = KillTimer(Some(hwnd), EMIT);
                changed();
                LRESULT(0)
            }
            WM_STOP => {
                let _ = DestroyWindow(hwnd);
                LRESULT(0)
            }
            WM_CLOSE => LRESULT(0),
            WM_DESTROY => {
                WINDOW.store(0, Ordering::SeqCst);
                let _ = RemovePropW(hwnd, MARK);
                PostQuitMessage(0);
                LRESULT(0)
            }
            // Private requests some programs send the taskbar ("minimize everything"...).
            WM_COMMAND | WM_SYSCOMMAND | WM_USER..=0xBFFF => forward(msg, w, l),
            _ => DefWindowProcW(hwnd, msg, w, l),
        }
    }
}

fn changed() {
    if let Some(tell) = ON_CHANGE.lock().unwrap().as_ref() {
        tell();
    }
}

fn window_of(handle: u32) -> HWND {
    HWND(handle as i32 as isize as _)
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

#[derive(Serialize)]
pub struct TrayIcon {
    id: u64,
    name: String,
    /// The app's own tooltip, when it says more than the name.
    tip: String,
    image: Option<String>,
    /// "light" or "dark" for a one-colour symbol, else "".
    tone: &'static str,
}

/// The name to show: the program's, unless that reads like a file name ("aw-qt") and the
/// tooltip starts with something better ("ActivityWatch - Running").
fn label(program: &str, tip: &str) -> String {
    let file_like = program.is_empty()
        || program.ends_with("notification icon")
        || (!program.contains(' ') && program.contains(['.', '-', '_']));
    let head = tip.lines().next().unwrap_or("").split([':', '\u{2013}', '\u{2014}']).next().unwrap_or("");
    let head = head.split(" - ").next().unwrap_or("").trim();
    if file_like && !head.is_empty() { head.to_string() } else { program.to_string() }
}

#[tauri::command(async)]
pub fn tray_icons() -> Vec<TrayIcon> {
    let icons = ICONS.lock().unwrap().clone();
    let own = std::process::id();
    let mut out: Vec<TrayIcon> = icons
        .into_iter()
        .filter(|i| !i.hidden && !is_system_icon(&i.guid))
        .filter_map(|i| {
            let pid = apps::window_pid(window_of(i.hwnd));
            if pid == own || pid == 0 {
                return None;
            }
            let exe = apps::process_exe(pid).unwrap_or_default();
            // No picture and no words is a placeholder, not something to click.
            if i.image.is_none() && i.tip.is_empty() {
                return None;
            }
            let program = if exe.is_empty() { String::new() } else { apps::app_name(&exe.to_lowercase(), &exe, "") };
            let name = label(&program, &i.tip);
            Some(TrayIcon { id: i.id, name, tip: i.tip, image: i.image, tone: i.tone })
        })
        .collect();
    out.sort_by_key(|i| (i.name.to_lowercase(), i.id));
    out
}

/// What the taskbar posts to an app for a click, in order: (event, only for version 3 up).
fn click_events(button: &str) -> &'static [(u32, bool)] {
    const NIN_SELECT: u32 = WM_USER;
    match button {
        "left" => &[(WM_LBUTTONDOWN, false), (WM_LBUTTONUP, false), (NIN_SELECT, true)],
        "double" => &[(WM_LBUTTONDBLCLK, false), (WM_LBUTTONUP, false), (NIN_SELECT, true)],
        "middle" => &[(WM_MBUTTONDOWN, false), (WM_MBUTTONUP, false)],
        "right" => &[(WM_RBUTTONDOWN, false), (WM_RBUTTONUP, false), (WM_CONTEXTMENU, true)],
        _ => &[],
    }
}

/// How one event is packed: version 4 apps get the pointer's place, older ones only the id.
fn click_params(version: u32, uid: u32, event: u32, at: POINT) -> (usize, isize) {
    if version >= 4 {
        let place = (at.x as u16 as u32) | ((at.y as u16 as u32) << 16);
        (place as usize, ((event & 0xFFFF) | (uid << 16)) as i32 as isize)
    } else {
        (uid as usize, event as isize)
    }
}

/// The app whose icon was clicked last, until the dock is clicked again.
static LAST_CLICKED: AtomicU32 = AtomicU32::new(0);

/// Is the app in front the one whose icon was just clicked, showing a menu or flyout
/// rather than an ordinary window? Answers once per click on an icon.
pub fn menu_may_be_open() -> bool {
    let pid = LAST_CLICKED.swap(0, Ordering::SeqCst);
    let front = unsafe { GetForegroundWindow() };
    pid != 0 && apps::window_pid(front) == pid && !apps::is_taskbar_window(front, std::process::id())
}

/// Click an icon as if it were on the Windows taskbar.
#[tauri::command]
pub fn tray_click(id: u64, button: String) -> Result<(), String> {
    let icon = ICONS
        .lock()
        .unwrap()
        .iter()
        .find(|i| i.id == id)
        .cloned()
        .ok_or("That app is no longer running.")?;
    if icon.callback == 0 {
        return Err("This icon doesn't do anything when clicked.".into());
    }
    let hwnd = window_of(icon.hwnd);
    unsafe {
        let mut at = POINT::default();
        let _ = GetCursorPos(&mut at);
        // Let the app bring its window or menu to the front.
        let pid = apps::window_pid(hwnd);
        let _ = AllowSetForegroundWindow(pid);
        LAST_CLICKED.store(pid, Ordering::SeqCst);
        for &(event, newer) in click_events(&button) {
            if newer && icon.version < 3 {
                continue;
            }
            let (w, l) = click_params(icon.version, icon.uid, event, at);
            PostMessageW(Some(hwnd), icon.callback, WPARAM(w), LPARAM(l)).map_err(|e| {
                if e.code().0 as u32 == 0x8007_0005 {
                    "Windows blocks clicks on this icon because the app runs as administrator.".to_string()
                } else {
                    "That app didn't answer.".to_string()
                }
            })?;
        }
        // The app may want the newer events without our knowing. If it did nothing, send
        // the one it would be waiting for; an app of the older kind doesn't react to it.
        let newer = click_events(&button).iter().find(|e| e.1).map(|e| e.0);
        if let (false, true, Some(event)) = (icon.version_known, icon.version < 3, newer) {
            let handle = icon.hwnd;
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(400));
                if apps::window_pid(GetForegroundWindow()) != pid {
                    let (w, l) = click_params(4, icon.uid, event, at);
                    let _ = PostMessageW(Some(window_of(handle)), icon.callback, WPARAM(w), LPARAM(l));
                }
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::Shell::{
        Shell_NotifyIconW, SHAppBarMessage, ABE_TOP, ABM_GETSTATE, ABM_GETTASKBARPOS, ABM_NEW, ABM_QUERYPOS, ABM_REMOVE, APPBARDATA, NOTIFYICONDATAW,
        NOTIFY_ICON_DATA_FLAGS, NOTIFY_ICON_MESSAGE,
    };

    fn wire(op: u32, size: u32, fill: &[(usize, u32)], tip: &str) -> Vec<u8> {
        let mut d = vec![0u8; 8 + size as usize];
        let mut put = |at: usize, v: u32| d[at..at + 4].copy_from_slice(&v.to_le_bytes());
        put(0, SIGNATURE);
        put(4, op);
        put(8, size);
        for &(at, v) in fill {
            put(8 + at, v);
        }
        for (i, c) in tip.encode_utf16().enumerate() {
            d[32 + i * 2..34 + i * 2].copy_from_slice(&c.to_le_bytes());
        }
        d
    }

    #[test]
    fn reads_the_wire_format() {
        let d = wire(NIM_ADD, 956, &[(4, 77), (8, 5), (12, 0x7), (16, 0x401), (20, 99)], "OneDrive – up to date");
        let n = parse(&d).unwrap();
        assert_eq!((n.hwnd, n.uid, n.callback, n.icon), (77, 5, 0x401, 99));
        assert_eq!(n.tip, "OneDrive – up to date");
        assert_eq!(n.guid, None);
        // The oldest, short form, and rubbish of every length.
        assert_eq!(parse(&wire(NIM_ADD, 152, &[(4, 7)], "Old")).unwrap().tip, "Old");
        for n in 0..d.len() {
            let _ = parse(&d[..n]);
        }
        assert!(parse(&[0; 964]).is_none());
    }

    #[test]
    fn keeps_the_list() {
        let pic = |h: u32| (h != 0).then(|| (format!("pic{h}"), ""));
        let mut l = Vec::new();
        let add = Notice { op: NIM_ADD, hwnd: 1, uid: 1, flags: 7, callback: 9, icon: 4, tip: "A".into(), ..Default::default() };
        assert!(apply(&mut l, &add, true, pic));
        assert!(apply(&mut l, &add, false, pic)); // asked again: no second copy
        assert_eq!(l.len(), 1);
        // Only the named fields change.
        let tip = Notice { op: NIM_MODIFY, hwnd: 1, uid: 1, flags: NIF_TIP, tip: "B".into(), ..Default::default() };
        assert!(apply(&mut l, &tip, true, pic));
        assert_eq!((l[0].tip.as_str(), l[0].image.as_deref(), l[0].callback), ("B", Some("pic4"), 9));
        // An unknown icon counts only if Explorer knows it.
        let other = Notice { uid: 2, ..tip.clone() };
        assert!(!apply(&mut l, &other, false, pic));
        assert!(apply(&mut l, &other, true, pic));
        assert_eq!(l.len(), 2);
        // One that doesn't say where clicks go is asked, once, to be added again.
        let bare = Notice { uid: 3, ..tip.clone() };
        assert!(apply(&mut l, &bare, true, pic));
        assert!(should_add_again(&mut l, &bare));
        assert!(!should_add_again(&mut l, &bare));
        assert!(!should_add_again(&mut l, &tip), "this one has a callback");
        l.pop();
        let hide = Notice { op: NIM_MODIFY, hwnd: 1, uid: 1, flags: NIF_STATE, state: 1, state_mask: 1, ..Default::default() };
        apply(&mut l, &hide, true, pic);
        assert!(l[0].hidden);
        assert!(apply(&mut l, &Notice { op: NIM_DELETE, hwnd: 1, uid: 1, ..Default::default() }, true, pic));
        assert_eq!(l.len(), 1);
    }

    #[test]
    fn version_survives_a_missed_message() {
        let pic = |_: u32| None;
        let mut l = Vec::new();
        let add = Notice { op: NIM_ADD, hwnd: 1, uid: 1, flags: 7, callback: 9, version: 4, ..Default::default() };
        apply(&mut l, &add, true, pic);
        assert_eq!((l[0].version, l[0].version_known), (4, false));
        // What the app asks for wins over the hint, then and later.
        apply(&mut l, &Notice { op: NIM_SETVERSION, version: 0, ..add.clone() }, true, pic);
        apply(&mut l, &Notice { op: NIM_MODIFY, ..add.clone() }, true, pic);
        assert_eq!((l[0].version, l[0].version_known), (0, true));
        // A balloon's time isn't a version.
        apply(&mut l, &Notice { uid: 2, version: 10000, ..add }, true, pic);
        assert_eq!(l[1].version, 0);
    }

    #[test]
    fn asks_again_when_answers_were_missed() {
        let s = Duration::from_millis;
        let mut a = Asking::new();
        assert!(!a.tick(s(0), false), "not in front yet");
        assert!(a.tick(s(10), true));
        assert!(!a.tick(s(5000), true), "nothing missed");
        assert!(!a.tick(s(6000), false) && !a.tick(s(6010), true), "too late to matter");
        let mut a = Asking::new();
        let mut asked = 0;
        for t in (0..60_000).step_by(10) {
            asked += a.tick(s(t), t % 1000 != 500) as u32;
        }
        assert_eq!(asked, Asking::MOST, "always in the way: gives up");
    }

    #[test]
    fn names_read_well() {
        assert_eq!(label("aw-qt", "ActivityWatch"), "ActivityWatch");
        assert_eq!(label("Windows Security notification icon", "Windows Security - No actions needed."), "Windows Security");
        assert_eq!(label("Microsoft OneDrive", "OneDrive - Personal\nSyncing"), "Microsoft OneDrive");
        assert_eq!(label("aw-qt", ""), "aw-qt");
    }

    #[test]
    fn packs_clicks() {
        let at = POINT { x: -5, y: 1000 };
        assert_eq!(click_params(0, 501, WM_RBUTTONUP, at), (501, WM_RBUTTONUP as isize));
        let (w, l) = click_params(4, 501, WM_CONTEXTMENU, at);
        assert_eq!((w as u16 as i16, (w >> 16) as u16), (-5, 1000));
        assert_eq!((l as u32 & 0xFFFF, l as u32 >> 16), (WM_CONTEXTMENU, 501));
    }

    fn taskbar_answers() -> (usize, usize, RECT) {
        unsafe {
            let mut abd = APPBARDATA { cbSize: size_of::<APPBARDATA>() as u32, ..Default::default() };
            let state = SHAppBarMessage(ABM_GETSTATE, &mut abd);
            let ok = SHAppBarMessage(ABM_GETTASKBARPOS, &mut abd);
            (state, ok, abd.rc)
        }
    }

    /// The visible windows of a program.
    fn windows_of(pid: u32) -> Vec<isize> {
        unsafe extern "system" fn each(h: HWND, l: LPARAM) -> BOOL {
            let (pid, out) = unsafe { &mut *(l.0 as *mut (u32, Vec<isize>)) };
            if apps::window_pid(h) == *pid && unsafe { IsWindowVisible(h).as_bool() } {
                out.push(h.0 as isize);
            }
            BOOL(1)
        }
        let mut ctx = (pid, Vec::new());
        unsafe {
            let _ = EnumWindows(Some(each), LPARAM(&mut ctx as *mut _ as isize));
        }
        ctx.1
    }

    /// What the apps on this PC have, and whether each can be clicked. Unlike `live_tray`
    /// it also works while an installed dock is running. LUMA_TRAY_SHEET=<file> saves the list.
    #[test]
    #[ignore]
    fn live_list() {
        WANTED.store(true, Ordering::SeqCst);
        start();
        std::thread::sleep(Duration::from_secs(5));
        let list = tray_icons();
        for i in ICONS.lock().unwrap().iter() {
            println!("callback {:<5x} version {} {}", i.callback, i.version, i.tip.lines().next().unwrap_or(""));
        }
        for i in &list {
            println!("{:<34} {:<6} picture {:<5} {}", i.name, i.tone, i.image.is_some(), i.tip.replace(['\r', '\n'], " / "));
        }
        if let Ok(file) = std::env::var("LUMA_TRAY_SHEET") {
            std::fs::write(file, serde_json::to_string(&list).unwrap()).unwrap();
        }
        // LUMA_TRAY_CLICK=<name>: right-click that icon, see its menu open, and close it.
        if let Ok(name) = std::env::var("LUMA_TRAY_CLICK") {
            let icon = list.iter().find(|i| i.name.contains(&name)).expect("that icon");
            let owner = window_of(ICONS.lock().unwrap().iter().find(|i| i.id == icon.id).unwrap().hwnd);
            // LUMA_TRAY_VERSION=<n>: as if the app had asked for that version.
            if let Ok(v) = std::env::var("LUMA_TRAY_VERSION") {
                ICONS.lock().unwrap().iter_mut().find(|i| i.id == icon.id).unwrap().version = v.parse().unwrap();
                ICONS.lock().unwrap().iter_mut().for_each(|i| i.version_known = false);
            }
            let before = windows_of(apps::window_pid(owner));
            tray_click(icon.id, "right".into()).unwrap();
            std::thread::sleep(Duration::from_millis(1800));
            let menu: Vec<_> = windows_of(apps::window_pid(owner)).into_iter().filter(|h| !before.contains(h)).collect();
            unsafe {
                let _ = PostMessageW(Some(owner), WM_CANCELMODE, WPARAM(0), LPARAM(0));
                for &h in &menu {
                    let _ = PostMessageW(Some(HWND(h as _)), WM_KEYDOWN, WPARAM(0x1B), LPARAM(0));
                }
            }
            std::thread::sleep(Duration::from_millis(500));
            let left = windows_of(apps::window_pid(owner)).iter().filter(|h| menu.contains(h)).count();
            println!("still open afterwards: {left}");
            println!("menu opened: {}", !menu.is_empty());
        }
        stop();
        assert!(!list.is_empty());
    }

    /// Against this PC's real Explorer and apps: `cargo test live_tray -- --ignored --nocapture`.
    /// Clicks only an icon of its own. Needs the installed dock closed.
    #[test]
    #[ignore]
    fn live_tray() {
        static GOT: Mutex<Vec<(usize, isize)>> = Mutex::new(Vec::new());
        unsafe extern "system" fn owner(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
            if m == WM_APP + 7 {
                GOT.lock().unwrap().push((w.0, l.0));
                return LRESULT(0);
            }
            unsafe { DefWindowProcW(h, m, w, l) }
        }
        unsafe {
            let before = taskbar_answers();
            let real = real_taskbar().expect("Explorer's taskbar");
            WANTED.store(true, Ordering::SeqCst);
            start();
            std::thread::sleep(Duration::from_secs(4));
            let ours = FindWindowW(CLASS, None).unwrap();
            assert!(is_ours(ours), "our window is the first one found");
            assert_eq!(real_taskbar(), Some(real));
            assert!(!IsWindowVisible(ours).as_bool());
            assert_eq!(taskbar_answers(), before, "taskbar questions still reach Explorer");
            // And from another program.
            let ask = "Add-Type 'using System;using System.Runtime.InteropServices;public class A{[StructLayout(LayoutKind.Sequential)]public struct D{public int cb;public IntPtr h;public uint m,e;public int l,t,r,b;public IntPtr p;}[DllImport(\"shell32.dll\")]public static extern IntPtr SHAppBarMessage(uint m,ref D d);}'; $d=New-Object A+D; $d.cb=[Runtime.InteropServices.Marshal]::SizeOf($d); [void][A]::SHAppBarMessage(5,[ref]$d); \"$($d.l) $($d.t) $($d.r) $($d.b)\"";
            let out = std::process::Command::new("powershell").args(["-NoProfile", "-Command", ask]).output().unwrap();
            let r = before.2;
            assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), format!("{} {} {} {}", r.left, r.top, r.right, r.bottom), "{}", String::from_utf8_lossy(&out.stderr));

            // A dock of our own: reserve a strip on top, as dock.rs does, and give it back.
            let strip = CreateWindowExW(Default::default(), w!("STATIC"), None, WS_POPUP, 0, 0, 0, 0, None, None, None, None).unwrap();
            let mut abd = APPBARDATA { cbSize: size_of::<APPBARDATA>() as u32, hWnd: strip, uCallbackMessage: WM_APP + 9, ..Default::default() };
            assert_eq!(SHAppBarMessage(ABM_NEW, &mut abd), 1);
            abd.uEdge = ABE_TOP;
            abd.rc = RECT { left: 0, top: 0, right: r.right, bottom: 30 };
            SHAppBarMessage(ABM_QUERYPOS, &mut abd);
            assert_eq!((abd.rc.left, abd.rc.right, abd.rc.bottom - abd.rc.top), (0, r.right, 30));
            SHAppBarMessage(ABM_REMOVE, &mut abd);
            let _ = DestroyWindow(strip);

            let class = WNDCLASSW { lpfnWndProc: Some(owner), lpszClassName: w!("LumaTrayTest"), ..Default::default() };
            RegisterClassW(&class);
            let h = CreateWindowExW(Default::default(), w!("LumaTrayTest"), None, WS_POPUP, 0, 0, 0, 0, None, None, None, None).unwrap();
            let mut nid = NOTIFYICONDATAW {
                cbSize: size_of::<NOTIFYICONDATAW>() as u32,
                hWnd: h,
                uID: 42,
                uFlags: NOTIFY_ICON_DATA_FLAGS(NIF_MESSAGE | NIF_ICON | NIF_TIP),
                uCallbackMessage: WM_APP + 7,
                hIcon: LoadIconW(None, IDI_INFORMATION).unwrap(),
                ..Default::default()
            };
            for (i, c) in "Tray test".encode_utf16().enumerate() {
                nid.szTip[i] = c;
            }
            assert!(Shell_NotifyIconW(NOTIFY_ICON_MESSAGE(NIM_ADD), &nid).as_bool());
            nid.Anonymous.uVersion = 4;
            assert!(Shell_NotifyIconW(NOTIFY_ICON_MESSAGE(NIM_SETVERSION), &nid).as_bool(), "Explorer has it too");
            let mine = ICONS.lock().unwrap().iter().find(|i| i.uid == 42 && i.hwnd == h.0 as u32).cloned().expect("our icon is listed");
            assert_eq!((mine.tip.as_str(), mine.version), ("Tray test", 4));
            assert!(mine.image.is_some());
            tray_click(mine.id, "right".into()).unwrap();
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                DispatchMessageW(&msg);
            }
            let events: Vec<u32> = GOT.lock().unwrap().iter().map(|g| g.1 as u32 & 0xFFFF).collect();
            assert!(events.ends_with(&[WM_RBUTTONDOWN, WM_RBUTTONUP, WM_CONTEXTMENU]), "{events:x?}");
            assert!(Shell_NotifyIconW(NOTIFY_ICON_MESSAGE(NIM_DELETE), &nid).as_bool());
            assert!(!ICONS.lock().unwrap().iter().any(|i| i.id == mine.id));

            stop();
            std::thread::sleep(Duration::from_millis(1500));
            assert_eq!(FindWindowW(CLASS, None).unwrap(), real, "gone without a trace");
            assert_eq!(taskbar_answers(), before);
        }
    }
}
