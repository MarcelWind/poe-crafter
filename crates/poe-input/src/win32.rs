use std::mem::{size_of, zeroed};
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{sleep, JoinHandle};
use std::time::{Duration, Instant};

use clipboard_win::{get_clipboard_string, set_clipboard_string};
use poe_timing::{DelayProfile, DelaySettings, Rng};
use thiserror::Error;
use winapi::ctypes::c_void;
use winapi::shared::minwindef::{BOOL, DWORD, LPARAM, TRUE};
use winapi::shared::windef::{HWND, POINT, RECT};
use winapi::um::handleapi::CloseHandle;
use winapi::um::processthreadsapi::{GetCurrentThreadId, OpenProcess};
use winapi::um::winbase::QueryFullProcessImageNameW;
use winapi::um::wingdi::{
    BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetPixel, SelectObject,
    BITMAPINFO, BITMAPINFOHEADER, BI_RGB, CLR_INVALID, DIB_RGB_COLORS, SRCCOPY,
};
use winapi::um::winnt::PROCESS_QUERY_LIMITED_INFORMATION;
use winapi::um::winuser::{
    AttachThreadInput, BringWindowToTop, ClientToScreen, EnumWindows, GetClientRect, GetCursorPos,
    GetDC, GetForegroundWindow, GetWindowTextW, GetWindowThreadProcessId, IsIconic,
    IsWindowVisible, ReleaseDC, SendInput, SetCursorPos, SetForegroundWindow, SetProcessDPIAware,
    ShowWindow, INPUT, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_KEYUP,
    MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
    MOUSEEVENTF_WHEEL, MOUSEINPUT, SW_RESTORE, VK_CONTROL, VK_SHIFT,
};

use crate::calibration::{Color, NormPoint, NormRect, PanelGuard};
use crate::config::ParsedHotkeys;
use crate::vision::CapturedImage;

const WINDOW_TITLE_BUFFER: usize = 512;
const CLIPBOARD_TIMEOUT: Duration = Duration::from_millis(3_000);
const COPY_ATTEMPT_WAIT: Duration = Duration::from_millis(350);
const COPY_MAX_ATTEMPTS: u32 = 3;
// First copy attempt stays fast so a normal read does not dominate the
// configured action/post-click delays. Retries use longer holds and hover
// settles to ride out a lag spike.
const COPY_MODIFIER_LEAD: Duration = Duration::from_millis(10);
const COPY_FAST_KEY_HOLD: Duration = Duration::from_millis(25);
const COPY_RETRY_KEY_HOLD: Duration = Duration::from_millis(60);
const COPY_FAST_HOVER_SETTLE: Duration = Duration::from_millis(25);
const COPY_RETRY_HOVER_SETTLE: Duration = Duration::from_millis(120);
const MOVE_SETTLE: Duration = Duration::from_millis(20);
const CLICK_SETTLE: Duration = Duration::from_millis(20);
const POST_CLICK_SETTLE: Duration = Duration::from_millis(150);
const KEY_SETTLE: Duration = Duration::from_millis(5);
const CLIPBOARD_POLL: Duration = Duration::from_millis(20);
const HOLD_SETTLE: Duration = Duration::from_millis(80);
// Time allowed for a stale tooltip to close after the cursor leaves it, before
// the cursor is moved onto a different slot.
const HOVER_CLEAR_SETTLE: Duration = Duration::from_millis(60);
// Longer settle for screen captures: hovering a stash tab expands the strip
// (shifting the whole grid) and item tooltips fade out over a few frames.
pub(crate) const CAPTURE_CLEAR_SETTLE: Duration = Duration::from_millis(300);

/// Neutral client point used to dismiss hover-only UI. Hovering an item in the
/// stash opens an interactive tooltip that can cover currency slots or the
/// guard region; parking in the game world clears it.
pub fn neutral_point() -> NormPoint {
    NormPoint::new(0.5, 0.5)
}

#[derive(Debug, Error)]
pub enum InputError {
    #[error("game window not found")]
    WindowNotFound,
    #[error("game is not foreground")]
    NotForeground,
    #[error("window client area is empty")]
    EmptyClientArea,
    #[error("point is outside the game client area")]
    PointOutsideWindow,
    #[error("calibration target `{0}` is missing")]
    MissingCalibration(String),
    #[error("clipboard error: {0}")]
    Clipboard(String),
    #[error("input error: {0}")]
    Input(String),
    #[error("timed out waiting for {0}")]
    Timeout(String),
    #[error("panel guard failed: expected {expected:?}, sampled {actual:?}")]
    PanelGuard { expected: Color, actual: Color },
    #[error("vision error: {0}")]
    Vision(String),
    #[error("cancelled")]
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowInfo {
    pub title: String,
    pub client_width: i32,
    pub client_height: i32,
    pub origin_x: i32,
    pub origin_y: i32,
    pub foreground: bool,
}

/// Parsed currency clipboard output: display name and stack size.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StackRead {
    pub display_name: String,
    pub count: u32,
}

