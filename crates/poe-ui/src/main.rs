#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod run_stats;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::num::NonZeroIsize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use eframe::egui;
use poe_craft::{
    analytic_estimates, attempts_for_confidence, base_influences, conflict_key, expected_attempts,
    is_reserved_target, is_supported_base, simulate_build_streaming, AugmentMode, BaseSpec,
    BuildOptions, BuildPlan, BuildSimLimit, BuildSimProgress, Costs, EstimateSource, Goal,
    Influence, PlanFile, PlanStep, Pool, PoolMod, Requirement, SimError, Slot, StartRarity,
    StepAction, StepEstimate, StepTarget, ValueCheck,
};
use poe_data::{load_cache, BaseItem, PobData};
use poe_input::{
    currency_tab_supported_defaults, global_cursor_position, resolve_relative, AppConfig,
    Calibration, CapturedImage, CostConfig, CurrencyLayout, GridConfig, ImageGuard, ItemConfig,
    ItemSource, NormPoint, NormRect, TabConfig, TabLayout, Win32Game, Win32GameIo,
};
use raw_window_handle::{
    DisplayHandle, HandleError, HasDisplayHandle, HasWindowHandle, RawWindowHandle,
    Win32WindowHandle, WindowHandle,
};
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use winapi::shared::windef::HWND;
use winapi::um::winuser::{
    GetWindowLongPtrW, IsIconic, IsWindowVisible, PostMessageW, SetForegroundWindow,
    SetWindowLongPtrW, SetWindowPos, ShowWindow, GWL_EXSTYLE, SWP_FRAMECHANGED, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SW_HIDE, SW_RESTORE, SW_SHOW, WM_CLOSE, WS_EX_APPWINDOW,
};

const DISPLAY_TEXTURE_MAX_SIDE: u32 = 2048;
use poe_item::{parse_item, Resolver};
use poe_session::{
    plan_currencies, CraftSession, Currency, ProgressKind, SessionConfig, SessionLogger,
    SessionProgress, SessionReport,
};
use poe_timing::DelaySettings;
use run_stats::{PlanKey, ResetOutcome, RunStats};

const DATA_LOCK: &str = "data/pob-lock.json";
const DATA_DIR: &str = "data/pob";
const GROUPS_LOCK: &str = "data/repoe-lock.json";
const GROUPS_DIR: &str = "data/repoe";
const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
const SIMULATION_PROGRESS_INTERVAL: Duration = Duration::from_millis(250);

fn updates_installable() -> bool {
    !cfg!(debug_assertions) || std::env::var_os("POE_CRAFTER_ALLOW_DEBUG_UPDATE").is_some()
}

fn main() -> eframe::Result {
    if let Some(code) = poe_update::apply_from_args(std::env::args_os()) {
        std::process::exit(code);
    }
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1080.0, 720.0])
            .with_min_inner_size([860.0, 560.0])
            .with_taskbar(false),
        ..Default::default()
    };
    eframe::run_native(
        "PoE Crafter",
        options,
        Box::new(|cc| Ok(Box::new(PoEApp::new(cc)))),
    )
}

fn window_handle(cc: &eframe::CreationContext<'_>) -> Option<isize> {
    let handle = cc.window_handle().ok()?;
    match handle.as_raw() {
        RawWindowHandle::Win32(handle) => Some(handle.hwnd.get()),
        _ => None,
    }
}

fn keep_off_taskbar(hwnd: Option<isize>) {
    let Some(hwnd) = hwnd else {
        return;
    };
    let hwnd = hwnd as HWND;
    unsafe {
        let style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        let desired = style & !WS_EX_APPWINDOW;
        if desired != style {
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, desired as isize);
            SetWindowPos(
                hwnd,
                std::ptr::null_mut(),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
        }
    }
}

fn window_hidden_or_minimized(hwnd: isize) -> bool {
    let hwnd = hwnd as HWND;
    unsafe { IsWindowVisible(hwnd) == 0 || IsIconic(hwnd) != 0 }
}

fn hide_main_window(hwnd: Option<isize>, ctx: &egui::Context) {
    if let Some(hwnd) = hwnd {
        unsafe {
            ShowWindow(hwnd as HWND, SW_HIDE);
        }
    } else {
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
    }
}

fn show_main_window(hwnd: Option<isize>, ctx: &egui::Context) {
    if let Some(hwnd) = hwnd {
        keep_off_taskbar(Some(hwnd));
        let hwnd = hwnd as HWND;
        unsafe {
            if IsIconic(hwnd) != 0 {
                ShowWindow(hwnd, SW_RESTORE);
            } else {
                ShowWindow(hwnd, SW_SHOW);
            }
            SetForegroundWindow(hwnd);
        }
        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        ctx.request_repaint();
    } else {
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
    }
}

fn exit_main_window(hwnd: Option<isize>, ctx: &egui::Context) {
    if let Some(hwnd) = hwnd {
        unsafe {
            PostMessageW(hwnd as HWND, WM_CLOSE, 0, 0);
        }
    } else {
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }
}

fn setup_tray(ctx: &egui::Context, hwnd: Option<isize>) -> Result<TrayState, String> {
    let icon_data = eframe::icon_data::from_png_bytes(include_bytes!("../assets/poe-crafter.png"))
        .map_err(|error| format!("loading tray icon PNG: {error}"))?;
    let icon = tray_icon::Icon::from_rgba(icon_data.rgba, icon_data.width, icon_data.height)
        .map_err(|error| format!("creating tray icon: {error}"))?;

    let menu = Menu::new();
    let show = MenuItem::new("Show", true, None);
    let hide = MenuItem::new("Hide", true, None);
    let separator = PredefinedMenuItem::separator();
    let quit = MenuItem::new("Exit", true, None);
    menu.append_items(&[&show, &hide, &separator, &quit])
        .map_err(|error| format!("building tray menu: {error}"))?;

    let tray = TrayIconBuilder::new()
        .with_tooltip("PoE Crafter")
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .with_icon(icon)
        .build()
        .map_err(|error| format!("building tray icon: {error}"))?;

    let show_id = show.id().clone();
    let hide_id = hide.id().clone();
    let quit_id = quit.id().clone();

    let menu_ctx = ctx.clone();
    MenuEvent::set_event_handler(Some(Arc::new(move |event: MenuEvent| {
        if event.id == show_id {
            show_main_window(hwnd, &menu_ctx);
        } else if event.id == hide_id {
            hide_main_window(hwnd, &menu_ctx);
        } else if event.id == quit_id {
            exit_main_window(hwnd, &menu_ctx);
        }
    })));

    let tray_ctx = ctx.clone();
    TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
        if let TrayIconEvent::Click {
            button: MouseButton::Left,
            button_state: MouseButtonState::Up,
            ..
        } = event
        {
            if hwnd.map(window_hidden_or_minimized).unwrap_or(true) {
                show_main_window(hwnd, &tray_ctx);
            } else {
                hide_main_window(hwnd, &tray_ctx);
            }
        }
    }));

    Ok(TrayState { _icon: tray })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tab {
    Plan,
    Simulate,
    Run,
    Inspect,
    Calibrate,
    Settings,
}

