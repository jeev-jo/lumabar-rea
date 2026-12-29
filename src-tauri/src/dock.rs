//! The dock window: a borderless strip on the top or bottom screen edge,
//! registered with Windows as an AppBar so maximized windows stop at its edge.
//!
//! Behind fullscreen apps: Windows tells AppBars when an app goes fullscreen, but not
//! reliably, and it counts the screenshot overlay too. So that message, a change of the
//! front window and a slow timer all lead to `check_fullscreen`, which looks for itself.

use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Mutex, OnceLock};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager, WebviewWindow};
use windows::core::{w, BOOL};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DwmGetWindowAttribute, DwmSetWindowAttribute, DWMWA_CLOAKED, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Shell::{
    DefSubclassProc, SHAppBarMessage, SetWindowSubclass, ABE_BOTTOM, ABE_TOP, ABM_NEW,
    ABM_QUERYPOS, ABM_REMOVE, ABM_SETPOS, ABN_FULLSCREENAPP, ABN_POSCHANGED, APPBARDATA,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetForegroundWindow, GetWindowLongPtrW, GetWindowRect, IsIconic, IsWindowVisible, IsZoomed,
    RegisterWindowMessageW, SetTimer, SetWindowLongPtrW, SetWindowPos, GWL_EXSTYLE, GWL_STYLE, WM_TIMER,
    WS_CAPTION, WS_EX_APPWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT,
    HWND_BOTTOM, HWND_NOTOPMOST, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW,
    WM_DISPLAYCHANGE, WM_DPICHANGED, WM_ENDSESSION, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
};

use crate::{apps, preview, settings, taskbar, widgets};

const SUBCLASS_ID: usize = 0x4C41_4221;
const FULLSCREEN_TIMER: usize = 0x4C41_4222;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Edge {
    Top,
    Bottom,
}

#[derive(Clone, Copy)]
struct DockState {
    hwnd: isize,
    edge: Edge,
    callback_msg: u32,
    /// Broadcast by Explorer when it (re)creates the taskbar, e.g. after a crash.
    taskbar_created_msg: u32,
    registered: bool,
    /// Width of the bar's content in CSS px, reported by the page.
    bar_width: f64,
}

static STATE: Mutex<DockState> = Mutex::new(DockState {
    hwnd: 0,
    edge: Edge::Bottom,
    callback_msg: 0,
    taskbar_created_msg: 0,
    registered: false,
    bar_width: 640.0,
});

fn snapshot() -> DockState {
    *STATE.lock().unwrap()
}

fn appbar_data(state: &DockState) -> APPBARDATA {
    APPBARDATA {
        cbSize: std::mem::size_of::<APPBARDATA>() as u32,
        hWnd: HWND(state.hwnd as _),
        uCallbackMessage: state.callback_msg,
        ..Default::default()
    }
}

/// Called once from Tauri's setup hook, on the main thread.
pub fn init(window: &WebviewWindow) -> tauri::Result<()> {
    let hwnd = HWND(window.hwnd()?.0 as _);
    make_tool_window(hwnd);
    round_corners(hwnd);
    unsafe {
        let callback_msg = RegisterWindowMessageW(w!("LumaAiBar.AppBarCallback"));
        let taskbar_created_msg = RegisterWindowMessageW(w!("TaskbarCreated"));
        {
            let mut s = STATE.lock().unwrap();
            s.hwnd = hwnd.0 as isize;
            s.callback_msg = callback_msg;
            s.taskbar_created_msg = taskbar_created_msg;
            s.edge = settings::get().edge;
        }
        register();

        let _ = SetWindowSubclass(hwnd, Some(subclass_proc), SUBCLASS_ID, 0);
        SetTimer(Some(hwnd), FULLSCREEN_TIMER, 500, None);
    }
    let app = window.app_handle().clone();
    let _ = CLOSE_POPUPS.set(Box::new(move || {
        preview::hide(&app);
        widgets::popover_hide_now(&app);
    }));
    apply_position();
    Ok(())
}

// ---------------------------------------------------------------------------
// Fullscreen apps
// ---------------------------------------------------------------------------

/// Closes the dock's popups. A callback, so the tests don't pull in Tauri.
static CLOSE_POPUPS: OnceLock<Box<dyn Fn() + Send + Sync>> = OnceLock::new();
/// The fullscreen window the dock is behind, or 0.
static COVER: AtomicIsize = AtomicIsize::new(0);
/// What Windows last said about a fullscreen app on our display.
static SHELL_SAYS: AtomicBool = AtomicBool::new(false);