struct WindowSearch {
    needle: String,
    found: Option<HWND>,
}

unsafe extern "system" fn enum_window(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let search = &mut *(lparam as *mut WindowSearch);
    if IsWindowVisible(hwnd) == 0 || !process_matches(hwnd) {
        return TRUE;
    }
    let mut buffer = [0u16; WINDOW_TITLE_BUFFER];
    let length = GetWindowTextW(hwnd, buffer.as_mut_ptr(), buffer.len() as i32);
    if length <= 0 {
        return TRUE;
    }
    let title = String::from_utf16_lossy(&buffer[..length as usize]).to_lowercase();
    if title.contains("path of exile 2") {
        return TRUE;
    }
    if title.contains(&search.needle) {
        search.found = Some(hwnd);
        return 0;
    }
    TRUE
}

unsafe fn process_matches(hwnd: HWND) -> bool {
    let mut pid: DWORD = 0;
    GetWindowThreadProcessId(hwnd, &mut pid);
    if pid == 0 {
        return false;
    }
    let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
    if handle.is_null() {
        return false;
    }
    let mut buffer = [0u16; 1024];
    let mut length = buffer.len() as DWORD;
    let ok = QueryFullProcessImageNameW(handle, 0, buffer.as_mut_ptr(), &mut length);
    CloseHandle(handle);
    if ok == 0 || length == 0 {
        return false;
    }
    let path = String::from_utf16_lossy(&buffer[..length as usize]).to_lowercase();
    path.contains("pathofexile") && !path.contains("pathofexile2") && !path.contains("launcher")
}

pub struct Win32Game {
    hwnd: HWND,
    title: String,
    action_delay: DelayProfile,
    post_click_settle: Duration,
    rng: Rng,
    hotkeys: ParsedHotkeys,
    stop_latch: Arc<AtomicBool>,
    cancel_flag: Option<Arc<AtomicBool>>,
    stop_watcher_stop: Arc<AtomicBool>,
    stop_watcher: Option<JoinHandle<()>>,
}

impl Drop for Win32Game {
    fn drop(&mut self) {
        self.stop_watcher_stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.stop_watcher.take() {
            let _ = handle.join();
        }
        // Best effort: never leave a synthetic Shift key held if a session exits
        // while a currency stack is attached to the cursor.
        let _ = send_key(VK_SHIFT as u32, true);
    }
}

impl Win32Game {
    pub fn find(title_substring: &str) -> Result<Self, InputError> {
        unsafe {
            SetProcessDPIAware();
        }
        let mut search = WindowSearch {
            needle: title_substring.to_lowercase(),
            found: None,
        };
        unsafe {
            EnumWindows(
                Some(enum_window),
                &mut search as *mut WindowSearch as LPARAM,
            );
        }
        let hwnd = search.found.ok_or(InputError::WindowNotFound)?;
        let mut buffer = [0u16; WINDOW_TITLE_BUFFER];
        let length = unsafe { GetWindowTextW(hwnd, buffer.as_mut_ptr(), buffer.len() as i32) };
        let title = if length > 0 {
            String::from_utf16_lossy(&buffer[..length as usize])
        } else {
            title_substring.to_string()
        };
        Ok(Self {
            hwnd,
            title,
            action_delay: DelaySettings::default().action,
            post_click_settle: POST_CLICK_SETTLE,
            rng: Rng::from_entropy(),
            hotkeys: ParsedHotkeys::default(),
            stop_latch: Arc::new(AtomicBool::new(false)),
            cancel_flag: None,
            stop_watcher_stop: Arc::new(AtomicBool::new(false)),
            stop_watcher: None,
        })
    }

    pub fn set_action_delay(&mut self, profile: DelayProfile) {
        self.action_delay = profile;
    }

    pub fn set_post_click_settle(&mut self, millis: u64) {
        self.post_click_settle = Duration::from_millis(millis);
    }

    pub fn apply_hotkeys(&mut self, hotkeys: ParsedHotkeys) {
        self.hotkeys = hotkeys;
        self.restart_stop_watcher();
    }