enum WorkerMessage {
    DataProgress(poe_data::DataProgress),
    DataReady(Result<String, String>),
    Inspected(Result<String, String>),
    PlanValidated(Result<String, String>),
    Simulated(Result<String, String>),
    SimulationProgress(String),
    Preview(Result<String, String>),
    Progress(SessionProgress),
    Session(Box<Result<SessionReport, String>>),
    StartRequested { point: Option<(i32, i32)> },
    Screenshot(Result<CapturedImage, String>),
    VisionTest(Result<String, String>),
    UpdateStatus(String),
    UpdateProgress(poe_update::UpdateProgress),
    UpdateFinished(Result<String, String>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CalibrateSection {
    Currency,
    Advanced,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum VisionTarget {
    #[default]
    None,
    Guard,
    HorizontalStrip,
    VerticalStrip,
    TabContent,
    TabSelected,
    TabUnselected,
}

struct VisionState {
    image: Option<CapturedImage>,
    texture: Option<egui::TextureHandle>,
    drag_start: Option<egui::Pos2>,
    selection: Option<NormRect>,
    target: VisionTarget,
    tab_index: u32,
    message: String,
    currency_positions: BTreeMap<String, NormPoint>,
    selected_currency: Option<String>,
    currency_tab: Option<u32>,
    currency_image_dirty: bool,
    currency_drag: Option<String>,
    // Retained for the hidden legacy overlay editor.
    edit_layout: bool,
    layout_rect: Option<NormRect>,
    layout_slots: BTreeMap<String, NormPoint>,
    layout_reference: Option<PathBuf>,
    layout_reference_text: String,
    layout_texture: Option<egui::TextureHandle>,
}

impl Default for VisionState {
    fn default() -> Self {
        Self {
            image: None,
            texture: None,
            drag_start: None,
            selection: None,
            target: VisionTarget::None,
            tab_index: 0,
            message: String::new(),
            currency_positions: currency_tab_supported_defaults(),
            selected_currency: Some("alt".to_string()),
            currency_tab: None,
            currency_image_dirty: false,
            currency_drag: None,
            edit_layout: false,
            layout_rect: None,
            layout_slots: BTreeMap::new(),
            layout_reference: None,
            layout_reference_text: String::new(),
            layout_texture: None,
        }
    }
}

struct TrayState {
    _icon: TrayIcon,
}

struct PoEApp {
    tab: Tab,
    hwnd: Option<isize>,
    tray: Option<TrayState>,
    cache_path: String,
    calibration_path: String,
    delays_path: String,
    plan_path: String,
    plan_file_chosen: bool,
    log_dir: String,
    config_path: String,
    config: AppConfig,
    delays: DelaySettings,
    item_path: String,
    item_text: String,
    calibration: Option<Calibration>,
    inspect_output: String,
    plan_output: String,
    events: Vec<String>,
    run_stats: RunStats,
    run_plan_signature: Option<(String, Option<(u64, SystemTime)>)>,
    run_plan_error: Option<String>,
    status: String,
    busy: bool,
    running: bool,
    simulation_running: bool,
    simulation_stopping: bool,
    simulation_cancel: Option<Arc<AtomicBool>>,
    simulation_progress: Option<String>,
    update_busy: bool,
    update_output: String,
    cancel: Option<Arc<AtomicBool>>,
    run_worker: Option<thread::JoinHandle<()>>,
    start_cancel: Option<Arc<AtomicBool>>,
    start_worker: Option<thread::JoinHandle<()>>,
    ctx: egui::Context,
    sender: Sender<WorkerMessage>,
    receiver: Receiver<WorkerMessage>,
    max_steps: u32,
    max_seconds: u64,
    max_cost: String,
    runs: u64,
    items_mode: bool,
    seed: u64,
    seed_enabled: bool,
    verify_currency: bool,
    hold_currency: bool,
    builder: Option<BuilderState>,
    pending_item_anchor: Option<(i32, i32)>,
    vision: VisionState,
    calibrate_section: Option<CalibrateSection>,
}

impl PoEApp {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        cc.egui_ctx.set_visuals(egui::Visuals::dark());
        let (sender, receiver) = channel();
        let mut app = Self {
            tab: Tab::Plan,
            hwnd: window_handle(cc),
            tray: None,
            cache_path: "target/poe-data.msgpack".to_string(),
            calibration_path: Calibration::default_path().display().to_string(),
            delays_path: "delays.toml".to_string(),
            plan_path: "plans/es-boots-alt.toml".to_string(),
            plan_file_chosen: false,
            log_dir: "logs".to_string(),
            config_path: "config.toml".to_string(),
            config: AppConfig::default(),
            delays: DelaySettings::default(),
            item_path: String::new(),
            item_text: String::new(),
            calibration: None,
            inspect_output: String::new(),
            plan_output: String::new(),
            events: Vec::new(),
            run_stats: RunStats::default(),
            run_plan_signature: None,
            run_plan_error: None,
            status: "Ready".to_string(),
            busy: false,
            running: false,
            simulation_running: false,
            simulation_stopping: false,
            simulation_cancel: None,
            simulation_progress: None,
            update_busy: false,
            update_output: String::new(),
            cancel: None,
            run_worker: None,
            start_cancel: None,
            start_worker: None,
            ctx: cc.egui_ctx.clone(),
            sender,
            receiver,
            max_steps: 10_000,
            max_seconds: 3_600,
            max_cost: String::new(),
            runs: 1_000,
            items_mode: false,
            seed: 42,
            seed_enabled: false,
            verify_currency: true,
            hold_currency: true,
            builder: None,
            pending_item_anchor: None,
            vision: VisionState::default(),
            calibrate_section: Some(CalibrateSection::Currency),
        };
        app.reload_calibration();
        app.reload_config();
        app.reload_delays();
        keep_off_taskbar(app.hwnd);
        app.apply_window_level();
        match setup_tray(&app.ctx, app.hwnd) {
            Ok(tray) => app.tray = Some(tray),
            Err(error) => app.status = format!("Tray icon unavailable: {error}"),
        }
        app.restart_hotkey_monitor();
        if app.config.update.check_on_startup {
            app.start_update_check();
        } else if !poe_data::cache_is_current(&app.cache()) {
            app.start_data_setup();
        }
        app
    }

    fn cache(&self) -> PathBuf {
        PathBuf::from(&self.cache_path)
    }

    fn plan_path(&self) -> PathBuf {
        PathBuf::from(&self.plan_path)
    }

    fn refresh_run_plan_meta(&mut self) {
        let path = self.plan_path();
        let signature = std::fs::metadata(&path)
            .ok()
            .and_then(|meta| meta.modified().ok().map(|modified| (meta.len(), modified)));
        let signature = (self.plan_path.clone(), signature);
        if self.run_plan_signature.as_ref() == Some(&signature) {
            return;
        }
        self.run_plan_signature = Some(signature);
        match PlanFile::load(&path) {
            Ok(plan) => {
                let legacy = matches!(plan, PlanFile::Legacy(_));
                let steps = match &plan {
                    PlanFile::Steps(build) => build.steps.len().max(1),
                    PlanFile::Legacy(_) => 1,
                };
                let currencies = plan_currencies(&plan).unwrap_or_default();
                let key = PlanKey {
                    path: self.plan_path.clone(),
                    legacy,
                    steps,
                    currencies: currencies.clone(),
                };
                if self.run_stats.configure(key, steps, currencies, legacy) {
                    self.events.clear();
                    self.status = "Run stats reset for the selected plan.".to_string();
                }
                self.run_plan_error = None;
            }
            Err(error) => {
                self.run_plan_error = Some(error.to_string());
            }
        }
    }

    fn reset_run_stats(&mut self) {
        match self.run_stats.reset() {
            ResetOutcome::CurrentOnly => {
                self.status = "Cleared current attempt. Press Reset again to clear all run stats."
                    .to_string();
            }
            ResetOutcome::All => {
                self.events.clear();
                self.status = "Cleared all run stats.".to_string();
            }
        }
    }

    fn calibration_path(&self) -> PathBuf {
        PathBuf::from(&self.calibration_path)
    }

    fn delays_path(&self) -> PathBuf {
        PathBuf::from(&self.delays_path)
    }

    fn log_dir(&self) -> PathBuf {
        PathBuf::from(&self.log_dir)
    }

    fn config_path(&self) -> PathBuf {
        PathBuf::from(&self.config_path)
    }

    /// Load the builder data on demand.
    fn ensure_builder_loaded(&mut self, ui: &mut egui::Ui) -> bool {
        if self.builder.is_some() {
            return true;
        }
        if !poe_data::cache_is_current(&self.cache()) {
            ui.colored_label(
                egui::Color32::YELLOW,
                "The data cache is missing or outdated. Download it before building a plan.",
            );
            if ui.button("Download data").clicked() {
                self.start_data_setup();
            }
            return false;
        }
        match load_ui_data(&self.cache()) {
            Ok(data) => {
                self.builder = Some(BuilderState::new(Arc::new(data)));
                true
            }
            Err(error) => {
                ui.colored_label(
                    egui::Color32::RED,
                    format!("Cannot load data cache: {error}"),
                );
                false
            }
        }
    }

    fn reload_config(&mut self) {
        let path = self.config_path();
        match AppConfig::load_or_default(&path) {
            Ok(config) => {
                self.config = config;
                self.status = format!("Loaded hotkey config {}", path.display());
            }
            Err(error) => {
                self.status = format!("Hotkey config error: {error}");
            }
        }
    }

    fn save_config(&mut self) {
        let path = self.config_path();
        match self.config.save(&path) {
            Ok(()) => {
                self.status = format!("Saved config {}", path.display());
            }
            Err(error) => {
                self.status = format!("Config error: {error}");
            }
        }
    }

    fn apply_window_level(&self) {
        let level = if self.config.window.always_on_top {
            egui::WindowLevel::AlwaysOnTop
        } else {
            egui::WindowLevel::Normal
        };
        self.ctx
            .send_viewport_cmd(egui::ViewportCommand::WindowLevel(level));
    }

    fn reload_delays(&mut self) {
        let path = self.delays_path();
        match DelaySettings::load_or_default(&path) {
            Ok(settings) => self.delays = settings,
            Err(error) => {
                self.delays = DelaySettings::default();
                self.status = format!("Timing settings error: {error}");
            }
        }
    }

    fn save_delays(&mut self) {
        let path = self.delays_path();
        match self.delays.save(&path) {
            Ok(()) => self.status = format!("Saved timing settings {}", path.display()),
            Err(error) => self.status = format!("Timing settings error: {error}"),
        }
    }

    fn restart_hotkey_monitor(&mut self) {
        if let Some(cancel) = self.start_cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        if let Some(worker) = self.start_worker.take() {
            let _ = worker.join();
        }
        let hotkeys = match self.config.hotkeys.parse() {
            Ok(hotkeys) => hotkeys,
            Err(error) => {
                self.status = format!("Global hotkeys disabled: {error}");
                return;
            }
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        let sender = self.sender.clone();
        let ctx = self.ctx.clone();
        let hwnd = self.hwnd;
        self.start_cancel = Some(cancel);
        self.start_worker = Some(thread::spawn(move || {
            let mut start_was_down = false;
            let mut minimize_was_down = false;
            let mut restore_was_down = false;
            while !worker_cancel.load(Ordering::Relaxed) {
                let start_down = hotkeys.start.is_down();
                let minimize_down = hotkeys.minimize.is_down();
                let restore_down = hotkeys.restore.is_down();

                if restore_down && !restore_was_down {
                    show_main_window(hwnd, &ctx);
                }
                if minimize_down && !minimize_was_down && !restore_down {
                    hide_main_window(hwnd, &ctx);
                }
                if start_down && !start_was_down && !minimize_down && !restore_down {
                    let point = global_cursor_position().ok();
                    let _ = sender.send(WorkerMessage::StartRequested { point });
                    ctx.request_repaint();
                }

                start_was_down = start_down;
                minimize_was_down = minimize_down;
                restore_was_down = restore_down;
                thread::sleep(Duration::from_millis(50));
            }
        }));
    }

    fn reload_calibration(&mut self) {
        let path = self.calibration_path();
        match Calibration::load(&path) {
            Ok(calibration) => {
                self.calibration = Some(calibration);
                self.sync_currency_layout();
                self.status = format!("Loaded {}", path.display());
            }
            Err(error) => {
                self.calibration = None;
                self.status = format!("Calibration not loaded: {error}");
            }
        }
    }

    fn request_repaint(&self, ctx: &egui::Context) {
        if self.running || self.busy || self.update_busy {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }

    fn handle_messages(&mut self) {
        while let Ok(message) = self.receiver.try_recv() {
            match message {
                WorkerMessage::DataProgress(progress) => {
                    self.status = format!(
                        "Data {}/{}: {}{}",
                        progress.completed,
                        progress.total,
                        progress.path,
                        if progress.downloaded { "" } else { " (reused)" }
                    );
                }
                WorkerMessage::DataReady(result) => {
                    self.busy = false;
                    match result {
                        Ok(message) => {
                            self.status = message.clone();
                        }
                        Err(error) => {
                            self.status = format!("Data setup failed: {error}");
                        }
                    }
                }
                WorkerMessage::Inspected(result) => {
                    self.busy = false;
                    self.inspect_output = result.unwrap_or_else(|error| error);
                }
                WorkerMessage::PlanValidated(result) => {
                    self.busy = false;
                    self.plan_output = result.unwrap_or_else(|error| error);
                }
                WorkerMessage::Simulated(result) => {
                    self.busy = false;
                    self.simulation_running = false;
                    self.simulation_stopping = false;
                    self.simulation_cancel = None;
                    self.simulation_progress = None;
                    self.plan_output = result.unwrap_or_else(|error| error);
                }
                WorkerMessage::SimulationProgress(text) => {
                    if !self.simulation_stopping {
                        self.simulation_progress = Some(text);
                    }
                }
                WorkerMessage::Preview(result) => {
                    self.busy = false;
                    self.running = false;
                    match result {
                        Ok(text) => {
                            for line in text.lines() {
                                self.push_event(format!("Preview: {line}"));
                            }
                            self.status = "Preview complete.".to_string();
                        }
                        Err(error) => {
                            self.push_event(format!("Preview stopped: {error}"));
                            self.status = error;
                        }
                    }
                    self.join_worker();
                }
                WorkerMessage::Progress(progress) => {
                    self.run_stats.record(&progress);
                    self.push_event(format_progress(&progress));
                }
                WorkerMessage::StartRequested { point } => {
                    if self.running || self.busy || self.update_busy {
                        self.status =
                            "Start hotkey ignored while another action is running.".to_string();
                    } else {
                        self.pending_item_anchor = point;
                        self.start_session(false);
                    }
                }
                WorkerMessage::VisionTest(result) => {
                    self.busy = false;
                    match result {
                        Ok(report) => {
                            self.vision.message = report.clone();
                            self.status = "Vision test complete.".to_string();
                        }
                        Err(error) => {
                            self.vision.message = error.clone();
                            self.status = error;
                        }
                    }
                }
                WorkerMessage::Screenshot(result) => {
                    self.busy = false;
                    match result {
                        Ok(image) => {
                            let display = image.resized_fit(DISPLAY_TEXTURE_MAX_SIDE);
                            let color = egui::ColorImage::from_rgba_unmultiplied(
                                [display.width as usize, display.height as usize],
                                &display.to_rgba(),
                            );
                            self.vision.texture = Some(self.ctx.load_texture(
                                "calibration-screenshot",
                                color,
                                egui::TextureOptions::LINEAR,
                            ));
                            self.vision.image = Some(image);
                            self.vision.currency_image_dirty = true;
                            match self.persist_currency_layout() {
                                Ok(()) => {
                                    self.vision.message = "Screenshot captured. Drag a \
                                        rectangle, then apply it."
                                        .to_string();
                                    self.status = "Screenshot captured.".to_string();
                                }
                                Err(message) => {
                                    self.vision.message = message.clone();
                                    self.status = message;
                                }
                            }
                        }
                        Err(error) => {
                            self.vision.message = error.clone();
                            self.status = error;
                        }
                    }
                }
                WorkerMessage::UpdateStatus(message) => {
                    self.status = message.clone();
                    self.update_output = message;
                }
                WorkerMessage::UpdateProgress(progress) => {
                    let percent = progress.total.map(|total| {
                        if total == 0 {
                            100.0
                        } else {
                            progress.downloaded as f64 / total as f64 * 100.0
                        }
                    });
                    let message = match percent {
                        Some(percent) => format!("Downloading update... {percent:.0}%"),
                        None => format!("Downloading update... {} KiB", progress.downloaded / 1024),
                    };
                    self.status = message.clone();
                    self.update_output = message;
                }
                WorkerMessage::UpdateFinished(result) => {
                    self.update_busy = false;
                    match result {
                        Ok(message) => {
                            self.status = message.clone();
                            self.update_output = message;
                        }
                        Err(error) => {
                            self.status = format!("Update check failed: {error}");
                            self.update_output = format!("Update check failed: {error}");
                        }
                    }
                    if !poe_data::cache_is_current(&self.cache()) && !self.busy {
                        self.start_data_setup();
                    }
                }
                WorkerMessage::Session(result) => {
                    self.running = false;
                    self.busy = false;
                    match *result {
                        Ok(report) => {
                            self.run_stats.finish(report.success);
                            self.push_event_lines(&format_report(&report));
                            self.status = format!("Session ended: {:?}", report.stop_reason);
                        }
                        Err(error) => {
                            self.run_stats.finish(false);
                            self.push_event(format!("Session stopped: {error}"));
                            self.status = error;
                        }
                    }
                    self.join_worker();
                }
            }
        }
    }

    fn join_worker(&mut self) {
        if let Some(handle) = self.run_worker.take() {
            let _ = handle.join();
        }
    }

    fn push_event(&mut self, event: String) {
        self.events.push(event);
        if self.events.len() > 200 {
            self.events.remove(0);
        }
    }

    fn push_event_lines(&mut self, text: &str) {
        for line in text.lines() {
            self.push_event(line.to_string());
        }
    }

    fn start_update_check(&mut self) {
        if self.update_busy || self.running || self.busy {
            return;
        }
        self.update_busy = true;
        self.status = format!("Checking for updates (current {CURRENT_VERSION})...");
        self.update_output = self.status.clone();
        let sender = self.sender.clone();
        thread::spawn(move || {
            let release = match poe_update::check_for_update(CURRENT_VERSION) {
                Ok(release) => release,
                Err(error) => {
                    let _ = sender.send(WorkerMessage::UpdateFinished(Err(error.to_string())));
                    return;
                }
            };
            let Some(release) = release else {
                let _ = sender.send(WorkerMessage::UpdateFinished(Ok(format!(
                    "Version {CURRENT_VERSION} is up to date."
                ))));
                return;
            };
            if !updates_installable() {
                let _ = sender.send(WorkerMessage::UpdateFinished(Ok(format!(
                    "Version {} is available. Debug builds do not auto-install updates.",
                    release.version
                ))));
                return;
            }
            let _ = sender.send(WorkerMessage::UpdateStatus(format!(
                "Update {} available; downloading...",
                release.version
            )));
            let staging = poe_update::staging_dir(&release.version);
            let progress_sender = sender.clone();
            let mut progress = |progress: poe_update::UpdateProgress| {
                let _ = progress_sender.send(WorkerMessage::UpdateProgress(progress));
            };
            let staged =
                match poe_update::download_and_stage(&release, &staging, Some(&mut progress)) {
                    Ok(staged) => staged,
                    Err(error) => {
                        let _ = sender.send(WorkerMessage::UpdateFinished(Err(error.to_string())));
                        return;
                    }
                };
            let target = match std::env::current_exe()
                .ok()
                .and_then(|path| path.parent().map(Path::to_path_buf))
            {
                Some(target) => target,
                None => {
                    let _ = sender.send(WorkerMessage::UpdateFinished(Err(
                        "cannot locate the current executable directory".to_string(),
                    )));
                    return;
                }
            };
            let _ = sender.send(WorkerMessage::UpdateStatus(
                "Update downloaded; restarting...".to_string(),
            ));
            thread::sleep(Duration::from_millis(300));
            let working_dir = std::env::current_dir().ok();
            if let Err(error) =
                poe_update::apply_and_restart(&staged, &target, working_dir.as_deref())
            {
                let _ = sender.send(WorkerMessage::UpdateFinished(Err(error.to_string())));
                return;
            }
            std::process::exit(0);
        });
    }

    fn start_data_setup(&mut self) {
        if poe_data::cache_is_current(&self.cache()) {
            self.status = "Data cache is already present.".to_string();
            return;
        }
        self.busy = true;
        self.status = "Data cache missing or outdated; fetching pinned data...".to_string();
        let sender = self.sender.clone();
        let progress_sender = sender.clone();
        let cache = self.cache();
        thread::spawn(move || {
            let mut progress = |progress: poe_data::DataProgress| {
                let _ = progress_sender.send(WorkerMessage::DataProgress(progress));
            };
            let result = poe_data::ensure_cache_with_groups(
                Path::new(DATA_LOCK),
                Path::new(DATA_DIR),
                Path::new(GROUPS_LOCK),
                Path::new(GROUPS_DIR),
                &cache,
                Some(&mut progress),
            )
            .map(|outcome| {
                format!(
                    "Data cache ready: {} files ({} downloaded, {} reused).",
                    outcome.files, outcome.downloaded, outcome.skipped
                )
            })
            .map_err(|error| error.to_string());
            let _ = sender.send(WorkerMessage::DataReady(result));
        });
    }

    fn start_screenshot(&mut self) {
        self.busy = true;
        self.vision.message =
            "Capturing client screenshot (cursor parked to clear hover UI)...".to_string();
        let sender = self.sender.clone();
        let title = self
            .calibration
            .as_ref()
            .map(|calibration| calibration.game_title.clone())
            .unwrap_or_else(|| "Path of Exile".to_string());
        thread::spawn(move || {
            let result = (|| -> Result<CapturedImage, String> {
                let mut game = Win32Game::find(&title).map_err(|error| error.to_string())?;
                game.focus().map_err(|error| error.to_string())?;
                // Park in the game world before capturing. Hovering the stash
                // tab strip expands an extra tab-name row, which shifts the
                // stash grid down and produces a screenshot that no longer
                // matches the live layout during a run.
                let _ = game.park_cursor(NormPoint::new(0.5, 0.5));
                thread::sleep(Duration::from_millis(300));
                game.capture_client().map_err(|error| error.to_string())
            })();
            let _ = sender.send(WorkerMessage::Screenshot(result));
        });
    }

    fn start_vision_test(&mut self) {
        self.busy = true;
        self.vision.message = "Testing the live guard and tab detection...".to_string();
        let sender = self.sender.clone();
        let path = self.calibration_path();
        thread::spawn(move || {
            let result = (|| -> Result<String, String> {
                let calibration = Calibration::load(&path).map_err(|error| error.to_string())?;
                let game =
                    Win32Game::find(&calibration.game_title).map_err(|error| error.to_string())?;
                game.focus().map_err(|error| error.to_string())?;
                thread::sleep(Duration::from_millis(200));
                let mut io = Win32GameIo::new(game, calibration, Some(path.clone()))
                    .map_err(|error| error.to_string())?;
                io.test_vision()
            })();
            let _ = sender.send(WorkerMessage::VisionTest(result));
        });
    }

    fn apply_vision_selection(&mut self) {
        let Some(rect) = self.vision.selection else {
            self.vision.message = "Drag a rectangle on the screenshot first.".to_string();
            return;
        };
        let target = self.vision.target;
        let tab_index = self.vision.tab_index;
        let image = self.vision.image.clone();
        let base = self.calibration_path();
        let mut calibration = self.calibration.take().unwrap_or_else(Calibration::empty);
        if let Some(image) = &image {
            calibration.set_capture_size(image.width as i32, image.height as i32);
        }
        let result = (|| -> Result<String, String> {
            match target {
                VisionTarget::None => Err("Choose what the selection should become.".to_string()),
                VisionTarget::Guard => {
                    let image = image
                        .as_ref()
                        .ok_or_else(|| "Capture a screenshot first.".to_string())?;
                    let reference = save_crop(image, &base, rect, "guard.png")?;
                    calibration
                        .set_guard(ImageGuard::new(rect, reference))
                        .map_err(|error| error.to_string())?;
                    Ok("guard template".to_string())
                }
                VisionTarget::HorizontalStrip => {
                    calibration
                        .set_strip("horizontal", rect)
                        .map_err(|error| error.to_string())?;
                    Ok("horizontal tab strip".to_string())
                }
                VisionTarget::VerticalStrip => {
                    calibration
                        .set_strip("vertical", rect)
                        .map_err(|error| error.to_string())?;
                    Ok("vertical tab strip".to_string())
                }
                VisionTarget::TabContent => {
                    let existing = calibration.tab(tab_index).cloned();
                    let selected = existing
                        .as_ref()
                        .map(|tab| tab.selected.clone())
                        .unwrap_or_else(|| {
                            PathBuf::from(format!(
                                "calibration-templates/tab{tab_index}-selected.png"
                            ))
                        });
                    let unselected = existing.as_ref().and_then(|tab| tab.unselected.clone());
                    let header_region = existing.as_ref().and_then(|tab| tab.header_region);
                    let layout = existing.as_ref().and_then(|tab| tab.layout.clone());
                    let kind = existing
                        .as_ref()
                        .map(|tab| tab.kind.clone())
                        .unwrap_or_else(|| "tab".to_string());
                    let name = existing
                        .as_ref()
                        .map(|tab| tab.name.clone())
                        .unwrap_or_else(|| format!("Tab {tab_index}"));
                    let columns = existing
                        .as_ref()
                        .map(|tab| tab.content.columns)
                        .unwrap_or(12);
                    let rows = existing.as_ref().map(|tab| tab.content.rows).unwrap_or(12);
                    calibration
                        .upsert_tab(TabConfig {
                            index: tab_index,
                            kind,
                            name,
                            selected,
                            unselected,
                            content: GridConfig {
                                region: rect,
                                columns,
                                rows,
                            },
                            header_region,
                            layout,
                        })
                        .map_err(|error| error.to_string())?;
                    Ok(format!(
                        "tab {tab_index} content grid (capture the header templates next)"
                    ))
                }
                VisionTarget::TabSelected => {
                    let image = image
                        .as_ref()
                        .ok_or_else(|| "Capture a screenshot first.".to_string())?;
                    let mut tab = calibration
                        .tab(tab_index)
                        .cloned()
                        .ok_or_else(|| "Apply the tab content rectangle first.".to_string())?;
                    tab.selected =
                        save_crop(image, &base, rect, &format!("tab{tab_index}-selected.png"))?;
                    tab.header_region = Some(rect);
                    calibration
                        .upsert_tab(tab)
                        .map_err(|error| error.to_string())?;
                    Ok(format!("tab {tab_index} selected template"))
                }
                VisionTarget::TabUnselected => {
                    let image = image
                        .as_ref()
                        .ok_or_else(|| "Capture a screenshot first.".to_string())?;
                    let mut tab = calibration
                        .tab(tab_index)
                        .cloned()
                        .ok_or_else(|| "Apply the tab content rectangle first.".to_string())?;
                    tab.unselected = Some(save_crop(
                        image,
                        &base,
                        rect,
                        &format!("tab{tab_index}-unselected.png"),
                    )?);
                    tab.header_region = Some(rect);
                    calibration
                        .upsert_tab(tab)
                        .map_err(|error| error.to_string())?;
                    Ok(format!("tab {tab_index} unselected template"))
                }
            }
        })();

        match result {
            Ok(what) => match calibration.save(&base) {
                Ok(()) => {
                    self.calibration = Some(calibration);
                    self.vision.message = format!("Saved {what} to {}", base.display());
                    self.status = self.vision.message.clone();
                }
                Err(error) => {
                    self.calibration = Some(calibration);
                    self.vision.message = format!("Cannot save calibration: {error}");
                }
            },
            Err(error) => {
                self.calibration = Some(calibration);
                self.vision.message = error;
            }
        }
    }

    fn accordion_header(
        &mut self,
        ui: &mut egui::Ui,
        section: CalibrateSection,
        label: &str,
    ) -> bool {
        let open = self.calibrate_section == Some(section);
        let marker = if open { "v" } else { ">" };
        let response = ui.add_sized(
            [ui.available_width(), 26.0],
            egui::Button::new(format!("{marker}  {label}")).selected(open),
        );
        if response.clicked() {
            self.calibrate_section = if open { None } else { Some(section) };
        }
        open
    }

    fn calibrate_options(&mut self, ui: &mut egui::Ui) {
        if self.busy {
            ui.label("Working...");
        }
        if self.accordion_header(ui, CalibrateSection::Currency, "Currency tab layout") {
            self.currency_positions_controls(ui);
        }
        if self.accordion_header(
            ui,
            CalibrateSection::Advanced,
            "Advanced: guard and tab switching",
        ) {
            self.guard_options(ui);
        }
    }

    fn draw_calibrate_canvas(&mut self, ui: &mut egui::Ui) {
        const X_SPAN: f32 = 0.5;
        if ui
            .add_enabled(
                !self.busy && !self.update_busy,
                egui::Button::new("Capture stash screenshot"),
            )
            .on_hover_text(
                "Keep the stash tab strip collapsed (no tab-name row above the grid). The \
                 cursor is parked in the game world first so hover-only UI cannot shift the grid.",
            )
            .clicked()
        {
            self.start_screenshot();
        }
        let texture = self.vision.texture.clone();
        let aspect = self
            .vision
            .image
            .as_ref()
            .map(|image| (image.width as f32 * X_SPAN) / image.height.max(1) as f32)
            .unwrap_or(0.55);
        let mut width = ui.available_width().clamp(200.0, 700.0);
        let mut height = width / aspect.max(0.1);
        if height > 680.0 {
            height = 680.0;
            width = height * aspect.max(0.1);
        }
        let (response, painter) =
            ui.allocate_painter(egui::vec2(width, height), egui::Sense::click_and_drag());
        let frame = response.rect;
        if let Some(texture) = &texture {
            painter.image(
                texture.id(),
                frame,
                egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(X_SPAN, 1.0)),
                egui::Color32::WHITE,
            );
        } else {
            painter.rect_filled(
                frame,
                egui::CornerRadius::ZERO,
                egui::Color32::from_gray(24),
            );
            painter.text(
                frame.center(),
                egui::Align2::CENTER_CENTER,
                "Capture a stash screenshot",
                egui::FontId::proportional(14.0),
                egui::Color32::GRAY,
            );
        }
        for key in Calibration::currency_targets() {
            if let Some(point) = self.vision.currency_positions.get(*key) {
                if point.x > X_SPAN {
                    continue;
                }
                let center = egui::pos2(
                    frame.left() + point.x / X_SPAN * frame.width(),
                    frame.top() + point.y * frame.height(),
                );
                let selected = self.vision.selected_currency.as_deref() == Some(*key);
                let size = if selected { 16.0 } else { 12.0 };
                let square = egui::Rect::from_center_size(center, egui::vec2(size, size));
                painter.rect_filled(
                    square,
                    egui::CornerRadius::ZERO,
                    if selected {
                        egui::Color32::YELLOW
                    } else {
                        egui::Color32::LIGHT_GREEN
                    },
                );
                painter.text(
                    center + egui::vec2(8.0, -8.0),
                    egui::Align2::LEFT_BOTTOM,
                    *key,
                    egui::FontId::monospace(9.0),
                    egui::Color32::WHITE,
                );
            }
        }
        if let Some(selection) = self.vision.selection {
            if selection.x <= X_SPAN {
                let min = egui::pos2(
                    frame.left() + selection.x / X_SPAN * frame.width(),
                    frame.top() + selection.y * frame.height(),
                );
                let max = egui::pos2(
                    frame.left() + (selection.x + selection.w).min(X_SPAN) / X_SPAN * frame.width(),
                    frame.top() + (selection.y + selection.h).min(1.0) * frame.height(),
                );
                let stroke = egui::Stroke::new(2.0, egui::Color32::YELLOW);
                painter.line_segment([min, egui::pos2(max.x, min.y)], stroke);
                painter.line_segment([egui::pos2(max.x, min.y), max], stroke);
                painter.line_segment([max, egui::pos2(min.x, max.y)], stroke);
                painter.line_segment([egui::pos2(min.x, max.y), min], stroke);
            }
        }
        match self.calibrate_section {
            Some(CalibrateSection::Currency) => {
                if response.drag_started() {
                    if let Some(pointer) = response.interact_pointer_pos() {
                        if let Some(key) = hit_currency_span(
                            frame,
                            &self.vision.currency_positions,
                            pointer,
                            X_SPAN,
                        ) {
                            self.vision.selected_currency = Some(key.clone());
                            self.vision.currency_drag = Some(key);
                        } else {
                            self.vision.currency_drag = None;
                        }
                    }
                }
                if response.dragged() {
                    if let (Some(key), Some(pointer)) = (
                        self.vision.currency_drag.clone(),
                        response.interact_pointer_pos(),
                    ) {
                        let point = NormPoint::new(
                            (pointer.x - frame.left()) / frame.width().max(1.0) * X_SPAN,
                            (pointer.y - frame.top()) / frame.height().max(1.0),
                        );
                        if point.is_valid() {
                            self.vision.currency_positions.insert(key, point);
                        }
                    }
                }
                if response.drag_stopped() && self.vision.currency_drag.take().is_some() {
                    self.save_currency_layout();
                }
                if response.clicked() {
                    if let Some(pointer) = response.interact_pointer_pos() {
                        if let Some(key) = hit_currency_span(
                            frame,
                            &self.vision.currency_positions,
                            pointer,
                            X_SPAN,
                        ) {
                            self.vision.selected_currency = Some(key);
                        }
                    }
                }
            }
            Some(CalibrateSection::Advanced) => {
                if response.drag_started() {
                    self.vision.drag_start = response.interact_pointer_pos();
                }
                if response.dragged() {
                    if let (Some(start), Some(current)) =
                        (self.vision.drag_start, response.interact_pointer_pos())
                    {
                        self.vision.selection = drag_rect_span(frame, start, current, X_SPAN);
                    }
                }
                if response.drag_stopped() {
                    self.vision.drag_start = None;
                }
            }
            None => {}
        }
    }

    fn currency_positions_controls(&mut self, ui: &mut egui::Ui) {
        ui.label(
            "Select a currency and drag its square on the left screenshot, or edit its \
             coordinates below.",
        );
        let mut layout_changed = false;
        ui.horizontal(|ui| {
            if ui.button("Use game defaults").clicked() {
                self.vision.currency_positions = currency_tab_supported_defaults();
                self.vision.message = "Loaded default currency positions.".to_string();
                layout_changed = true;
            }
        });
        ui.horizontal(|ui| {
            let mut switch_tab = self.vision.currency_tab.is_some();
            if ui
                .checkbox(&mut switch_tab, "Switch to a tab before clicking")
                .changed()
            {
                self.vision.currency_tab = switch_tab.then_some(0);
                layout_changed = true;
            }
            if let Some(tab) = &mut self.vision.currency_tab {
                ui.label("Tab index");
                if ui.add(egui::DragValue::new(tab).range(0..=255)).changed() {
                    layout_changed = true;
                }
            }
        });

        egui::Grid::new("currency-layout-positions")
            .num_columns(3)
            .spacing([12.0, 4.0])
            .show(ui, |ui| {
                ui.label("Currency");
                ui.label("X");
                ui.label("Y");
                ui.end_row();
                for key in Calibration::currency_targets() {
                    let key = *key;
                    let selected = self.vision.selected_currency.as_deref() == Some(key);
                    if ui
                        .selectable_label(selected, default_item_name(key))
                        .clicked()
                    {
                        self.vision.selected_currency = Some(key.to_string());
                    }
                    let mut point = self
                        .vision
                        .currency_positions
                        .get(key)
                        .copied()
                        .unwrap_or(NormPoint::new(0.5, 0.5));
                    let mut changed = false;
                    if ui
                        .add(
                            egui::DragValue::new(&mut point.x)
                                .speed(0.001)
                                .range(0.0..=1.0)
                                .fixed_decimals(2),
                        )
                        .changed()
                    {
                        changed = true;
                    }
                    if ui
                        .add(
                            egui::DragValue::new(&mut point.y)
                                .speed(0.001)
                                .range(0.0..=1.0)
                                .fixed_decimals(2),
                        )
                        .changed()
                    {
                        changed = true;
                    }
                    if changed {
                        self.vision
                            .currency_positions
                            .insert(key.to_string(), point);
                        layout_changed = true;
                    }
                    ui.end_row();
                }
            });
        if layout_changed {
            self.save_currency_layout();
        }
        if !self.vision.message.is_empty() {
            ui.label(&self.vision.message);
        }
    }

    fn load_currency_image(&mut self, path: &Path) {
        let resolved = resolve_relative(&self.calibration_path(), path);
        match CapturedImage::load_png(&resolved) {
            Ok(image) => {
                let display = image.resized_fit(DISPLAY_TEXTURE_MAX_SIDE);
                let color = egui::ColorImage::from_rgba_unmultiplied(
                    [display.width as usize, display.height as usize],
                    &display.to_rgba(),
                );
                self.vision.texture = Some(self.ctx.load_texture(
                    "currency-layout-image",
                    color,
                    egui::TextureOptions::LINEAR,
                ));
                self.vision.image = Some(image);
                self.vision.currency_image_dirty = false;
                self.vision.message = format!("Loaded {}.", resolved.display());
            }
            Err(error) => {
                self.vision.message = format!("Cannot load image: {error}");
            }
        }
    }

    fn sync_currency_layout(&mut self) {
        let Some(calibration) = &self.calibration else {
            return;
        };
        let Some(layout) = &calibration.currency_layout else {
            return;
        };
        let mut positions = currency_tab_supported_defaults();
        positions.extend(layout.positions.clone());
        self.vision.currency_positions = positions;
        self.vision.currency_tab = layout.tab;
        if let Some(path) = layout.image.clone() {
            self.load_currency_image(&path);
        }
    }

    fn persist_currency_layout(&mut self) -> Result<(), String> {
        let base = self.calibration_path();
        let mut calibration = self.calibration.take().unwrap_or_else(Calibration::empty);
        let mut layout = calibration
            .currency_layout
            .clone()
            .unwrap_or(CurrencyLayout {
                image: None,
                pattern: None,
                tab: None,
                positions: BTreeMap::new(),
            });
        layout.positions = self.vision.currency_positions.clone();
        layout.tab = self.vision.currency_tab;
        layout.pattern = None;
        if self.vision.currency_image_dirty {
            if let Some(image) = self.vision.image.clone() {
                match save_currency_image(&image, &base, "currency-layout.png") {
                    Ok(path) => {
                        calibration.set_capture_size(image.width as i32, image.height as i32);
                        layout.image = Some(path);
                        self.vision.currency_image_dirty = false;
                    }
                    Err(error) => {
                        self.calibration = Some(calibration);
                        return Err(format!("Cannot save currency image: {error}"));
                    }
                }
            }
        }
        calibration.currency_layout = Some(layout);
        let result = calibration
            .save(&base)
            .map_err(|error| format!("Cannot save currency layout: {error}"));
        self.calibration = Some(calibration);
        result
    }

    fn save_currency_layout(&mut self) {
        if let Err(message) = self.persist_currency_layout() {
            self.vision.message = message.clone();
            self.status = message;
        }
    }

    fn guard_options(&mut self, ui: &mut egui::Ui) {
        ui.label(
            "Select an option, then drag its rectangle on the screenshot at left. The current \
             region is shown next to each option.",
        );
        ui.horizontal(|ui| {
            if ui
                .add_enabled(
                    !self.busy && !self.update_busy,
                    egui::Button::new("Test guard/tabs"),
                )
                .clicked()
            {
                self.start_vision_test();
            }
            if ui.button("Reload calibration").clicked() {
                self.reload_calibration();
            }
        });
        if !self.vision.message.is_empty() {
            ui.label(&self.vision.message);
        }

        ui.horizontal(|ui| {
            ui.label("Tab index");
            let changed = ui
                .add(egui::DragValue::new(&mut self.vision.tab_index).range(0..=255))
                .changed();
            if changed
                && matches!(
                    self.vision.target,
                    VisionTarget::TabContent
                        | VisionTarget::TabSelected
                        | VisionTarget::TabUnselected
                )
            {
                self.vision.selection = self.selection_for_target(self.vision.target);
            }
        });
        for target in vision_targets() {
            let rect = if self.vision.target == target {
                self.vision.selection
            } else {
                self.selection_for_target(target)
            };
            let coords = rect
                .map(format_rect)
                .unwrap_or_else(|| "not set".to_string());
            let selected = self.vision.target == target;
            if ui
                .add_sized(
                    [ui.available_width(), 22.0],
                    egui::Button::new(format!("{:<30} {}", vision_target_label(target), coords))
                        .selected(selected),
                )
                .clicked()
            {
                self.vision.target = target;
                self.vision.selection = self.selection_for_target(target);
            }
        }
        if let Some(selection) = self.vision.selection {
            ui.label(format!("Rectangle: {}", format_rect(selection)));
        }
        if ui
            .add_enabled(
                self.vision.target != VisionTarget::None
                    && self.vision.selection.is_some()
                    && !self.busy,
                egui::Button::new("Save rectangle"),
            )
            .clicked()
        {
            self.apply_vision_selection();
        }
    }

    fn selection_for_target(&self, target: VisionTarget) -> Option<NormRect> {
        let calibration = self.calibration.as_ref()?;
        match target {
            VisionTarget::Guard => calibration.guard.as_ref().map(|guard| guard.region),
            VisionTarget::HorizontalStrip => calibration
                .strips
                .horizontal
                .as_ref()
                .map(|strip| strip.region),
            VisionTarget::VerticalStrip => calibration
                .strips
                .vertical
                .as_ref()
                .map(|strip| strip.region),
            VisionTarget::TabContent => calibration
                .tab(self.vision.tab_index)
                .map(|tab| tab.content.region),
            VisionTarget::TabSelected | VisionTarget::TabUnselected => calibration
                .tab(self.vision.tab_index)
                .and_then(|tab| tab.header_region),
            VisionTarget::None => None,
        }
    }

    #[allow(dead_code)]
    fn strip_buttons_editor(&mut self, ui: &mut egui::Ui) {
        ui.label("Strip scroll buttons (optional)");
        let path = self.calibration_path();
        let Some(calibration) = self.calibration.as_mut() else {
            return;
        };
        for orientation in ["horizontal", "vertical"] {
            let Some(strip) = (match orientation {
                "horizontal" => calibration.strips.horizontal.as_mut(),
                _ => calibration.strips.vertical.as_mut(),
            }) else {
                continue;
            };
            ui.label(orientation);
            let mut previous = strip
                .previous_button
                .unwrap_or_else(|| strip.region.center());
            let mut next = strip.next_button.unwrap_or_else(|| strip.region.center());
            let mut edited = false;
            ui.horizontal(|ui| {
                ui.label("prev");
                edited |= ui
                    .add(
                        egui::DragValue::new(&mut previous.x)
                            .speed(0.001)
                            .range(0.0..=1.0)
                            .fixed_decimals(2),
                    )
                    .changed();
                edited |= ui
                    .add(
                        egui::DragValue::new(&mut previous.y)
                            .speed(0.001)
                            .range(0.0..=1.0)
                            .fixed_decimals(2),
                    )
                    .changed();
                ui.label("next");
                edited |= ui
                    .add(
                        egui::DragValue::new(&mut next.x)
                            .speed(0.001)
                            .range(0.0..=1.0)
                            .fixed_decimals(2),
                    )
                    .changed();
                edited |= ui
                    .add(
                        egui::DragValue::new(&mut next.y)
                            .speed(0.001)
                            .range(0.0..=1.0)
                            .fixed_decimals(2),
                    )
                    .changed();
                if ui.button("Use region center").clicked() {
                    previous = strip.region.center();
                    next = previous;
                    edited = true;
                }
                if ui.button("Clear").clicked() {
                    strip.previous_button = None;
                    strip.next_button = None;
                }
            });
            if edited {
                strip.previous_button = Some(previous);
                strip.next_button = Some(next);
            }
        }
        if ui.button("Save strip buttons").clicked() {
            match calibration.save(&path) {
                Ok(()) => {
                    self.vision.message = format!("Saved strip buttons to {}.", path.display());
                    self.status = self.vision.message.clone();
                }
                Err(error) => {
                    self.vision.message = format!("Cannot save strip buttons: {error}");
                }
            }
        }
    }

    #[allow(dead_code)]
    fn layout_editor(&mut self, ui: &mut egui::Ui) {
        ui.heading("Irregular tab layout");
        ui.label(
            "Use the overlay for tabs whose slots are not a uniform grid, such as the currency \
             tab. Place and resize the rectangle over the stash content in the screenshot; the \
             colored dots are the item slots. Supported currency slots are yellow and labeled.",
        );
        ui.checkbox(
            &mut self.vision.edit_layout,
            "Edit layout overlay on the screenshot",
        );
        ui.horizontal(|ui| {
            ui.label("Tab index");
            ui.add(egui::DragValue::new(&mut self.vision.tab_index).range(0..=255));
            if ui.button("Use currency tab layout").clicked() {
                self.load_currency_layout_preset();
            }
            if ui.button("Load saved layout").clicked() {
                self.load_saved_layout();
            }
        });
        if let Some(rect) = self.vision.layout_rect {
            let mut edited = rect;
            ui.horizontal(|ui| {
                ui.label("x");
                ui.add(
                    egui::DragValue::new(&mut edited.x)
                        .speed(0.001)
                        .range(0.0..=1.0),
                );
                ui.label("y");
                ui.add(
                    egui::DragValue::new(&mut edited.y)
                        .speed(0.001)
                        .range(0.0..=1.0),
                );
                ui.label("w");
                ui.add(
                    egui::DragValue::new(&mut edited.w)
                        .speed(0.001)
                        .range(0.05..=1.0),
                );
                ui.label("h");
                ui.add(
                    egui::DragValue::new(&mut edited.h)
                        .speed(0.001)
                        .range(0.05..=1.0),
                );
            });
            edited.w = edited.w.min((1.0 - edited.x).max(0.05));
            edited.h = edited.h.min((1.0 - edited.y).max(0.05));
            self.vision.layout_rect = Some(edited);
        } else {
            ui.label("No overlay placed. Click 'Use currency tab layout' to start.");
        }
        ui.horizontal(|ui| {
            ui.label("Reference PNG (optional)");
            if ui
                .add(
                    egui::TextEdit::singleline(&mut self.vision.layout_reference_text)
                        .desired_width(300.0),
                )
                .changed()
            {
                let text = self.vision.layout_reference_text.trim().to_string();
                self.vision.layout_reference = (!text.is_empty()).then(|| PathBuf::from(text));
                self.vision.layout_texture = None;
            }
            if ui.button("Load reference").clicked() {
                self.load_layout_reference();
            }
        });
        ui.horizontal(|ui| {
            if ui.button("Save tab layout").clicked() {
                self.save_tab_layout();
            }
            if ui.button("Remove saved layout").clicked() {
                self.remove_tab_layout();
            }
        });
        ui.label(format!("Layout slots: {}", self.vision.layout_slots.len()));
    }

    #[allow(dead_code)]
    fn load_currency_layout_preset(&mut self) {
        let tab_index = self.vision.tab_index;
        let existing = self
            .calibration
            .as_ref()
            .and_then(|calibration| calibration.tab(tab_index).cloned());
        let rect = existing
            .as_ref()
            .and_then(|tab| tab.layout.as_ref().map(|layout| layout.rect))
            .or_else(|| existing.as_ref().map(|tab| tab.content.region))
            .unwrap_or_else(|| NormRect::new(0.05, 0.17, 0.73, 0.6));
        let slots = existing
            .as_ref()
            .and_then(|tab| tab.layout.as_ref().map(|layout| layout.slots.clone()))
            .filter(|slots| !slots.is_empty())
            .unwrap_or_default();
        let reference = existing.as_ref().and_then(|tab| {
            tab.layout
                .as_ref()
                .and_then(|layout| layout.reference.clone())
        });
        self.vision.layout_rect = Some(rect);
        self.vision.layout_slots = slots;
        self.vision.layout_reference = reference;
        self.vision.layout_reference_text = self
            .vision
            .layout_reference
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_default();
        self.vision.layout_texture = None;
        self.vision.edit_layout = true;
        if self.vision.layout_reference.is_some() {
            self.load_layout_reference();
        }
        self.vision.message =
            "Placed the currency-tab overlay. Drag or resize it to match the stash content."
                .to_string();
    }

    #[allow(dead_code)]
    fn load_saved_layout(&mut self) {
        let tab_index = self.vision.tab_index;
        let layout = self
            .calibration
            .as_ref()
            .and_then(|calibration| calibration.tab(tab_index))
            .and_then(|tab| tab.layout.clone());
        let Some(layout) = layout else {
            self.vision.message = format!("Tab {tab_index} has no saved layout.");
            return;
        };
        self.vision.layout_rect = Some(layout.rect);
        self.vision.layout_slots = layout.slots;
        self.vision.layout_reference = layout.reference;
        self.vision.layout_reference_text = self
            .vision
            .layout_reference
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_default();
        self.vision.layout_texture = None;
        self.vision.edit_layout = true;
        if self.vision.layout_reference.is_some() {
            self.load_layout_reference();
        }
        self.vision.message = format!("Loaded the saved layout for tab {tab_index}.");
    }

    #[allow(dead_code)]
    fn load_layout_reference(&mut self) {
        let Some(path) = self.vision.layout_reference.clone() else {
            self.vision.message = "Set a reference PNG path first.".to_string();
            return;
        };
        let resolved = resolve_relative(&self.calibration_path(), &path);
        match CapturedImage::load_png(&resolved) {
            Ok(image) => {
                let color = egui::ColorImage::from_rgba_unmultiplied(
                    [image.width as usize, image.height as usize],
                    &image.to_rgba(),
                );
                self.vision.layout_texture = Some(self.ctx.load_texture(
                    "layout-reference",
                    color,
                    egui::TextureOptions::LINEAR,
                ));
                self.vision.message = format!("Loaded layout reference {}.", resolved.display());
            }
            Err(error) => {
                self.vision.layout_texture = None;
                self.vision.message = format!("Cannot load layout reference: {error}");
            }
        }
    }

    #[allow(dead_code)]
    fn save_tab_layout(&mut self) {
        let Some(rect) = self.vision.layout_rect else {
            self.vision.message = "Place the layout overlay first.".to_string();
            return;
        };
        if self.vision.layout_slots.is_empty() {
            self.vision.message = "The layout has no slots.".to_string();
            return;
        }
        let layout = TabLayout {
            reference: self.vision.layout_reference.clone(),
            rect,
            slots: self.vision.layout_slots.clone(),
        };
        let tab_index = self.vision.tab_index;
        let path = self.calibration_path();
        let outcome = if let Some(calibration) = self.calibration.as_mut() {
            let Some(tab) = calibration
                .tabs
                .iter_mut()
                .find(|tab| tab.index == tab_index)
            else {
                self.vision.message =
                    "Create the tab content grid for this index first.".to_string();
                return;
            };
            tab.layout = Some(layout);
            calibration
                .save(&path)
                .map(|()| format!("Saved layout for tab {tab_index} to {}.", path.display()))
                .map_err(|error| format!("Cannot save layout: {error}"))
        } else {
            Err("Load a calibration first.".to_string())
        };
        match outcome {
            Ok(message) => {
                self.vision.message = message.clone();
                self.status = message;
            }
            Err(message) => {
                self.vision.message = message.clone();
                self.status = message;
            }
        }
    }

    #[allow(dead_code)]
    fn remove_tab_layout(&mut self) {
        let tab_index = self.vision.tab_index;
        let path = self.calibration_path();
        let outcome = if let Some(calibration) = self.calibration.as_mut() {
            let Some(tab) = calibration
                .tabs
                .iter_mut()
                .find(|tab| tab.index == tab_index)
            else {
                return;
            };
            tab.layout = None;
            calibration
                .save(&path)
                .map(|()| format!("Removed layout for tab {tab_index}."))
                .map_err(|error| format!("Cannot save calibration: {error}"))
        } else {
            return;
        };
        match outcome {
            Ok(message) => {
                self.vision.layout_rect = None;
                self.vision.layout_slots.clear();
                self.vision.layout_texture = None;
                self.vision.message = message.clone();
                self.status = message;
            }
            Err(message) => {
                self.vision.message = message.clone();
                self.status = message;
            }
        }
    }

    #[allow(dead_code)]
    fn item_editor(&mut self, ui: &mut egui::Ui) {
        ui.heading("Item sources");
        ui.label(
            "Map each currency to an inventory point or a tab grid cell. The clipboard name is \
             verified before clicking.",
        );
        let path = self.calibration_path();
        let Some(calibration) = self.calibration.as_mut() else {
            ui.label("Load a calibration first.");
            return;
        };
        if calibration.tabs.is_empty() {
            ui.label("Add a tab above before mapping tab sources.");
        }
        let first_tab = calibration.tabs.first().map(|tab| tab.index);
        egui::Grid::new("item-sources")
            .num_columns(4)
            .spacing([8.0, 4.0])
            .show(ui, |ui| {
                ui.label("Item");
                ui.label("Display name");
                ui.label("Source");
                ui.label("Position");
                ui.end_row();
                for key in Calibration::currency_targets() {
                    let key = *key;
                    match calibration.items.get_mut(key) {
                        Some(item) => {
                            ui.label(key);
                            ui.add(
                                egui::TextEdit::singleline(&mut item.display_name)
                                    .desired_width(210.0),
                            );
                            let is_tab = matches!(item.source, ItemSource::Tab { .. });
                            let is_layout = matches!(item.source, ItemSource::Layout { .. });
                            ui.horizontal(|ui| {
                                if ui
                                    .selectable_label(!is_tab && !is_layout, "Inventory")
                                    .clicked()
                                {
                                    item.source = ItemSource::Inventory { x: 0.5, y: 0.5 };
                                }
                                let tab_enabled = first_tab.is_some();
                                if ui
                                    .add_enabled(
                                        tab_enabled,
                                        egui::Button::new("Grid").selected(is_tab),
                                    )
                                    .clicked()
                                {
                                    item.source = ItemSource::Tab {
                                        tab: first_tab.unwrap_or(0),
                                        column: 0,
                                        row: 0,
                                    };
                                }
                                if ui
                                    .add_enabled(
                                        tab_enabled,
                                        egui::Button::new("Layout").selected(is_layout),
                                    )
                                    .clicked()
                                {
                                    item.source = ItemSource::Layout {
                                        tab: first_tab.unwrap_or(0),
                                    };
                                }
                            });
                            match &mut item.source {
                                ItemSource::Inventory { x, y } => {
                                    ui.horizontal(|ui| {
                                        ui.label("x");
                                        ui.add(
                                            egui::DragValue::new(x).speed(0.001).range(0.0..=1.0),
                                        );
                                        ui.label("y");
                                        ui.add(
                                            egui::DragValue::new(y).speed(0.001).range(0.0..=1.0),
                                        );
                                    });
                                }
                                ItemSource::Tab { tab, column, row } => {
                                    ui.horizontal(|ui| {
                                        ui.label("tab");
                                        ui.add(egui::DragValue::new(tab).range(0..=255));
                                        ui.label("col");
                                        ui.add(egui::DragValue::new(column).range(0..=63));
                                        ui.label("row");
                                        ui.add(egui::DragValue::new(row).range(0..=63));
                                    });
                                }
                                ItemSource::Layout { tab } => {
                                    ui.horizontal(|ui| {
                                        ui.label("tab");
                                        ui.add(egui::DragValue::new(tab).range(0..=255));
                                        ui.label("layout slot");
                                    });
                                }
                            }
                        }
                        None => {
                            ui.label(key);
                            ui.label("not configured");
                            ui.horizontal(|ui| {
                                if ui.button("Add inventory").clicked() {
                                    calibration.items.insert(
                                        key.to_string(),
                                        ItemConfig {
                                            display_name: default_item_name(key).to_string(),
                                            source: ItemSource::Inventory { x: 0.5, y: 0.5 },
                                        },
                                    );
                                }
                                if let Some(tab) = first_tab {
                                    if ui.button("Add tab").clicked() {
                                        calibration.items.insert(
                                            key.to_string(),
                                            ItemConfig {
                                                display_name: default_item_name(key).to_string(),
                                                source: ItemSource::Tab {
                                                    tab,
                                                    column: 0,
                                                    row: 0,
                                                },
                                            },
                                        );
                                    }
                                }
                            });
                            ui.label("");
                        }
                    }
                    ui.end_row();
                }
            });
        if ui.button("Save item sources").clicked() {
            match calibration.save(&path) {
                Ok(()) => {
                    self.vision.message = format!("Saved item sources to {}", path.display());
                    self.status = self.vision.message.clone();
                }
                Err(error) => {
                    self.vision.message = format!("Cannot save calibration: {error}");
                }
            }
        }
    }

    fn start_inspect(&mut self) {
        let text = if self.item_text.trim().is_empty() {
            let path = PathBuf::from(&self.item_path);
            match std::fs::read_to_string(&path) {
                Ok(text) => text,
                Err(error) => {
                    self.inspect_output = format!("Cannot read {}: {error}", path.display());
                    return;
                }
            }
        } else {
            self.item_text.clone()
        };
        self.busy = true;
        self.inspect_output = "Resolving...".to_string();
        let sender = self.sender.clone();
        let cache = self.cache();
        thread::spawn(move || {
            let result = inspect_text(&cache, &text);
            let _ = sender.send(WorkerMessage::Inspected(result));
        });
    }

    fn start_validate(&mut self) {
        if self.busy || self.simulation_running {
            return;
        }
        let Some(builder) = self.builder.as_ref() else {
            self.plan_output = "Open the Plan tab and load a plan first.".to_string();
            return;
        };
        let data = builder.data.clone();
        let plan = builder.plan.clone();
        self.busy = true;
        self.plan_output = "Validating...".to_string();
        let sender = self.sender.clone();
        thread::spawn(move || {
            let result = validate_build_plan(&data, &plan);
            let _ = sender.send(WorkerMessage::PlanValidated(result));
        });
    }

    fn start_simulation(&mut self) {
        if self.busy || self.simulation_running {
            return;
        }
        let cost_config = self.config.costs.clone();
        let Some(builder) = self.builder.as_ref() else {
            self.plan_output = "Open the Plan tab and load a plan first.".to_string();
            return;
        };
        let data = builder.data.clone();
        let mut plan = builder.plan.clone();
        plan.options.compute_costs = cost_config.compute_costs;
        plan.costs = costs_from_config(&cost_config);
        let count = self.runs.max(1);
        let limit = if self.items_mode {
            BuildSimLimit::Items(count)
        } else {
            BuildSimLimit::Attempts(count)
        };
        let seed = if self.seed_enabled {
            self.seed
        } else {
            random_seed()
        };
        let cancel = Arc::new(AtomicBool::new(false));
        self.simulation_cancel = Some(cancel.clone());
        self.simulation_running = true;
        self.simulation_stopping = false;
        self.simulation_progress = Some("Starting simulation...".to_string());
        self.busy = true;
        self.plan_output.clear();
        let sender = self.sender.clone();
        thread::spawn(move || {
            run_simulation_worker(data, plan, limit, seed, cancel, sender);
        });
    }

    fn stop_simulation(&mut self) {
        if let Some(cancel) = &self.simulation_cancel {
            cancel.store(true, Ordering::Relaxed);
        }
        self.simulation_stopping = true;
        self.simulation_progress = Some("Stopping...".to_string());
    }

    fn start_session(&mut self, dry_run: bool) {
        if self.running || self.busy || self.update_busy {
            if self.update_busy {
                self.status = "Wait for the update check to finish.".to_string();
            }
            return;
        }
        if let Some(builder) = &self.builder {
            if !builder.plan_matches_path(&self.plan_path) {
                self.status = "Save the plan before starting: the run uses the saved plan file, \
                    not the Plan tab's unsaved plan."
                    .to_string();
                return;
            }
            if builder.plan_is_dirty() {
                self.status =
                    "The plan has unsaved changes. Save or reload it before starting.".to_string();
                return;
            }
        }
        self.refresh_run_plan_meta();
        let item_anchor = self.pending_item_anchor.take();
        let has_legacy_item = self
            .calibration
            .as_ref()
            .is_some_and(|calibration| calibration.item.is_some());
        if item_anchor.is_none() && !has_legacy_item {
            self.status =
                "Hover the item in game and press the start hotkey, or calibrate an item point."
                    .to_string();
            return;
        }
        let cache = self.cache();
        let plan = self.plan_path();
        let calibration = self.calibration_path();
        let delays = self.delays_path();
        let log_dir = self.log_dir();
        let config = self.config_path();
        let max_steps = if dry_run { 1 } else { self.max_steps.max(1) };
        let max_seconds = self.max_seconds.max(1);
        let max_cost = match self.max_cost.trim() {
            "" => None,
            value => match value.parse::<f64>() {
                Ok(value) if value > 0.0 => Some(value),
                _ => {
                    self.status = "Max cost must be a positive number or empty".to_string();
                    return;
                }
            },
        };
        let verify_currency = self.verify_currency;
        let hold_currency = self.hold_currency;
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel = Some(cancel.clone());
        self.running = true;
        self.busy = true;
        self.status = if dry_run {
            "Preview".to_string()
        } else {
            format!("Real session running. {} stops.", self.config.hotkeys.stop)
        };
        let sender = self.sender.clone();
        let handle = thread::spawn(move || {
            let result = run_session(SessionRequest {
                cache,
                plan,
                calibration,
                delays,
                log_dir,
                config,
                dry_run,
                max_steps,
                max_seconds,
                max_cost,
                verify_currency,
                hold_currency,
                item_anchor,
                cancel,
                sender: sender.clone(),
            });
            match result {
                SessionResult::Preview(result) => {
                    let _ = sender.send(WorkerMessage::Preview(result));
                }
                SessionResult::Ran(result) => {
                    let _ = sender.send(WorkerMessage::Session(result));
                }
            }
        });
        self.run_worker = Some(handle);
    }

    fn stop_session(&mut self) {
        if let Some(cancel) = &self.cancel {
            cancel.store(true, Ordering::Relaxed);
        }
        self.status = "Stop requested. Releasing held currency...".to_string();
    }
}

fn random_seed() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as u64)
        .unwrap_or(42)
        ^ (std::process::id() as u64)
}

fn currency_cost_mut(costs: &mut CostConfig, currency: Currency) -> Option<&mut f64> {
    match currency {
        Currency::Transmute => Some(&mut costs.transmute),
        Currency::Alt => Some(&mut costs.alt),
        Currency::Aug => Some(&mut costs.aug),
        Currency::Regal => Some(&mut costs.regal),
        Currency::Alch => Some(&mut costs.alch),
        Currency::Scour => Some(&mut costs.scour),
        Currency::Exalted => Some(&mut costs.exalted),
        Currency::Annulment => Some(&mut costs.annulment),
        Currency::WisdomScroll | Currency::Chaos => None,
    }
}

fn costs_from_config(config: &CostConfig) -> Costs {
    Costs {
        transmute: config.transmute,
        alt: config.alt,
        aug: config.aug,
        regal: config.regal,
        alch: config.alch,
        scour: config.scour,
        wisdom_scroll: config.wisdom_scroll,
        exalted: config.exalted,
        annulment: config.annulment,
        chaos: 0.0,
    }
}

fn price_table_ui(ui: &mut egui::Ui, costs: &mut CostConfig, currency_per_chaos: bool) -> bool {
    let mut changed = false;
    egui::Grid::new("simulate_cost_prices")
        .num_columns(2)
        .spacing([8.0, 4.0])
        .show(ui, |ui| {
            for currency in Currency::ALL {
                let Some(chaos_per_unit) = currency_cost_mut(costs, currency) else {
                    continue;
                };
                ui.label(currency.label());
                if currency_per_chaos {
                    let mut per_chaos = if *chaos_per_unit > 0.0 {
                        1.0 / *chaos_per_unit
                    } else {
                        0.0
                    };
                    if ui
                        .add(
                            egui::DragValue::new(&mut per_chaos)
                                .range(0.0..=1_000_000.0)
                                .speed(0.1)
                                .suffix(format!(" {}/chaos", currency.key())),
                        )
                        .changed()
                    {
                        *chaos_per_unit = if per_chaos > 0.0 {
                            1.0 / per_chaos
                        } else {
                            0.0
                        };
                        changed = true;
                    }
                } else if ui
                    .add(
                        egui::DragValue::new(chaos_per_unit)
                            .range(0.0..=1_000_000.0)
                            .speed(0.01)
                            .suffix(" chaos"),
                    )
                    .changed()
                {
                    changed = true;
                }
                ui.end_row();
            }
        });
    changed
}

fn tab_menu_ui(ui: &mut egui::Ui, tab: &mut Tab) {
    ui.selectable_value(tab, Tab::Plan, "Plan");
    ui.selectable_value(tab, Tab::Simulate, "Simulate");
    ui.selectable_value(tab, Tab::Run, "Run");
    ui.selectable_value(tab, Tab::Inspect, "Inspect");
    ui.selectable_value(tab, Tab::Calibrate, "Calibrate");
    ui.selectable_value(tab, Tab::Settings, "Settings");
}

fn menu_info_ui(ui: &mut egui::Ui, stop: &str, panel_guard: Option<bool>) {
    ui.small(format!("Emergency stop: {stop}"));
    if let Some(panel_guard) = panel_guard {
        ui.small(if panel_guard {
            "Panel guard: on"
        } else {
            "Panel guard: off"
        });
    }
}

impl eframe::App for PoEApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        keep_off_taskbar(self.hwnd);
        self.handle_messages();