/// Is the dock behind a fullscreen app?
pub fn is_covered() -> bool {
    COVER.load(Ordering::SeqCst) != 0
}

/// Things that fill the screen for a moment without being a fullscreen app: screenshot
/// tools, and Windows' own Start, search, task switcher and lock screen.
fn is_overlay(exe: &str, class: &str) -> bool {
    const NOT_APPS: &[&str] = &[
        "snippingtool.exe", "screenclippinghost.exe", "screensketch.exe", "sharex.exe", "greenshot.exe",
        "lightshot.exe", "flameshot.exe", "snagitcapture.exe", "snagit32.exe", "picpick.exe",
        "startmenuexperiencehost.exe", "searchhost.exe", "searchapp.exe", "shellexperiencehost.exe",
        "lockapp.exe", "textinputhost.exe", "luma-ai-bar.exe",
    ];
    let name = exe.rsplit('\\').next().unwrap_or("").to_lowercase();
    // A folder window can be fullscreen (F11); the desktop and task view are Explorer too.
    NOT_APPS.contains(&name.as_str()) || name.starts_with("powertoys.") || (name == "explorer.exe" && class != "CabinetWClass")
}

/// A window on the dock's display, frontmost first.
struct Seen {
    hwnd: isize,
    pid: u32,
    /// Fills the display, and is an app rather than an overlay.
    fills: bool,
    /// An ordinary window that isn't pinned on top.
    ordinary: bool,
}

/// The fullscreen window the dock should be behind. One counts if it is in use (`front`),
/// if Windows says so, or if it already did (someone may be busy on another display).
/// Any other app's window in front of it means that the user has switched away.
fn find_cover(seen: &[Seen], front: u32, shell_says: bool, current: isize) -> isize {
    let mut above: Vec<u32> = Vec::new();
    for s in seen {
        if s.fills && (s.pid == front || shell_says || s.hwnd == current) {
            return if above.iter().all(|&p| p == s.pid) { s.hwnd } else { 0 };
        }
        if s.ordinary {
            above.push(s.pid);
        }
    }
    0
}

/// The windows on the same display as `dock`.
fn look(dock: HWND, reserved: bool) -> Vec<Seen> {
    unsafe extern "system" fn each(h: HWND, l: LPARAM) -> BOOL {
        unsafe { (*(l.0 as *mut Vec<HWND>)).push(h) };
        BOOL(1)
    }
    let mut all: Vec<HWND> = Vec::new();
    let mut info = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
    unsafe {
        if !GetMonitorInfoW(MonitorFromWindow(dock, MONITOR_DEFAULTTONEAREST), &mut info).as_bool() {
            return Vec::new();
        }
        let _ = EnumWindows(Some(each), LPARAM(&mut all as *mut _ as isize));
    }
    let m = info.rcMonitor;
    let own = std::process::id();
    let mut out = Vec::new();
    for h in all {
        unsafe {
            if !IsWindowVisible(h).as_bool() || IsIconic(h).as_bool() {
                continue;
            }
            let mut r = RECT::default();
            if GetWindowRect(h, &mut r).is_err() || r.right <= m.left || r.left >= m.right || r.bottom <= m.top || r.top >= m.bottom {
                continue;
            }
            let mut cloaked = 0u32;
            let _ = DwmGetWindowAttribute(h, DWMWA_CLOAKED, &mut cloaked as *mut u32 as *mut core::ffi::c_void, 4);
            let pid = apps::window_pid(h);
            if cloaked != 0 || pid == own {
                continue;
            }
            let ex = GetWindowLongPtrW(h, GWL_EXSTYLE) as u32;
            let passive = ex & WS_EX_APPWINDOW.0 == 0
                && ex & (WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0 | WS_EX_TRANSPARENT.0) != 0;
            let whole = r.left <= m.left && r.top <= m.top && r.right >= m.right && r.bottom >= m.bottom;
            // Maximized windows stop at the dock, unless Windows refused us the space.
            let maximized = !reserved && IsZoomed(h).as_bool() && GetWindowLongPtrW(h, GWL_STYLE) as u32 & WS_CAPTION.0 == WS_CAPTION.0;
            let fills = whole && !passive && !maximized
                && !is_overlay(&apps::process_exe(pid).unwrap_or_default(), &apps::class_name(h));
            let ordinary = !fills && ex & WS_EX_TOPMOST.0 == 0 && apps::is_taskbar_window(h, own);
            if fills || ordinary {
                out.push(Seen { hwnd: h.0 as isize, pid, fills, ordinary });
            }
        }
    }
    out
}