    /// Poll the stop shortcut in the background and latch any press. The
    /// session spends time in sleeps and cursor moves, so a quick tap could
    /// otherwise fall entirely between foreground stop checks.
    fn restart_stop_watcher(&mut self) {
        self.stop_watcher_stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.stop_watcher.take() {
            let _ = handle.join();
        }
        self.stop_watcher_stop = Arc::new(AtomicBool::new(false));
        let stop_flag = self.stop_watcher_stop.clone();
        let latch = self.stop_latch.clone();
        let hotkeys = self.hotkeys.clone();
        self.stop_watcher = Some(std::thread::spawn(move || {
            while !stop_flag.load(Ordering::Relaxed) {
                if hotkeys.stop.is_down() && !hotkeys.window_shortcut_active() {
                    latch.store(true, Ordering::Relaxed);
                    return;
                }
                sleep(Duration::from_millis(10));
            }
        }));
    }

    pub fn set_cancel_flag(&mut self, flag: Arc<AtomicBool>) {
        self.cancel_flag = Some(flag);
    }

    /// Delay before the next client mouse action.
    fn wait_between_actions(&mut self) {
        let millis = self.action_delay.sample(&mut self.rng);
        if millis > 0 {
            sleep(Duration::from_millis(millis));
        }
    }

    pub fn window_info(&self) -> Result<WindowInfo, InputError> {
        let (width, height, origin_x, origin_y) = self.client_rect()?;
        Ok(WindowInfo {
            title: self.title.clone(),
            client_width: width,
            client_height: height,
            origin_x,
            origin_y,
            foreground: self.is_foreground(),
        })
    }

    pub fn is_foreground(&self) -> bool {
        unsafe { GetForegroundWindow() == self.hwnd }
    }

    pub fn require_foreground(&self) -> Result<(), InputError> {
        if self.is_foreground() {
            Ok(())
        } else {
            Err(InputError::NotForeground)
        }
    }

    pub fn emergency_stop(&self) -> bool {
        self.stop_latch.load(Ordering::Relaxed)
            || self
                .cancel_flag
                .as_ref()
                .is_some_and(|flag| flag.load(Ordering::Relaxed))
            || (self.hotkeys.stop.is_down() && !self.hotkeys.window_shortcut_active())
    }

    /// Sample one client-area pixel from the composed desktop. Sampling the
    /// window DC directly can return black or stale pixels for accelerated
    /// game windows, so this uses screen coordinates instead.
    pub fn sample_color(&self, point: NormPoint) -> Result<Color, InputError> {
        let (width, height, origin_x, origin_y) = self.client_rect()?;
        let x = origin_x + (point.x * width.max(1) as f32).round() as i32;
        let y = origin_y + (point.y * height.max(1) as f32).round() as i32;
        let screen = null_mut();
        let dc = unsafe { GetDC(screen) };
        if dc.is_null() {
            return Err(InputError::Input("GetDC failed".to_string()));
        }
        let value = unsafe { GetPixel(dc, x, y) };
        unsafe {
            ReleaseDC(screen, dc);
        }
        if value == CLR_INVALID {
            return Err(InputError::Input("GetPixel failed".to_string()));
        }
        Ok(Color::from_bgr(value))
    }

    /// Capture the whole game client area as BGRA.
    pub fn capture_client(&self) -> Result<CapturedImage, InputError> {
        let (width, height, origin_x, origin_y) = self.client_rect()?;
        capture_screen_region(origin_x, origin_y, width, height)
    }

    /// Capture a normalized rectangle of the game client area as BGRA.
    pub fn capture_rect(&self, rect: NormRect) -> Result<CapturedImage, InputError> {
        let (width, height, origin_x, origin_y) = self.client_rect()?;
        let (x, y, w, h) = rect.to_pixels(origin_x, origin_y, width, height);
        capture_screen_region(x, y, w, h)
    }

    /// Move the cursor without clicking. Screenshot captures use this to clear
    /// hover-only UI (such as an expanded stash tab strip) that would otherwise
    /// shift the captured layout.
    pub fn park_cursor(&mut self, point: NormPoint) -> Result<(), InputError> {
        self.require_foreground()?;
        self.move_to(point)
    }

    /// Park the cursor in the game world to dismiss hover-only UI. Requires the
    /// game to be foreground so an error path can never move the system pointer
    /// while another application is active.
    pub fn clear_hover(&mut self) -> Result<(), InputError> {
        self.require_foreground()?;
        self.move_to(neutral_point())
    }

    /// Dismiss hover-only UI and give the game time to finish hiding it before
    /// a screenshot or template match. The settle always runs: the cursor may
    /// already be parked while a tooltip from the last hover is still visible.
    pub fn park_for_capture(&mut self) -> Result<(), InputError> {
        self.clear_hover()?;
        sleep(CAPTURE_CLEAR_SETTLE);
        Ok(())
    }

