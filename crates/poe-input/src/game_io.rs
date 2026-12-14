use std::path::{Path, PathBuf};
use std::result::Result;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use poe_session::{Currency, GameIo, IoError, WindowInfo};

use crate::calibration::{resolve_relative, Calibration, ItemSource, NormPoint, NormRect};
use crate::vision::{
    best_match, find_match_in_region, match_best_of, CapturedImage, GrayImage, MatchParams,
    MatchResult, VisionError,
};
use crate::win32::{
    global_cursor_position, neutral_point, InputError, Win32Game, CAPTURE_CLEAR_SETTLE,
};

const TAB_SCROLL_STEP: i32 = 120;
const MAX_TAB_SCROLL_STEPS: usize = 5;
const TAB_CLICK_ATTEMPTS: usize = 3;
const TAB_SETTLE: u64 = 250;
const GUARD_CHECK_INTERVAL: Duration = Duration::from_secs(5);
const GUARD_MONITOR_TICK: Duration = Duration::from_millis(100);
// Fail closed if a session action keeps the cursor busy for longer than this
// without a fresh guard sample.
const GUARD_MAX_AGE: Duration = Duration::from_secs(10);

#[derive(Clone)]
struct LoadedGuard {
    region: NormRect,
    template: GrayImage,
    params: MatchParams,
}

struct GuardStatus {
    ok: AtomicBool,
    error: Mutex<Option<String>>,
    last_ok: Mutex<Option<Instant>>,
}

/// Tracks whether the session is currently driving the cursor. The guard
/// monitor samples only while this is idle so a capture cannot race an action
/// (or include transient hover UI).
struct Activity {
    depth: AtomicUsize,
    epoch: AtomicU64,
    last_change: Mutex<Option<Instant>>,
}

impl Activity {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            depth: AtomicUsize::new(0),
            epoch: AtomicU64::new(0),
            last_change: Mutex::new(None),
        })
    }

    fn is_idle(&self) -> bool {
        self.depth.load(Ordering::Acquire) == 0
    }

    /// True once enough time has passed since the last cursor action for
    /// hover-only UI (item tooltips, expanded tab strips) to disappear.
    fn hover_settled(&self) -> bool {
        self.last_change
            .lock()
            .ok()
            .and_then(|last| *last)
            .is_none_or(|at| at.elapsed() >= CAPTURE_CLEAR_SETTLE)
    }
}

struct ActionGuard(Arc<Activity>);

impl ActionGuard {
    fn new(activity: &Arc<Activity>) -> Self {
        activity.depth.fetch_add(1, Ordering::AcqRel);
        activity.epoch.fetch_add(1, Ordering::AcqRel);
        Self(activity.clone())
    }
}

impl Drop for ActionGuard {
    fn drop(&mut self) {
        self.0.epoch.fetch_add(1, Ordering::AcqRel);
        self.0.depth.fetch_sub(1, Ordering::AcqRel);
        if let Ok(mut last_change) = self.0.last_change.lock() {
            *last_change = Some(Instant::now());
        }
    }
}