/// Go behind a fullscreen app, or come back. Must run on the main thread.
pub fn check_fullscreen() {
    let state = snapshot();
    if state.hwnd == 0 {
        return;
    }
    let hwnd = HWND(state.hwnd as _);
    let front = apps::window_pid(unsafe { GetForegroundWindow() });
    let current = COVER.load(Ordering::SeqCst);
    let cover = find_cover(&look(hwnd, state.registered), front, SHELL_SAYS.load(Ordering::SeqCst), current);
    COVER.store(cover, Ordering::SeqCst);
    if cover != 0 && current == 0 {
        if let Some(close) = CLOSE_POPUPS.get() {
            close();
        }
    }
    // Not only when it changes: also puts right whatever else moved the dock.
    if is_topmost(hwnd) == (cover != 0) {
        set_level(hwnd);
    }
}

fn is_topmost(hwnd: HWND) -> bool {
    unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST.0 != 0 }
}

/// Put the dock above everything, or below everything while an app is fullscreen.
fn set_level(hwnd: HWND) {
    let go = |to: HWND| unsafe {
        let _ = SetWindowPos(hwnd, Some(to), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
    };
    if is_covered() {
        go(HWND_BOTTOM);
        return;
    }
    // Once it has been at the bottom, Windows ignores a plain request to be on top (and
    // reports success); it has to be made an ordinary window first.
    if !is_topmost(hwnd) {
        go(HWND_NOTOPMOST);
    }
    go(HWND_TOPMOST);
}

/// Ask Windows 11 to round the window's corners (and clip any backdrop to them).
/// Older Windows ignores this.
pub fn round_corners(hwnd: HWND) {
    unsafe {
        let pref = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &pref as *const _ as *const core::ffi::c_void,
            std::mem::size_of_val(&pref) as u32,
        );
    }
}

/// Keep a window out of Alt-Tab and stop clicks on it from stealing focus.
pub fn make_tool_window(hwnd: HWND) {
    unsafe {
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        SetWindowLongPtrW(
            hwnd,
            GWL_EXSTYLE,
            ex | (WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0) as isize,
        );
    }
}

pub fn current_edge() -> Edge {
    snapshot().edge
}

/// Register with the shell as an AppBar (again, after an Explorer restart).
fn register() {
    let mut s = STATE.lock().unwrap();
    let mut abd = appbar_data(&s);
    // Other programs can announce a new taskbar too; registering twice is refused,
    // so let go of any earlier registration first.
    unsafe { SHAppBarMessage(ABM_REMOVE, &mut abd) };
    let ok = unsafe { SHAppBarMessage(ABM_NEW, &mut abd) } != 0;
    s.registered = ok;
    if !ok {
        log("[dock] ABM_NEW failed - the dock will not reserve screen space");
    }
}

/// Ask the shell for our strip on the current edge, then move the window into it.
fn apply_position() {
    let state = snapshot();
    if state.hwnd == 0 {
        return;
    }
    let hwnd = HWND(state.hwnd as _);
    unsafe {
        let prefs = settings::get();
        let displays = settings::displays();
        // The chosen display if it is still connected, else the main one.
        let Some(display) = prefs
            .display
            .as_ref()
            .and_then(|id| displays.iter().find(|d| &d.id == id))
            .or_else(|| displays.iter().find(|d| d.primary))
            .or(displays.first())
        else {
            log("[dock] no display found");
            return;
        };
        // A move to a display with another scale sends WM_DPICHANGED, which re-runs this.
        let dpi = GetDpiForWindow(hwnd).max(96) as i32;
        let height = prefs.size.strip_height() * dpi / 96;

        let mut rc = display.rect;
        match state.edge {
            Edge::Bottom => rc.top = rc.bottom - height,
            Edge::Top => rc.bottom = rc.top + height,
        }

        if state.registered {
            let mut abd = appbar_data(&state);
            abd.uEdge = match state.edge {
                Edge::Bottom => ABE_BOTTOM,
                Edge::Top => ABE_TOP,
            };
            abd.rc = rc;
            // The shell may move the rect to clear other app bars; keep our height.
            SHAppBarMessage(ABM_QUERYPOS, &mut abd);
            match state.edge {
                Edge::Bottom => abd.rc.top = abd.rc.bottom - height,
                Edge::Top => abd.rc.bottom = abd.rc.top + height,
            }
            SHAppBarMessage(ABM_SETPOS, &mut abd);
            rc = abd.rc;
        }

        // The strip above is what the shell reserves. The window itself is only the
        // bar, centred in it, so the glass backdrop and the corners fit the bar and
        // clicks beside it reach the desktop.
        let RECT { left, top, right, bottom } = rc;
        let bar_h = prefs.size.bar_height() * dpi / 96;
        let bar_w = ((state.bar_width * dpi as f64 / 96.0).round() as i32).clamp(120, (right - left - 16).max(120));
        let _ = SetWindowPos(
            hwnd,
            None,
            left + (right - left - bar_w) / 2,
            top + (bottom - top - bar_h) / 2,
            bar_w,
            bar_h,
            SWP_NOACTIVATE | SWP_NOZORDER | SWP_SHOWWINDOW,
        );
        set_level(hwnd);
    }
}