    /// Move the cursor onto the item and leave it there. Used after a
    /// successful session so the pointer does not end parked mid-screen.
    pub fn rest_on_item(&mut self, point: NormPoint) -> Result<(), InputError> {
        self.require_foreground()?;
        self.move_to(point)
    }

    /// Hover `point`, routing through the neutral point when the cursor is
    /// currently elsewhere. PoE item tooltips are interactive: moving straight
    /// from a hovered item to a slot covered by its tooltip keeps the item
    /// hovered, so Ctrl+C would copy the item instead of that slot's currency.
    fn hover_at(&mut self, point: NormPoint) -> Result<(), InputError> {
        self.require_foreground()?;
        let (width, height, origin_x, origin_y) = self.client_rect()?;
        let (target_x, target_y) = point.to_screen(origin_x, origin_y, width, height);
        let (neutral_x, neutral_y) = neutral_point().to_screen(origin_x, origin_y, width, height);
        let current = cursor_pos()?;
        if current.x == target_x && current.y == target_y {
            return Ok(());
        }
        if current.x != neutral_x || current.y != neutral_y {
            self.move_to(neutral_point())?;
            sleep(HOVER_CLEAR_SETTLE);
        }
        self.move_to(point)
    }

    /// Hover a point for a clipboard read. Unlike `hover_at`, this always emits
    /// a fresh mouse move (nudging away and back when already on the point) and
    /// waits `settle` for the game to update the hovered item.
    fn force_hover_at(&mut self, point: NormPoint, settle: Duration) -> Result<(), InputError> {
        self.require_foreground()?;
        let (width, height, origin_x, origin_y) = self.client_rect()?;
        let (target_x, target_y) = point.to_screen(origin_x, origin_y, width, height);
        let (neutral_x, neutral_y) = neutral_point().to_screen(origin_x, origin_y, width, height);
        let current = cursor_pos()?;
        if current.x == target_x && current.y == target_y {
            if width > 1 {
                let nudge_x = if target_x + 1 < origin_x + width {
                    target_x + 1
                } else {
                    target_x - 1
                };
                if nudge_x >= origin_x && nudge_x < origin_x + width {
                    set_cursor(nudge_x, target_y)?;
                    sleep(MOVE_SETTLE);
                    set_cursor(target_x, target_y)?;
                    sleep(MOVE_SETTLE);
                }
            }
        } else if current.x != neutral_x || current.y != neutral_y {
            self.move_to(neutral_point())?;
            sleep(HOVER_CLEAR_SETTLE);
            self.move_to(point)?;
        } else {
            self.move_to(point)?;
        }
        sleep(settle);
        Ok(())
    }

    /// Move, click once, and settle. Used for tab-strip selection.
    pub fn click_point(&mut self, point: NormPoint, left: bool) -> Result<(), InputError> {
        self.require_foreground()?;
        self.move_to(point)?;
        sleep(CLICK_SETTLE);
        self.mouse_click(left)?;
        sleep(self.post_click_settle);
        Ok(())
    }

    /// Move over a point and send one wheel step. Positive `delta` scrolls up.
    pub fn scroll_point(&mut self, point: NormPoint, delta: i32) -> Result<(), InputError> {
        self.require_foreground()?;
        self.move_to(point)?;
        sleep(MOVE_SETTLE);
        self.mouse_wheel(delta)?;
        sleep(self.post_click_settle);
        Ok(())
    }

    pub fn verify_panel(&self, guard: PanelGuard) -> Result<(), InputError> {
        let actual = self.sample_color(guard.point)?;
        if guard.matches(actual) {
            Ok(())
        } else {
            Err(InputError::PanelGuard {
                expected: guard.color,
                actual,
            })
        }
    }

    /// Bring the game window to the foreground. The CLI process is normally the
    /// foreground process when the user runs a command, so it may transfer
    /// activation even when Windows would block a background process.
    pub fn focus(&self) -> Result<(), InputError> {
        unsafe {
            if IsIconic(self.hwnd) != 0 {
                ShowWindow(self.hwnd, SW_RESTORE);
            }
            if self.is_foreground() {
                return Ok(());
            }
            let foreground = GetForegroundWindow();
            let current_thread = GetCurrentThreadId();
            let foreground_thread = if foreground.is_null() {
                0
            } else {
                GetWindowThreadProcessId(foreground, null_mut())
            };
            let attached = foreground_thread != 0
                && foreground_thread != current_thread
                && AttachThreadInput(current_thread, foreground_thread, TRUE) != 0;
            BringWindowToTop(self.hwnd);
            SetForegroundWindow(self.hwnd);
            if attached {
                AttachThreadInput(current_thread, foreground_thread, 0);
            }
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if self.is_foreground() {
                return Ok(());
            }
            sleep(Duration::from_millis(30));
        }
        Err(InputError::NotForeground)
    }