        let horizontal_menu = self.config.menu_horizontal;
        let panel_guard = self
            .calibration
            .as_ref()
            .map(|calibration| calibration.panel.is_some());

        egui::TopBottomPanel::top("top").show(ctx, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.heading("PoE Crafter");
                if horizontal_menu {
                    ui.separator();
                    tab_menu_ui(ui, &mut self.tab);
                }
            });
            if horizontal_menu {
                ui.horizontal(|ui| {
                    menu_info_ui(ui, &self.config.hotkeys.stop, panel_guard);
                });
            }
            ui.add_space(4.0);
        });

        egui::TopBottomPanel::bottom("footer").show(ctx, |ui| {
            ui.add_space(2.0);
            ui.horizontal(|ui| {
                ui.label(&self.status);
                if self.running || self.busy || self.update_busy {
                    ui.spinner();
                }
            });
            if let Some(builder) = &self.builder {
                if !builder.output.is_empty() {
                    ui.add(
                        egui::Label::new(egui::RichText::new(&builder.output).monospace()).wrap(),
                    );
                }
            }
            ui.add_space(2.0);
        });

        if !horizontal_menu {
            egui::SidePanel::left("nav")
                .default_width(150.0)
                .show(ctx, |ui| {
                    ui.add_space(8.0);
                    tab_menu_ui(ui, &mut self.tab);
                    ui.separator();
                    menu_info_ui(ui, &self.config.hotkeys.stop, panel_guard);
                });
        }

        egui::CentralPanel::default().show(ctx, |ui| match self.tab {
            Tab::Calibrate => self.calibrate_tab(ui),
            Tab::Inspect => self.inspect_tab(ui),
            Tab::Plan => self.plan_tab(ui),
            Tab::Simulate => self.simulate_tab(ui),
            Tab::Run => self.run_tab(ui),
            Tab::Settings => self.settings_tab(ui),
        });

        self.request_repaint(ctx);
    }
}

impl PoEApp {
    fn calibrate_tab(&mut self, ui: &mut egui::Ui) {
        ui.horizontal_top(|ui| {
            let total_width = ui.available_width();
            let left_width = (total_width * 0.5).clamp(220.0, 620.0);
            ui.allocate_ui_with_layout(
                egui::vec2(left_width, 0.0),
                egui::Layout::top_down(egui::Align::LEFT),
                |ui| {
                    ui.set_width(left_width);
                    self.draw_calibrate_canvas(ui);
                },
            );
            ui.separator();
            ui.vertical(|ui| {
                let height = ui.available_height().clamp(360.0, 720.0);
                egui::ScrollArea::vertical()
                    .id_salt("calibrate-options")
                    .max_height(height)
                    .show(ui, |ui| {
                        self.calibrate_options(ui);
                    });
            });
        });
    }

    fn inspect_tab(&mut self, ui: &mut egui::Ui) {
        ui.heading("Item Inspector");
        ui.label("Load a captured item text file or paste item text.");
        path_row(
            ui,
            "Item file",
            &mut self.item_path,
            PathKind::File,
            "samples/items",
            self.hwnd,
        );
        ui.horizontal(|ui| {
            if ui.button("Load file").clicked() {
                if let Ok(text) = std::fs::read_to_string(PathBuf::from(&self.item_path)) {
                    self.item_text = text;
                } else {
                    self.status = format!("Cannot read {}", self.item_path);
                }
            }
            if ui.button("Inspect").clicked() {
                self.start_inspect();
            }
        });
        ui.separator();
        ui.add(
            egui::TextEdit::multiline(&mut self.item_text)
                .desired_rows(10)
                .desired_width(f32::INFINITY),
        );
        ui.separator();
        output(ui, &self.inspect_output);
    }

    fn plan_tab(&mut self, ui: &mut egui::Ui) {
        let mut plan_path = self.plan_path.clone();
        let mut plan_file_chosen = self.plan_file_chosen;
        let hwnd = self.hwnd;
        egui::ScrollArea::vertical()
            .id_salt("plan_tab_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if !self.ensure_builder_loaded(ui) {
                    return;
                }
                if let Some(builder) = self.builder.as_mut() {
                    builder.ui(ui, &mut plan_path, &mut plan_file_chosen, hwnd);
                }
            });
        if plan_path != self.plan_path {
            self.plan_path = plan_path;
        }
        self.plan_file_chosen = plan_file_chosen;
    }

    fn simulate_tab(&mut self, ui: &mut egui::Ui) {
        ui.heading("Simulate");
        if !self.ensure_builder_loaded(ui) {
            return;
        }
        let controls_enabled = !self.simulation_running;
        ui.add_enabled_ui(controls_enabled, |ui| {
            if let Some(builder) = self.builder.as_mut() {
                builder.simulation_options_ui(ui);
            }
        });
        ui.separator();
        ui.add_enabled_ui(controls_enabled, |ui| {
            let mut costs_changed = false;
            if ui
                .checkbox(&mut self.config.costs.compute_costs, "Compute Costs")
                .changed()
            {
                costs_changed = true;
            }
            if self.config.costs.compute_costs {
                ui.horizontal(|ui| {
                    ui.label("Prices");
                    costs_changed |= ui
                        .selectable_value(
                            &mut self.config.cost_currency_per_chaos,
                            false,
                            "chaos / currency",
                        )
                        .changed();
                    costs_changed |= ui
                        .selectable_value(
                            &mut self.config.cost_currency_per_chaos,
                            true,
                            "currency / chaos",
                        )
                        .changed();
                });
                let currency_per_chaos = self.config.cost_currency_per_chaos;
                costs_changed |= price_table_ui(ui, &mut self.config.costs, currency_per_chaos);
            }
            if costs_changed {
                self.save_config();
            }
        });
        ui.separator();
        let mut simulate = false;
        let mut validate = false;
        let mut stop = false;
        ui.horizontal(|ui| {
            if self.simulation_running {
                let label = if self.simulation_stopping {
                    "Stopping..."
                } else {
                    "Stop"
                };
                if ui
                    .add_enabled(!self.simulation_stopping, egui::Button::new(label))
                    .clicked()
                {
                    stop = true;
                }
                ui.spinner();
            } else if ui
                .add_enabled(!self.busy, egui::Button::new("Simulate"))
                .clicked()
            {
                simulate = true;
            }
            if ui
                .add_enabled(
                    !self.simulation_running && !self.busy,
                    egui::Button::new("Validate"),
                )
                .clicked()
            {
                validate = true;
            }
        });
        ui.add_enabled_ui(controls_enabled, |ui| {
            if let Some(builder) = self.builder.as_mut() {
                ui.horizontal(|ui| {
                    let count_label = if self.items_mode { "Items" } else { "Attempts" };
                    ui.checkbox(&mut self.items_mode, count_label);
                    ui.add(egui::DragValue::new(&mut self.runs).range(1..=1_000_000));
                    ui.label("Confidence");
                    ui.add(
                        egui::DragValue::new(&mut builder.plan.options.confidence)
                            .range(0.01..=0.999)
                            .speed(0.005),
                    );
                    ui.checkbox(&mut self.seed_enabled, "Seed");
                    if self.seed_enabled {
                        ui.add(egui::DragValue::new(&mut self.seed));
                    }
                });
            }
        });
        if stop {
            self.stop_simulation();
        }
        if validate {
            self.start_validate();
        }
        if simulate {
            self.start_simulation();
        }
        ui.separator();
        if self.simulation_running {
            output(
                ui,
                self.simulation_progress
                    .as_deref()
                    .unwrap_or("Starting simulation..."),
            );
        } else {
            output(ui, &self.plan_output);
        }
    }

    fn settings_tab(&mut self, ui: &mut egui::Ui) {
        ui.heading("Settings");
        ui.label("Global keyboard shortcuts. Use names such as F9, F12, or Shift+F8.");

        let mut hotkeys_changed = false;
        egui::Grid::new("hotkey-settings")
            .num_columns(3)
            .spacing([12.0, 6.0])
            .striped(true)
            .show(ui, |ui| {
                ui.strong("Action");
                centered_grid_heading(ui, "Shortcut");
                ui.strong("Notes");
                ui.end_row();

                hotkeys_changed |= hotkey_row(
                    ui,
                    "Start",
                    &mut self.config.hotkeys.start,
                    "works while the UI is in the background",
                );
                hotkeys_changed |= hotkey_row(
                    ui,
                    "Stop",
                    &mut self.config.hotkeys.stop,
                    "requires game focus",
                );
                hotkeys_changed |= hotkey_row(
                    ui,
                    "Calibrate",
                    &mut self.config.hotkeys.calibrate,
                    "requires game focus",
                );
                hotkeys_changed |= hotkey_row(
                    ui,
                    "Minimize",
                    &mut self.config.hotkeys.minimize,
                    "hides the window; works while the UI is in the background",
                );
                hotkeys_changed |= hotkey_row(
                    ui,
                    "Restore",
                    &mut self.config.hotkeys.restore,
                    "shows and focuses the window; works while hidden",
                );
            });
        if ui.button("Defaults").clicked() {
            self.config.hotkeys = Default::default();
            hotkeys_changed = true;
        }
        if hotkeys_changed {
            self.save_config();
            self.restart_hotkey_monitor();
        }
        if let Err(error) = self.config.hotkeys.parse() {
            ui.colored_label(egui::Color32::RED, error.to_string());
        }

        ui.separator();
        ui.label("Window");
        if ui
            .checkbox(&mut self.config.window.always_on_top, "Always on top")
            .changed()
        {
            self.save_config();
            self.apply_window_level();
        }
        ui.small("The taskbar entry is hidden. Use the tray icon or the minimize/restore hotkeys.");

        ui.separator();
        ui.horizontal(|ui| {
            ui.label("Menu:");
            ui.label("Vertical");
            let changed = ui
                .add(egui::Checkbox::without_text(
                    &mut self.config.menu_horizontal,
                ))
                .changed();
            ui.label("Horizontal");
            if changed {
                self.save_config();
            }
        });

        ui.separator();
        ui.label("Random craft timings");
        let mut timings_changed = false;
        ui.horizontal(|ui| {
            ui.label("Mean");
            timings_changed |= ui
                .add(
                    egui::DragValue::new(&mut self.delays.action.mean_ms)
                        .range(0.0..=10_000.0)
                        .speed(1.0)
                        .suffix(" ms"),
                )
                .changed();
            ui.label("Deviation");
            timings_changed |= ui
                .add(
                    egui::DragValue::new(&mut self.delays.action.deviation_ms)
                        .range(0.0..=10_000.0)
                        .speed(1.0)
                        .suffix(" ms"),
                )
                .changed();
            let (min, max) = self.delays.action.bounds();
            let mut range = format!("{:.0}-{:.0} ms", min, max);
            ui.add(
                egui::TextEdit::singleline(&mut range)
                    .desired_width(90.0)
                    .interactive(false),
            );
        });
        ui.horizontal(|ui| {
            ui.label("Post-click settle");
            timings_changed |= ui
                .add(
                    egui::DragValue::new(&mut self.delays.post_click_ms)
                        .range(0..=2_000)
                        .speed(1.0)
                        .suffix(" ms"),
                )
                .changed();
        });
        if timings_changed {
            if let Err(error) = self.delays.validate() {
                ui.colored_label(
                    egui::Color32::RED,
                    format!("Timing settings error: {error}"),
                );
            } else {
                self.save_delays();
            }
        }

        ui.separator();
        ui.label(format!("Application version: {CURRENT_VERSION}"));
        if ui
            .checkbox(
                &mut self.config.update.check_on_startup,
                "Check for updates on startup",
            )
            .changed()
        {
            self.save_config();
        }
        ui.horizontal(|ui| {
            if ui.button("Reload cache").clicked() {
                self.builder = None;
                self.status =
                    "Data cache will reload the next time the Plan tab is shown.".to_string();
            }
            if ui
                .add_enabled(
                    !self.update_busy && !self.busy && !self.running,
                    egui::Button::new("Check for updates"),
                )
                .clicked()
            {
                self.start_update_check();
            }
        });
        if !self.update_output.is_empty() {
            ui.separator();
            output(ui, &self.update_output);
        }
    }

    fn run_tab(&mut self, ui: &mut egui::Ui) {
        self.refresh_run_plan_meta();
        ui.heading("Run");
        ui.label(format!(
            "Preview reads the item and recommends an action. Start sends mouse clicks; \
             keep the stash/inventory open and use {} to stop.",
            self.config.hotkeys.stop
        ));
        ui.horizontal(|ui| {
            ui.checkbox(&mut self.verify_currency, "Verify currency");
            ui.checkbox(&mut self.hold_currency, "Hold currency");
        });
        ui.horizontal(|ui| {
            ui.label("Max steps");
            ui.add(egui::DragValue::new(&mut self.max_steps).range(1..=1_000_000));
            ui.label("Max seconds");
            ui.add(egui::DragValue::new(&mut self.max_seconds).range(1..=86_400));
            ui.label("Max cost");
            ui.add(
                egui::TextEdit::singleline(&mut self.max_cost)
                    .hint_text("optional")
                    .desired_width(90.0),
            );
        });
        ui.horizontal(|ui| {
            let ready = !self.running && !self.busy && !self.update_busy;
            if ui
                .add_enabled(ready, egui::Button::new("Preview"))
                .clicked()
            {
                self.pending_item_anchor = None;
                self.start_session(true);
            }
            let label = if self.running { "Stop" } else { "Start" };
            let response = ui.add_enabled(self.running || ready, egui::Button::new(label));
            // Stop on mouse-down as well as click: the session continuously
            // moves the cursor, so a press that starts on the button can have
            // its release teleported away before egui reports a click.
            let pressed_on_button = self.running
                && ui.input(|input| input.pointer.primary_pressed())
                && (response.is_pointer_button_down_on() || response.contains_pointer());
            if response.clicked() || pressed_on_button {
                if self.running {
                    self.stop_session();
                } else {
                    self.pending_item_anchor = None;
                    self.start_session(false);
                }
            }
            if ui.add_enabled(ready, egui::Button::new("Reset")).clicked() {
                self.reset_run_stats();
            }
            if self.running {
                ui.spinner();
            }
        });
        ui.label(format!(
            "Item anchor: hover the item in game and press {}; the button uses a legacy calibrated item point.",
            self.config.hotkeys.start
        ));
        if let Some(calibration) = &self.calibration {
            if calibration.guard.is_none() && calibration.panel.is_none() {
                ui.colored_label(
                    egui::Color32::YELLOW,
                    "Panel guard is off. Configure an image guard on the open stash/inventory for a pre-click guard.",
                );
            }
            if calibration.item.is_none() {
                ui.colored_label(
                    egui::Color32::YELLOW,
                    "No legacy item point is calibrated; use the start hotkey while hovering the item.",
                );
            }
        }
        ui.separator();
        ui.columns(2, |columns| {
            columns[0].heading("Result");
            run_stats_ui(
                &mut columns[0],
                &self.run_stats,
                self.run_plan_error.as_deref(),
            );
            columns[1].heading("Live events");
            egui::ScrollArea::vertical()
                .id_salt("events")
                .max_height(280.0)
                .show(&mut columns[1], |ui| {
                    for event in self.events.iter().rev() {
                        ui.monospace(event);
                    }
                });
        });
    }
}