unsafe extern "system" fn subclass_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    let state = snapshot();
    if state.callback_msg != 0 && msg == state.callback_msg {
        match wparam.0 as u32 {
            ABN_POSCHANGED => apply_position(),
            ABN_FULLSCREENAPP => {
                SHELL_SAYS.store(lparam.0 != 0, Ordering::SeqCst);
                check_fullscreen();
            }
            _ => {}
        }
        return LRESULT(0);
    }
    if msg == WM_TIMER && wparam.0 == FULLSCREEN_TIMER {
        check_fullscreen();
        return LRESULT(0);
    }
    if state.taskbar_created_msg != 0 && msg == state.taskbar_created_msg {
        // Explorer restarted and forgot every AppBar: register and place again.
        log("[dock] taskbar recreated - re-registering");
        taskbar::on_taskbar_recreated();
        STATE.lock().unwrap().registered = false;
        register();
        apply_position();
    }
    if msg == WM_ENDSESSION && wparam.0 != 0 {
        // Logoff or shutdown: the process may be ended without an Exit event.
        taskbar::restore();
    }
    let result = unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
    if msg == WM_DISPLAYCHANGE || msg == WM_DPICHANGED {
        apply_position();
    }
    result
}

/// Give the reserved screen space back. Called on exit.
pub fn shutdown() {
    let mut s = STATE.lock().unwrap();
    if s.registered {
        let mut abd = appbar_data(&s);
        unsafe { SHAppBarMessage(ABM_REMOVE, &mut abd) };
        s.registered = false;
    }
}

fn log(msg: &str) {
    eprintln!("{msg}");
}

pub fn set_edge(edge: Edge) {
    STATE.lock().unwrap().edge = edge;
}

/// Re-place the dock after a settings change. Must run on the main thread.
pub fn reposition() {
    apply_position();
}

/// The page reports the bar's natural width whenever its content changes.
#[tauri::command]
pub fn dock_set_bar_width(app: AppHandle, width: f64) {
    {
        let mut s = STATE.lock().unwrap();
        if (s.bar_width - width).abs() < 1.0 {
            return;
        }
        s.bar_width = width;
    }
    let _ = app.run_on_main_thread(apply_position);
}