    pub fn capture_point(&mut self, timeout: Duration) -> Result<NormPoint, InputError> {
        let start = Instant::now();
        while start.elapsed() < timeout {
            if self.emergency_stop() {
                return Err(InputError::Cancelled);
            }
            if self.is_foreground() && self.hotkeys.calibrate.is_down() {
                let point = cursor_pos()?;
                let (width, height, origin_x, origin_y) = self.client_rect()?;
                return NormPoint::from_screen(point.x, point.y, origin_x, origin_y, width, height)
                    .ok_or(InputError::PointOutsideWindow);
            }
            sleep(Duration::from_millis(30));
        }
        Err(InputError::Timeout(
            "calibration point (focus game, hover target, press F8)".to_string(),
        ))
    }

    pub fn read_item(&mut self, point: NormPoint) -> Result<String, InputError> {
        self.require_foreground()?;
        let result = self.read_item_at(point);
        // Leave the cursor parked rather than back on the item: a lingering
        // item tooltip would otherwise cover the guard region until the next
        // action moves the cursor.
        let _ = self.clear_hover();
        result
    }

    fn read_item_at(&mut self, point: NormPoint) -> Result<String, InputError> {
        // Advanced Mod Descriptions is enabled, so the game's Ctrl+C copy
        // already includes the affix headers, tiers, and roll ranges.
        match self.copy_text_until(point, looks_like_equipment_text)? {
            CopyOutcome::Accepted(text) => Ok(text),
            CopyOutcome::Rejected { attempts, text } => Err(InputError::Timeout(format!(
                "clipboard text after {attempts} attempts; last clipboard: {}",
                clipboard_preview(&text)
            ))),
            CopyOutcome::Empty { attempts } => Err(InputError::Timeout(format!(
                "clipboard text after {attempts} attempts; clipboard remained empty"
            ))),
        }
    }

    pub fn read_currency(&mut self, point: NormPoint) -> Result<StackRead, InputError> {
        self.require_foreground()?;
        let result = self.read_currency_at(point);
        let _ = self.clear_hover();
        result
    }

    fn read_currency_at(&mut self, point: NormPoint) -> Result<StackRead, InputError> {
        match self.copy_text_until(point, |text| parse_stack_text(text).is_some())? {
            CopyOutcome::Accepted(text) => Ok(parse_stack_text(&text)
                .expect("accepted clipboard text must parse as a currency stack")),
            CopyOutcome::Rejected { attempts, text } => Err(InputError::Input(format!(
                "clipboard text is not a currency stack after {attempts} attempts: {}",
                clipboard_preview(&text)
            ))),
            // An empty currency slot produces no clipboard text. Treat it as
            // zero so the session aborts before attempting a click.
            CopyOutcome::Empty { .. } => Ok(StackRead {
                display_name: String::new(),
                count: 0,
            }),
        }
    }

    /// Repeatedly hover, send Ctrl+C, and wait for matching clipboard text.
    /// A dropped keypress, stale hover, or clipboard collision is retried
    /// instead of immediately waiting out the full timeout on a static
    /// clipboard.
    fn copy_text_until(
        &mut self,
        point: NormPoint,
        accept: impl Fn(&str) -> bool,
    ) -> Result<CopyOutcome, InputError> {
        let deadline = Instant::now() + CLIPBOARD_TIMEOUT;
        let mut attempts = 0u32;
        let mut last_rejected: Option<String> = None;
        while attempts < COPY_MAX_ATTEMPTS && Instant::now() < deadline {
            attempts += 1;
            let (hover_settle, key_hold) = if attempts == 1 {
                (COPY_FAST_HOVER_SETTLE, COPY_FAST_KEY_HOLD)
            } else {
                (COPY_RETRY_HOVER_SETTLE, COPY_RETRY_KEY_HOLD)
            };
            self.force_hover_at(point, hover_settle)?;
            self.require_foreground()?;
            self.clear_clipboard()?;
            self.send_copy_combo(key_hold)?;
            let attempt_deadline = (Instant::now() + COPY_ATTEMPT_WAIT).min(deadline);
            loop {
                if self.emergency_stop() {
                    return Err(InputError::Cancelled);
                }
                if !self.is_foreground() {
                    return Err(InputError::NotForeground);
                }
                match get_clipboard_string() {
                    Ok(text) if accept(&text) => return Ok(CopyOutcome::Accepted(text)),
                    Ok(text) if !text.trim().is_empty() => {
                        // The game copied something else (for example the
                        // previously hovered currency). Retrying the copy is
                        // more useful than polling the same rejected text.
                        last_rejected = Some(text);
                        break;
                    }
                    _ => {}
                }
                if Instant::now() >= attempt_deadline {
                    break;
                }
                sleep(CLIPBOARD_POLL);
            }
        }
        Ok(match last_rejected {
            Some(text) => CopyOutcome::Rejected { attempts, text },
            None => CopyOutcome::Empty { attempts },
        })
    }