impl Drop for PoEApp {
    fn drop(&mut self) {
        TrayIconEvent::set_event_handler::<fn(TrayIconEvent)>(None);
        MenuEvent::set_event_handler(None);
        self.tray = None;
        if let Some(cancel) = &self.cancel {
            cancel.store(true, Ordering::Relaxed);
        }
        if let Some(cancel) = &self.start_cancel {
            cancel.store(true, Ordering::Relaxed);
        }
        if let Some(handle) = self.start_worker.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.run_worker.take() {
            let _ = handle.join();
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum PathKind {
    File,
    SaveFile,
}

fn centered_grid_heading(ui: &mut egui::Ui, text: &str) {
    ui.with_layout(
        egui::Layout::centered_and_justified(egui::Direction::TopDown),
        |ui| {
            ui.strong(text);
        },
    );
}

fn hotkey_row(ui: &mut egui::Ui, label: &str, value: &mut String, hint: &str) -> bool {
    ui.label(label);
    let row_height = ui.spacing().interact_size.y;
    let changed = ui
        .add_sized(
            [120.0, row_height],
            egui::TextEdit::singleline(value)
                .desired_width(120.0)
                .horizontal_align(egui::Align::Center)
                .font(egui::TextStyle::Monospace),
        )
        .changed();
    ui.small(hint);
    ui.end_row();
    changed
}

fn path_row(
    ui: &mut egui::Ui,
    label: &str,
    value: &mut String,
    kind: PathKind,
    default_dir: &str,
    parent: Option<isize>,
) {
    egui::Grid::new(label)
        .num_columns(2)
        .spacing([8.0, 4.0])
        .show(ui, |ui| {
            ui.label(label);
            ui.horizontal(|ui| {
                let width = (ui.available_width() - 78.0).max(120.0);
                ui.add(
                    egui::TextEdit::singleline(value)
                        .desired_width(width)
                        .font(egui::TextStyle::Monospace),
                );
                if ui.button("Browse").clicked() {
                    if let Some(selected) = pick_path(value, kind, default_dir, parent) {
                        *value = selected.display().to_string();
                    }
                }
            });
            ui.end_row();
        });
}

struct ParentWindow(NonZeroIsize);

impl HasWindowHandle for ParentWindow {
    fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
        let handle = RawWindowHandle::Win32(Win32WindowHandle::new(self.0));
        Ok(unsafe { WindowHandle::borrow_raw(handle) })
    }
}

impl HasDisplayHandle for ParentWindow {
    fn display_handle(&self) -> Result<DisplayHandle<'_>, HandleError> {
        Err(HandleError::Unavailable)
    }
}

fn pick_path(
    current: &str,
    kind: PathKind,
    default_dir: &str,
    parent: Option<isize>,
) -> Option<PathBuf> {
    let current = Path::new(current);
    let mut dialog = rfd::FileDialog::new();
    if let Some(owner) = parent.and_then(NonZeroIsize::new) {
        dialog = dialog.set_parent(&ParentWindow(owner));
    }
    let default = if default_dir == "." {
        std::env::current_dir().ok()
    } else {
        Some(PathBuf::from(default_dir))
    };
    let start = default.filter(|directory| directory.is_dir()).or_else(|| {
        current
            .parent()
            .filter(|directory| !directory.as_os_str().is_empty())
            .map(Path::to_path_buf)
    });
    if let Some(directory) = start {
        dialog = dialog.set_directory(directory);
    }
    match kind {
        PathKind::File | PathKind::SaveFile => {
            if let Some(name) = current.file_name().and_then(|name| name.to_str()) {
                let extension = current
                    .extension()
                    .and_then(|extension| extension.to_str())
                    .unwrap_or_default();
                if !extension.is_empty() {
                    dialog = dialog.add_filter(extension, &[extension]);
                }
                dialog = dialog.set_file_name(name);
            }
            if matches!(kind, PathKind::SaveFile) {
                dialog.save_file()
            } else {
                dialog.pick_file()
            }
        }
    }
}

fn output(ui: &mut egui::Ui, text: &str) {
    egui::ScrollArea::both()
        .id_salt("output")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.monospace(text);
        });
}

fn format_currency_counts(counts: &BTreeMap<Currency, u64>) -> String {
    counts
        .iter()
        .map(|(currency, count)| format!("{} {count}", currency.key()))
        .collect::<Vec<_>>()
        .join(", ")
}

fn run_stats_ui(ui: &mut egui::Ui, stats: &RunStats, error: Option<&str>) {
    if let Some(error) = error {
        ui.colored_label(egui::Color32::RED, error);
        return;
    }
    if !stats.is_configured() {
        ui.label("Load a plan to show run stats.");
        return;
    }
    ui.horizontal_wrapped(|ui| {
        ui.label(format!("Current attempt: {}", stats.current.attempts));
        ui.separator();
        ui.label(format!("Successes: {}", stats.total_successes));
        ui.separator();
        ui.label(format!("Attempts: {}", stats.total_attempts));
    });
    if !stats.current.currency.is_empty() {
        ui.small(format!(
            "Current spend: {}",
            format_currency_counts(&stats.current.currency)
        ));
    }
    ui.separator();
    egui::ScrollArea::both()
        .id_salt("run_stats_scroll")
        .max_height(280.0)
        .show(ui, |ui| {
            egui::Grid::new("run_stats_grid")
                .striped(true)
                .spacing([12.0, 4.0])
                .show(ui, |ui| {
                    ui.strong("Step");
                    ui.strong("Successes/Attempts");
                    for currency in &stats.currencies {
                        ui.strong(currency.key()).on_hover_text(currency.label());
                    }
                    ui.end_row();
                    for (index, step) in stats.steps.iter().enumerate() {
                        ui.monospace((index + 1).to_string());
                        ui.monospace(format!("{}/{}", step.successes, step.attempts));
                        for currency in &stats.currencies {
                            let count = step.currency.get(currency).copied().unwrap_or(0);
                            ui.monospace(count.to_string());
                        }
                        ui.end_row();
                    }
                });
        });
}

fn vision_targets() -> [VisionTarget; 6] {
    [
        VisionTarget::Guard,
        VisionTarget::HorizontalStrip,
        VisionTarget::VerticalStrip,
        VisionTarget::TabContent,
        VisionTarget::TabSelected,
        VisionTarget::TabUnselected,
    ]
}

fn format_rect(rect: NormRect) -> String {
    format!(
        "x {:.2} y {:.2} w {:.2} h {:.2}",
        rect.x, rect.y, rect.w, rect.h
    )
}

fn vision_target_label(target: VisionTarget) -> &'static str {
    match target {
        VisionTarget::None => "Nothing",
        VisionTarget::Guard => "Panel guard",
        VisionTarget::HorizontalStrip => "Horizontal tab strip",
        VisionTarget::VerticalStrip => "Vertical tab strip",
        VisionTarget::TabContent => "Tab content grid",
        VisionTarget::TabSelected => "Tab selected template",
        VisionTarget::TabUnselected => "Tab unselected template",
    }
}

fn drag_rect(frame: egui::Rect, start: egui::Pos2, current: egui::Pos2) -> Option<NormRect> {
    let clamp = |point: egui::Pos2| {
        egui::pos2(
            point.x.clamp(frame.left(), frame.right()),
            point.y.clamp(frame.top(), frame.bottom()),
        )
    };
    let start = clamp(start);
    let current = clamp(current);
    let min_x = start.x.min(current.x);
    let min_y = start.y.min(current.y);
    let max_x = start.x.max(current.x);
    let max_y = start.y.max(current.y);
    let x = (min_x - frame.left()) / frame.width().max(1.0);
    let y = (min_y - frame.top()) / frame.height().max(1.0);
    let w = (max_x - min_x) / frame.width().max(1.0);
    let h = (max_y - min_y) / frame.height().max(1.0);
    let rect = NormRect::new(x, y, w, h);
    (w > 0.002 && h > 0.002 && rect.is_valid()).then_some(rect)
}

fn drag_rect_span(
    frame: egui::Rect,
    start: egui::Pos2,
    current: egui::Pos2,
    x_span: f32,
) -> Option<NormRect> {
    let mut rect = drag_rect(frame, start, current)?;
    rect.x *= x_span;
    rect.w *= x_span;
    Some(rect)
}

fn save_crop(
    image: &CapturedImage,
    calibration_path: &Path,
    rect: NormRect,
    filename: &str,
) -> Result<PathBuf, String> {
    let (x, y, w, h) = rect.to_pixels(0, 0, image.width as i32, image.height as i32);
    let x = x.clamp(0, image.width as i32 - 1);
    let y = y.clamp(0, image.height as i32 - 1);
    let w = w.min(image.width as i32 - x).max(1);
    let h = h.min(image.height as i32 - y).max(1);
    let crop = image
        .crop(x, y, w, h)
        .ok_or_else(|| "selection is outside the screenshot".to_string())?;
    let dir = calibration_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .join("calibration-templates");
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    let path = dir.join(filename);
    crop.save_png(&path).map_err(|error| error.to_string())?;
    Ok(PathBuf::from("calibration-templates").join(filename))
}

fn hit_currency_span(
    frame: egui::Rect,
    positions: &BTreeMap<String, NormPoint>,
    pointer: egui::Pos2,
    x_span: f32,
) -> Option<String> {
    let mut best: Option<(f32, String)> = None;
    for key in Calibration::currency_targets() {
        if let Some(point) = positions.get(*key) {
            if point.x > x_span {
                continue;
            }
            let center = egui::pos2(
                frame.left() + point.x / x_span * frame.width(),
                frame.top() + point.y * frame.height(),
            );
            let distance = center.distance(pointer);
            if distance <= 18.0 && best.as_ref().is_none_or(|(best, _)| distance < *best) {
                best = Some((distance, (*key).to_string()));
            }
        }
    }
    best.map(|(_, key)| key)
}

fn save_currency_image(
    image: &CapturedImage,
    calibration_path: &Path,
    filename: &str,
) -> Result<PathBuf, String> {
    let dir = calibration_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .join("calibration-templates");
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    let path = dir.join(filename);
    image.save_png(&path).map_err(|error| error.to_string())?;
    Ok(PathBuf::from("calibration-templates").join(filename))
}

fn default_item_name(key: &str) -> &'static str {
    match key {
        "transmute" => "Orb of Transmutation",
        "alt" => "Orb of Alteration",
        "aug" => "Orb of Augmentation",
        "regal" => "Regal Orb",
        "alch" => "Orb of Alchemy",
        "scour" => "Orb of Scouring",
        "chaos" => "Chaos Orb",
        "wisdom_scroll" => "Scroll of Wisdom",
        "exalted" => "Exalted Orb",
        "annulment" => "Orb of Annulment",
        _ => "Item",
    }
}

fn format_progress(progress: &SessionProgress) -> String {
    match progress.kind {
        ProgressKind::Started => format!(
            "started at {:.1}s; goal {}",
            progress.elapsed_seconds,
            evaluation_summary(progress.evaluation.as_ref())
        ),
        ProgressKind::Applied => format!(
            "#{} | step {} | {:.1}s | {} | {}",
            progress.currency_actions,
            progress.step_index + 1,
            progress.elapsed_seconds,
            progress
                .currency
                .map(|currency| currency.label().to_string())
                .unwrap_or_else(|| "?".to_string()),
            evaluation_summary(progress.evaluation.as_ref())
        ),
    }
}

fn evaluation_summary(evaluation: Option<&poe_craft::GoalEvaluation>) -> String {
    match evaluation {
        Some(evaluation) => {
            let mut parts = Vec::new();
            if evaluation.weighted_total > 0 {
                parts.push(format!("score {}", evaluation.score));
            }
            if evaluation.required_total > 0 {
                parts.push(format!(
                    "{}/{} required",
                    evaluation.required_matched, evaluation.required_total
                ));
            }
            parts.push(
                if evaluation.satisfied {
                    "satisfied"
                } else {
                    "not satisfied"
                }
                .to_string(),
            );
            parts.join(", ")
        }
        None => "-".to_string(),
    }
}

fn inspect_text(cache: &Path, text: &str) -> Result<String, String> {
    if text.trim().is_empty() {
        return Err("No item text provided.".to_string());
    }
    let data = load_ui_data(cache)?;
    let parsed = parse_item(text);
    let resolver = Resolver::new(&data);
    let resolved = resolver.resolve_item(&parsed);
    let mut out = String::new();
    out.push_str(&format!(
        "{} | {:?} | ilvl {}\n",
        parsed.item_class.as_deref().unwrap_or("?"),
        parsed.rarity.unwrap_or(poe_item::Rarity::Other),
        parsed
            .item_level
            .map(|level| level.to_string())
            .unwrap_or_else(|| "?".to_string())
    ));
    if let Some(base) = &parsed.base_type {
        out.push_str(&format!("Base: {base}\n"));
    }
    out.push_str(&format!(
        "Influences: {}\n",
        if parsed.influences.is_empty() {
            "none".to_string()
        } else {
            parsed
                .influences
                .iter()
                .map(|influence| influence.display())
                .collect::<Vec<_>>()
                .join(", ")
        }
    ));
    out.push_str(&format!("Tags: {}\n\n", resolved.base_tags.join(", ")));
    for group in &resolved.groups {
        out.push_str(&format!("[{:>2}] {:?}\n", group.index, group.kind));
        for line in &group.lines {
            out.push_str(&format!("     {}\n", line.text));
        }
        match &group.matched {
            Some(matched) => out.push_str(&format!(
                "     -> {} | {:?} | tier {:?} | group {}\n",
                matched.mod_id, matched.mod_type, matched.tier, matched.group
            )),
            None => out.push_str(&format!(
                "     -> unresolved: {}\n",
                group.note.as_deref().unwrap_or("no match")
            )),
        }
    }
    Ok(out)
}

#[derive(Debug, Clone, Default)]
struct BaseNode {
    label: String,
    item_class: Option<String>,
    tags: Vec<String>,
    bases: Vec<String>,
    tag_sets: Vec<Vec<String>>,
    children: Vec<BaseNode>,
}

impl BaseNode {
    fn new(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            ..Default::default()
        }
    }

    fn leaf(&self) -> Option<BaseLeaf> {
        self.item_class.as_ref().map(|item_class| BaseLeaf {
            label: self.label.clone(),
            item_class: item_class.clone(),
            tags: self.tags.clone(),
            bases: self.bases.clone(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct BaseLeaf {
    label: String,
    item_class: String,
    tags: Vec<String>,
    bases: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct BaseChoice {
    label: String,
    tag: Option<String>,
}

fn is_tree_base(base: &BaseItem) -> bool {
    (is_supported_base(base) || base.sub_type.as_deref() == Some("Cluster"))
        && !base.name.starts_with("Random ")
        && !(base.tags.len() == 1 && base.tags[0] == "default")
}

fn build_base_tree(data: &PobData) -> (BaseNode, BTreeMap<String, Vec<usize>>) {
    let mut root = BaseNode::new("");
    for base in data.bases.iter() {
        if !is_tree_base(base) {
            continue;
        }
        let category = base_category(base);
        if category == "Other" {
            continue;
        }
        let subtype = armour_subtype(&base.tags);
        if category == "Jewels"
            && !matches!(
                jewel_group(base),
                "Base Jewel" | "Abyss Jewel" | "Cluster Jewel"
            )
        {
            continue;
        }
        if matches!(category, "Helmets" | "Gloves" | "Boots" | "Body Armours") && subtype.is_none()
        {
            continue;
        }
        if category == "Offhand" && base.item_class == "Shield" && subtype.is_none() {
            continue;
        }
        let path = base_tree_path(base, category, subtype);
        let mut node = &mut root;
        for label in &path {
            let index = match node.children.iter().position(|child| &child.label == label) {
                Some(index) => index,
                None => {
                    node.children.push(BaseNode::new(label.clone()));
                    node.children.len() - 1
                }
            };
            node = &mut node.children[index];
        }
        if node.item_class.is_none() {
            node.item_class = Some(base.item_class.clone());
        }
        node.bases.push(base.name.clone());
        node.tag_sets.push(base.tags.clone());
    }
    finalize_base_tree(&mut root);
    sort_base_tree(&mut root, true);
    let mut base_paths = BTreeMap::new();
    collect_base_paths(&root, &mut Vec::new(), &mut base_paths);
    (root, base_paths)
}

fn collect_base_paths(
    node: &BaseNode,
    prefix: &mut Vec<usize>,
    out: &mut BTreeMap<String, Vec<usize>>,
) {
    if node.item_class.is_some() {
        for name in &node.bases {
            out.insert(name.clone(), prefix.clone());
        }
        return;
    }
    for (index, child) in node.children.iter().enumerate() {
        prefix.push(index);
        collect_base_paths(child, prefix, out);
        prefix.pop();
    }
}

fn base_tree_path(base: &BaseItem, category: &str, subtype: Option<&str>) -> Vec<String> {
    if category == "Weapons" {
        return vec![
            "Weapons".to_string(),
            weapon_handedness(base).to_string(),
            weapon_class_label(base),
        ];
    }
    if category == "Jewels" {
        return vec![
            "Jewels".to_string(),
            jewel_group(base).to_string(),
            base.name.clone(),
        ];
    }
    let label = match subtype {
        Some(subtype) => format!("{} ({subtype})", base.item_class),
        None => base.item_class.clone(),
    };
    match category {
        "Offhand" if base.item_class == "Shield" => {
            vec!["Offhand".to_string(), "Shield".to_string(), label]
        }
        _ => vec![category.to_string(), label],
    }
}

fn weapon_handedness(base: &BaseItem) -> &'static str {
    let has = |tag: &str| base.tags.iter().any(|entry| entry == tag);
    if has("two_hand_weapon")
        || has("twohand")
        || base.item_class.contains("Two Handed")
        || matches!(base.item_class.as_str(), "Bow" | "Staff")
    {
        "Two-Handed"
    } else {
        "One-Handed"
    }
}

fn weapon_class_label(base: &BaseItem) -> String {
    match base.sub_type.as_deref() {
        Some("Rune Dagger") => "Rune Dagger".to_string(),
        Some("Warstaff") => "Warstaff".to_string(),
        Some("Thrusting") => "Thrusting Sword".to_string(),
        Some(other) => format!("{} ({other})", base.item_class),
        None => base.item_class.clone(),
    }
}

fn jewel_group(base: &BaseItem) -> &'static str {
    match base.sub_type.as_deref() {
        Some("Abyss") => "Abyss Jewel",
        Some("Cluster") => "Cluster Jewel",
        Some("Timeless") => "Timeless Jewel",
        Some("Charm") => "Charms",
        _ if base
            .tags
            .iter()
            .any(|tag| tag == "strjewel" || tag == "dexjewel" || tag == "intjewel") =>
        {
            "Base Jewel"
        }
        _ => "Other Jewels",
    }
}

fn is_weapon_class(item_class: &str) -> bool {
    [
        "Sword",
        "Axe",
        "Mace",
        "Claw",
        "Dagger",
        "Wand",
        "Bow",
        "Staff",
        "Sceptre",
        "Fishing Rod",
    ]
    .iter()
    .any(|needle| item_class.contains(needle))
}

fn base_category(base: &BaseItem) -> &'static str {
    let has = |tag: &str| base.tags.iter().any(|entry| entry == tag);
    if has("amulet") || has("belt") || has("ring") {
        "Jewelry"
    } else if has("helmet") {
        "Helmets"
    } else if has("gloves") {
        "Gloves"
    } else if has("boots") {
        "Boots"
    } else if has("body_armour") {
        "Body Armours"
    } else if has("shield") || has("quiver") {
        "Offhand"
    } else if has("jewel") || base.item_class.contains("Jewel") {
        "Jewels"
    } else if has("weapon")
        || has("one_hand_weapon")
        || has("two_hand_weapon")
        || is_weapon_class(&base.item_class)
    {
        "Weapons"
    } else {
        "Other"
    }
}

fn armour_subtype(tags: &[String]) -> Option<&'static str> {
    let has = |tag: &str| tags.iter().any(|entry| entry == tag);
    if has("focus_can_roll_minion_modifiers") {
        Some("MINION")
    } else if has("str_dex_int_armour") {
        Some("STR/DEX/INT")
    } else if has("str_dex_armour") {
        Some("STR/DEX")
    } else if has("str_int_armour") {
        Some("STR/INT")
    } else if has("dex_int_armour") {
        Some("DEX/INT")
    } else if has("str_armour") {
        Some("STR")
    } else if has("dex_armour") {
        Some("DEX")
    } else if has("int_armour") {
        Some("INT")
    } else {
        None
    }
}

fn finalize_base_tree(node: &mut BaseNode) {
    if node.item_class.is_some() {
        let mut sets = node.tag_sets.iter();
        if let Some(first) = sets.next() {
            let mut intersection: BTreeSet<String> = first.iter().cloned().collect();
            for tags in sets {
                let set: BTreeSet<&String> = tags.iter().collect();
                intersection.retain(|tag| set.contains(tag));
            }
            node.tags = if intersection.is_empty() {
                first.clone()
            } else {
                intersection.into_iter().collect()
            };
        }
        node.tag_sets.clear();
        node.bases.sort();
        node.bases.dedup();
    }
    for child in &mut node.children {
        finalize_base_tree(child);
    }
}

fn sort_base_tree(node: &mut BaseNode, root: bool) {
    if root {
        node.children
            .sort_by_key(|child| (top_level_rank(&child.label), child.label.clone()));
    } else {
        node.children
            .sort_by_key(|child| (subtype_rank(&child.label), child.label.clone()));
    }
    for child in &mut node.children {
        sort_base_tree(child, false);
    }
}

fn top_level_rank(label: &str) -> u8 {
    match label {
        "Jewelry" => 0,
        "Helmets" => 1,
        "Gloves" => 2,
        "Boots" => 3,
        "Body Armours" => 4,
        "Offhand" => 5,
        "Weapons" => 6,
        "Jewels" => 7,
        _ => 8,
    }
}

fn subtype_rank(label: &str) -> u8 {
    let Some(start) = label.find('(') else {
        return 9;
    };
    match label[start + 1..].trim_end_matches(')') {
        "STR" => 0,
        "STR/DEX" => 1,
        "STR/INT" => 2,
        "STR/DEX/INT" => 3,
        "DEX" => 4,
        "DEX/INT" => 5,
        "INT" => 6,
        "MINION" => 7,
        _ => 9,
    }
}

fn leaf_at(root: &BaseNode, path: &[usize]) -> Option<BaseLeaf> {
    let mut node = root;
    for index in path {
        node = node.children.get(*index)?;
    }
    node.leaf()
}

fn first_leaf(node: &BaseNode, prefix: &mut Vec<usize>) -> Option<(Vec<usize>, BaseLeaf)> {
    if let Some(leaf) = node.leaf() {
        return Some((prefix.clone(), leaf));
    }
    for (index, child) in node.children.iter().enumerate() {
        prefix.push(index);
        if let Some(found) = first_leaf(child, prefix) {
            return Some(found);
        }
        prefix.pop();
    }
    None
}

fn find_leaf_by_class_tags(
    root: &BaseNode,
    item_class: &str,
    tags: &[String],
) -> Option<(Vec<usize>, BaseLeaf)> {
    let mut candidates = Vec::new();
    collect_leaves(root, &mut Vec::new(), &mut candidates);
    let target: BTreeSet<&String> = tags.iter().collect();
    let mut best: Option<(isize, Vec<usize>, BaseLeaf)> = None;
    for (path, leaf) in candidates {
        if leaf.item_class != item_class {
            continue;
        }
        let overlap = leaf.tags.iter().filter(|tag| target.contains(tag)).count();
        let extra = leaf.tags.len().saturating_sub(overlap);
        let score = overlap as isize - extra as isize;
        if best
            .as_ref()
            .is_none_or(|(best_score, _, _)| score > *best_score)
        {
            best = Some((score, path, leaf));
        }
    }
    best.map(|(_, path, leaf)| (path, leaf))
}

fn collect_leaves(node: &BaseNode, prefix: &mut Vec<usize>, out: &mut Vec<(Vec<usize>, BaseLeaf)>) {
    if let Some(leaf) = node.leaf() {
        out.push((prefix.clone(), leaf));
        return;
    }
    for (index, child) in node.children.iter().enumerate() {
        prefix.push(index);
        collect_leaves(child, prefix, out);
        prefix.pop();
    }
}

fn search_key(text: &str) -> String {
    text.to_ascii_lowercase()
        .replace('z', "s")
        .chars()
        .filter(|character| character.is_ascii_alphanumeric())
        .collect()
}

fn search_variants(text: &str) -> Vec<String> {
    let key = search_key(text);
    if key.is_empty() {
        return Vec::new();
    }
    let mut variants = vec![key.clone()];
    if let Some(stem) = key.strip_suffix("ves") {
        variants.push(format!("{stem}ff"));
    }
    if let Some(stem) = key.strip_suffix("es") {
        variants.push(stem.to_string());
    }
    if let Some(stem) = key.strip_suffix('s') {
        variants.push(stem.to_string());
    }
    variants.sort();
    variants.dedup();
    variants
}

fn path_labels(root: &BaseNode, path: &[usize]) -> String {
    let mut node = root;
    let mut labels = Vec::new();
    for index in path {
        let Some(child) = node.children.get(*index) else {
            break;
        };
        labels.push(child.label.clone());
        node = child;
    }
    labels.join(" / ")
}

fn selected_base_display(selected_base: &str, leaf: &BaseLeaf) -> String {
    if selected_base.is_empty() {
        return "none".to_string();
    }
    if selected_base == leaf.label {
        return "no enchant".to_string();
    }
    let prefix = format!("{} — ", leaf.label);
    selected_base
        .strip_prefix(&prefix)
        .unwrap_or(selected_base)
        .to_string()
}

fn base_node_at<'a>(root: &'a BaseNode, path: &[usize]) -> Option<&'a BaseNode> {
    let mut node = root;
    for index in path {
        node = node.children.get(*index)?;
    }
    Some(node)
}