#[tauri::command]
pub fn quit_app(app: AppHandle) {
    app.exit(0);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seen(hwnd: isize, pid: u32, fills: bool) -> Seen {
        Seen { hwnd, pid, fills, ordinary: !fills }
    }

    #[test]
    fn goes_behind_fullscreen_apps_only() {
        let film = || seen(1, 10, true);
        assert_eq!(find_cover(&[film(), seen(2, 20, false)], 10, false, 0), 1);
        // Another app in front of it: the user switched away.
        assert_eq!(find_cover(&[seen(2, 20, false), film()], 20, true, 1), 0);
        // Its own dialog in front of it doesn't bring the dock back.
        assert_eq!(find_cover(&[seen(3, 10, false), film()], 10, false, 1), 1);
        // Busy on another display: stay behind.
        assert_eq!(find_cover(&[film()], 99, false, 1), 1);
        // Fills the screen but nobody uses it, such as a graphics driver's overlay.
        assert_eq!(find_cover(&[film(), seen(2, 20, false)], 20, false, 0), 0);
        assert_eq!(find_cover(&[], 10, true, 1), 0);
    }

    #[test]
    fn screenshot_tools_are_not_fullscreen_apps() {
        assert!(is_overlay(r"C:\Program Files\WindowsApps\x\SnippingTool\SnippingTool.exe", "a"));
        assert!(is_overlay(r"C:\Windows\explorer.exe", "WorkerW"));
        assert!(!is_overlay(r"C:\Windows\explorer.exe", "CabinetWClass"));
        assert!(!is_overlay(r"C:\Games\game.exe", "UnityWndClass"));
    }
    /// Another program covers the screen for a few seconds with an almost invisible
    /// window: `cargo test live_fullscreen -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn live_fullscreen() {
        use windows::Win32::UI::HiDpi::{SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};
        unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        let at = taskbar_window();
        let none = look(at, true);
        println!("now: {} windows, {} fill the screen", none.len(), none.iter().filter(|s| s.fills).count());
        let form = "Add-Type -A System.Windows.Forms; $f=New-Object Windows.Forms.Form; $f.Text='Luma test'; $f.FormBorderStyle='None'; $f.Opacity=0.01; $f.StartPosition='Manual'; $f.Bounds=[Windows.Forms.Screen]::PrimaryScreen.Bounds; $f.TopMost=$true; $t=New-Object Windows.Forms.Timer; $t.Interval=2500; $t.add_Tick({$f.Close()}); $t.Start(); [void]$f.ShowDialog()";
        let mut child = std::process::Command::new("powershell").args(["-NoProfile", "-STA", "-Command", form]).spawn().unwrap();
        let pid = child.id();
        let mut found = false;
        for _ in 0..80 {
            std::thread::sleep(std::time::Duration::from_millis(100));
            let seen = look(at, true);
            if let Some(s) = seen.iter().find(|s| s.pid == pid && s.fills) {
                assert_eq!(find_cover(&seen, pid, false, 0), s.hwnd);
                found = true;
                break;
            }
        }
        let _ = child.wait();
        assert!(found, "the fullscreen window was seen");
        let after = look(at, true);
        assert!(!after.iter().any(|s| s.pid == pid));
    }

    /// The same against the installed dock's own window, twice: it goes behind and comes
    /// back. `cargo test live_dock_returns -- --ignored --nocapture`, with a dock running.
    #[test]
    #[ignore]
    fn live_dock_returns() {
        use windows::Win32::UI::WindowsAndMessaging::FindWindowW;
        let dock = unsafe { FindWindowW(w!("Tauri Window"), w!("luma-ai-bar")) }.expect("a running dock");
        {
            let mut s = STATE.lock().unwrap();
            s.hwnd = dock.0 as isize;
            s.registered = true;
        }
        let run = |ms: u64, until: bool| {
            for t in 0..ms / 100 {
                std::thread::sleep(std::time::Duration::from_millis(100));
                check_fullscreen();
                if is_topmost(dock) == until {
                    return Some(t * 100);
                }
            }
            None
        };
        check_fullscreen();
        assert!(is_topmost(dock), "on top to begin with");
        SHELL_SAYS.store(true, Ordering::SeqCst); // a background test can't be the front app
        for _ in 0..2 {
            let form = "Add-Type -A System.Windows.Forms; $f=New-Object Windows.Forms.Form; $f.Text='Luma test'; $f.FormBorderStyle='None'; $f.Opacity=0.01; $f.StartPosition='Manual'; $f.Bounds=[Windows.Forms.Screen]::PrimaryScreen.Bounds; $f.TopMost=$true; $t=New-Object Windows.Forms.Timer; $t.Interval=2500; $t.add_Tick({$f.Close()}); $t.Start(); [void]$f.ShowDialog()";
            let mut child = std::process::Command::new("powershell").args(["-NoProfile", "-STA", "-Command", form]).spawn().unwrap();
            let down = run(8000, false);
            let _ = child.wait();
            let up = run(3000, true);
            println!("went behind: {down:?} ms, back on top after it closed: {up:?} ms");
            assert!(down.is_some() && up.is_some());
        }
        std::thread::sleep(std::time::Duration::from_secs(1));
        assert!(is_topmost(dock), "and stays there");
    }

    fn taskbar_window() -> HWND {
        crate::trayicons::real_taskbar().unwrap()
    }
}