    fn send_copy_combo(&mut self, key_hold: Duration) -> Result<(), InputError> {
        send_key(VK_CONTROL as u32, false)?;
        sleep(COPY_MODIFIER_LEAD);
        send_key('C' as u32, false)?;
        sleep(key_hold);
        send_key('C' as u32, true)?;
        sleep(KEY_SETTLE);
        send_key(VK_CONTROL as u32, true)?;
        Ok(())
    }

    pub fn begin_hold(&mut self, currency_point: NormPoint) -> Result<(), InputError> {
        self.require_foreground()?;
        self.hover_at(currency_point)?;
        sleep(CLICK_SETTLE);
        self.mouse_click(false)?;
        sleep(HOLD_SETTLE);
        send_key(VK_SHIFT as u32, false)?;
        sleep(KEY_SETTLE);
        if self.emergency_stop() {
            let _ = send_key(VK_SHIFT as u32, true);
            return Err(InputError::Cancelled);
        }
        // The stack is attached to the cursor; parking only moves it and keeps
        // any tooltip off the stash panel while the next action is prepared.
        let _ = self.clear_hover();
        Ok(())
    }

    pub fn use_held(&mut self, item_point: NormPoint) -> Result<(), InputError> {
        self.require_foreground()?;
        // Shift keeps a stack attached to the cursor, so no item tooltip can be
        // covering the item point; move directly instead of paying the neutral
        // detour.
        self.move_to(item_point)?;
        self.wait_between_actions();
        if self.emergency_stop() {
            return Err(InputError::Cancelled);
        }
        self.mouse_click(true)?;
        sleep(self.post_click_settle);
        let _ = self.clear_hover();
        if self.emergency_stop() {
            return Err(InputError::Cancelled);
        }
        Ok(())
    }

    pub fn end_hold(&mut self) -> Result<(), InputError> {
        send_key(VK_SHIFT as u32, true)?;
        sleep(HOLD_SETTLE);
        let _ = self.clear_hover();
        Ok(())
    }

    pub fn apply_currency(
        &mut self,
        currency_point: NormPoint,
        item_point: NormPoint,
    ) -> Result<(), InputError> {
        self.require_foreground()?;
        let result = self.apply_currency_steps(currency_point, item_point);
        let _ = self.clear_hover();
        result
    }

    fn apply_currency_steps(
        &mut self,
        currency_point: NormPoint,
        item_point: NormPoint,
    ) -> Result<(), InputError> {
        self.hover_at(currency_point)?;
        sleep(CLICK_SETTLE);
        self.mouse_click(false)?;
        self.wait_between_actions();
        if self.emergency_stop() {
            return Err(InputError::Cancelled);
        }

        self.require_foreground()?;
        // The right-clicked stack is attached to the cursor, so its tooltip
        // cannot hide the item point; move directly to avoid the neutral
        // detour on the no-hold path.
        self.move_to(item_point)?;
        sleep(MOVE_SETTLE);
        self.mouse_click(true)?;
        sleep(self.post_click_settle);
        if self.emergency_stop() {
            return Err(InputError::Cancelled);
        }

        // The game clears the held currency after applying it. Do not click the
        // currency slot again: doing so picks the remaining stack back up and
        // leaves it attached to the cursor.
        Ok(())
    }

    fn clear_clipboard(&mut self) -> Result<(), InputError> {
        set_clipboard_string("").map_err(|error| InputError::Clipboard(error.to_string()))
    }

    pub fn clipboard_text(&mut self) -> Result<String, InputError> {
        get_clipboard_string().map_err(|error| InputError::Clipboard(error.to_string()))
    }