struct BuilderState {
    data: Arc<PobData>,
    plan: BuildPlan,
    /// Snapshot of the plan as last loaded from or written to disk.
    saved_plan: BuildPlan,
    /// Path the plan was loaded from or saved to, if any.
    saved_plan_path: Option<String>,
    base_tree: BaseNode,
    base_paths: BTreeMap<String, Vec<usize>>,
    base_path: Vec<usize>,
    base_leaf: Option<BaseLeaf>,
    selected_base: String,
    available_influences: Vec<Influence>,
    selected_cluster_tag: Option<String>,
    base_items_open: bool,
    base_dirty: bool,
    base_query: String,
    mod_query: String,
    mod_slot: Slot,
    mod_weighted: bool,
    active_step: usize,
    pool: Option<Pool>,
    output: String,
    base_key: String,
}

impl BuilderState {
    fn new(data: Arc<PobData>) -> Self {
        let (base_tree, base_paths) = build_base_tree(&data);
        let mut prefix = Vec::new();
        let (base_path, base_leaf) = match first_leaf(&base_tree, &mut prefix) {
            Some((path, leaf)) => (path, Some(leaf)),
            None => (Vec::new(), None),
        };
        let (item_class, tags) = base_leaf
            .as_ref()
            .map(|leaf| (Some(leaf.item_class.clone()), leaf.tags.clone()))
            .unwrap_or((None, vec![]));
        let selected_base = base_leaf
            .as_ref()
            .and_then(|leaf| leaf.bases.first().cloned())
            .unwrap_or_default();
        let available_influences = data
            .base_by_name(&selected_base)
            .map(base_influences)
            .unwrap_or_default();
        let plan = BuildPlan {
            schema: 2,
            name: "New plan".to_string(),
            start: StartRarity::Normal,
            base: BaseSpec {
                item_class,
                base_names: vec![],
                tags,
                item_level: 86,
                unrestricted: false,
                influences: vec![],
            },
            options: BuildOptions::default(),
            steps: vec![PlanStep {
                name: "Step 1".to_string(),
                action: StepAction::Alt,
                goal: Goal::default(),
                automatic_success: false,
                on_success: StepTarget::Next,
                on_fail: StepTarget::Restart,
                max_attempts: None,
                augment: AugmentMode::IfNeeded,
            }],
            costs: Costs::default(),
        };
        let base_key = base_key(&plan);
        let saved_plan = plan.clone();
        let mut state = Self {
            data,
            plan,
            saved_plan,
            saved_plan_path: None,
            base_tree,
            base_paths,
            base_path,
            base_leaf,
            selected_base,
            available_influences,
            selected_cluster_tag: None,
            base_items_open: false,
            base_dirty: false,
            base_query: String::new(),
            mod_query: String::new(),
            mod_slot: Slot::Prefix,
            mod_weighted: false,
            active_step: 0,
            pool: None,
            output: "Set a base, add steps, and add mods to each step.".to_string(),
            base_key,
        };
        state.rebuild_pool();
        state
    }

    fn load_plan(&mut self, plan: BuildPlan, plan_path: &str) {
        self.base_query.clear();
        self.active_step = 0;
        let mut plan = plan;
        let cleared_quality = normalize_quality_constraints(&mut plan);
        self.plan = plan;
        self.base_dirty = false;
        self.base_key = base_key(&self.plan);
        self.select_base_from_plan();
        self.sync_cosmetic_from_plan();
        self.base_items_open = false;
        if self.plan.base.base_names.is_empty() && self.plan.base.tags.is_empty() {
            self.base_dirty = true;
        }
        self.sync_base();
        self.output = "Loaded schema 2 plan.".to_string();
        if cleared_quality > 0 {
            self.output.push_str(&format!(
                "\nCleared min_value on {cleared_quality} requirement(s) that also set min_tier."
            ));
        }
        self.rebuild_pool();
        normalize_value_behaviors(&mut self.plan, self.pool.as_ref());
        self.saved_plan = self.plan.clone();
        self.saved_plan_path = Some(plan_path.to_string());
    }

    fn plan_is_dirty(&self) -> bool {
        self.plan != self.saved_plan
    }

    fn plan_matches_path(&self, path: &str) -> bool {
        self.saved_plan_path.as_deref() == Some(path)
    }

    fn select_base_from_plan(&mut self) {
        if let Some(name) = self.plan.base.base_names.first() {
            if let Some(path) = self.base_paths.get(name).cloned() {
                if let Some(leaf) = leaf_at(&self.base_tree, &path) {
                    self.base_path = path;
                    self.selected_base = name.clone();
                    self.base_leaf = Some(leaf);
                    return;
                }
            }
        }
        if let Some(class) = &self.plan.base.item_class {
            if let Some((path, leaf)) =
                find_leaf_by_class_tags(&self.base_tree, class, &self.plan.base.tags)
            {
                self.selected_base = leaf.bases.first().cloned().unwrap_or_default();
                self.base_path = path;
                self.base_leaf = Some(leaf);
                return;
            }
        }
        let mut prefix = Vec::new();
        if let Some((path, leaf)) = first_leaf(&self.base_tree, &mut prefix) {
            self.selected_base = leaf.bases.first().cloned().unwrap_or_default();
            self.base_path = path;
            self.base_leaf = Some(leaf);
        }
    }

    fn set_base_path(&mut self, path: Vec<usize>) {
        self.set_base_selection(path, None);
    }

    fn set_base_selection(&mut self, path: Vec<usize>, base: Option<String>) {
        self.base_path = path;
        self.base_items_open = false;
        self.selected_cluster_tag = None;
        if let Some(leaf) = leaf_at(&self.base_tree, &self.base_path) {
            if let Some((label, tag)) = self.default_cluster_choice(&leaf) {
                self.selected_base = label;
                self.selected_cluster_tag = Some(tag);
            } else {
                self.selected_base = base
                    .filter(|name| leaf.bases.contains(name))
                    .or_else(|| leaf.bases.first().cloned())
                    .unwrap_or_default();
            }
            self.base_leaf = Some(leaf);
            self.base_dirty = true;
        }
        self.refresh_available_influences();
        self.sync_base();
    }

    fn default_cluster_choice(&self, leaf: &BaseLeaf) -> Option<(String, String)> {
        for base in &leaf.bases {
            if let Some(cluster) = self.data.cluster_jewels.get(base) {
                if let Some(skill) = cluster.skills.first() {
                    let enchant = skill
                        .enchant
                        .first()
                        .cloned()
                        .unwrap_or_else(|| skill.name.clone());
                    return Some((format!("{base} — {enchant}"), skill.tag.clone()));
                }
            }
        }
        None
    }

    fn sync_cosmetic_from_plan(&mut self) {
        self.selected_cluster_tag = None;
        let Some(leaf) = self.base_leaf.clone() else {
            self.refresh_available_influences();
            return;
        };
        for base in &leaf.bases {
            if let Some(cluster) = self.data.cluster_jewels.get(base) {
                if let Some(skill) = cluster
                    .skills
                    .iter()
                    .find(|skill| self.plan.base.tags.contains(&skill.tag))
                {
                    self.selected_cluster_tag = Some(skill.tag.clone());
                    let enchant = skill
                        .enchant
                        .first()
                        .cloned()
                        .unwrap_or_else(|| skill.name.clone());
                    self.selected_base = format!("{base} — {enchant}");
                    self.refresh_available_influences();
                    return;
                }
            }
        }
        self.selected_base = self
            .plan
            .base
            .base_names
            .first()
            .filter(|name| leaf.bases.contains(name))
            .cloned()
            .or_else(|| leaf.bases.first().cloned())
            .unwrap_or_default();
        self.refresh_available_influences();
    }

    fn cosmetic_bases(&self, leaf: &BaseLeaf) -> Vec<BaseChoice> {
        let mut choices = Vec::new();
        for base in &leaf.bases {
            choices.push(BaseChoice {
                label: base.clone(),
                tag: None,
            });
            if let Some(cluster) = self.data.cluster_jewels.get(base) {
                for skill in &cluster.skills {
                    let enchant = skill
                        .enchant
                        .first()
                        .cloned()
                        .unwrap_or_else(|| skill.name.clone());
                    choices.push(BaseChoice {
                        label: format!("{base} — {enchant}"),
                        tag: Some(skill.tag.clone()),
                    });
                }
            }
        }
        choices
    }

    fn set_cosmetic_base(&mut self, choice: BaseChoice) {
        let previous_tag = self.selected_cluster_tag.clone();
        let base_name = choice.label.clone();
        let base_specific =
            !self.plan.base.base_names.is_empty() || !self.plan.base.influences.is_empty();
        self.selected_base = choice.label;
        self.selected_cluster_tag = choice.tag;
        self.base_items_open = false;
        self.refresh_available_influences();
        let cluster_leaf = self.base_leaf.as_ref().is_some_and(|leaf| {
            leaf.bases
                .iter()
                .any(|base| self.data.cluster_jewels.contains_key(base))
        });
        if cluster_leaf && (self.selected_cluster_tag.is_some() || previous_tag.is_some()) {
            self.base_dirty = true;
            self.sync_base();
        } else if base_specific && !cluster_leaf {
            self.apply_specific_base(&base_name);
        }
    }

    fn refresh_available_influences(&mut self) {
        let available = self
            .data
            .base_by_name(&self.selected_base)
            .map(base_influences)
            .unwrap_or_default();
        self.available_influences = available;
    }

    fn set_influence(&mut self, influence: Influence, enabled: bool) {
        if enabled {
            if self.plan.base.influences.contains(&influence)
                || self.plan.base.influences.len() >= 2
                || !self.available_influences.contains(&influence)
            {
                return;
            }
            if self.plan.base.base_names.is_empty() {
                if self.selected_base.is_empty() {
                    return;
                }
                self.plan.base.base_names = vec![self.selected_base.clone()];
            }
            self.plan.base.influences.push(influence);
        } else {
            self.plan
                .base
                .influences
                .retain(|entry| *entry != influence);
        }
    }

    fn apply_specific_base(&mut self, base_name: &str) {
        let Some(base) = self.data.base_by_name(base_name) else {
            return;
        };
        let supported = base_influences(base);
        let before = self.plan.base.influences.len();
        self.plan
            .base
            .influences
            .retain(|influence| supported.contains(influence));
        if before != self.plan.base.influences.len() {
            self.output = format!(
                "Base {base_name} does not support all selected influences; unsupported influences were removed."
            );
        }
        self.plan.base.base_names = vec![base_name.to_string()];
    }

    fn rebuild_pool(&mut self) {
        match self.plan.pool(&self.data) {
            Ok(pool) => {
                self.pool = Some(pool);
            }
            Err(error) => {
                self.pool = None;
                self.output = format!("Pool error: {error}");
            }
        }
    }

    fn sync_base(&mut self) {
        if self.base_dirty {
            if let Some(leaf) = &self.base_leaf {
                let mut tags = leaf.tags.clone();
                if let Some(tag) = &self.selected_cluster_tag {
                    if !tags.contains(tag) {
                        tags.push(tag.clone());
                    }
                }
                self.plan.base.item_class = Some(leaf.item_class.clone());
                self.plan.base.base_names.clear();
                self.plan.base.tags = tags;
                self.plan.base.influences.clear();
            }
            self.base_dirty = false;
        }
        let key = base_key(&self.plan);
        if key != self.base_key {
            self.base_key = key;
            self.rebuild_pool();
        }
    }

    fn validate(&mut self) {
        self.sync_base();
        match self.plan.validate(&self.data) {
            Ok(summary) => {
                self.rebuild_pool();
                self.output = format!(
                    "Valid: {} | pool {} prefixes / {} suffixes | {} steps",
                    summary.base, summary.prefixes, summary.suffixes, summary.steps
                );
            }
            Err(error) => {
                self.output = format!("Invalid plan: {error}");
            }
        }
    }

    fn save(&mut self, plan_path: &str) {
        self.validate();
        if self.output.starts_with("Invalid") || self.output.starts_with("Pool error") {
            return;
        }
        let text = match self.plan.to_toml() {
            Ok(text) => text,
            Err(error) => {
                self.output = format!("Cannot serialize plan: {error}");
                return;
            }
        };
        let path = Path::new(plan_path);
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                if let Err(error) = std::fs::create_dir_all(parent) {
                    self.output = format!("Cannot create {}: {error}", parent.display());
                    return;
                }
            }
        }
        let temp = path.with_extension("toml.tmp");
        if let Err(error) = std::fs::write(&temp, text) {
            self.output = format!("Cannot write {}: {error}", temp.display());
            return;
        }
        let backup = path.with_extension("toml.bak");
        let had_old = path.exists();
        if had_old {
            let _ = std::fs::remove_file(&backup);
            if let Err(error) = std::fs::rename(path, &backup) {
                let _ = std::fs::remove_file(&temp);
                self.output = format!("Cannot back up {}: {error}", path.display());
                return;
            }
        }
        if let Err(error) = std::fs::rename(&temp, path) {
            let _ = std::fs::remove_file(&temp);
            if had_old {
                let _ = std::fs::rename(&backup, path);
            }
            self.output = format!("Cannot finalize {}: {error}", path.display());
            return;
        }
        if had_old {
            let _ = std::fs::remove_file(&backup);
        }
        self.saved_plan = self.plan.clone();
        self.saved_plan_path = Some(plan_path.to_string());
        self.output = format!("Saved {}\n{}", path.display(), self.output);
    }

    fn plan_header_ui(
        &mut self,
        ui: &mut egui::Ui,
        plan_path: &mut String,
        plan_file_chosen: &mut bool,
        hwnd: Option<isize>,
    ) {
        ui.horizontal(|ui| {
            ui.add(egui::TextEdit::singleline(&mut self.plan.name).desired_width(220.0));
            let mut save_as = false;
            let mut load = false;
            if ui.button("Save").clicked() {
                if *plan_file_chosen {
                    self.save(plan_path.as_str());
                } else {
                    save_as = true;
                }
            }
            if ui.button("Save As").clicked() {
                save_as = true;
            }
            if ui.button("Load").clicked() {
                load = true;
            }
            if ui.button("Validate").clicked() {
                self.validate();
            }
            if save_as {
                let current = plan_path.clone();
                if let Some(selected) = pick_path(&current, PathKind::SaveFile, "plans", hwnd) {
                    *plan_path = selected.display().to_string();
                    *plan_file_chosen = true;
                    self.save(plan_path.as_str());
                }
            }
            if load {
                let current = plan_path.clone();
                if let Some(selected) = pick_path(&current, PathKind::File, "plans", hwnd) {
                    *plan_path = selected.display().to_string();
                    *plan_file_chosen = true;
                    self.load_from_path(plan_path.as_str());
                    // The name field was rendered before the dialog closed; repaint
                    // so it immediately shows the loaded plan's name.
                    ui.ctx().request_repaint();
                }
            }
        });
    }

    fn load_from_path(&mut self, plan_path: &str) {
        match PlanFile::load(Path::new(plan_path)) {
            Ok(PlanFile::Steps(plan)) => {
                self.load_plan(plan, plan_path);
                self.output = format!("Loaded {plan_path}\n{}", self.output);
            }
            Ok(PlanFile::Legacy(_)) => {
                self.output = "Legacy schema 1 plans cannot be edited in the builder.".to_string();
            }
            Err(error) => {
                self.output = format!("Cannot load plan: {error}");
            }
        }
    }

    fn simulation_options_ui(&mut self, ui: &mut egui::Ui) {
        ui.label("Plan options");
        ui.horizontal_wrapped(|ui| {
            ui.label("Start");
            egui::ComboBox::from_id_salt("builder_start")
                .selected_text(format!("{:?}", self.plan.start))
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.plan.start, StartRarity::Normal, "normal");
                    ui.selectable_value(&mut self.plan.start, StartRarity::Magic, "magic");
                    ui.selectable_value(&mut self.plan.start, StartRarity::Rare, "rare");
                });
        });
    }

    fn ui(
        &mut self,
        ui: &mut egui::Ui,
        plan_path: &mut String,
        plan_file_chosen: &mut bool,
        hwnd: Option<isize>,
    ) {
        self.plan_header_ui(ui, plan_path, plan_file_chosen, hwnd);
        ui.separator();
        ui.horizontal(|ui| {
            ui.label("Search base");
            ui.text_edit_singleline(&mut self.base_query);
        });
        let variants = search_variants(self.base_query.trim());
        if !variants.is_empty() {
            let mut hits: Vec<(String, Vec<usize>, Option<String>)> = self
                .base_paths
                .iter()
                .filter(|(name, _)| {
                    variants
                        .iter()
                        .any(|variant| search_key(name).contains(variant))
                })
                .take(12)
                .map(|(name, path)| {
                    (
                        format!("{name}  ->  {}", path_labels(&self.base_tree, path)),
                        path.clone(),
                        Some(name.clone()),
                    )
                })
                .collect();
            let mut leaves = Vec::new();
            collect_leaves(&self.base_tree, &mut Vec::new(), &mut leaves);
            hits.extend(
                leaves
                    .iter()
                    .filter(|(path, leaf)| {
                        let haystack = format!(
                            "{} {} {}",
                            path_labels(&self.base_tree, path),
                            leaf.label,
                            leaf.item_class
                        );
                        variants
                            .iter()
                            .any(|variant| search_key(&haystack).contains(variant))
                    })
                    .take(12)
                    .map(|(path, leaf)| {
                        (
                            format!(
                                "{} (class)  ->  {}",
                                leaf.label,
                                path_labels(&self.base_tree, path)
                            ),
                            path.clone(),
                            None,
                        )
                    }),
            );
            egui::ScrollArea::vertical()
                .id_salt("builder_base_search")
                .max_height(160.0)
                .show(ui, |ui| {
                    for (label, path, base) in hits {
                        if ui.selectable_label(false, label).clicked() {
                            self.set_base_selection(path, base);
                            self.base_query.clear();
                        }
                    }
                });
        }
        let selected_leaf = leaf_at(&self.base_tree, &self.base_path);
        let selected_leaf_has_choices = selected_leaf.as_ref().is_some_and(|leaf| {
            leaf.bases.len() > 1
                || leaf
                    .bases
                    .iter()
                    .any(|base| self.data.cluster_jewels.contains_key(base))
        });
        let mut class_action: Option<Vec<usize>> = None;
        let mut controls_shown = false;

        ui.horizontal_wrapped(|ui| {
            let mut node = &self.base_tree;
            let mut prefix = Vec::new();
            for index in &self.base_path {
                let Some(child) = node.children.get(*index) else {
                    break;
                };
                if ui.selectable_label(true, &child.label).clicked() {
                    class_action = Some(prefix.clone());
                }
                prefix.push(*index);
                node = child;
            }
            if let Some(leaf) = &selected_leaf {
                if selected_leaf_has_choices {
                    let label = selected_base_display(&self.selected_base, leaf);
                    if ui.selectable_label(true, label).clicked() {
                        self.base_items_open = !self.base_items_open;
                    }
                }
                if !self.base_items_open {
                    ui.label("Item level");
                    ui.add(egui::DragValue::new(&mut self.plan.base.item_level).range(1..=100));
                    ui.checkbox(&mut self.plan.base.unrestricted, "Unrestricted");
                    controls_shown = true;
                }
            }
        });

        let class_changed = class_action.is_some();
        if let Some(path) = class_action {
            self.set_base_path(path);
        } else if let Some(leaf) = &selected_leaf {
            if self.base_items_open {
                let cosmetic = self.cosmetic_bases(leaf);
                let mut chosen = None;
                egui::ScrollArea::vertical()
                    .id_salt("builder_base_items")
                    .max_height(150.0)
                    .show(ui, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            for choice in cosmetic {
                                if ui
                                    .selectable_label(
                                        self.selected_base == choice.label,
                                        &choice.label,
                                    )
                                    .clicked()
                                {
                                    chosen = Some(choice);
                                }
                            }
                        });
                    });
                if let Some(choice) = chosen {
                    self.set_cosmetic_base(choice);
                }
                ui.horizontal(|ui| {
                    ui.label("Item level");
                    ui.add(egui::DragValue::new(&mut self.plan.base.item_level).range(1..=100));
                    ui.checkbox(&mut self.plan.base.unrestricted, "Unrestricted");
                });
                controls_shown = true;
            }
        } else if let Some(node) = base_node_at(&self.base_tree, &self.base_path) {
            let mut next = None;
            ui.horizontal_wrapped(|ui| {
                for (index, child) in node.children.iter().enumerate() {
                    if ui.selectable_label(false, &child.label).clicked() {
                        let mut path = self.base_path.clone();
                        path.push(index);
                        next = Some(path);
                    }
                }
            });
            if let Some(path) = next {
                self.set_base_path(path);
            }
            ui.horizontal(|ui| {
                ui.label("Item level");
                ui.add(egui::DragValue::new(&mut self.plan.base.item_level).range(1..=100));
                ui.checkbox(&mut self.plan.base.unrestricted, "Unrestricted");
            });
            controls_shown = true;
        }
        if !controls_shown && !class_changed {
            ui.horizontal(|ui| {
                ui.label("Item level");
                ui.add(egui::DragValue::new(&mut self.plan.base.item_level).range(1..=100));
                ui.checkbox(&mut self.plan.base.unrestricted, "Unrestricted");
            });
        }
        if !self.plan.base.base_names.is_empty() {
            ui.small(format!(
                "Plan uses specific base: {} (select a class to switch)",
                self.plan.base.base_names.join(", ")
            ));
        }
        if !self.available_influences.is_empty() {
            let mut influence_change = None;
            ui.horizontal_wrapped(|ui| {
                ui.label("Influences");
                let selected_count = self.plan.base.influences.len();
                for influence in Influence::ALL {
                    let supported = self.available_influences.contains(&influence);
                    let mut checked = self.plan.base.influences.contains(&influence);
                    let can_toggle = supported && (checked || selected_count < 2);
                    let mut response = ui.add_enabled(
                        can_toggle,
                        egui::Checkbox::new(&mut checked, influence.display()),
                    );
                    if !supported {
                        response = response.on_disabled_hover_text("not supported by this base");
                    } else if !checked && selected_count >= 2 {
                        response = response.on_disabled_hover_text("at most two influences");
                    }
                    if response.changed() {
                        influence_change = Some((influence, checked));
                    }
                }
            });
            if let Some((influence, enabled)) = influence_change {
                self.set_influence(influence, enabled);
            }
        }
        self.sync_base();

        ui.separator();
        let mut remove_step = None;
        for index in 0..self.plan.steps.len() {
            let mut step = self.plan.steps[index].clone();
            let old_name = step.name.clone();
            let current_name = step.name.clone();
            let step_names = self
                .plan
                .steps
                .iter()
                .map(|step| step.name.clone())
                .collect::<Vec<_>>();
            ui.push_id(("builder_step", index), |ui| {
                egui::CollapsingHeader::new(format!("{}. {}", index + 1, step.name))
                    .id_salt(("builder_step_header", index))
                    .default_open(index == self.active_step)
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            ui.label("Name");
                            ui.add(
                                egui::TextEdit::singleline(&mut step.name)
                                    .id_salt(("builder_step_name", index))
                                    .desired_width(110.0),
                            );
                            ui.label("Action");
                            egui::ComboBox::from_id_salt(("builder_action", index))
                                .selected_text(step.action.label())
                                .width(100.0)
                                .show_ui(ui, |ui| {
                                    for action in all_step_actions() {
                                        ui.selectable_value(
                                            &mut step.action,
                                            action,
                                            action.label(),
                                        );
                                    }
                                });
                            if step.action == StepAction::Check {
                                ui.label("goal check only");
                            }
                            if step.action == StepAction::AltAug {
                                ui.label("Augment");
                                egui::ComboBox::from_id_salt(("builder_aug", index))
                                    .selected_text(format!("{:?}", step.augment))
                                    .width(80.0)
                                    .show_ui(ui, |ui| {
                                        ui.selectable_value(
                                            &mut step.augment,
                                            AugmentMode::Never,
                                            "never",
                                        );
                                        ui.selectable_value(
                                            &mut step.augment,
                                            AugmentMode::IfNeeded,
                                            "if needed",
                                        );
                                        ui.selectable_value(
                                            &mut step.augment,
                                            AugmentMode::Always,
                                            "always",
                                        );
                                    });
                            }
                            if ui.button("Remove").clicked() {
                                remove_step = Some(index);
                            }
                        });
                        if step.action == StepAction::Check {
                            step.automatic_success = false;
                        }
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            if step.action != StepAction::Check {
                                ui.checkbox(&mut step.automatic_success, "auto accept");
                            }
                            ui.label("On success");
                            edit_step_target(
                                ui,
                                ("builder_success", index),
                                &step_names,
                                &current_name,
                                true,
                                &mut step.on_success,
                            );
                            if !step.automatic_success {
                                ui.label("On fail");
                                edit_step_target(
                                    ui,
                                    ("builder_fail", index),
                                    &step_names,
                                    &current_name,
                                    false,
                                    &mut step.on_fail,
                                );
                            }
                        });
                        if !step.automatic_success {
                            edit_goal(ui, &mut step.goal, self.pool.as_ref());
                        }
                    });
            });
            if step.action == StepAction::Check {
                step.max_attempts = None;
            }
            let new_name = step.name.trim().to_string();
            let renamed = new_name != old_name;
            self.plan.steps[index] = step;
            if renamed {
                let invalid = new_name.is_empty()
                    || is_reserved_target(&new_name)
                    || self
                        .plan
                        .steps
                        .iter()
                        .enumerate()
                        .any(|(other, step)| other != index && step.name == new_name);
                if invalid {
                    self.plan.steps[index].name = old_name;
                    self.output = "Step names must be unique and not reserved.".to_string();
                } else {
                    rename_step_targets(&mut self.plan.steps, &old_name, &new_name);
                }
            }
        }
        if let Some(index) = remove_step {
            if self.plan.steps.len() > 1 {
                let removed_name = self.plan.steps[index].name.clone();
                self.plan.steps.remove(index);
                for step in &mut self.plan.steps {
                    if step.on_success == StepTarget::Step(removed_name.clone()) {
                        step.on_success = StepTarget::Next;
                    }
                    if step.on_fail == StepTarget::Step(removed_name.clone()) {
                        step.on_fail = StepTarget::Next;
                    }
                }
                self.active_step = self.active_step.min(self.plan.steps.len() - 1);
            }
        }
        ui.add_space(8.0);
        if ui.button("Add step").clicked() {
            let name = unique_step_name(&self.plan, &format!("Step {}", self.plan.steps.len() + 1));
            self.plan.steps.push(PlanStep {
                name,
                action: StepAction::Alt,
                goal: Goal::default(),
                automatic_success: false,
                on_success: StepTarget::Next,
                on_fail: StepTarget::Restart,
                max_attempts: None,
                augment: AugmentMode::IfNeeded,
            });
            self.active_step = self.plan.steps.len() - 1;
        }

        ui.separator();
        ui.horizontal(|ui| {
            ui.label("Edit mods for");
            egui::ComboBox::from_id_salt("builder_active_step")
                .selected_text(
                    self.plan
                        .steps
                        .get(self.active_step)
                        .map(|step| step.name.clone())
                        .unwrap_or_default(),
                )
                .show_ui(ui, |ui| {
                    for (index, step) in self.plan.steps.iter().enumerate() {
                        ui.selectable_value(&mut self.active_step, index, &step.name);
                    }
                });
        });
        let active_automatic = self
            .plan
            .steps
            .get(self.active_step)
            .is_some_and(|step| step.automatic_success);
        if active_automatic {
            ui.label("Active step uses auto accept; its goal is hidden and ignored.");
            return;
        }
        ui.horizontal(|ui| {
            ui.label("Search");
            ui.text_edit_singleline(&mut self.mod_query);
            egui::ComboBox::from_id_salt("builder_mod_slot")
                .selected_text(format!("{:?}", self.mod_slot))
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.mod_slot, Slot::Prefix, "prefix");
                    ui.selectable_value(&mut self.mod_slot, Slot::Suffix, "suffix");
                    ui.selectable_value(&mut self.mod_slot, Slot::Any, "any");
                });
            let weighted = self.mod_weighted;
            ui.checkbox(
                &mut self.mod_weighted,
                if weighted { "Weighted" } else { "Required" },
            );
        });
        let active_goal = self
            .plan
            .steps
            .get(self.active_step)
            .map(|step| step.goal.clone());
        let mod_slot = self.mod_slot;
        let conflict_profiles = goal_conflict_profiles(active_goal.as_ref(), self.pool.as_ref());
        let mut chosen = None;
        if let Some(pool) = &self.pool {
            let results = pool.search(&self.mod_query, self.mod_slot, usize::MAX);
            if results.is_empty() {
                ui.label("No eligible mods for the current base/level/influences.");
            }

            struct ModGroup<'a> {
                key: String,
                text: String,
                tiers: Vec<&'a PoolMod>,
            }

            let mut groups: Vec<ModGroup> = Vec::new();
            let mut group_index: HashMap<String, usize> = HashMap::new();
            for entry in results {
                let text = pool_mod_text(entry);
                let key = format!("{:?}\u{1f}{}\u{1f}{}", entry.slot, entry.group, text);
                match group_index.get(&key) {
                    Some(&index) => groups[index].tiers.push(entry),
                    None => {
                        group_index.insert(key.clone(), groups.len());
                        groups.push(ModGroup {
                            key,
                            text,
                            tiers: vec![entry],
                        });
                    }
                }
            }
            for group in &mut groups {
                group.tiers.sort_by_key(|entry| entry.tier);
            }
            groups.sort_by_cached_key(|group| group.text.to_ascii_lowercase());

            let mut count_rows = false;
            for kind in CountKind::ALL {
                if !kind.available_for(mod_slot) {
                    continue;
                }
                if !count_rows {
                    ui.label("Counts");
                    count_rows = true;
                }
                let current = active_goal.as_ref().and_then(|goal| kind.get(goal));
                let text = match current {
                    Some(value) => format!("{} (>= {value})", kind.label()),
                    None => kind.label().to_string(),
                };
                if ui.selectable_label(current.is_some(), text).clicked() {
                    chosen = Some(ModChoice::Count(kind));
                }
            }
            if count_rows {
                ui.separator();
            }
            for group in groups.iter().take(50) {
                let selection = group.tiers.first().map(|entry| ModSelection {
                    slot: entry.slot,
                    group: entry.group.clone(),
                    affix: entry.affix.clone(),
                    tier: entry.tier,
                });
                let selected = selection.as_ref().and_then(|selection| {
                    active_goal
                        .as_ref()
                        .and_then(|goal| find_selected_mod(goal, selection))
                });
                let group_conflict = group
                    .tiers
                    .first()
                    .and_then(|entry| picker_conflict(entry, &conflict_profiles));
                let mut header_text = group.text.clone();
                if selected.is_some() {
                    header_text = format!("\u{2713} {header_text}");
                }
                if group_conflict.is_some() {
                    header_text = format!("\u{26a0} {header_text}");
                }
                let response = egui::CollapsingHeader::new(header_text.as_str())
                    .id_salt(("builder_mod_group", group.key.as_str()))
                    .show(ui, |ui| {
                        for entry in &group.tiers {
                            let accepted = tier_is_accepted(selected.as_ref(), entry.tier);
                            ui.horizontal(|ui| {
                                let row = ui.selectable_label(accepted, pool_mod_tier_label(entry));
                                if let Some(conflict) = &group_conflict {
                                    ui.label(
                                        egui::RichText::new("\u{26a0}")
                                            .color(ui.visuals().warn_fg_color),
                                    )
                                    .on_hover_text(conflict);
                                }
                                if row.clicked() {
                                    chosen = Some(ModChoice::Tier(ModSelection {
                                        slot: entry.slot,
                                        group: entry.group.clone(),
                                        affix: entry.affix.clone(),
                                        tier: entry.tier,
                                    }));
                                }
                            });
                        }
                    });
                if let Some(conflict) = &group_conflict {
                    response.header_response.on_hover_text(conflict);
                }
            }
        } else {
            ui.label("Pool is unavailable; fix the base or influences first.");
        }
        if let Some(choice) = chosen {
            if let Some(step) = self.plan.steps.get_mut(self.active_step) {
                match choice {
                    ModChoice::Tier(selection) => {
                        upsert_tier_selection(&mut step.goal, &selection, self.mod_weighted);
                    }
                    ModChoice::Count(kind) => {
                        let goal = &mut step.goal;
                        if kind.get(goal).is_some() {
                            kind.set(goal, None);
                        } else {
                            kind.set(goal, Some(1));
                        }
                    }
                }
                self.rebuild_pool();
            }
        }
    }
}