struct GuardMonitor {
    status: Arc<GuardStatus>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Drop for GuardMonitor {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

struct LoadedStrip {
    region: NormRect,
    previous_button: Option<NormPoint>,
    next_button: Option<NormPoint>,
}

struct LoadedTab {
    index: u32,
    selected: GrayImage,
    unselected: Option<GrayImage>,
}

struct VisionEngine {
    guard: Option<LoadedGuard>,
    strips: Vec<LoadedStrip>,
    tabs: Vec<LoadedTab>,
    params: MatchParams,
}

impl VisionEngine {
    fn load(
        calibration: &Calibration,
        calibration_path: Option<&Path>,
    ) -> Result<Self, VisionError> {
        calibration
            .validate()
            .map_err(|error| VisionError::InvalidConfig(error.to_string()))?;
        let base = calibration_path.unwrap_or_else(|| Path::new("calibration.toml"));
        let guard = match &calibration.guard {
            Some(guard) => Some(LoadedGuard {
                region: guard.region,
                template: load_template(base, &guard.reference)?,
                params: guard.params(),
            }),
            None => None,
        };
        let params = calibration
            .guard
            .as_ref()
            .map(|guard| guard.params())
            .unwrap_or_default();
        let mut strips = Vec::new();
        if let Some(strip) = &calibration.strips.horizontal {
            strips.push(LoadedStrip {
                region: strip.region,
                previous_button: strip.previous_button,
                next_button: strip.next_button,
            });
        }
        if let Some(strip) = &calibration.strips.vertical {
            strips.push(LoadedStrip {
                region: strip.region,
                previous_button: strip.previous_button,
                next_button: strip.next_button,
            });
        }
        let mut tabs = Vec::new();
        for tab in &calibration.tabs {
            tabs.push(LoadedTab {
                index: tab.index,
                selected: load_template(base, &tab.selected)?,
                unselected: tab
                    .unselected
                    .as_deref()
                    .map(|path| load_template(base, path))
                    .transpose()?,
            });
        }
        Ok(Self {
            guard,
            strips,
            tabs,
            params,
        })
    }

    fn has_tabs(&self) -> bool {
        !self.tabs.is_empty()
    }
}

fn load_template(base: &Path, path: &Path) -> Result<GrayImage, VisionError> {
    let resolved = resolve_relative(base, path);
    Ok(GrayImage::load_png(&resolved)?.prepared())
}

/// Windows implementation of the session I/O boundary.
pub struct Win32GameIo {
    pub game: Win32Game,
    pub calibration: Calibration,
    vision: VisionEngine,
    item_anchor: Option<NormPoint>,
    diagnostics_dir: PathBuf,
    verified_source: Option<(Currency, u32, Instant)>,
    guard_monitor: Option<GuardMonitor>,
    activity: Arc<Activity>,
}

impl Win32GameIo {
    pub fn new(
        game: Win32Game,
        calibration: Calibration,
        calibration_path: Option<PathBuf>,
    ) -> Result<Self, VisionError> {
        let vision = VisionEngine::load(&calibration, calibration_path.as_deref())?;
        Ok(Self {
            game,
            calibration,
            vision,
            item_anchor: None,
            diagnostics_dir: PathBuf::from("logs"),
            verified_source: None,
            guard_monitor: None,
            activity: Activity::new(),
        })
    }

    /// Use the cursor position captured at session start as the item anchor.
    pub fn set_item_anchor(&mut self, point: NormPoint) {
        self.item_anchor = Some(point);
    }

    pub fn set_diagnostics_dir(&mut self, dir: PathBuf) {
        self.diagnostics_dir = dir;
    }

    /// Start a background panel-guard monitor.
    ///
    /// The first guard check runs synchronously so the session never starts
    /// against a closed panel. After that, the expensive image match runs off
    /// the crafting hot path, and the session only reads an atomic status.
    pub fn start_guard_monitor(&mut self) -> Result<(), String> {
        if self.guard_monitor.is_some() {
            return Ok(());
        }
        let Some(guard) = self.vision.guard.clone() else {
            return Ok(());
        };
        let status = Arc::new(GuardStatus {
            ok: AtomicBool::new(false),
            error: Mutex::new(None),
            last_ok: Mutex::new(None),
        });
        // The start hotkey captures the item while it is hovered, so an item
        // tooltip is usually up at this point. Clear it before the initial
        // guard capture, otherwise the tooltip is matched against the stash
        // chrome and the session aborts before its first action.
        self.game
            .park_for_capture()
            .map_err(|error| error.to_string())?;
        check_guard(&self.game, &guard, &self.diagnostics_dir)?;
        status.ok.store(true, Ordering::Relaxed);
        if let Ok(mut last_ok) = status.last_ok.lock() {
            *last_ok = Some(Instant::now());
        }

        let stop = Arc::new(AtomicBool::new(false));
        let game_title = self.calibration.game_title.clone();
        let diagnostics_dir = self.diagnostics_dir.clone();
        let thread_status = status.clone();
        let thread_stop = stop.clone();
        let thread_activity = self.activity.clone();
        let handle = thread::spawn(move || {
            let game = match Win32Game::find(&game_title) {
                Ok(game) => game,
                Err(error) => {
                    set_guard_failure(&thread_status, format!("game window not found: {error}"));
                    return;
                }
            };
            let mut next = Instant::now() + GUARD_CHECK_INTERVAL;
            loop {
                while Instant::now() < next {
                    if thread_stop.load(Ordering::Relaxed) {
                        return;
                    }
                    let remaining = next.saturating_duration_since(Instant::now());
                    thread::sleep(remaining.min(GUARD_MONITOR_TICK));
                }
                // Only sample while the session is idle and the cursor is
                // parked in the game world. During a session action the cursor
                // hovers the item, a currency slot, or the tab strip, and the
                // captured region can contain an item tooltip or a shifted
                // stash grid. Those are transient UI, not a closed panel, so
                // retry shortly instead.
                if !thread_activity.is_idle()
                    || !thread_activity.hover_settled()
                    || !cursor_is_parked(&game)
                {
                    next = Instant::now() + GUARD_MONITOR_TICK;
                    continue;
                }
                let epoch = thread_activity.epoch.load(Ordering::Acquire);
                let result = check_guard(&game, &guard, &diagnostics_dir);
                if thread_activity.epoch.load(Ordering::Acquire) != epoch {
                    // An action started (or finished) during the capture, so
                    // the sample may contain transient hover UI. Discard it.
                    next = Instant::now() + GUARD_MONITOR_TICK;
                    continue;
                }
                match result {
                    Ok(()) => {
                        thread_status.ok.store(true, Ordering::Relaxed);
                        if let Ok(mut last_ok) = thread_status.last_ok.lock() {
                            *last_ok = Some(Instant::now());
                        }
                        if let Ok(mut error) = thread_status.error.lock() {
                            *error = None;
                        }
                    }
                    Err(error) => set_guard_failure(&thread_status, error),
                }
                if thread_stop.load(Ordering::Relaxed) {
                    return;
                }
                next = Instant::now() + GUARD_CHECK_INTERVAL;
            }
        });
        self.guard_monitor = Some(GuardMonitor {
            status,
            stop,
            handle: Some(handle),
        });
        Ok(())
    }

    /// Park, capture, and match the image guard synchronously. Used by the
    /// synchronous preflight path when the monitor sample is stale or failed.
    fn verify_guard(&mut self, guard: &LoadedGuard) -> Result<(), String> {
        let _activity = ActionGuard::new(&self.activity);
        self.game
            .park_for_capture()
            .map_err(|error| error.to_string())?;
        let (_, image, _, _) = self
            .capture_region(guard.region, guard.params.search_px)
            .map_err(|error| error.to_string())?;
        let candidate = image.to_gray().prepared();
        match best_match(&candidate, &guard.template, &guard.params) {
            Some(result) if result.score >= guard.params.threshold => Ok(()),
            Some(result) => {
                self.save_vision_failure(&image, "guard", Some(result.score));
                Err(format!(
                    "panel guard score {:.3} is below {:.3}; is the stash/inventory open?",
                    result.score, guard.params.threshold
                ))
            }
            None => {
                self.save_vision_failure(&image, "guard", None);
                Err(
                    "panel guard could not be matched; check the guard template and client size"
                        .to_string(),
                )
            }
        }
    }

    /// Capture the live guard and selected tab without clicking. Used by the
    /// UI test button.
    pub fn test_vision(&mut self) -> Result<String, String> {
        let mut out = String::new();
        if self.vision.guard.is_some() || self.vision.has_tabs() {
            self.game
                .park_for_capture()
                .map_err(|error| error.to_string())?;
        }
        if let Some(guard) = &self.vision.guard {
            let (_, image, client_width, client_height) = self
                .capture_region(guard.region, guard.params.search_px)
                .map_err(|error| error.to_string())?;
            let candidate = image.to_gray().prepared();
            match best_match(&candidate, &guard.template, &guard.params) {
                Some(result) => out.push_str(&format!(
                    "Guard score {:.3} (threshold {:.3}) at scale {:.2}, client {client_width}x{client_height}\n",
                    result.score, guard.params.threshold, result.scale
                )),
                None => out.push_str("Guard could not be matched\n"),
            }
        } else if self.calibration.panel.is_some() {
            out.push_str("Legacy pixel guard is configured\n");
        } else {
            out.push_str("No panel guard is configured\n");
        }
        if self.vision.has_tabs() {
            match self.current_tab_and_strip() {
                Ok(Some((tab, strip))) => {
                    out.push_str(&format!("Selected tab: {tab} (strip {strip})\n"))
                }
                Ok(None) => out.push_str("Selected tab: not identified\n"),
                Err(error) => out.push_str(&format!("Selected tab error: {error}\n")),
            }
        }
        Ok(out)
    }

    /// Reject an item anchor that sits in a stash tab when the plan needs a
    /// different tab: switching away would hide the item.
    pub fn validate_item_anchor(&self, currencies: &[Currency]) -> Result<(), InputError> {
        let Some(anchor) = self.item_anchor.or(self.calibration.item) else {
            return Ok(());
        };
        let Some(item_tab) = self
            .calibration
            .tabs
            .iter()
            .find(|tab| tab.content.region.contains(anchor))
            .map(|tab| tab.index)
        else {
            return Ok(());
        };
        for currency in currencies {
            if let Some(tab) = self.calibration.source_tab(currency.key()) {
                if tab != item_tab {
                    return Err(InputError::Vision(format!(
                        "item anchor is inside tab {item_tab} but `{}` comes from tab {tab}; place the item in the player inventory or keep all sources in the same tab",
                        currency.key()
                    )));
                }
            }
        }
        Ok(())
    }

    fn item_point(&self) -> Result<NormPoint, IoError> {
        self.item_anchor
            .or(self.calibration.item)
            .ok_or_else(|| IoError::MissingCalibration("item".to_string()))
    }

    fn currency_source(&self, currency: Currency) -> Result<(NormPoint, Option<u32>), IoError> {
        let key = currency.key();
        if let Some(layout) = &self.calibration.currency_layout {
            if let Some(point) = layout.positions.get(key) {
                return Ok((*point, layout.tab));
            }
        }
        let source = self
            .calibration
            .item_source(key)
            .ok_or_else(|| IoError::MissingCalibration(key.to_string()))?;
        match source {
            ItemSource::Inventory { x, y } => Ok((NormPoint::new(x, y), None)),
            ItemSource::Tab { tab, column, row } => {
                let tab_config = self
                    .calibration
                    .tab(tab)
                    .ok_or_else(|| IoError::MissingCalibration(format!("tab {tab} for `{key}`")))?;
                let point = tab_config.content.cell_center(column, row).ok_or_else(|| {
                    IoError::Input(format!(
                        "item `{key}` cell ({column}, {row}) is outside tab {tab}"
                    ))
                })?;
                Ok((point, Some(tab)))
            }
            ItemSource::Layout { tab } => {
                let tab_config = self
                    .calibration
                    .tab(tab)
                    .ok_or_else(|| IoError::MissingCalibration(format!("tab {tab} for `{key}`")))?;
                let layout = tab_config.layout.as_ref().ok_or_else(|| {
                    IoError::MissingCalibration(format!("tab {tab} layout for `{key}`"))
                })?;
                let point = layout.slot_point(key).ok_or_else(|| {
                    IoError::MissingCalibration(format!(
                        "item `{key}` is not present in tab {tab} layout"
                    ))
                })?;
                Ok((point, Some(tab)))
            }
        }
    }

    fn expected_display_name(&self, currency: Currency) -> String {
        self.calibration
            .display_name(currency.key())
            .map(str::to_string)
            .unwrap_or_else(|| currency.label().to_string())
    }

    fn capture_region(
        &self,
        region: NormRect,
        pad_px: u32,
    ) -> Result<(NormRect, CapturedImage, i32, i32), IoError> {
        let info = self.game.window_info().map_err(map_input)?;
        let padded = pad_region(region, pad_px, info.client_width, info.client_height);
        let image = self.game.capture_rect(padded).map_err(map_input)?;
        Ok((padded, image, info.client_width, info.client_height))
    }

    fn current_tab_and_strip(&self) -> Result<Option<(u32, usize)>, IoError> {
        if self.vision.tabs.is_empty() {
            return Ok(None);
        }
        let templates: Vec<&GrayImage> = self.vision.tabs.iter().map(|tab| &tab.selected).collect();
        let mut best: Option<(u32, usize, MatchResult)> = None;
        for (strip_index, strip) in self.vision.strips.iter().enumerate() {
            let (_, image, _, _) =
                self.capture_region(strip.region, self.vision.params.search_px)?;
            let candidate = image.to_gray().prepared();
            let Some((matched, _)) = match_best_of(&candidate, &templates, &self.vision.params)
            else {
                continue;
            };
            if !matched.result.passes(&self.vision.params) {
                continue;
            }
            let Some(tab) = self.vision.tabs.get(matched.index) else {
                continue;
            };
            if best
                .as_ref()
                .is_none_or(|(_, _, current)| matched.result.score > current.score)
            {
                best = Some((tab.index, strip_index, matched.result));
            }
        }
        Ok(best.map(|(tab, strip, _)| (tab, strip)))
    }

    fn current_selected_tab(&self) -> Result<Option<u32>, IoError> {
        Ok(self.current_tab_and_strip()?.map(|(tab, _)| tab))
    }

    fn find_tab(
        &self,
        tab_index: u32,
        strip_filter: Option<usize>,
    ) -> Result<Option<(NormPoint, MatchResult)>, IoError> {
        let Some(tab) = self.vision.tabs.iter().find(|tab| tab.index == tab_index) else {
            return Ok(None);
        };
        let mut templates: Vec<&GrayImage> = Vec::new();
        if let Some(unselected) = &tab.unselected {
            templates.push(unselected);
        }
        templates.push(&tab.selected);
        let mut best: Option<(NormPoint, MatchResult)> = None;
        for (strip_index, strip) in self.vision.strips.iter().enumerate() {
            if strip_filter.is_some_and(|filter| filter != strip_index) {
                continue;
            }
            let (padded, image, client_width, client_height) =
                self.capture_region(strip.region, self.vision.params.search_px)?;
            let candidate = image.to_gray().prepared();
            for template in &templates {
                let Some(result) = find_match_in_region(&candidate, template, &self.vision.params)
                else {
                    continue;
                };
                if result.score < self.vision.params.threshold {
                    continue;
                }
                let (center_x, center_y) = result.center_native;
                let point = NormPoint::new(
                    padded.x + center_x / client_width.max(1) as f32,
                    padded.y + center_y / client_height.max(1) as f32,
                );
                if !point.is_valid() {
                    continue;
                }
                if best
                    .as_ref()
                    .is_none_or(|(_, current)| result.score > current.score)
                {
                    best = Some((point, result));
                }
            }
        }
        Ok(best)
    }

    fn try_select_tab(
        &mut self,
        tab_index: u32,
        strip_filter: Option<usize>,
    ) -> Result<bool, IoError> {
        // Locate the tab with the strip collapsed, as it was calibrated. A
        // strip left expanded by an earlier hover shifts the header row, so
        // wait for the collapse before capturing.
        self.game.park_for_capture().map_err(map_input)?;
        let Some((point, _)) = self.find_tab(tab_index, strip_filter)? else {
            return Ok(false);
        };
        self.check_action_gate()?;
        self.game.click_point(point, true).map_err(map_input)?;
        // Hovering the clicked tab expands the strip and shifts the whole
        // stash grid down. Park so the selected-tab check and the following
        // currency read use the calibrated, non-hovered layout.
        self.game.park_for_capture().map_err(map_input)?;
        for _ in 0..TAB_CLICK_ATTEMPTS {
            self.sleep(TAB_SETTLE);
            if self.current_selected_tab()? == Some(tab_index) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn check_action_gate(&mut self) -> Result<(), IoError> {
        if self.game.emergency_stop() {
            return Err(IoError::Cancelled);
        }
        if !self.game.is_foreground() {
            return Err(IoError::NotForeground);
        }
        self.preflight()
    }

    fn save_region_failure(&self, region: NormRect, label: &str) {
        if let Ok((_, image, _, _)) = self.capture_region(region, self.vision.params.search_px) {
            self.save_vision_failure(&image, label, None);
        }
    }

    fn save_vision_failure(&self, image: &CapturedImage, label: &str, score: Option<f32>) {
        save_vision_failure_image(&self.diagnostics_dir, image, label, score);
    }

    fn read_verified_stack(
        &mut self,
        currency: Currency,
        point: NormPoint,
    ) -> Result<u32, IoError> {
        let read = self.game.read_currency(point).map_err(map_input)?;
        if read.count > 0 {
            let expected = self.expected_display_name(currency);
            if !names_match(&read.display_name, &expected) {
                self.save_region_failure(
                    rect_around(point, 0.03),
                    &format!("source-{}", currency.key()),
                );
                return Err(IoError::Preflight(format!(
                    "source slot holds `{}`, expected `{expected}`",
                    read.display_name
                )));
            }
        }
        Ok(read.count)
    }

    fn prepare_source_tab(&mut self, tab_index: u32) -> Result<(), IoError> {
        self.preflight()?;
        let identified = self.current_tab_and_strip()?;
        if identified.is_some_and(|(tab, _)| tab == tab_index) {
            return Ok(());
        }
        if self.try_select_tab(tab_index, identified.map(|(_, strip)| strip))? {
            return Ok(());
        }
        let Some((_, strip_index)) = identified else {
            if let Some(strip) = self.vision.strips.first() {
                self.save_region_failure(strip.region, &format!("tab-{tab_index}"));
            }
            return Err(IoError::Preflight(format!(
                "target stash tab {tab_index} was not found; show the tab strip and retry"
            )));
        };
        // The first sweep moves forward; the reverse sweep must first undo that
        // movement and then continue past the starting position, otherwise the
        // opposite side of the strip is never searched.
        for (delta, steps) in [
            (TAB_SCROLL_STEP, MAX_TAB_SCROLL_STEPS),
            (-TAB_SCROLL_STEP, MAX_TAB_SCROLL_STEPS * 2),
        ] {
            for _ in 0..steps {
                self.check_action_gate()?;
                let Some((button, center)) = self.vision.strips.get(strip_index).map(|strip| {
                    (
                        if delta > 0 {
                            strip.next_button
                        } else {
                            strip.previous_button
                        },
                        strip.region.center(),
                    )
                }) else {
                    break;
                };
                if let Some(button) = button {
                    self.game.click_point(button, true).map_err(map_input)?;
                } else {
                    self.game.scroll_point(center, delta).map_err(map_input)?;
                }
                self.sleep(120);
                if self.try_select_tab(tab_index, Some(strip_index))? {
                    return Ok(());
                }
            }
        }
        if let Some(strip) = self.vision.strips.get(strip_index) {
            self.save_region_failure(strip.region, &format!("tab-{tab_index}"));
        }
        Err(IoError::Preflight(format!(
            "target stash tab {tab_index} was not found; show or scroll the tab strip and retry"
        )))
    }
}

impl GameIo for Win32GameIo {
    fn window_info(&mut self) -> Result<WindowInfo, IoError> {
        let info = self.game.window_info().map_err(map_input)?;
        Ok(WindowInfo {
            title: info.title,
            client_width: info.client_width,
            client_height: info.client_height,
            foreground: info.foreground,
        })
    }

    fn is_foreground(&mut self) -> Result<bool, IoError> {
        Ok(self.game.is_foreground())
    }

    fn emergency_stop(&mut self) -> bool {
        self.game.emergency_stop()
    }

    fn preflight(&mut self) -> Result<(), IoError> {
        if self.guard_monitor.is_some() {
            let fresh_ok = self.guard_monitor.as_ref().is_some_and(|monitor| {
                monitor.status.ok.load(Ordering::Relaxed)
                    && monitor
                        .status
                        .last_ok
                        .lock()
                        .ok()
                        .and_then(|last_ok| *last_ok)
                        .is_some_and(|at| at.elapsed() <= GUARD_MAX_AGE)
            });
            if fresh_ok {
                return Ok(());
            }
            // The background sample is stale or reported a failure. Re-check
            // synchronously on the session thread (which can park the cursor)
            // instead of trusting an old cached result.
            let Some(guard) = self.vision.guard.clone() else {
                return Err(IoError::Preflight(
                    "panel guard has not been checked recently".to_string(),
                ));
            };
            let result = self.verify_guard(&guard);
            if let Some(monitor) = self.guard_monitor.as_ref() {
                match &result {
                    Ok(()) => {
                        monitor.status.ok.store(true, Ordering::Relaxed);
                        if let Ok(mut last_ok) = monitor.status.last_ok.lock() {
                            *last_ok = Some(Instant::now());
                        }
                        if let Ok(mut error) = monitor.status.error.lock() {
                            *error = None;
                        }
                    }
                    Err(message) => set_guard_failure(&monitor.status, message.clone()),
                }
            }
            return result.map_err(IoError::Preflight);
        }
        if let Some(guard) = self.vision.guard.clone() {
            // Drop any item tooltip or expanded tab strip before matching.
            self.verify_guard(&guard).map_err(IoError::Preflight)
        } else if let Some(guard) = self.calibration.panel {
            // The legacy guard is a single pixel probe, so only clear hover;
            // the full capture settle is unnecessary on this hot path.
            self.game
                .clear_hover()
                .map_err(|error| IoError::Preflight(error.to_string()))?;
            self.game.verify_panel(guard).map_err(map_input)
        } else {
            Ok(())
        }
    }

    fn prepare_source(&mut self, currency: Currency) -> Result<(), IoError> {
        let _activity = ActionGuard::new(&self.activity);
        let (point, tab) = self.currency_source(currency)?;
        if let Some(tab_index) = tab {
            if self.vision.has_tabs() {
                self.validate_item_anchor(&[currency]).map_err(map_input)?;
                self.prepare_source_tab(tab_index)?;
            }
        }
        // Verify the slot identity even when stack-count verification is
        // disabled: a wrong or rearranged slot must never apply a different
        // currency. This covers inventory/current-view sources too, which
        // previously skipped the check entirely.
        let count = self.read_verified_stack(currency, point)?;
        if count == 0 {
            return Err(IoError::Preflight(format!(
                "the configured source slot for `{}` is empty",
                currency.key()
            )));
        }
        // The session reads the count immediately after preparation; reuse it
        // instead of running another clipboard copy/poll cycle.
        self.verified_source = Some((currency, count, Instant::now()));
        Ok(())
    }

    fn read_item(&mut self) -> Result<String, IoError> {
        let _activity = ActionGuard::new(&self.activity);
        let item = self.item_point()?;
        self.game.read_item(item).map_err(map_input)
    }

    fn read_currency(&mut self, currency: Currency) -> Result<u32, IoError> {
        let _activity = ActionGuard::new(&self.activity);
        if let Some((cached_currency, count, at)) = self.verified_source.take() {
            if cached_currency == currency && at.elapsed() <= Duration::from_millis(500) {
                return Ok(count);
            }
        }
        let (point, _) = self.currency_source(currency)?;
        self.read_verified_stack(currency, point)
    }

    fn apply_currency(&mut self, currency: Currency) -> Result<(), IoError> {
        let _activity = ActionGuard::new(&self.activity);
        self.verified_source = None;
        self.preflight()?;
        let (point, _) = self.currency_source(currency)?;
        let item = self.item_point()?;
        self.game.apply_currency(point, item).map_err(map_input)
    }

    fn begin_currency(&mut self, currency: Currency) -> Result<(), IoError> {
        let _activity = ActionGuard::new(&self.activity);
        self.verified_source = None;
        self.preflight()?;
        let (point, _) = self.currency_source(currency)?;
        self.game.begin_hold(point).map_err(map_input)
    }

    fn use_currency(&mut self) -> Result<(), IoError> {
        let _activity = ActionGuard::new(&self.activity);
        self.verified_source = None;
        self.preflight()?;
        let item = self.item_point()?;
        self.game.use_held(item).map_err(map_input)
    }

    fn end_currency(&mut self) -> Result<(), IoError> {
        let _activity = ActionGuard::new(&self.activity);
        self.verified_source = None;
        self.game.end_hold().map_err(map_input)
    }

    fn finish_success(&mut self) {
        // Stop background sampling first; otherwise it keeps retrying to find
        // a parked cursor while the pointer rests on the item.
        let _ = self.guard_monitor.take();
        // Leave the cursor on the crafted item for a friendlier finish.
        if let Ok(item) = self.item_point() {
            let _ = self.game.rest_on_item(item);
        }
    }

    fn sleep(&mut self, millis: u64) {
        thread::sleep(Duration::from_millis(millis));
    }

    fn set_cancel_flag(&mut self, flag: Arc<AtomicBool>) {
        self.game.set_cancel_flag(flag);
    }
}

fn names_match(actual: &str, expected: &str) -> bool {
    normalize_name(actual) == normalize_name(expected)
}

fn normalize_name(value: &str) -> String {
    value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

fn rect_around(point: NormPoint, half_size: f32) -> NormRect {
    let x = (point.x - half_size).max(0.0);
    let y = (point.y - half_size).max(0.0);
    let right = (point.x + half_size).min(1.0);
    let bottom = (point.y + half_size).min(1.0);
    NormRect::new(x, y, (right - x).max(0.0001), (bottom - y).max(0.0001))
}

fn pad_region(region: NormRect, pad_px: u32, client_width: i32, client_height: i32) -> NormRect {
    let pad_x = pad_px as f32 / client_width.max(1) as f32;
    let pad_y = pad_px as f32 / client_height.max(1) as f32;
    let x = (region.x - pad_x).max(0.0);
    let y = (region.y - pad_y).max(0.0);
    let right = (region.x + region.w + pad_x).min(1.0);
    let bottom = (region.y + region.h + pad_y).min(1.0);
    NormRect::new(x, y, (right - x).max(0.0001), (bottom - y).max(0.0001))
}

/// True when the cursor sits on the neutral park point for the current client
/// area. The session parks there after every action and read, so a capture
/// from any other position would include transient hover UI (item tooltips or
/// an expanded stash tab strip).
fn cursor_is_parked(game: &Win32Game) -> bool {
    let Ok(info) = game.window_info() else {
        return false;
    };
    let Ok((x, y)) = global_cursor_position() else {
        return false;
    };
    let (parked_x, parked_y) = neutral_point().to_screen(
        info.origin_x,
        info.origin_y,
        info.client_width,
        info.client_height,
    );
    (x - parked_x).abs() <= 2 && (y - parked_y).abs() <= 2
}

fn check_guard(
    game: &Win32Game,
    guard: &LoadedGuard,
    diagnostics_dir: &Path,
) -> Result<(), String> {
    let info = game.window_info().map_err(|error| error.to_string())?;
    let padded = pad_region(
        guard.region,
        guard.params.search_px,
        info.client_width,
        info.client_height,
    );
    let image = game
        .capture_rect(padded)
        .map_err(|error| error.to_string())?;
    let candidate = image.to_gray().prepared();
    match best_match(&candidate, &guard.template, &guard.params) {
        Some(result) if result.score >= guard.params.threshold => Ok(()),
        Some(result) => {
            save_vision_failure_image(diagnostics_dir, &image, "guard", Some(result.score));
            Err(format!(
                "panel guard score {:.3} is below {:.3}; is the stash/inventory open?",
                result.score, guard.params.threshold
            ))
        }
        None => {
            save_vision_failure_image(diagnostics_dir, &image, "guard", None);
            Err(
                "panel guard could not be matched; check the guard template and client size"
                    .to_string(),
            )
        }
    }
}

fn set_guard_failure(status: &GuardStatus, error: String) {
    status.ok.store(false, Ordering::Relaxed);
    if let Ok(mut current) = status.error.lock() {
        *current = Some(error);
    }
}

fn save_vision_failure_image(
    diagnostics_dir: &Path,
    image: &CapturedImage,
    label: &str,
    score: Option<f32>,
) {
    let epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or_default();
    let path = diagnostics_dir.join(format!("vision-{epoch}-{label}.png"));
    if image.save_png(&path).is_ok() {
        let details = format!(
            "{{\"label\":\"{label}\",\"score\":{},\"width\":{},\"height\":{}}}\n",
            score
                .map(|value| format!("{value:.4}"))
                .unwrap_or_else(|| "null".to_string()),
            image.width,
            image.height
        );
        let _ = std::fs::write(path.with_extension("json"), details);
    }
}

pub fn map_input(error: InputError) -> IoError {
    match error {
        InputError::WindowNotFound => IoError::WindowNotFound,
        InputError::NotForeground => IoError::NotForeground,
        InputError::EmptyClientArea => IoError::Input("window client area is empty".to_string()),
        InputError::PointOutsideWindow => {
            IoError::Input("calibration point is outside the window".to_string())
        }
        InputError::MissingCalibration(target) => IoError::MissingCalibration(target),
        InputError::Clipboard(message) => IoError::Clipboard(message),
        InputError::Input(message) => IoError::Input(message),
        InputError::Timeout(message) => IoError::Timeout(message),
        InputError::PanelGuard { expected, actual } => IoError::Preflight(format!(
            "panel guard expected {expected:?}, sampled {actual:?}; is the stash/inventory open?"
        )),
        InputError::Vision(message) => IoError::Preflight(message),
        InputError::Cancelled => IoError::Cancelled,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guard_failure_updates_shared_status() {
        let status = GuardStatus {
            ok: AtomicBool::new(true),
            error: Mutex::new(None),
            last_ok: Mutex::new(None),
        };
        set_guard_failure(&status, "panel closed".to_string());
        assert!(!status.ok.load(Ordering::Relaxed));
        assert_eq!(
            status.error.lock().expect("guard status").as_deref(),
            Some("panel closed")
        );
    }
}