    fn move_to(&mut self, point: NormPoint) -> Result<(), InputError> {
        let (width, height, origin_x, origin_y) = self.client_rect()?;
        let (x, y) = point.to_screen(origin_x, origin_y, width, height);
        if x < origin_x || y < origin_y || x >= origin_x + width || y >= origin_y + height {
            return Err(InputError::PointOutsideWindow);
        }
        let current = cursor_pos()?;
        if current.x == x && current.y == y {
            return Ok(());
        }
        set_cursor(x, y)?;
        sleep(MOVE_SETTLE);
        let current = cursor_pos()?;
        if current.x != x || current.y != y {
            return Err(InputError::Input(
                "cursor did not move to the requested point".to_string(),
            ));
        }
        Ok(())
    }

    fn mouse_click(&mut self, left: bool) -> Result<(), InputError> {
        self.require_foreground()?;
        let (down, up) = if left {
            (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP)
        } else {
            (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP)
        };
        send_mouse(down)?;
        sleep(CLICK_SETTLE);
        send_mouse(up)
    }

    fn mouse_wheel(&mut self, delta: i32) -> Result<(), InputError> {
        self.require_foreground()?;
        let mut input: INPUT = unsafe { zeroed() };
        input.type_ = INPUT_MOUSE;
        unsafe {
            *input.u.mi_mut() = MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: delta as DWORD,
                dwFlags: MOUSEEVENTF_WHEEL,
                time: 0,
                dwExtraInfo: 0,
            };
        }
        send_input(&input)
    }

    fn client_rect(&self) -> Result<(i32, i32, i32, i32), InputError> {
        let mut rect: RECT = unsafe { zeroed() };
        if unsafe { GetClientRect(self.hwnd, &mut rect) } == 0 {
            return Err(InputError::Input("GetClientRect failed".to_string()));
        }
        let width = rect.right - rect.left;
        let height = rect.bottom - rect.top;
        if width <= 0 || height <= 0 {
            return Err(InputError::EmptyClientArea);
        }
        let mut origin = POINT { x: 0, y: 0 };
        if unsafe { ClientToScreen(self.hwnd, &mut origin) } == 0 {
            return Err(InputError::Input("ClientToScreen failed".to_string()));
        }
        Ok((width, height, origin.x, origin.y))
    }
}

/// Copy a screen rectangle into a top-down 32-bit BGRA buffer.
fn capture_screen_region(
    x: i32,
    y: i32,
    width: i32,
    height: i32,
) -> Result<CapturedImage, InputError> {
    if width <= 0 || height <= 0 {
        return Err(InputError::EmptyClientArea);
    }
    let screen = null_mut();
    let screen_dc = unsafe { GetDC(screen) };
    if screen_dc.is_null() {
        return Err(InputError::Input("GetDC failed".to_string()));
    }
    let memory_dc = unsafe { CreateCompatibleDC(screen_dc) };
    if memory_dc.is_null() {
        unsafe {
            ReleaseDC(screen, screen_dc);
        }
        return Err(InputError::Input("CreateCompatibleDC failed".to_string()));
    }

    let mut bitmap_info: BITMAPINFO = unsafe { zeroed() };
    bitmap_info.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as DWORD;
    bitmap_info.bmiHeader.biWidth = width;
    bitmap_info.bmiHeader.biHeight = -height;
    bitmap_info.bmiHeader.biPlanes = 1;
    bitmap_info.bmiHeader.biBitCount = 32;
    bitmap_info.bmiHeader.biCompression = BI_RGB;

    let mut bits: *mut c_void = null_mut();
    let bitmap = unsafe {
        CreateDIBSection(
            memory_dc,
            &bitmap_info,
            DIB_RGB_COLORS,
            &mut bits,
            null_mut(),
            0,
        )
    };
    if bitmap.is_null() || bits.is_null() {
        unsafe {
            DeleteDC(memory_dc);
            ReleaseDC(screen, screen_dc);
        }
        return Err(InputError::Input("CreateDIBSection failed".to_string()));
    }

    let previous = unsafe { SelectObject(memory_dc, bitmap as *mut c_void) };
    let copied = unsafe { BitBlt(memory_dc, 0, 0, width, height, screen_dc, x, y, SRCCOPY) };
    unsafe {
        SelectObject(memory_dc, previous);
    }

    let result = if copied == 0 {
        Err(InputError::Input("BitBlt failed".to_string()))
    } else {
        let length = width as usize * height as usize * 4;
        let data = unsafe { std::slice::from_raw_parts(bits as *const u8, length) };
        Ok(CapturedImage::new(
            width as u32,
            height as u32,
            data.to_vec(),
        ))
    };

    unsafe {
        DeleteObject(bitmap as *mut c_void);
        DeleteDC(memory_dc);
        ReleaseDC(screen, screen_dc);
    }
    result
}