fn target_label(target: &StepTarget) -> String {
    match target {
        StepTarget::Next => "next".to_string(),
        StepTarget::Repeat => "repeat".to_string(),
        StepTarget::Restart => "restart".to_string(),
        StepTarget::Halt => "halt".to_string(),
        StepTarget::Step(name) => format!("step: {name}"),
    }
}

fn edit_step_target(
    ui: &mut egui::Ui,
    id: impl std::hash::Hash,
    step_names: &[String],
    current_name: &str,
    allow_halt: bool,
    target: &mut StepTarget,
) {
    // egui caps ComboBox popups at 200px by default, which hides later step
    // targets below the fold. Grow the popup to fit its rows, bounded by the
    // space available on the side of the screen with the most room.
    let eligible = step_names
        .iter()
        .filter(|name| name.as_str() != current_name)
        .count();
    let rows = 3 + usize::from(allow_halt) + eligible;
    let row_height = ui.spacing().interact_size.y + ui.spacing().item_spacing.y;
    let screen = ui.ctx().screen_rect();
    let widget_top = ui.next_widget_position().y;
    let space_below = (screen.bottom() - widget_top - ui.spacing().interact_size.y - 8.0).max(0.0);
    let space_above = (widget_top - screen.top() - 8.0).max(0.0);
    let available = space_below.max(space_above).max(160.0);
    let height = (rows as f32 * row_height + 12.0).min(available).max(160.0);

    egui::ComboBox::from_id_salt(id)
        .selected_text(target_label(target))
        .width(120.0)
        .height(height)
        .show_ui(ui, |ui| {
            for candidate in [StepTarget::Next, StepTarget::Repeat, StepTarget::Restart] {
                ui.selectable_value(target, candidate.clone(), target_label(&candidate));
            }
            if allow_halt {
                ui.selectable_value(target, StepTarget::Halt, "halt");
            }
            for name in step_names {
                if name == current_name {
                    continue;
                }
                let candidate = StepTarget::Step(name.clone());
                ui.selectable_value(target, candidate.clone(), format!("step: {name}"));
            }
        });
}

fn rename_step_targets(steps: &mut [PlanStep], old_name: &str, new_name: &str) {
    for step in steps {
        if step.on_success == StepTarget::Step(old_name.to_string()) {
            step.on_success = StepTarget::Step(new_name.to_string());
        }
        if step.on_fail == StepTarget::Step(old_name.to_string()) {
            step.on_fail = StepTarget::Step(new_name.to_string());
        }
    }
}

fn unique_step_name(plan: &BuildPlan, base: &str) -> String {
    let mut candidate = base.to_string();
    let mut suffix = 2;
    while plan.steps.iter().any(|step| step.name == candidate) {
        candidate = format!("{base} {suffix}");
        suffix += 1;
    }
    candidate
}

/// Goal counts are edited through pseudo-mod entries so the step's mod lists
/// are the single place that defines what the item must look like.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CountKind {
    Prefixes,
    Suffixes,
    OpenPrefixes,
    OpenSuffixes,
}

impl CountKind {
    const ALL: [CountKind; 4] = [
        CountKind::Prefixes,
        CountKind::Suffixes,
        CountKind::OpenPrefixes,
        CountKind::OpenSuffixes,
    ];

    fn slot(self) -> Slot {
        match self {
            CountKind::Prefixes | CountKind::OpenPrefixes => Slot::Prefix,
            CountKind::Suffixes | CountKind::OpenSuffixes => Slot::Suffix,
        }
    }

    fn label(self) -> &'static str {
        match self {
            CountKind::Prefixes => "Number of prefixes",
            CountKind::Suffixes => "Number of suffixes",
            CountKind::OpenPrefixes => "Number of open prefixes",
            CountKind::OpenSuffixes => "Number of open suffixes",
        }
    }

    fn available_for(self, slot: Slot) -> bool {
        slot == Slot::Any || slot == self.slot()
    }

    fn get(self, goal: &Goal) -> Option<u8> {
        match self {
            CountKind::Prefixes => goal.min_prefixes,
            CountKind::Suffixes => goal.min_suffixes,
            CountKind::OpenPrefixes => goal.min_open_prefixes,
            CountKind::OpenSuffixes => goal.min_open_suffixes,
        }
    }

    fn set(self, goal: &mut Goal, value: Option<u8>) {
        match self {
            CountKind::Prefixes => goal.min_prefixes = value,
            CountKind::Suffixes => goal.min_suffixes = value,
            CountKind::OpenPrefixes => goal.min_open_prefixes = value,
            CountKind::OpenSuffixes => goal.min_open_suffixes = value,
        }
    }
}

#[derive(Debug, Clone)]
struct ModSelection {
    slot: Slot,
    group: String,
    affix: String,
    tier: u32,
}

enum ModChoice {
    Tier(ModSelection),
    Count(CountKind),
}

fn all_step_actions() -> [StepAction; 12] {
    [
        StepAction::Transmute,
        StepAction::Alt,
        StepAction::AltAug,
        StepAction::Augment,
        StepAction::Regal,
        StepAction::Alch,
        StepAction::Exalt,
        StepAction::Scour,
        StepAction::ScourAlch,
        StepAction::Chaos,
        StepAction::Annul,
        StepAction::Check,
    ]
}

fn normalize_quality_constraints(plan: &mut BuildPlan) -> usize {
    let mut cleared = 0;
    for step in &mut plan.steps {
        for requirement in step
            .goal
            .required
            .iter_mut()
            .chain(step.goal.weighted.iter_mut())
        {
            if requirement.min_tier.is_some() && requirement.min_value.is_some() {
                requirement.min_value = None;
                requirement.value_average = false;
                cleared += 1;
            }
        }
    }
    cleared
}

fn normalize_value_behaviors(plan: &mut BuildPlan, pool: Option<&Pool>) {
    let Some(pool) = pool else {
        return;
    };
    for step in &mut plan.steps {
        for requirement in step
            .goal
            .required
            .iter_mut()
            .chain(step.goal.weighted.iter_mut())
        {
            if requirement.min_value.is_none() {
                continue;
            }
            let Some(entry) = matching_pool_mod(requirement, Some(pool)) else {
                continue;
            };
            match value_behavior(entry) {
                ValueBehavior::First { index } => {
                    requirement.value_index = index;
                    requirement.value_average = false;
                }
                ValueBehavior::Average { first } => {
                    requirement.value_index = first;
                    requirement.value_average = true;
                }
                ValueBehavior::Index => {
                    requirement.value_average = false;
                }
            }
        }
    }
}

fn base_key(plan: &BuildPlan) -> String {
    format!(
        "{:?}|{:?}|{:?}|{}|{}|{:?}",
        plan.base.item_class,
        plan.base.base_names,
        plan.base.tags,
        plan.base.item_level,
        plan.base.unrestricted,
        plan.base.influences
    )
}

/// Human-readable mod text used as the primary identifier in the mod picker.
fn pool_mod_text(entry: &PoolMod) -> String {
    let text = entry
        .stat_lines
        .iter()
        .map(|line| line.template.trim())
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("  /  ");
    if text.is_empty() {
        entry.affix.clone()
    } else {
        text
    }
}

fn format_roll(value: f64) -> String {
    if (value - value.round()).abs() < f64::EPSILON {
        format!("{}", value.round() as i64)
    } else {
        format!("{value}")
    }
}

fn format_roll_range(min: f64, max: f64) -> String {
    if (min - max).abs() < f64::EPSILON {
        format_roll(min)
    } else {
        format!("{}-{}", format_roll(min), format_roll(max))
    }
}

/// Tier row label such as `(25-29) "of Fury" | T3`.
fn pool_mod_tier_label(entry: &PoolMod) -> String {
    let mut rolls = Vec::new();
    for line in &entry.stat_lines {
        for (min, max) in &line.ranges {
            rolls.push(format_roll_range(*min, *max));
        }
        for flat in &line.flat {
            rolls.push(format_roll(*flat));
        }
    }

    let mut label = String::new();
    if !rolls.is_empty() {
        label.push('(');
        label.push_str(&rolls.join(", "));
        label.push_str(") ");
    }
    let affix = entry.affix.trim();
    if !affix.is_empty() {
        label.push('"');
        label.push_str(affix);
        label.push_str("\" | ");
    }
    label.push_str(&format!("T{}", entry.tier));
    label
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QualityMode {
    Any,
    Tier,
    Value,
}

impl QualityMode {
    fn from_requirement(requirement: &Requirement) -> Self {
        if requirement.min_tier.is_some() {
            Self::Tier
        } else if requirement.min_value.is_some() || !requirement.value_checks.is_empty() {
            Self::Value
        } else {
            Self::Any
        }
    }

    fn label(self) -> &'static str {
        match self {
            QualityMode::Any => "Any",
            QualityMode::Tier => "Tier",
            QualityMode::Value => "Value",
        }
    }

    fn apply(self, requirement: &mut Requirement) {
        match self {
            QualityMode::Any => {
                requirement.min_tier = None;
                requirement.min_value = None;
                requirement.min_percentile = None;
                requirement.value_average = false;
                requirement.value_checks.clear();
            }
            QualityMode::Tier => {
                requirement.min_value = None;
                requirement.min_percentile = None;
                requirement.value_average = false;
                requirement.value_checks.clear();
                if requirement.min_tier.is_none() {
                    requirement.min_tier = Some(1);
                }
            }
            QualityMode::Value => {
                requirement.min_tier = None;
                requirement.min_percentile = None;
                if requirement.min_value.is_none() && requirement.value_checks.is_empty() {
                    requirement.min_value = Some(1.0);
                }
            }
        }
    }
}

fn read_only_textbox(ui: &mut egui::Ui, text: &str, width: f32, hover: &str) -> egui::Response {
    let mut text = text.to_owned();
    let height = ui.spacing().interact_size.y.max(20.0);
    ui.add_sized(
        [width, height],
        egui::TextEdit::singleline(&mut text).interactive(false),
    )
    .on_hover_text(hover)
}

fn requirement_identity(requirement: &Requirement) -> String {
    requirement
        .group
        .clone()
        .or_else(|| requirement.affix.clone())
        .unwrap_or_default()
}

fn requirement_matches_pool_mod(requirement: &Requirement, entry: &PoolMod) -> bool {
    (requirement.slot == Slot::Any || requirement.slot == entry.slot)
        && requirement
            .group
            .as_ref()
            .is_none_or(|group| group == &entry.group)
        && requirement
            .affix
            .as_ref()
            .is_none_or(|affix| affix == &entry.affix)
}

fn matching_pool_mod<'a>(requirement: &Requirement, pool: Option<&'a Pool>) -> Option<&'a PoolMod> {
    if requirement.group.is_none() && requirement.affix.is_none() {
        return None;
    }
    let pool = pool?;
    let matching = pool
        .candidates(requirement.slot)
        .into_iter()
        .filter(|entry| requirement_matches_pool_mod(requirement, entry))
        .collect::<Vec<_>>();
    if let Some(tier) = requirement.min_tier {
        if let Some(entry) = matching.iter().copied().find(|entry| entry.tier == tier) {
            return Some(entry);
        }
    }
    matching.into_iter().min_by_key(|entry| entry.tier)
}

#[derive(Debug, Clone, Copy)]
struct SelectedMod {
    tier: Option<u32>,
}

fn requirement_matches_selection(requirement: &Requirement, selection: &ModSelection) -> bool {
    let slot_ok = requirement.slot == Slot::Any || requirement.slot == selection.slot;
    let identity_ok = match (&requirement.group, &requirement.affix) {
        (Some(group), _) => group == &selection.group,
        (None, Some(affix)) => affix == &selection.affix,
        (None, None) => false,
    };
    slot_ok && identity_ok
}

fn find_selected_mod(goal: &Goal, selection: &ModSelection) -> Option<SelectedMod> {
    if let Some(requirement) = goal
        .required
        .iter()
        .find(|requirement| requirement_matches_selection(requirement, selection))
    {
        return Some(SelectedMod {
            tier: requirement.min_tier,
        });
    }
    goal.weighted
        .iter()
        .find(|requirement| requirement_matches_selection(requirement, selection))
        .map(|requirement| SelectedMod {
            tier: requirement.min_tier,
        })
}

#[derive(Debug, Default)]
struct GoalConflicts {
    required: Vec<Option<String>>,
    weighted: Vec<Option<String>>,
}

#[derive(Debug, Clone)]
struct RequirementProfile {
    weighted: bool,
    index: usize,
    label: String,
    group: String,
    exclusive_groups: Vec<String>,
}

fn goal_conflict_profiles(goal: Option<&Goal>, pool: Option<&Pool>) -> Vec<RequirementProfile> {
    let (Some(goal), Some(pool)) = (goal, pool) else {
        return Vec::new();
    };
    let mut profiles = Vec::new();
    for (weighted, requirements) in [(false, &goal.required), (true, &goal.weighted)] {
        for (index, requirement) in requirements.iter().enumerate() {
            let label = matching_pool_mod(requirement, Some(pool))
                .map(pool_mod_text)
                .unwrap_or_else(|| requirement_identity(requirement));
            for profile in pool.requirement_conflict_profiles(requirement) {
                profiles.push(RequirementProfile {
                    weighted,
                    index,
                    label: label.clone(),
                    group: profile.group,
                    exclusive_groups: profile.exclusive_groups,
                });
            }
        }
    }
    profiles
}

fn goal_conflict_markers(goal: &Goal, pool: Option<&Pool>) -> GoalConflicts {
    let profiles = goal_conflict_profiles(Some(goal), pool);
    let mut conflicts = GoalConflicts {
        required: vec![None; goal.required.len()],
        weighted: vec![None; goal.weighted.len()],
    };
    for (left_index, left) in profiles.iter().enumerate() {
        for right in profiles.iter().skip(left_index + 1) {
            let Some(group) = conflict_key(
                &left.group,
                &left.exclusive_groups,
                &right.group,
                &right.exclusive_groups,
            ) else {
                continue;
            };
            let left_message = format!("Conflicts with \"{}\" (mod group {group})", right.label);
            let right_message = format!("Conflicts with \"{}\" (mod group {group})", left.label);
            set_conflict_marker(&mut conflicts, left, left_message);
            set_conflict_marker(&mut conflicts, right, right_message);
        }
    }
    conflicts
}

fn set_conflict_marker(
    conflicts: &mut GoalConflicts,
    profile: &RequirementProfile,
    message: String,
) {
    let markers = if profile.weighted {
        &mut conflicts.weighted
    } else {
        &mut conflicts.required
    };
    if let Some(marker) = markers.get_mut(profile.index) {
        if marker.is_none() {
            *marker = Some(message);
        }
    }
}

fn picker_conflict(entry: &PoolMod, profiles: &[RequirementProfile]) -> Option<String> {
    for profile in profiles {
        if profile.group == entry.group {
            continue;
        }
        if let Some(group) = conflict_key(
            &entry.group,
            &entry.exclusive_groups,
            &profile.group,
            &profile.exclusive_groups,
        ) {
            return Some(format!(
                "Conflicts with \"{}\" (mod group {group})",
                profile.label
            ));
        }
    }
    None
}

fn tier_is_accepted(selected: Option<&SelectedMod>, tier: u32) -> bool {
    selected.is_some_and(|selected| selected.tier.is_some_and(|min_tier| tier <= min_tier))
}

fn apply_tier_selection(requirement: &mut Requirement, selection: &ModSelection) {
    requirement.slot = selection.slot;
    requirement.group = Some(selection.group.clone());
    requirement.affix = None;
    requirement.min_tier = Some(selection.tier);
    requirement.min_value = None;
    requirement.min_percentile = None;
    requirement.value_index = 0;
    requirement.value_average = false;
    requirement.value_checks.clear();
}

fn remove_duplicate_matches(
    requirements: &mut Vec<Requirement>,
    selection: &ModSelection,
    keep: Option<usize>,
) {
    let mut index = requirements.len();
    while index > 0 {
        index -= 1;
        if keep != Some(index) && requirement_matches_selection(&requirements[index], selection) {
            requirements.remove(index);
        }
    }
}

fn upsert_tier_selection(goal: &mut Goal, selection: &ModSelection, target_weighted: bool) -> bool {
    let target_same_tier = if target_weighted {
        goal.weighted.iter().any(|requirement| {
            requirement_matches_selection(requirement, selection)
                && requirement.min_tier == Some(selection.tier)
        })
    } else {
        goal.required.iter().any(|requirement| {
            requirement_matches_selection(requirement, selection)
                && requirement.min_tier == Some(selection.tier)
        })
    };
    if target_same_tier {
        goal.required
            .retain(|requirement| !requirement_matches_selection(requirement, selection));
        goal.weighted
            .retain(|requirement| !requirement_matches_selection(requirement, selection));
        return false;
    }

    if target_weighted {
        if let Some(index) = goal
            .weighted
            .iter()
            .position(|requirement| requirement_matches_selection(requirement, selection))
        {
            apply_tier_selection(&mut goal.weighted[index], selection);
            goal.required
                .retain(|requirement| !requirement_matches_selection(requirement, selection));
            remove_duplicate_matches(&mut goal.weighted, selection, Some(index));
            return true;
        }
    } else if let Some(index) = goal
        .required
        .iter()
        .position(|requirement| requirement_matches_selection(requirement, selection))
    {
        apply_tier_selection(&mut goal.required[index], selection);
        goal.weighted
            .retain(|requirement| !requirement_matches_selection(requirement, selection));
        remove_duplicate_matches(&mut goal.required, selection, Some(index));
        return true;
    }

    let mut requirement = if target_weighted {
        goal.required
            .iter()
            .find(|requirement| requirement_matches_selection(requirement, selection))
            .cloned()
    } else {
        goal.weighted
            .iter()
            .find(|requirement| requirement_matches_selection(requirement, selection))
            .cloned()
    }
    .unwrap_or_default();

    goal.required
        .retain(|requirement| !requirement_matches_selection(requirement, selection));
    goal.weighted
        .retain(|requirement| !requirement_matches_selection(requirement, selection));
    apply_tier_selection(&mut requirement, selection);
    if target_weighted {
        goal.weighted.push(requirement);
    } else {
        goal.required.push(requirement);
    }
    true
}

fn compact_value_label(template: &str, ordinal: Option<usize>, index: usize) -> String {
    let lower = template.to_ascii_lowercase();
    let armour = lower.contains("armour");
    let evasion = lower.contains("evasion");
    let energy_shield = lower.contains("energy shield");
    let mut base = if armour && evasion && energy_shield {
        "Armour/Evasion/ES".to_string()
    } else if armour && evasion {
        "Armour/Evasion".to_string()
    } else if armour && energy_shield {
        "Armour/ES".to_string()
    } else if evasion && energy_shield {
        "Evasion/ES".to_string()
    } else if energy_shield {
        "ES".to_string()
    } else if evasion {
        "Evasion".to_string()
    } else if armour {
        "Armour".to_string()
    } else if lower.contains("maximum life") || lower.contains(" to life") {
        "Life".to_string()
    } else if lower.contains("accuracy") {
        "Accuracy".to_string()
    } else if lower.contains("light radius") {
        "Light Radius".to_string()
    } else {
        let mut text = template.trim();
        loop {
            let before = text;
            for prefix in [
                "+#% ",
                "+# ",
                "+% ",
                "+ ",
                "#% ",
                "# ",
                "% ",
                "to ",
                "increased ",
                "adds ",
                "add ",
            ] {
                if let Some(rest) = text.strip_prefix(prefix) {
                    text = rest.trim_start();
                }
            }
            if text == before {
                break;
            }
        }
        if text.is_empty() {
            format!("Value {}", index + 1)
        } else {
            text.chars().take(24).collect()
        }
    };
    if let Some(ordinal) = ordinal {
        base.push_str(&format!(" [{ordinal}]"));
    }
    base
}

fn mod_value_options(entry: &PoolMod) -> Vec<(usize, String)> {
    let mut options = Vec::new();
    let mut labels: Vec<String> = Vec::new();
    let mut index = 0;
    for line in &entry.stat_lines {
        let count = line.ranges.len() + line.flat.len();
        for ordinal in 0..count {
            let mut label =
                compact_value_label(&line.template, (count > 1).then_some(ordinal + 1), index);
            if labels.iter().any(|existing| existing == &label) {
                label = format!("{label} [{}]", index + 1);
            }
            labels.push(label.clone());
            options.push((index, label));
            index += 1;
        }
    }
    options
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ValueBehavior {
    Index,
    First { index: usize },
    Average { first: usize },
}

fn value_behavior(entry: &PoolMod) -> ValueBehavior {
    let mut value_start = 0usize;
    let mut average = None;
    let mut first_defense = None;
    let mut first_physical = None;
    let mut has_stun = false;
    let mut has_accuracy = false;

    for line in &entry.stat_lines {
        let count = line.ranges.len() + line.flat.len();
        let lower = line.template.to_ascii_lowercase();
        let is_added_damage = count == 2
            && (lower.starts_with("adds ") || lower.contains(" added "))
            && lower.contains("damage");
        if average.is_none() && is_added_damage {
            average = Some(value_start);
        }
        if lower.contains("stun and block recovery") {
            has_stun = true;
        } else if count > 0 && first_defense.is_none() {
            first_defense = Some(value_start);
        }
        if lower.contains("physical damage") && count > 0 && first_physical.is_none() {
            first_physical = Some(value_start);
        }
        if lower.contains("accuracy rating") {
            has_accuracy = true;
        }
        value_start += count;
    }

    if let Some(first) = average {
        return ValueBehavior::Average { first };
    }
    if has_stun {
        if let Some(index) = first_defense {
            return ValueBehavior::First { index };
        }
    }
    if has_accuracy {
        if let Some(index) = first_physical {
            return ValueBehavior::First { index };
        }
    }
    ValueBehavior::Index
}

fn requirement_slot_label(slot: Slot) -> &'static str {
    match slot {
        Slot::Prefix => "Prefix",
        Slot::Suffix => "Suffix",
        Slot::Any => "Any",
    }
}

const REQ_INDEX_WIDTH: f32 = 28.0;
const REQ_SLOT_WIDTH: f32 = 48.0;
const REQ_TEXT_WIDTH: f32 = 150.0;
const REQ_QUALITY_WIDTH: f32 = 64.0;
const REQ_VALUE_WIDTH: f32 = 60.0;
const REQ_AVG_WIDTH: f32 = 30.0;
const REQ_IDX_WIDTH: f32 = 84.0;
const REQ_VALUE_FIELDS_WIDTH: f32 = 220.0;
const REQ_VALUE_FIELD_LABEL_WIDTH: f32 = 150.0;
const REQ_VALUE_FIELD_WIDTH: f32 = 60.0;
const REQ_WEIGHT_LABEL_WIDTH: f32 = 80.0;
const REQ_WEIGHT_FIELD_WIDTH: f32 = 50.0;

fn edit_goal(ui: &mut egui::Ui, goal: &mut Goal, pool: Option<&Pool>) {
    let conflicts = goal_conflict_markers(goal, pool);
    let has_required =
        !goal.required.is_empty() || CountKind::ALL.iter().any(|kind| kind.get(goal).is_some());
    if has_required {
        ui.separator();
        ui.label("Required");
        edit_count_requirements(ui, goal);
        edit_requirement_rows(ui, &mut goal.required, false, pool, &conflicts.required);
    }
    if !goal.weighted.is_empty() {
        ui.separator();
        ui.label(egui::RichText::new("Weighted").strong());
        let (value_width, extra_width) = {
            let first = &goal.weighted[0];
            let entry = matching_pool_mod(first, pool);
            (
                requirement_value_width(first, entry),
                requirement_extra_width(first, entry),
            )
        };
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            let height = ui.spacing().interact_size.y;
            ui.allocate_space(egui::vec2(REQ_INDEX_WIDTH, height));
            ui.allocate_space(egui::vec2(REQ_SLOT_WIDTH, height));
            ui.allocate_space(egui::vec2(REQ_TEXT_WIDTH, height));
            ui.allocate_space(egui::vec2(REQ_QUALITY_WIDTH, height));
            if value_width > 0.0 {
                ui.allocate_space(egui::vec2(value_width, height));
            }
            if extra_width > 0.0 {
                ui.allocate_space(egui::vec2(extra_width, height));
            }
            ui.allocate_ui_with_layout(
                egui::vec2(REQ_WEIGHT_LABEL_WIDTH, height),
                egui::Layout::right_to_left(egui::Align::Center),
                |ui| {
                    ui.label("Min Weight");
                },
            );
            ui.add_sized(
                [REQ_WEIGHT_FIELD_WIDTH, height],
                egui::DragValue::new(&mut goal.min_score).range(0..=1000),
            );
        });
        edit_requirement_rows(ui, &mut goal.weighted, true, pool, &conflicts.weighted);
    }
}