/// Global cursor position in screen coordinates.
pub fn global_cursor_position() -> Result<(i32, i32), InputError> {
    let point = cursor_pos()?;
    Ok((point.x, point.y))
}

fn cursor_pos() -> Result<POINT, InputError> {
    let mut point = POINT { x: 0, y: 0 };
    if unsafe { GetCursorPos(&mut point) } == 0 {
        return Err(InputError::Input("GetCursorPos failed".to_string()));
    }
    Ok(point)
}

fn set_cursor(x: i32, y: i32) -> Result<(), InputError> {
    if unsafe { SetCursorPos(x, y) } == 0 {
        return Err(InputError::Input("SetCursorPos failed".to_string()));
    }
    Ok(())
}

fn send_mouse(flags: DWORD) -> Result<(), InputError> {
    let mut input: INPUT = unsafe { zeroed() };
    input.type_ = INPUT_MOUSE;
    unsafe {
        *input.u.mi_mut() = MOUSEINPUT {
            dx: 0,
            dy: 0,
            mouseData: 0,
            dwFlags: flags,
            time: 0,
            dwExtraInfo: 0,
        };
    }
    send_input(&input)
}

fn send_key(vk: u32, up: bool) -> Result<(), InputError> {
    let mut input: INPUT = unsafe { zeroed() };
    input.type_ = INPUT_KEYBOARD;
    unsafe {
        *input.u.ki_mut() = KEYBDINPUT {
            wVk: vk as u16,
            wScan: 0,
            dwFlags: if up { KEYEVENTF_KEYUP } else { 0 },
            time: 0,
            dwExtraInfo: 0,
        };
    }
    send_input(&input)
}

fn send_input(input: &INPUT) -> Result<(), InputError> {
    let sent = unsafe {
        SendInput(
            1,
            input as *const INPUT as *mut INPUT,
            size_of::<INPUT>() as i32,
        )
    };
    if sent != 1 {
        return Err(InputError::Input("SendInput failed".to_string()));
    }
    Ok(())
}

enum CopyOutcome {
    Accepted(String),
    Rejected { attempts: u32, text: String },
    Empty { attempts: u32 },
}

fn clipboard_preview(text: &str) -> String {
    let joined = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if joined.is_empty() {
        return "empty".to_string();
    }
    let preview: String = joined.chars().take(120).collect();
    if joined.chars().count() > 120 {
        format!("{preview}...")
    } else {
        preview
    }
}

fn looks_like_equipment_text(text: &str) -> bool {
    text.contains("Item Class:")
        && (text.contains("Rarity: Normal")
            || text.contains("Rarity: Magic")
            || text.contains("Rarity: Rare")
            || text.contains("Rarity: Unique"))
}

fn parse_stack_size(text: &str) -> Option<u32> {
    let marker = text.find("Stack Size:")?;
    let rest = &text[marker + "Stack Size:".len()..];
    let digits = rest
        .trim_start()
        .chars()
        .take_while(|character| character.is_ascii_digit())
        .collect::<String>();
    digits.parse().ok()
}

fn parse_stack_text(text: &str) -> Option<StackRead> {
    let count = parse_stack_size(text)?;
    let display_name = text
        .lines()
        .take_while(|line| !line.trim_start().starts_with("--------"))
        .find(|line| {
            let trimmed = line.trim();
            !trimmed.is_empty()
                && !trimmed.starts_with("Item Class:")
                && !trimmed.starts_with("Rarity:")
        })?
        .trim()
        .to_string();
    Some(StackRead {
        display_name,
        count,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_currency_clipboard_text() {
        let text = "Item Class: Stackable Currency\nRarity: Currency\nVaal Orb\n--------\nStack Size: 367/20\n--------\nCorrupts an item\n";
        let read = parse_stack_text(text).unwrap();
        assert_eq!(read.display_name, "Vaal Orb");
        assert_eq!(read.count, 367);
    }

    #[test]
    fn missing_stack_size_is_none() {
        assert!(
            parse_stack_text("Item Class: Stackable Currency\nRarity: Currency\nChaos Orb\n")
                .is_none()
        );
    }

    #[test]
    fn clipboard_preview_collapses_whitespace_and_truncates() {
        let text = "Item Class: Stackable Currency\nRarity: Currency\nOrb of Scouring\n";
        assert_eq!(
            clipboard_preview(text),
            "Item Class: Stackable Currency Rarity: Currency Orb of Scouring"
        );
        assert_eq!(clipboard_preview("  \n\t"), "empty");
        let long = "x".repeat(150);
        let preview = clipboard_preview(&long);
        assert_eq!(preview.chars().count(), 123);
        assert!(preview.ends_with("..."));
    }
}