fn uses_per_value_fields(requirement: &Requirement, entry: Option<&PoolMod>) -> bool {
    let Some(entry) = entry else {
        return false;
    };
    QualityMode::from_requirement(requirement) == QualityMode::Value
        && value_behavior(entry) == ValueBehavior::Index
        && mod_value_options(entry).len() > 1
}

fn requirement_value_width(requirement: &Requirement, entry: Option<&PoolMod>) -> f32 {
    if QualityMode::from_requirement(requirement) == QualityMode::Any
        || uses_per_value_fields(requirement, entry)
    {
        0.0
    } else {
        REQ_VALUE_WIDTH
    }
}

fn requirement_extra_width(requirement: &Requirement, entry: Option<&PoolMod>) -> f32 {
    if uses_per_value_fields(requirement, entry) {
        return REQ_VALUE_FIELDS_WIDTH;
    }
    match QualityMode::from_requirement(requirement) {
        QualityMode::Any | QualityMode::Tier => 0.0,
        QualityMode::Value => match entry.map(value_behavior).unwrap_or(ValueBehavior::Index) {
            ValueBehavior::First { .. } => 0.0,
            ValueBehavior::Average { .. } => REQ_AVG_WIDTH,
            ValueBehavior::Index => {
                if entry.is_some() {
                    0.0
                } else {
                    REQ_IDX_WIDTH
                }
            }
        },
    }
}

fn ensure_per_value_checks(requirement: &mut Requirement, options: &[(usize, String)]) {
    if requirement.min_value.is_some() || requirement.min_percentile.is_some() {
        let legacy_index = requirement.value_index;
        if !requirement
            .value_checks
            .iter()
            .any(|check| check.value_index == legacy_index)
        {
            requirement.value_checks.push(ValueCheck {
                value_index: legacy_index,
                min_value: requirement.min_value.unwrap_or(0.0),
                min_percentile: requirement.min_percentile,
                value_average: requirement.value_average,
                label: options
                    .iter()
                    .find(|(index, _)| *index == legacy_index)
                    .map(|(_, label)| label.clone()),
            });
        }
    }
    requirement.min_value = None;
    requirement.min_percentile = None;
    requirement.value_average = false;
    for (value_index, label) in options {
        if let Some(check) = requirement
            .value_checks
            .iter_mut()
            .find(|check| check.value_index == *value_index)
        {
            check.label = Some(label.clone());
        } else {
            requirement.value_checks.push(ValueCheck {
                value_index: *value_index,
                min_value: 0.0,
                min_percentile: None,
                value_average: false,
                label: Some(label.clone()),
            });
        }
    }
    requirement
        .value_checks
        .retain(|check| options.iter().any(|(index, _)| *index == check.value_index));
    requirement
        .value_checks
        .sort_by_key(|check| check.value_index);
}

fn per_value_fields_ui(
    ui: &mut egui::Ui,
    requirement: &mut Requirement,
    options: &[(usize, String)],
    height: f32,
) {
    ensure_per_value_checks(requirement, options);
    let spacing = ui.spacing().item_spacing.y;
    let rows = options.len();
    let fields_height = rows as f32 * height + rows.saturating_sub(1) as f32 * spacing;
    ui.allocate_ui_with_layout(
        egui::vec2(REQ_VALUE_FIELDS_WIDTH, fields_height),
        egui::Layout::top_down(egui::Align::Min),
        |ui| {
            for (value_index, _) in options {
                let Some(check) = requirement
                    .value_checks
                    .iter_mut()
                    .find(|check| check.value_index == *value_index)
                else {
                    continue;
                };
                let label = check.label.clone().unwrap_or_default();
                ui.horizontal(|ui| {
                    ui.add_sized(
                        [REQ_VALUE_FIELD_LABEL_WIDTH, height],
                        egui::Label::new(label),
                    );
                    ui.add_sized(
                        [REQ_VALUE_FIELD_WIDTH, height],
                        egui::DragValue::new(&mut check.min_value)
                            .range(0.0..=1_000_000.0)
                            .speed(1.0),
                    )
                    .on_hover_text("0 means no minimum");
                });
            }
        },
    );
}

/// Pseudo-mod rows for the selected count constraints. They live in the
/// required list so counts are authored the same way as every other goal.
fn edit_count_requirements(ui: &mut egui::Ui, goal: &mut Goal) {
    for kind in CountKind::ALL {
        let Some(value) = kind.get(goal) else {
            continue;
        };
        let mut value = value;
        let mut remove = false;
        ui.push_id(("count_requirement", kind.label()), |ui| {
            ui.horizontal(|ui| {
                ui.label(format!("{:?}", kind.slot()));
                ui.label(kind.label());
                ui.add(egui::DragValue::new(&mut value).range(1..=3));
                if ui.button("Remove").clicked() {
                    remove = true;
                }
            });
        });
        kind.set(goal, (!remove).then_some(value));
    }
}

fn edit_requirement_rows(
    ui: &mut egui::Ui,
    requirements: &mut Vec<Requirement>,
    weighted: bool,
    pool: Option<&Pool>,
    conflicts: &[Option<String>],
) {
    let mut remove = None;
    for (index, requirement) in requirements.iter_mut().enumerate() {
        let entry = matching_pool_mod(requirement, pool);
        let options = entry.map(mod_value_options).unwrap_or_default();
        let mod_text = entry
            .map(pool_mod_text)
            .unwrap_or_else(|| requirement_identity(requirement));
        let identity = requirement_identity(requirement);
        let conflict = conflicts.get(index).and_then(|marker| marker.as_deref());
        ui.push_id((weighted, index), |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                let height = ui.spacing().interact_size.y;
                ui.add_sized(
                    [REQ_INDEX_WIDTH, height],
                    egui::Label::new(format!("{}.", index + 1)),
                );
                read_only_textbox(
                    ui,
                    requirement_slot_label(requirement.slot),
                    REQ_SLOT_WIDTH,
                    "Mod slot",
                );
                let text_response = read_only_textbox(ui, &mod_text, REQ_TEXT_WIDTH, &identity);
                if let Some(conflict) = conflict {
                    text_response.on_hover_text(conflict);
                }

                let mut mode = QualityMode::from_requirement(requirement);
                ui.allocate_ui_with_layout(
                    egui::vec2(REQ_QUALITY_WIDTH, height),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        egui::ComboBox::from_id_salt((weighted, index, "quality"))
                            .selected_text(mode.label())
                            .width(REQ_QUALITY_WIDTH)
                            .show_ui(ui, |ui| {
                                ui.selectable_value(&mut mode, QualityMode::Any, "Any");
                                ui.selectable_value(&mut mode, QualityMode::Tier, "Tier");
                                ui.selectable_value(&mut mode, QualityMode::Value, "Value");
                            });
                    },
                );
                if mode != QualityMode::from_requirement(requirement) {
                    mode.apply(requirement);
                }

                match mode {
                    QualityMode::Any => {}
                    QualityMode::Tier => {
                        let max_tier = pool
                            .and_then(|pool| pool.requirement_max_tier(requirement))
                            .unwrap_or(1_000);
                        let mut tier = requirement.min_tier.unwrap_or(1);
                        if ui
                            .add_sized(
                                [REQ_VALUE_WIDTH, height],
                                egui::DragValue::new(&mut tier)
                                    .range(1..=max_tier)
                                    // Only clamp user edits so loading a plan at a
                                    // different item level never rewrites tiers.
                                    .clamp_existing_to_range(false),
                            )
                            .changed()
                        {
                            requirement.min_tier = Some(tier);
                        }
                    }
                    QualityMode::Value => {
                        let per_value_fields = uses_per_value_fields(requirement, entry);
                        if !per_value_fields {
                            let bounds =
                                pool.and_then(|pool| pool.requirement_value_bounds(requirement));
                            let mut value = requirement.min_value.unwrap_or(1.0);
                            let mut drag = egui::DragValue::new(&mut value).speed(1.0);
                            if let Some((low, high)) = bounds {
                                drag = drag
                                    .range(low..=high)
                                    // Only clamp user edits so loading a plan at a
                                    // different item level never rewrites values.
                                    .clamp_existing_to_range(false);
                            }
                            if ui.add_sized([REQ_VALUE_WIDTH, height], drag).changed() {
                                requirement.min_value = Some(value);
                            }
                        }
                        match entry.map(value_behavior).unwrap_or(ValueBehavior::Index) {
                            ValueBehavior::First { index: first } => {
                                requirement.value_index = first;
                                requirement.value_average = false;
                            }
                            ValueBehavior::Average { first } => {
                                requirement.value_index = first;
                                requirement.value_average = true;
                                ui.add_sized([REQ_AVG_WIDTH, height], egui::Label::new("avg"));
                            }
                            ValueBehavior::Index => {
                                requirement.value_average = false;
                                if per_value_fields {
                                    per_value_fields_ui(ui, requirement, &options, height);
                                } else if entry.is_some() {
                                    requirement.value_index = 0;
                                } else {
                                    ui.allocate_ui_with_layout(
                                        egui::vec2(REQ_IDX_WIDTH, height),
                                        egui::Layout::left_to_right(egui::Align::Center),
                                        |ui| {
                                            ui.label("Idx");
                                            ui.add_sized(
                                                [REQ_VALUE_WIDTH, height],
                                                egui::DragValue::new(&mut requirement.value_index)
                                                    .range(0..=8),
                                            );
                                        },
                                    );
                                }
                            }
                        }
                    }
                }

                if weighted {
                    ui.allocate_ui_with_layout(
                        egui::vec2(REQ_WEIGHT_LABEL_WIDTH, height),
                        egui::Layout::right_to_left(egui::Align::Center),
                        |ui| {
                            ui.label("Weight");
                        },
                    );
                    ui.add_sized(
                        [REQ_WEIGHT_FIELD_WIDTH, height],
                        egui::DragValue::new(&mut requirement.weight).range(1..=100),
                    );
                }
                if let Some(conflict) = conflict {
                    ui.label(egui::RichText::new("\u{26a0}").color(ui.visuals().warn_fg_color))
                        .on_hover_text(conflict);
                }
                if ui.button("Remove").clicked() {
                    remove = Some(index);
                }
            });
        });
    }
    if let Some(index) = remove {
        requirements.remove(index);
    }
}

fn load_ui_data(cache: &Path) -> Result<PobData, String> {
    if poe_data::cache_is_current(cache) {
        match load_cache(cache) {
            Ok(data) => return Ok(data),
            Err(error) => {
                let _ = std::fs::remove_file(cache);
                eprintln!(
                    "Data cache {} could not be decoded ({error}); rebuilding...",
                    cache.display()
                );
            }
        }
    }
    poe_data::ensure_cache_with_groups(
        Path::new(DATA_LOCK),
        Path::new(DATA_DIR),
        Path::new(GROUPS_LOCK),
        Path::new(GROUPS_DIR),
        cache,
        None,
    )
    .map_err(|error| error.to_string())?;
    load_cache(cache).map_err(|error| error.to_string())
}

fn validate_build_plan(data: &PobData, plan: &BuildPlan) -> Result<String, String> {
    let summary = plan.validate(data).map_err(|error| error.to_string())?;
    let pool = plan.pool(data).map_err(|error| error.to_string())?;
    let mut out = format!(
        "Plan: {}\nBase: {}\nItem level: {}\nUnrestricted: {}\nInfluences: {}\nTags: {}\nPool: {} prefixes, {} suffixes\nSteps: {}\n",
        plan.name,
        summary.base,
        summary.item_level,
        plan.base.unrestricted,
        if plan.base.influences.is_empty() {
            "none".to_string()
        } else {
            plan.base
                .influences
                .iter()
                .map(|influence| influence.display())
                .collect::<Vec<_>>()
                .join(", ")
        },
        summary.base_tags.join(", "),
        summary.prefixes,
        summary.suffixes,
        summary.steps
    );
    for (index, step) in plan.steps.iter().enumerate() {
        let mode = if step.automatic_success {
            " | auto accept"
        } else {
            ""
        };
        if step.automatic_success {
            out.push_str(&format!(
                "  {}. {} ({}{}) on_success -> {}\n",
                index + 1,
                step.name,
                step.action.label(),
                mode,
                step.on_success
            ));
        } else {
            out.push_str(&format!(
                "  {}. {} ({}{}) on_success -> {} | on_fail -> {}\n",
                index + 1,
                step.name,
                step.action.label(),
                mode,
                step.on_success,
                step.on_fail
            ));
        }
    }
    for warning in plan.warnings() {
        out.push_str(&format!("  warning: {warning}\n"));
    }
    for (index, estimate) in analytic_estimates(plan, &pool).into_iter().enumerate() {
        if let Some(estimate) = estimate {
            out.push_str(&format!(
                "  p{}: {:.4}% | expected {} | confidence {}\n",
                index + 1,
                estimate.p_success.unwrap_or(0.0) * 100.0,
                estimate
                    .expected_attempts
                    .map(|value| format!("{value:.2}"))
                    .unwrap_or_else(|| "-".to_string()),
                estimate
                    .confidence_attempts
                    .map(|value| value.to_string())
                    .unwrap_or_else(|| "-".to_string())
            ));
        }
    }
    out.push_str("Plan is valid.\n");
    Ok(out)
}

fn run_simulation_worker(
    data: Arc<PobData>,
    plan: BuildPlan,
    limit: BuildSimLimit,
    seed: u64,
    cancel: Arc<AtomicBool>,
    sender: Sender<WorkerMessage>,
) {
    let plan_name = plan.name.clone();
    let compute_costs = plan.options.compute_costs;
    let confidence = plan.options.confidence;
    let start = Instant::now();
    let mut last_emit = start;
    let mut first_emit = true;
    let progress_sender = sender.clone();
    let result = {
        let mut on_progress = |progress: &BuildSimProgress<'_>| {
            if !first_emit && last_emit.elapsed() < SIMULATION_PROGRESS_INTERVAL {
                return;
            }
            first_emit = false;
            last_emit = Instant::now();
            let text = format_simulation_progress(
                progress,
                &plan_name,
                seed,
                limit,
                compute_costs,
                confidence,
                start.elapsed(),
            );
            let _ = progress_sender.send(WorkerMessage::SimulationProgress(text));
        };
        simulate_build_streaming(
            &data,
            plan,
            limit,
            seed,
            None,
            Some(&cancel),
            Some(&mut on_progress),
        )
    };
    let text = match result {
        Ok(report) => format_simulation_report(&report, compute_costs),
        Err(SimError::Cancelled) => "Simulation stopped before any runs completed.".to_string(),
        Err(error) => format!("Simulation failed: {error}"),
    };
    let _ = sender.send(WorkerMessage::Simulated(Ok(text)));
}

struct SimulationDisplay<'a> {
    plan_name: &'a str,
    seed: u64,
    limit: BuildSimLimit,
    completed_runs: u64,
    total_attempts: u64,
    successes: u64,
    mean_attempts: f64,
    mean_cost: f64,
    mean_currency: &'a BTreeMap<String, f64>,
    steps: &'a [StepEstimate],
    compute_costs: bool,
    elapsed: Option<Duration>,
    cancelled: bool,
    truncated: bool,
}

fn format_simulation_report(
    report: &poe_craft::BuildSimulationReport,
    compute_costs: bool,
) -> String {
    let display = SimulationDisplay {
        plan_name: &report.plan_name,
        seed: report.seed,
        limit: report.limit,
        completed_runs: report.completed_runs,
        total_attempts: report.total_attempts,
        successes: report.successes,
        mean_attempts: report.mean_attempts,
        mean_cost: report.mean_cost,
        mean_currency: &report.mean_currency,
        steps: &report.steps,
        compute_costs,
        elapsed: None,
        cancelled: report.cancelled,
        truncated: report.truncated,
    };
    format_simulation_text(&display)
}

fn format_simulation_progress(
    progress: &BuildSimProgress<'_>,
    plan_name: &str,
    seed: u64,
    limit: BuildSimLimit,
    compute_costs: bool,
    confidence: f64,
    elapsed: Duration,
) -> String {
    let completed_runs = progress.completed_runs;
    let mean_attempts = if completed_runs > 0 {
        progress.total_attempts as f64 / completed_runs as f64
    } else {
        0.0
    };
    let mean_cost = if completed_runs > 0 {
        progress.total_cost / completed_runs as f64
    } else {
        0.0
    };
    let mean_currency = if completed_runs > 0 {
        progress
            .total_currency
            .to_map()
            .into_iter()
            .map(|(name, value)| (name, value / completed_runs as f64))
            .collect()
    } else {
        BTreeMap::new()
    };
    let steps = progress
        .step_actions
        .iter()
        .zip(progress.step_accepts.iter())
        .enumerate()
        .map(|(index, (actions, accepts))| {
            let p = (*actions > 0).then_some(*accepts as f64 / *actions as f64);
            StepEstimate {
                step_index: index,
                p_success: p,
                source: EstimateSource::MonteCarlo,
                expected_attempts: p.and_then(expected_attempts),
                confidence_attempts: p.and_then(|p| attempts_for_confidence(p, confidence)),
                actions: *actions,
                accepts: *accepts,
                note: None,
            }
        })
        .collect::<Vec<_>>();
    let display = SimulationDisplay {
        plan_name,
        seed,
        limit,
        completed_runs,
        total_attempts: progress.total_attempts,
        successes: progress.successes,
        mean_attempts,
        mean_cost,
        mean_currency: &mean_currency,
        steps: &steps,
        compute_costs,
        elapsed: Some(elapsed),
        cancelled: false,
        truncated: false,
    };
    format_simulation_text(&display)
}

fn format_simulation_text(display: &SimulationDisplay<'_>) -> String {
    let mut out = String::new();
    if let Some(elapsed) = display.elapsed {
        out.push_str(&format!(
            "Simulating... elapsed {:.1}s\n",
            elapsed.as_secs_f64()
        ));
    }
    out.push_str(&format!(
        "Plan: {}\nSeed: {}\n",
        display.plan_name, display.seed
    ));
    match display.limit {
        BuildSimLimit::Runs(requested) => out.push_str(&format!(
            "Runs: {} completed / {requested} requested\n",
            display.completed_runs
        )),
        BuildSimLimit::Items(target) => out.push_str(&format!(
            "Items: {} succeeded / {target} target ({} runs)\n",
            display.successes, display.completed_runs
        )),
        BuildSimLimit::Attempts(target) => out.push_str(&format!(
            "Attempts: {} / {target} target ({} runs)\n",
            display.total_attempts, display.completed_runs
        )),
    }
    out.push_str(&format!(
        "Success rate: {:.4}% ({}/{} attempts)\nAttempts: mean {:.2}\n",
        if display.total_attempts > 0 {
            display.successes as f64 / display.total_attempts as f64 * 100.0
        } else {
            0.0
        },
        display.successes,
        display.total_attempts,
        display.mean_attempts
    ));
    if display.compute_costs {
        out.push_str(&format!("Cost: mean {:.3} chaos\n", display.mean_cost));
    }
    out.push_str(&format!(
        "Currency/run: {}\n",
        format_currency_map(display.mean_currency)
    ));
    if display.elapsed.is_none() {
        if display.cancelled {
            out.push_str("Stopped by user.\n");
        } else if display.truncated {
            out.push_str("Stopped at the attempt safety cap.\n");
        }
    }
    out.push_str("Steps:\n");
    for step in display.steps {
        out.push_str(&format!(
            "  {}: p={} expected {} confidence {} | actions {} accepts {}\n",
            step.step_index + 1,
            step.p_success
                .map(|value| format!("{:.4}%", value * 100.0))
                .unwrap_or_else(|| "-".to_string()),
            step.expected_attempts
                .map(|value| format!("{value:.2}"))
                .unwrap_or_else(|| "-".to_string()),
            step.confidence_attempts
                .map(|value| value.to_string())
                .unwrap_or_else(|| "-".to_string()),
            step.actions,
            step.accepts
        ));
    }
    out
}

fn format_currency_map(map: &std::collections::BTreeMap<String, f64>) -> String {
    if map.is_empty() {
        return "-".to_string();
    }
    map.iter()
        .map(|(name, value)| format!("{name} {value:.2}"))
        .collect::<Vec<_>>()
        .join(", ")
}

struct SessionRequest {
    cache: PathBuf,
    plan: PathBuf,
    calibration: PathBuf,
    delays: PathBuf,
    log_dir: PathBuf,
    config: PathBuf,
    dry_run: bool,
    max_steps: u32,
    max_seconds: u64,
    max_cost: Option<f64>,
    verify_currency: bool,
    hold_currency: bool,
    item_anchor: Option<(i32, i32)>,
    cancel: Arc<AtomicBool>,
    sender: Sender<WorkerMessage>,
}

enum SessionResult {
    Preview(Result<String, String>),
    Ran(Box<Result<SessionReport, String>>),
}

fn run_session(request: SessionRequest) -> SessionResult {
    match run_session_inner(&request) {
        Ok(SessionResult::Preview(text)) => SessionResult::Preview(text),
        Ok(SessionResult::Ran(result)) => SessionResult::Ran(result),
        Err(error) => {
            if request.dry_run {
                SessionResult::Preview(Err(error))
            } else {
                SessionResult::Ran(Box::new(Err(error)))
            }
        }
    }
}

fn run_session_inner(request: &SessionRequest) -> Result<SessionResult, String> {
    let data = load_ui_data(&request.cache)?;
    let plan = PlanFile::load(&request.plan).map_err(|error| error.to_string())?;
    let calibration = Calibration::load(&request.calibration).map_err(|error| error.to_string())?;
    let used_currencies = plan_currencies(&plan).unwrap_or_else(|| Currency::LEGACY.to_vec());
    if !request.dry_run {
        let required = used_currencies
            .iter()
            .map(|currency| currency.key())
            .collect::<Vec<_>>();
        let missing = calibration.missing(&required);
        if !missing.is_empty() {
            return Err(format!(
                "Calibration is incomplete; missing sources: {}.",
                missing.join(", ")
            ));
        }
    }
    let delays =
        DelaySettings::load_or_default(&request.delays).map_err(|error| error.to_string())?;
    let config = AppConfig::load_or_default(&request.config).map_err(|error| error.to_string())?;
    let hotkeys = config.hotkeys.parse().map_err(|error| error.to_string())?;
    let mut game = Win32Game::find(&calibration.game_title).map_err(|error| error.to_string())?;
    game.set_action_delay(delays.action);
    game.set_post_click_settle(delays.post_click_ms);
    game.apply_hotkeys(hotkeys);
    let info = game.window_info().map_err(|error| error.to_string())?;
    let item_anchor = match request.item_anchor {
        Some((x, y)) => Some(
            NormPoint::from_screen(
                x,
                y,
                info.origin_x,
                info.origin_y,
                info.client_width,
                info.client_height,
            )
            .ok_or_else(|| {
                "the captured item anchor is outside the game client area".to_string()
            })?,
        ),
        None => None,
    };
    let mut io = Win32GameIo::new(game, calibration, Some(request.calibration.clone()))
        .map_err(|error| format!("loading vision templates: {error}"))?;
    io.set_diagnostics_dir(request.log_dir.clone());
    match item_anchor {
        Some(point) => io.set_item_anchor(point),
        None if io.calibration.item.is_none() => {
            return Err(
                "No item anchor. Hover the item in game and press the start hotkey.".to_string(),
            )
        }
        None => {}
    }
    io.validate_item_anchor(&used_currencies)
        .map_err(|error| error.to_string())?;
    io.game.focus().map_err(|error| error.to_string())?;
    if !request.dry_run {
        io.start_guard_monitor()
            .map_err(|error| format!("panel guard: {error}"))?;
    }

    let config = SessionConfig {
        max_steps: request.max_steps,
        max_currency_actions: request.max_steps.saturating_mul(2).max(2),
        max_seconds: request.max_seconds,
        max_cost: request.max_cost,
        max_same_fingerprint: 3,
        verify_currency: request.verify_currency,
        hold_currency: request.hold_currency,
        require_foreground: true,
    };

    if request.dry_run {
        let mut session = CraftSession::new(plan, &data, &mut io, config, None)
            .map_err(|error| error.to_string())?;
        let preview = session.preview().map_err(|error| error.to_string())?;
        return Ok(SessionResult::Preview(Ok(format_preview(&preview))));
    }

    let epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or_default();
    let log_path = request.log_dir.join(format!("session-{epoch}.jsonl"));
    let logger = SessionLogger::create(&log_path).map_err(|error| error.to_string())?;
    let mut session = CraftSession::new(plan, &data, &mut io, config, Some(logger))
        .map_err(|error| error.to_string())?;
    let sender = request.sender.clone();
    session.set_progress_sink(Box::new(move |progress| {
        let _ = sender.send(WorkerMessage::Progress(progress));
    }));
    session.set_cancel_flag(request.cancel.clone());
    let result = session.run().map_err(|error| error.to_string());
    Ok(SessionResult::Ran(Box::new(result)))
}

fn format_preview(preview: &poe_session::PreviewReport) -> String {
    let mut out = format!(
        "Item: {} / {} | {:?}\nGoal: {} | score {}/{} | required {}/{}\nNext: {}\n",
        preview.item.item_class.as_deref().unwrap_or("?"),
        preview.item.name.as_deref().unwrap_or("?"),
        preview.item.rarity,
        if preview.evaluation.satisfied {
            "satisfied"
        } else {
            "not satisfied"
        },
        preview.evaluation.score,
        preview.min_score,
        preview.evaluation.required_matched,
        preview.evaluation.required_total,
        preview.next_action
    );
    if let (Some(index), Some(name), Some(total)) = (
        preview.step_index,
        preview.step_name.as_deref(),
        preview.step_total,
    ) {
        out.push_str(&format!("Step: {}/{total} | {name}\n", index + 1));
    }
    if !preview.currencies.is_empty() {
        out.push_str(&format!(
            "Currencies: {}\n",
            preview
                .currencies
                .iter()
                .map(|currency| currency.label())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    out
}

fn format_report(report: &SessionReport) -> String {
    let mut out = format!(
        "Session: {} ({:?})\nSteps: {} | actions: {} | elapsed: {:.1}s\n",
        if report.success { "success" } else { "stopped" },
        report.stop_reason,
        report.steps,
        report.currency_actions,
        report.elapsed_seconds
    );
    out.push_str(&format!(
        "Final item: {} / {} | goal: {}\n",
        report.final_item.item_class.as_deref().unwrap_or("?"),
        report.final_item.name.as_deref().unwrap_or("?"),
        if report.final_evaluation.satisfied {
            "satisfied"
        } else {
            "not satisfied"
        }
    ));
    if !report.currency_used.is_empty() {
        out.push_str(&format!(
            "Currency used: {}\n",
            report
                .currency_used
                .iter()
                .map(|(currency, count)| format!("{currency} {count}"))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if let Some(path) = &report.log_path {
        out.push_str(&format!("Log: {}\n", path.display()));
    }
    for warning in &report.warnings {
        out.push_str(&format!("Warning: {warning}\n"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use poe_data::{ClusterJewel, ClusterSkill};

    #[test]
    fn tray_icon_asset_decodes() {
        let data = eframe::icon_data::from_png_bytes(include_bytes!("../assets/poe-crafter.png"))
            .expect("tray icon must be a supported PNG");
        assert!(data.width > 0 && data.height > 0);
        tray_icon::Icon::from_rgba(data.rgba, data.width, data.height)
            .expect("tray icon RGBA must be valid");
    }

    fn base(name: &str, item_class: &str, sub_type: Option<&str>, tags: &[&str]) -> BaseItem {
        BaseItem {
            name: name.to_string(),
            item_class: item_class.to_string(),
            sub_type: sub_type.map(str::to_string),
            tags: tags.iter().map(|tag| tag.to_string()).collect(),
            influence_tags: BTreeMap::new(),
            implicit_mod_types: vec![],
            implicit_ids: vec![],
            level_req: None,
            str_req: None,
            dex_req: None,
            int_req: None,
        }
    }

    fn data() -> PobData {
        PobData {
            bases: vec![
                base("Lapis Amulet", "Amulet", None, &["amulet", "default"]),
                base(
                    "Titanium Spirit Shield",
                    "Shield",
                    None,
                    &["armour", "default", "shield", "int_armour", "int_shield"],
                ),
                base(
                    "Twig Spirit Shield",
                    "Shield",
                    Some("Energy Shield"),
                    &["armour", "default", "focus", "int_armour", "shield"],
                ),
                base(
                    "Bone Spirit Shield",
                    "Shield",
                    Some("Energy Shield"),
                    &[
                        "armour",
                        "default",
                        "focus",
                        "focus_can_roll_minion_modifiers",
                        "int_armour",
                        "shield",
                    ],
                ),
                base(
                    "Iron Gauntlets",
                    "Gloves",
                    Some("Armour"),
                    &["armour", "default", "gloves", "str_armour"],
                ),
                base(
                    "Zealot Gloves",
                    "Gloves",
                    Some("Armour"),
                    &["armour", "default", "gloves", "str_dex_armour"],
                ),
                base(
                    "Sharktooth Arrow Quiver",
                    "Quiver",
                    None,
                    &["default", "quiver"],
                ),
                base("Rugged Quiver", "Quiver", None, &["default", "quiver"]),
                base(
                    "Bastard Sword",
                    "Two Handed Sword",
                    None,
                    &["default", "sword", "two_hand_weapon", "twohand", "weapon"],
                ),
                base(
                    "Fiend Dagger",
                    "Dagger",
                    None,
                    &[
                        "attack_dagger",
                        "dagger",
                        "default",
                        "one_hand_weapon",
                        "onehand",
                        "weapon",
                    ],
                ),
                base(
                    "Boot Blade",
                    "Dagger",
                    Some("Rune Dagger"),
                    &["dagger", "default", "one_hand_weapon", "onehand", "weapon"],
                ),
                base(
                    "Primitive Staff",
                    "Staff",
                    None,
                    &["default", "staff", "two_hand_weapon", "twohand", "weapon"],
                ),
                base(
                    "Iron Staff",
                    "Staff",
                    Some("Warstaff"),
                    &[
                        "attack_staff",
                        "default",
                        "staff",
                        "two_hand_weapon",
                        "twohand",
                        "warstaff",
                        "weapon",
                    ],
                ),
                base(
                    "Random Two Hand Sword",
                    "Two Handed Sword",
                    None,
                    &["default"],
                ),
                base(
                    "Small Cluster Jewel",
                    "Jewel",
                    Some("Cluster"),
                    &["default", "expansion_jewel_small", "jewel", "not_for_sale"],
                ),
            ],
            cluster_jewels: BTreeMap::from([(
                "Small Cluster Jewel".to_string(),
                ClusterJewel {
                    size: "Small".to_string(),
                    skills: vec![ClusterSkill {
                        name: "Life".to_string(),
                        tag: "affliction_maximum_life".to_string(),
                        enchant: vec![
                            "Added Small Passive Skills grant: 4% increased maximum Life"
                                .to_string(),
                        ],
                    }],
                },
            )]),
            ..PobData::default()
        }
    }

    #[test]
    fn base_tree_groups_classes_and_subtypes() {
        let (root, paths) = build_base_tree(&data());
        assert_eq!(
            path_labels(&root, &paths["Lapis Amulet"]),
            "Jewelry / Amulet"
        );
        assert_eq!(
            path_labels(&root, &paths["Titanium Spirit Shield"]),
            "Offhand / Shield / Shield (INT)"
        );
        assert_eq!(
            path_labels(&root, &paths["Iron Gauntlets"]),
            "Gloves / Gloves (STR)"
        );
        assert_eq!(
            path_labels(&root, &paths["Zealot Gloves"]),
            "Gloves / Gloves (STR/DEX)"
        );
        assert_eq!(
            path_labels(&root, &paths["Sharktooth Arrow Quiver"]),
            "Offhand / Quiver"
        );
        assert_eq!(paths["Sharktooth Arrow Quiver"], paths["Rugged Quiver"]);
        assert_eq!(
            path_labels(&root, &paths["Bone Spirit Shield"]),
            "Offhand / Shield / Shield (MINION)"
        );
        assert_eq!(
            path_labels(&root, &paths["Twig Spirit Shield"]),
            "Offhand / Shield / Shield (INT)"
        );
        assert_eq!(
            path_labels(&root, &paths["Bastard Sword"]),
            "Weapons / Two-Handed / Two Handed Sword"
        );
        assert_eq!(
            path_labels(&root, &paths["Fiend Dagger"]),
            "Weapons / One-Handed / Dagger"
        );
        assert_eq!(
            path_labels(&root, &paths["Boot Blade"]),
            "Weapons / One-Handed / Rune Dagger"
        );
        assert_eq!(
            path_labels(&root, &paths["Primitive Staff"]),
            "Weapons / Two-Handed / Staff"
        );
        assert_eq!(
            path_labels(&root, &paths["Iron Staff"]),
            "Weapons / Two-Handed / Warstaff"
        );
        assert!(!paths.contains_key("Random Two Hand Sword"));
        assert_eq!(
            path_labels(&root, &paths["Small Cluster Jewel"]),
            "Jewels / Cluster Jewel / Small Cluster Jewel"
        );
        let leaf = leaf_at(&root, &paths["Iron Gauntlets"]).unwrap();
        assert_eq!(leaf.item_class, "Gloves");
        assert!(leaf.tags.contains(&"str_armour".to_string()));
        let shield = leaf_at(&root, &paths["Titanium Spirit Shield"]).unwrap();
        assert_eq!(shield.label, "Shield (INT)");
        assert!(shield.tags.contains(&"int_armour".to_string()));
        let minion = leaf_at(&root, &paths["Bone Spirit Shield"]).unwrap();
        assert!(minion
            .tags
            .contains(&"focus_can_roll_minion_modifiers".to_string()));
        let dagger = leaf_at(&root, &paths["Fiend Dagger"]).unwrap();
        assert!(dagger.tags.contains(&"attack_dagger".to_string()));
        let rune_dagger = leaf_at(&root, &paths["Boot Blade"]).unwrap();
        assert!(!rune_dagger.tags.contains(&"attack_dagger".to_string()));
        let staff = leaf_at(&root, &paths["Primitive Staff"]).unwrap();
        assert!(!staff.tags.contains(&"warstaff".to_string()));
        let warstaff = leaf_at(&root, &paths["Iron Staff"]).unwrap();
        assert!(warstaff.tags.contains(&"warstaff".to_string()));
    }

    #[test]
    fn base_tree_search_resolves_class_leaf() {
        let (root, _) = build_base_tree(&data());
        let (path, leaf) =
            find_leaf_by_class_tags(&root, "Shield", &["int_armour".to_string()]).unwrap();
        assert_eq!(leaf.label, "Shield (INT)");
        assert_eq!(path_labels(&root, &path), "Offhand / Shield / Shield (INT)");
    }

    #[test]
    fn search_variants_handle_plural_class_names() {
        assert!(search_variants("Warstaves").contains(&"warstaff".to_string()));
        assert!(search_variants("Swords").contains(&"sword".to_string()));
        assert!(search_variants("Axes").contains(&"axe".to_string()));
        assert!(search_variants("Staves").contains(&"staff".to_string()));
    }

    #[test]
    fn cluster_enchantment_choice_updates_base_tags() {
        let mut state = BuilderState::new(Arc::new(data()));
        let path = state.base_paths["Small Cluster Jewel"].clone();
        state.set_base_path(path);
        assert!(state
            .plan
            .base
            .tags
            .contains(&"affliction_maximum_life".to_string()));
        assert!(state
            .plan
            .base
            .tags
            .contains(&"expansion_jewel_small".to_string()));

        let leaf = state.base_leaf.clone().unwrap();
        let choices = state.cosmetic_bases(&leaf);
        let plain = choices
            .iter()
            .find(|choice| choice.tag.is_none())
            .cloned()
            .unwrap();
        state.set_cosmetic_base(plain);
        assert!(!state
            .plan
            .base
            .tags
            .contains(&"affliction_maximum_life".to_string()));
        assert!(state
            .plan
            .base
            .tags
            .contains(&"expansion_jewel_small".to_string()));

        let enchant = choices
            .into_iter()
            .find(|choice| choice.tag.as_deref() == Some("affliction_maximum_life"))
            .unwrap();
        state.set_cosmetic_base(enchant);
        assert!(state
            .plan
            .base
            .tags
            .contains(&"affliction_maximum_life".to_string()));
    }

    #[test]
    fn base_item_list_collapses_after_selection() {
        let mut state = BuilderState::new(Arc::new(data()));
        assert!(!state.base_items_open);
        state.base_items_open = true;
        let path = state.base_paths["Iron Gauntlets"].clone();
        state.set_base_path(path);
        assert!(!state.base_items_open);

        state.base_items_open = true;
        let leaf = state.base_leaf.clone().unwrap();
        let choice = state.cosmetic_bases(&leaf).into_iter().next().unwrap();
        state.set_cosmetic_base(choice);
        assert!(!state.base_items_open);
    }

    #[test]
    fn selecting_a_leaf_writes_class_tags() {
        let mut state = BuilderState::new(Arc::new(data()));
        assert!(state.plan.base.base_names.is_empty());
        assert!(!state.plan.base.tags.is_empty());
        let path = state.base_paths["Iron Gauntlets"].clone();
        state.set_base_path(path);
        assert_eq!(state.plan.base.item_class.as_deref(), Some("Gloves"));
        assert!(state.plan.base.tags.contains(&"str_armour".to_string()));
        assert!(state.plan.base.base_names.is_empty());
    }

    #[test]
    fn detects_unsaved_plan_changes_against_the_saved_file() {
        let mut state = BuilderState::new(Arc::new(data()));
        assert!(!state.plan_matches_path("plans/test.toml"));
        assert!(!state.plan_is_dirty());

        let plan = state.plan.clone();
        state.load_plan(plan, "plans/test.toml");
        assert!(state.plan_matches_path("plans/test.toml"));
        assert!(!state.plan_is_dirty());

        state.plan.name = "Edited".to_string();
        assert!(state.plan_is_dirty());
    }

    fn with_influences(mut data: PobData, base_name: &str, influences: &[(&str, &str)]) -> PobData {
        let base = data
            .bases
            .iter_mut()
            .find(|base| base.name == base_name)
            .unwrap();
        for (key, tag) in influences {
            base.influence_tags
                .insert((*key).to_string(), (*tag).to_string());
        }
        data
    }

    #[test]
    fn influence_selection_switches_to_concrete_base_and_caps_at_two() {
        let data = with_influences(
            data(),
            "Iron Gauntlets",
            &[
                ("shaper", "gloves_shaper"),
                ("adjudicator", "gloves_adjudicator"),
                ("basilisk", "gloves_basilisk"),
            ],
        );
        let mut state = BuilderState::new(Arc::new(data));
        let path = state.base_paths["Iron Gauntlets"].clone();
        state.set_base_path(path);
        state.set_influence(Influence::Shaper, true);
        assert_eq!(state.plan.base.base_names, vec!["Iron Gauntlets"]);
        assert_eq!(state.plan.base.influences, vec![Influence::Shaper]);

        state.set_influence(Influence::Warlord, true);
        state.set_influence(Influence::Hunter, true);
        assert_eq!(
            state.plan.base.influences,
            vec![Influence::Shaper, Influence::Warlord]
        );
    }

    #[test]
    fn changing_to_an_unsupported_base_removes_influences() {
        let data = with_influences(data(), "Fiend Dagger", &[("shaper", "dagger_shaper")]);
        let mut state = BuilderState::new(Arc::new(data));
        let path = state.base_paths["Fiend Dagger"].clone();
        state.set_base_path(path);
        state.set_cosmetic_base(BaseChoice {
            label: "Fiend Dagger".to_string(),
            tag: None,
        });
        state.set_influence(Influence::Shaper, true);
        assert_eq!(state.plan.base.influences, vec![Influence::Shaper]);

        state.set_cosmetic_base(BaseChoice {
            label: "Boot Blade".to_string(),
            tag: None,
        });
        assert!(state.plan.base.influences.is_empty());
        assert_eq!(state.plan.base.base_names, vec!["Boot Blade"]);
    }

    #[test]
    fn loading_a_plan_preserves_its_concrete_base() {
        let data = with_influences(data(), "Fiend Dagger", &[("shaper", "dagger_shaper")]);
        let mut state = BuilderState::new(Arc::new(data));
        let path = state.base_paths["Fiend Dagger"].clone();
        state.set_base_path(path);
        state.plan.base.base_names = vec!["Fiend Dagger".to_string()];
        state.selected_base = "Boot Blade".to_string();
        state.select_base_from_plan();
        state.sync_cosmetic_from_plan();
        assert_eq!(state.selected_base, "Fiend Dagger");
    }

    fn pool_mod(template: &str, affix: &str, tier: u32, ranges: &[(f64, f64)]) -> PoolMod {
        PoolMod {
            mod_id: format!("Test{tier}"),
            slot: Slot::Suffix,
            group: "CriticalStrikeMultiplier".to_string(),
            exclusive_groups: vec![],
            affix: affix.to_string(),
            level: 1,
            tier,
            weight: 1000.0,
            stat_lines: vec![poe_craft::StatLine {
                template: template.to_string(),
                ranges: ranges.to_vec(),
                flat: vec![],
                unscalable: false,
            }],
        }
    }

    #[test]
    fn picker_conflict_names_shared_group() {
        let mut entry = pool_mod(
            "#% increased Spell Damage",
            "Apprentice's",
            1,
            &[(10.0, 19.0)],
        );
        entry.exclusive_groups = vec!["WeaponCasterDamagePrefix".to_string()];
        let other = RequirementProfile {
            weighted: false,
            index: 0,
            label: "#% increased Fire Damage".to_string(),
            group: "FireDamageWeaponPrefix".to_string(),
            exclusive_groups: vec!["WeaponCasterDamagePrefix".to_string()],
        };
        let message = picker_conflict(&entry, &[other]).unwrap();
        assert!(message.contains("WeaponCasterDamagePrefix"));

        let same_family = RequirementProfile {
            weighted: false,
            index: 0,
            label: "same".to_string(),
            group: entry.group.clone(),
            exclusive_groups: entry.exclusive_groups.clone(),
        };
        assert!(picker_conflict(&entry, &[same_family]).is_none());
    }

    #[test]
    fn mod_picker_uses_mod_text_and_tier_rolls() {
        let entry = pool_mod(
            "#% to Global Critical Strike Multiplier",
            "of Fury",
            3,
            &[(25.0, 29.0)],
        );
        assert_eq!(
            pool_mod_text(&entry),
            "#% to Global Critical Strike Multiplier"
        );
        assert_eq!(pool_mod_tier_label(&entry), "(25-29) \"of Fury\" | T3");

        let prefix = pool_mod("# to maximum Energy Shield", "Blazing", 5, &[(27.0, 31.0)]);
        assert_eq!(pool_mod_tier_label(&prefix), "(27-31) \"Blazing\" | T5");
    }

    #[test]
    fn mod_tier_label_formats_multiple_rolls_and_flat_values() {
        let mut entry = pool_mod("# to maximum Life", "Hale", 2, &[(1.0, 3.0), (4.0, 4.0)]);
        entry.stat_lines[0].flat.push(0.4);
        assert_eq!(pool_mod_tier_label(&entry), "(1-3, 4, 0.4) \"Hale\" | T2");
    }

    #[test]
    fn simulation_live_text_uses_attempt_success_rate_and_omits_disabled_cost() {
        let currency = BTreeMap::new();
        let steps = Vec::new();
        let display = SimulationDisplay {
            plan_name: "Test",
            seed: 7,
            limit: BuildSimLimit::Attempts(1_000),
            completed_runs: 4,
            total_attempts: 2_807,
            successes: 4,
            mean_attempts: 701.75,
            mean_cost: 0.0,
            mean_currency: &currency,
            steps: &steps,
            compute_costs: false,
            elapsed: Some(Duration::from_millis(1_500)),
            cancelled: false,
            truncated: false,
        };
        let text = format_simulation_text(&display);
        assert!(text.contains("Simulating... elapsed 1.5s"));
        assert!(text.contains("Success rate: 0.1425% (4/2807 attempts)"));
        assert!(!text.contains("Cost: mean"));
    }

    #[test]
    fn simulation_final_text_marks_cancellation_and_shows_enabled_cost() {
        let currency = BTreeMap::from([("alt".to_string(), 700.75)]);
        let steps = Vec::new();
        let display = SimulationDisplay {
            plan_name: "Test",
            seed: 7,
            limit: BuildSimLimit::Attempts(1_000),
            completed_runs: 4,
            total_attempts: 2_807,
            successes: 4,
            mean_attempts: 701.75,
            mean_cost: 1.234,
            mean_currency: &currency,
            steps: &steps,
            compute_costs: true,
            elapsed: None,
            cancelled: true,
            truncated: false,
        };
        let text = format_simulation_text(&display);
        assert!(text.contains("Stopped by user."));
        assert!(text.contains("Cost: mean 1.234 chaos"));
        assert!(text.contains("Attempts: 2807 / 1000 target (4 runs)"));
    }

    #[test]
    fn live_event_uses_action_number_and_plan_step() {
        let progress = SessionProgress {
            kind: ProgressKind::Applied,
            step_index: 0,
            currency_actions: 197,
            currency: Some(Currency::Alt),
            evaluation: None,
            elapsed_seconds: 48.5,
            primary: true,
            accepted: false,
        };
        assert_eq!(
            format_progress(&progress),
            "#197 | step 1 | 48.5s | Orb of Alteration | -"
        );
    }

    fn evaluation(
        score: i32,
        required_total: usize,
        required_matched: usize,
        weighted_total: usize,
        satisfied: bool,
    ) -> poe_craft::GoalEvaluation {
        poe_craft::GoalEvaluation {
            satisfied,
            counts_ok: true,
            score,
            prefixes: 0,
            suffixes: 0,
            open_prefixes: 0,
            open_suffixes: 0,
            required_total,
            required_matched,
            weighted_total,
            weighted_matched: 0,
            missing_required: Vec::new(),
            matched_weighted: Vec::new(),
            distinct_failure: false,
        }
    }

    #[test]
    fn evaluation_summary_omits_absent_parts() {
        assert_eq!(
            evaluation_summary(Some(&evaluation(0, 0, 0, 0, false))),
            "not satisfied"
        );
        assert_eq!(
            evaluation_summary(Some(&evaluation(0, 1, 0, 0, false))),
            "0/1 required, not satisfied"
        );
        assert_eq!(
            evaluation_summary(Some(&evaluation(3, 0, 0, 2, false))),
            "score 3, not satisfied"
        );
        assert_eq!(
            evaluation_summary(Some(&evaluation(3, 1, 1, 2, true))),
            "score 3, 1/1 required, satisfied"
        );
    }

    #[test]
    fn quality_mode_keeps_constraints_exclusive() {
        let mut requirement = Requirement {
            min_tier: Some(2),
            min_value: Some(80.0),
            min_percentile: Some(0.5),
            value_average: true,
            value_checks: vec![ValueCheck {
                value_index: 0,
                min_value: 10.0,
                ..ValueCheck::default()
            }],
            ..Requirement::default()
        };
        QualityMode::Value.apply(&mut requirement);
        assert_eq!(requirement.min_tier, None);
        assert_eq!(requirement.min_value, Some(80.0));
        assert_eq!(requirement.min_percentile, None);
        assert_eq!(requirement.value_checks.len(), 1);

        QualityMode::Tier.apply(&mut requirement);
        assert_eq!(requirement.min_value, None);
        assert_eq!(requirement.min_tier, Some(1));
        assert_eq!(requirement.min_percentile, None);
        assert!(!requirement.value_average);
        assert!(requirement.value_checks.is_empty());

        QualityMode::Any.apply(&mut requirement);
        assert_eq!(requirement.min_tier, None);
        assert_eq!(requirement.min_value, None);
        assert_eq!(requirement.min_percentile, None);
        assert!(!requirement.value_average);
        assert!(requirement.value_checks.is_empty());
    }

    #[test]
    fn per_value_checks_are_created_for_combined_mods() {
        let mut requirement = Requirement {
            value_index: 0,
            min_value: Some(7.0),
            ..Requirement::default()
        };
        let options = vec![(0, "Armour".to_string()), (1, "Life".to_string())];
        ensure_per_value_checks(&mut requirement, &options);
        assert_eq!(requirement.min_value, None);
        assert_eq!(requirement.value_checks.len(), 2);
        assert_eq!(requirement.value_checks[0].min_value, 7.0);
        assert_eq!(requirement.value_checks[1].min_value, 0.0);
        assert_eq!(requirement.value_checks[0].label.as_deref(), Some("Armour"));
        assert_eq!(requirement.value_checks[1].label.as_deref(), Some("Life"));
    }

    #[test]
    fn requirement_identity_falls_back_to_affix() {
        let grouped = Requirement {
            group: Some("IncreasedLife".to_string()),
            affix: Some("Hale".to_string()),
            ..Requirement::default()
        };
        assert_eq!(requirement_identity(&grouped), "IncreasedLife");

        let affix_only = Requirement {
            affix: Some("Hale".to_string()),
            ..Requirement::default()
        };
        assert_eq!(requirement_identity(&affix_only), "Hale");
    }

    #[test]
    fn requirement_matching_uses_slot_group_and_affix() {
        let entry = pool_mod(
            "#% to Global Critical Strike Multiplier",
            "of Fury",
            3,
            &[(25.0, 29.0)],
        );
        let mut requirement = Requirement {
            slot: Slot::Suffix,
            group: Some("CriticalStrikeMultiplier".to_string()),
            ..Requirement::default()
        };
        assert!(requirement_matches_pool_mod(&requirement, &entry));

        requirement.slot = Slot::Prefix;
        assert!(!requirement_matches_pool_mod(&requirement, &entry));

        requirement.slot = Slot::Suffix;
        requirement.affix = Some("of Testing".to_string());
        assert!(!requirement_matches_pool_mod(&requirement, &entry));
    }

    #[test]
    fn mod_value_options_label_each_value() {
        let mut entry = pool_mod(
            "# to # Physical Damage",
            "of Testing",
            1,
            &[(1.0, 2.0), (3.0, 4.0)],
        );
        entry.stat_lines[0].flat.push(5.0);

        let options = mod_value_options(&entry);
        assert_eq!(
            options.iter().map(|(index, _)| *index).collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
        assert_eq!(options[0].1, "Physical Damage [1]");
        assert_eq!(options[2].1, "Physical Damage [3]");
    }

    #[test]
    fn mod_value_options_use_compact_combined_labels() {
        let entry = pool_mod_lines(&[
            ("# to Armour", &[(1.0, 2.0)]),
            ("# to Evasion Rating", &[(3.0, 4.0)]),
            ("# to maximum Energy Shield", &[(5.0, 6.0)]),
            ("# to maximum Life", &[(7.0, 8.0)]),
        ]);
        let labels = mod_value_options(&entry)
            .into_iter()
            .map(|(_, label)| label)
            .collect::<Vec<_>>();
        assert_eq!(labels, vec!["Armour", "Evasion", "ES", "Life"]);

        let combined = pool_mod_lines(&[
            ("# to Armour and Evasion", &[(1.0, 2.0)]),
            ("# to maximum Life", &[(3.0, 4.0)]),
        ]);
        let labels = mod_value_options(&combined)
            .into_iter()
            .map(|(_, label)| label)
            .collect::<Vec<_>>();
        assert_eq!(labels, vec!["Armour/Evasion", "Life"]);
    }

    fn pool_mod_lines(lines: &[(&str, &[(f64, f64)])]) -> PoolMod {
        PoolMod {
            mod_id: "Test".to_string(),
            slot: Slot::Prefix,
            group: "TestGroup".to_string(),
            exclusive_groups: vec![],
            affix: "of Testing".to_string(),
            level: 1,
            tier: 1,
            weight: 1000.0,
            stat_lines: lines
                .iter()
                .map(|(template, ranges)| poe_craft::StatLine {
                    template: template.to_string(),
                    ranges: ranges.to_vec(),
                    flat: vec![],
                    unscalable: false,
                })
                .collect(),
        }
    }

    fn selection(group: &str, tier: u32) -> ModSelection {
        ModSelection {
            slot: Slot::Prefix,
            group: group.to_string(),
            affix: "of Testing".to_string(),
            tier,
        }
    }

    #[test]
    fn tier_selection_replaces_moves_and_toggles() {
        let mut goal = Goal::default();
        let tier1 = selection("Life", 1);
        assert!(upsert_tier_selection(&mut goal, &tier1, false));
        assert_eq!(goal.required.len(), 1);
        assert_eq!(goal.required[0].min_tier, Some(1));

        let tier2 = selection("Life", 2);
        assert!(upsert_tier_selection(&mut goal, &tier2, false));
        assert_eq!(goal.required.len(), 1);
        assert_eq!(goal.required[0].min_tier, Some(2));

        assert!(upsert_tier_selection(&mut goal, &tier2, true));
        assert!(goal.required.is_empty());
        assert_eq!(goal.weighted.len(), 1);
        assert_eq!(goal.weighted[0].min_tier, Some(2));

        assert!(!upsert_tier_selection(&mut goal, &tier2, true));
        assert!(goal.weighted.is_empty());
    }

    #[test]
    fn untiered_selection_converts_to_tier() {
        let mut goal = Goal::default();
        goal.required.push(Requirement {
            slot: Slot::Prefix,
            group: Some("Life".to_string()),
            min_value: Some(10.0),
            value_index: 1,
            value_average: true,
            ..Requirement::default()
        });
        let tier2 = selection("Life", 2);
        assert!(upsert_tier_selection(&mut goal, &tier2, false));
        assert_eq!(goal.required.len(), 1);
        assert_eq!(goal.required[0].min_tier, Some(2));
        assert_eq!(goal.required[0].min_value, None);
        assert_eq!(goal.required[0].value_index, 0);
        assert!(!goal.required[0].value_average);
    }

    #[test]
    fn tier_highlight_covers_accepted_lower_tiers() {
        let selected = SelectedMod { tier: Some(4) };
        for tier in 1..=4 {
            assert!(tier_is_accepted(Some(&selected), tier));
        }
        assert!(!tier_is_accepted(Some(&selected), 5));

        let untiered = SelectedMod { tier: None };
        assert!(!tier_is_accepted(Some(&untiered), 1));
        assert!(!tier_is_accepted(None, 1));
    }

    #[test]
    fn value_behavior_detects_special_mods() {
        let armor = pool_mod_lines(&[
            ("% increased Armour", &[(6.0, 13.0)]),
            ("% increased Stun and Block Recovery", &[(6.0, 7.0)]),
        ]);
        assert_eq!(value_behavior(&armor), ValueBehavior::First { index: 0 });

        let weapon = pool_mod_lines(&[
            ("% increased Physical Damage", &[(15.0, 19.0)]),
            ("# to Accuracy Rating", &[(16.0, 20.0)]),
        ]);
        assert_eq!(value_behavior(&weapon), ValueBehavior::First { index: 0 });

        let added = pool_mod_lines(&[(
            "Adds # to # Physical Damage to Attacks",
            &[(1.0, 2.0), (4.0, 5.0)],
        )]);
        assert_eq!(value_behavior(&added), ValueBehavior::Average { first: 0 });

        let added_after_resistance = pool_mod_lines(&[
            ("# to Fire Resistance", &[(46.0, 48.0)]),
            ("# to # added Fire Damage", &[(45.0, 52.0), (75.0, 78.0)]),
        ]);
        assert_eq!(
            value_behavior(&added_after_resistance),
            ValueBehavior::Average { first: 1 }
        );

        let light_radius = pool_mod_lines(&[
            ("# to Accuracy Rating", &[(10.0, 20.0)]),
            ("% increased Light Radius", &[(10.0, 15.0)]),
        ]);
        assert_eq!(value_behavior(&light_radius), ValueBehavior::Index);
    }
}
