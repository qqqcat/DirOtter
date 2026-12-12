mod advanced_pages;
mod cleaning_results;
mod cleanup;
mod controller;
mod dashboard;
mod duplicates_pages;
mod history;
mod i18n;
mod memory_followup;
mod quick_cache;
mod ranked;
mod result_pages;
mod settings_pages;
mod theme;
#[allow(dead_code)]
mod ui_shell;
mod view_models;
mod volume_monitor;

use dirotter_actions::{
    build_deletion_plan_with_origin, ActionFailureKind, ExecutionMode, ExecutionReport,
    SelectionOrigin,
};
use dirotter_cache::CacheStore;
use dirotter_core::{
    ErrorKind, NodeId, NodeKind, NodeStore, RiskLevel, ScanErrorRecord, ScanSummary, SnapshotDelta,
};
use dirotter_scan::{start_scan, BatchEntry, ScanConfig, ScanEvent, ScanMode};
use dirotter_telemetry as telemetry;
use eframe::egui;
#[cfg(test)]
use i18n::has_translation;
use i18n::{
    detect_lang_from_locale, lang_native_label, lang_picker_label, lang_setting_value,
    parse_lang_setting, supported_languages, translate_ui,
};
#[cfg(test)]
use i18n::{translate_es, translate_fr};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use cleanup::{CleanupAnalysis, CleanupCandidate, CleanupCategory};
use controller::{
    start_delete_finalize_session, start_delete_session, start_duplicate_scan_session,
    start_memory_release_session, start_result_store_load_session, take_duplicate_updates,
    take_finished_delete, take_finished_delete_finalize, take_finished_memory_release,
    take_finished_result_store_load, DeleteFinalizeInput, DeleteFinalizeSession, DeleteSession,
    DuplicateScanSession, MemoryReleaseSession, QueuedDeleteRequest, ResultStoreLoadSession,
};

const MAX_PENDING_BATCH_EVENTS: usize = 32;
const MAX_PENDING_SNAPSHOTS: usize = 8;
const MAX_LIVE_FILES: usize = 20_000;
const MAX_CACHE_CLEANUP_ITEMS: usize = 96;
const MAX_CLEANUP_ITEMS_PER_CATEGORY: usize = 24;
const MAX_BLOCKED_ITEMS_PER_CATEGORY: usize = 12;
const MAX_CLEANUP_TOTAL_ITEMS: usize = 180;
const MIN_CLEANUP_BYTES: u64 = 64 * 1024 * 1024;
const MIN_CACHE_DIR_BYTES: u64 = 16 * 1024 * 1024;
const MEMORY_STATUS_REFRESH_MS: u64 = 2_000;
const IDLE_MEMORY_RELEASE_SECS: u64 = 45;
const AUTO_MEMORY_RELEASE_COOLDOWN_SECS: u64 = 120;
const HIGH_MEMORY_LOAD_PERCENT: u32 = 85;
const NAV_WIDTH: f32 = 194.0;
const INSPECTOR_WIDTH: f32 = 320.0;
const TOOLBAR_HEIGHT: f32 = 56.0;
const STATUSBAR_HEIGHT: f32 = 26.0;
const CONTROL_RADIUS: u8 = 0;
const CARD_PADDING: f32 = 24.0;
const CARD_STROKE_WIDTH: f32 = 1.0;
const CONTROL_HEIGHT: f32 = 42.0;
const NAV_ITEM_HEIGHT: f32 = 44.0;
const STATUS_BADGE_HEIGHT: f32 = 32.0;
const PAGE_MAX_WIDTH: f32 = 1360.0;
const DASHBOARD_PAGE_MAX_WIDTH: f32 = 1280.0;
const SETTINGS_PAGE_MAX_WIDTH: f32 = 1040.0;
const PAGE_SIDE_GUTTER: f32 = 64.0;
const DUPLICATE_AUTO_SELECT_MIN_WASTE_BYTES: u64 = 16 * 1024 * 1024;
const DUPLICATE_AUTO_SELECT_MIN_AGE_DAYS: u64 = 30;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Dashboard,
    Cleanup,
    CurrentScan,
    Duplicates,
    Errors,
    Diagnostics,
    Settings,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lang {
    Ar,
    De,
    En,
    He,
    Hi,
    Id,
    It,
    Ja,
    Ko,
    Nl,
    Pl,
    Ru,
    Zh,
    Fr,
    Es,
    Th,
    Tr,
    Uk,
    Vi,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AppStatus {
    Idle,
    Scanning,
    Finalizing,
    Completed,
    Deleting,
    DeleteExecuted,
    DeleteFailed,
    Cancelled,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SelectionSource {
    Table,
    Duplicate,
    Error,
}

#[derive(Default, Clone)]
struct SelectionState {
    selected_node: Option<NodeId>,
    selected_path: Option<String>,
    source: Option<SelectionSource>,
    ranked: Option<(NodeKind, u64)>,
    folder: Option<ranked::FolderContents>,
    scroll_to_rankings: bool,
}

#[derive(Default)]
struct PerfMetrics {
    frame_ms: f32,
    snapshot_queue_depth: usize,
    avg_snapshot_commit_ms: u64,
    avg_scan_batch_size: u64,
    last_update: Option<Instant>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ErrorFilter {
    All,
    User,
    Transient,
    System,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BoostAction {
    StartScan,
    QuickCacheCleanup,
    ReviewSuggestions,
    NoImmediateAction,
}

struct ScanSession {
    mode: ScanMode,
    cancel: Arc<AtomicBool>,
    relay: Arc<Mutex<ScanRelayState>>,
}

struct ScanFinalizeSession {
    relay: Arc<Mutex<ScanFinalizeRelayState>>,
}

struct ScanRelayState {
    latest_progress: Option<dirotter_scan::ScanProgress>,
    pending_batches: VecDeque<Vec<BatchEntry>>,
    latest_snapshot: Option<(SnapshotDelta, dirotter_scan::SnapshotView)>,
    finished: Option<FinishedPayload>,
    last_event_at: Instant,
    dropped_batches: u64,
    dropped_snapshots: u64,
    dropped_progress: u64,
}

#[derive(Default)]
struct ScanFinalizeRelayState {
    finished: Option<ScanFinalizePayload>,
}

struct FinishedPayload {
    summary: ScanSummary,
    store: NodeStore,
    errors: Vec<ScanErrorRecord>,
}

struct ScanFinalizePayload {
    growth: Growth,
    summary: ScanSummary,
    store: Option<NodeStore>,
    errors: Vec<ScanErrorRecord>,
    cleanup_analysis: CleanupAnalysis,
    top_files: Vec<dirotter_scan::RankedPath>,
    top_dirs: Vec<dirotter_scan::RankedPath>,
}

struct ScanResultSource {
    root: String,
    snapshot_saved: bool,
    // Apply successful deletions since the saved snapshot when reloading it.
    deleted_targets: Vec<SelectedTarget>,
}

#[derive(Clone)]
pub(crate) struct SelectedTarget {
    node_id: Option<NodeId>,
    name: Arc<str>,
    path: Arc<str>,
    size_bytes: u64,
    kind: NodeKind,
    file_count: u64,
    dir_count: u64,
}

#[derive(Clone)]
pub(crate) struct DeleteRequestScope {
    label: String,
    targets: Vec<SelectedTarget>,
    selection_origin: SelectionOrigin,
}

#[derive(Clone)]
struct CleanupDeleteRequest {
    category: CleanupCategory,
    label: String,
    targets: Vec<SelectedTarget>,
    estimated_bytes: u64,
    mode: ExecutionMode,
}

#[derive(Default)]
enum Growth {
    #[default]
    Hidden,
    Baseline,
    Compared(Vec<(Arc<str>, u64, u64)>),
    Error(String),
}

#[derive(Default)]
struct CleanupPanelState {
    growth: Growth,
    quick: quick_cache::QuickCache,
    receipt: Option<controller::CleanupReceipt>,
    analysis: Option<CleanupAnalysis>,
    detail_category: Option<CleanupCategory>,
    selected_paths: HashSet<Arc<str>>,
    pending_delete: Option<CleanupDeleteRequest>,
}

struct DuplicateGroupSelection {
    keep: usize,
    delete: Vec<bool>,
}

impl DuplicateGroupSelection {
    fn keep_copy(&mut self, index: usize) {
        self.delete.swap(self.keep, index);
        self.keep = index;
    }

    fn select_others(&mut self, enabled: bool) {
        self.delete.fill(enabled);
        self.delete[self.keep] = false;
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DuplicateSort {
    Waste,
    Size,
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum DuplicateReviewMode {
    Quick,
    #[default]
    Full,
}

#[derive(Clone)]
struct DuplicateDeleteRequest {
    label: String,
    targets: Vec<SelectedTarget>,
    estimated_bytes: u64,
    group_count: usize,
}

#[derive(Default)]
struct DuplicatePanelState {
    groups: Vec<dirotter_dup::DuplicateGroup>,
    rows: Vec<(usize, Option<usize>)>,
    visible_groups: usize,
    expanded_group_ids: HashSet<u64>,
    selections: HashMap<u64, DuplicateGroupSelection>,
    pending_delete: Option<DuplicateDeleteRequest>,
    sort: Option<DuplicateSort>,
    show_large_only: bool,
    total_duplicate_files: usize,
    total_reclaimable_bytes: u64,
    selected_groups_cache: usize,
    selected_files_cache: usize,
    selected_bytes_cache: u64,
    selection_totals_dirty: bool,
    review_mode: DuplicateReviewMode,
    review_completed: bool,
    stopped: bool,
    collapse_new_groups: bool,
}

const LARGE_DUPLICATE: u64 = 256 * 1024 * 1024;

impl DuplicatePanelState {
    fn rebuild_rows(&mut self) {
        self.rows.clear();
        self.visible_groups = 0;
        for index in 0..self.groups.len() {
            self.append_rows(index);
        }
    }

    fn append_rows(&mut self, index: usize) {
        let group = &self.groups[index];
        if self.show_large_only && group.size < LARGE_DUPLICATE {
            return;
        }
        self.visible_groups += 1;
        self.rows.push((index, None));
        if self.expanded_group_ids.contains(&group.id) {
            self.rows
                .extend((0..group.files.len()).map(|file| (index, Some(file))));
        }
    }

    fn can_delete_from(&self, group: &dirotter_dup::DuplicateGroup) -> bool {
        group.safety.class != dirotter_dup::DuplicateSafetyClass::NeverAutoDelete
            && (!self.show_large_only || group.size >= LARGE_DUPLICATE)
            && self.selections[&group.id].keep < group.files.len()
    }

    fn selected_files<'a>(
        &'a self,
        group: &'a dirotter_dup::DuplicateGroup,
    ) -> impl Iterator<Item = &'a dirotter_dup::DuplicateFileEntry> {
        let selection = &self.selections[&group.id];
        let allowed = self.can_delete_from(group);
        group
            .files
            .iter()
            .enumerate()
            .filter_map(move |(index, file)| {
                (allowed && index != selection.keep && selection.delete[index]).then_some(file)
            })
    }
}

#[derive(Clone)]
struct PendingDeleteConfirmation {
    request: DeleteRequestScope,
    risk: RiskLevel,
}

enum CleanupDetailsAction {
    SelectCategory(CleanupCategory),
    ToggleTarget { path: Arc<str>, checked: bool },
    FocusTarget(SelectedTarget),
    SelectAllSafe,
    ClearSelected,
    OpenSelectedLocation,
    TriggerPrimary,
    TriggerPermanent,
    Close,
}

enum DeleteConfirmAction {
    Confirm,
    Close,
}

enum CleanupDeleteConfirmAction {
    Confirm,
    Close,
}

enum DuplicateDeleteConfirmAction {
    RecycleBin,
    Permanent,
    Close,
}

impl Default for ScanRelayState {
    fn default() -> Self {
        Self {
            latest_progress: None,
            pending_batches: VecDeque::new(),
            latest_snapshot: None,
            finished: None,
            last_event_at: Instant::now(),
            dropped_batches: 0,
            dropped_snapshots: 0,
            dropped_progress: 0,
        }
    }
}

pub struct DirOtterNativeApp {
    egui_ctx: egui::Context,
    page: Page,
    available_volumes: Vec<dirotter_platform::VolumeInfo>,
    history: history::History,
    volume_monitor: volume_monitor::VolumeMonitor,
    root_input: String,
    scan_result_source: Option<ScanResultSource>,
    status: AppStatus,
    summary: ScanSummary,
    store: Option<NodeStore>,
    scan_session: Option<ScanSession>,
    scan_finalize_session: Option<ScanFinalizeSession>,
    delete_session: Option<DeleteSession>,
    delete_finalize_session: Option<DeleteFinalizeSession>,
    duplicate_scan_session: Option<DuplicateScanSession>,
    result_store_load_session: Option<ResultStoreLoadSession>,
    memory_release_session: Option<MemoryReleaseSession>,
    scan_mode: ScanMode,
    scan_current_path: Option<Arc<str>>,
    scan_last_event_at: Option<Instant>,
    scan_cancel_requested: bool,
    scan_dropped_batches: u64,
    scan_dropped_snapshots: u64,
    scan_dropped_progress: u64,

    pending_batch_events: VecDeque<Vec<BatchEntry>>,
    pending_snapshots: VecDeque<SnapshotDelta>,
    live_files: Vec<dirotter_scan::RankedPath>,
    live_top_files: Vec<dirotter_scan::RankedPath>,
    live_top_dirs: Vec<dirotter_scan::RankedPath>,
    completed_top_files: Vec<dirotter_scan::RankedPath>,
    completed_top_dirs: Vec<dirotter_scan::RankedPath>,
    last_coalesce_commit: Instant,
    cleanup: CleanupPanelState,
    duplicates: DuplicatePanelState,

    execution_report: Option<ExecutionReport>,
    pending_delete_confirmation: Option<PendingDeleteConfirmation>,
    queued_delete: Option<QueuedDeleteRequest>,
    explorer_feedback: Option<(String, bool)>,
    maintenance_feedback: Option<(String, bool)>,
    last_system_memory_release: Option<memory_followup::MemoryFollowup>,
    process_memory: Option<dirotter_platform::ProcessMemoryStats>,
    system_memory: Option<dirotter_platform::SystemMemoryStats>,
    last_memory_status_refresh: Option<Instant>,
    last_user_activity: Instant,
    last_auto_memory_release_at: Option<Instant>,

    errors: Vec<ScanErrorRecord>,
    language: Lang,
    theme_dark: bool,
    advanced_tools_enabled: bool,
    cache: Arc<CacheStore>,

    perf: PerfMetrics,
    diagnostics_json: String,
    selection: SelectionState,
    error_filter: ErrorFilter,
    missing_result_store_root: Option<String>,
}

impl DirOtterNativeApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        configure_fonts(&cc.egui_ctx);
        let cache = CacheStore::open_default()
            .or_else(|_| CacheStore::open_ephemeral())
            .expect("open settings and session storage");
        let language = cache
            .get_setting("language")
            .ok()
            .flatten()
            .and_then(|v| parse_lang_setting(&v))
            .unwrap_or_else(detect_lang);
        let theme_dark = cache
            .get_setting("theme")
            .ok()
            .flatten()
            .map(|v| v != "light")
            .unwrap_or(true);
        let advanced_tools_enabled = cache
            .get_setting("advanced_tools")
            .ok()
            .flatten()
            .map(|v| v == "true")
            .unwrap_or(false);
        let scan_mode = cache
            .get_setting("scan_mode")
            .ok()
            .flatten()
            .and_then(|value| ScanMode::from_setting(&value))
            .unwrap_or(ScanMode::Quick);
        let available_volumes = dirotter_platform::list_volumes().unwrap_or_default();
        let initial_root = preferred_root_from_volumes(&available_volumes);
        std::thread::spawn(|| {
            let _ = dirotter_platform::purge_all_staging_roots();
        });

        let mut app = Self {
            egui_ctx: cc.egui_ctx.clone(),
            page: Page::Dashboard,
            available_volumes,
            history: Default::default(),
            volume_monitor: Default::default(),
            root_input: initial_root,
            scan_result_source: None,
            status: AppStatus::Idle,
            summary: ScanSummary::default(),
            store: None,
            scan_session: None,
            scan_finalize_session: None,
            delete_session: None,
            delete_finalize_session: None,
            duplicate_scan_session: None,
            result_store_load_session: None,
            memory_release_session: None,
            scan_mode,
            scan_current_path: None,
            scan_last_event_at: None,
            scan_cancel_requested: false,
            scan_dropped_batches: 0,
            scan_dropped_snapshots: 0,
            scan_dropped_progress: 0,
            pending_batch_events: VecDeque::new(),
            pending_snapshots: VecDeque::new(),
            live_files: Vec::new(),
            live_top_files: Vec::new(),
            live_top_dirs: Vec::new(),
            completed_top_files: Vec::new(),
            completed_top_dirs: Vec::new(),
            last_coalesce_commit: Instant::now(),
            cleanup: CleanupPanelState::default(),
            duplicates: DuplicatePanelState {
                sort: Some(DuplicateSort::Waste),
                ..DuplicatePanelState::default()
            },
            execution_report: None,
            pending_delete_confirmation: None,
            queued_delete: None,
            explorer_feedback: None,
            maintenance_feedback: None,
            last_system_memory_release: None,
            process_memory: None,
            system_memory: None,
            last_memory_status_refresh: None,
            last_user_activity: Instant::now(),
            last_auto_memory_release_at: None,
            errors: Vec::new(),
            language,
            theme_dark,
            advanced_tools_enabled,
            cache: Arc::new(cache),
            perf: PerfMetrics::default(),
            diagnostics_json: String::new(),
            selection: SelectionState::default(),
            error_filter: ErrorFilter::All,
            missing_result_store_root: None,
        };

        if app.advanced_tools_enabled {
            if let Ok(Some(snapshot)) = app.cache.load_latest_snapshot(&app.root_input) {
                app.scan_result_source = Some(ScanResultSource {
                    root: app.root_input.clone(),
                    snapshot_saved: true,
                    deleted_targets: Vec::new(),
                });
                app.store = Some(snapshot);
                app.sync_summary_from_store();
                app.sync_rankings_from_store();
                app.refresh_cleanup_analysis();
            }
        }
        app.apply_theme(&cc.egui_ctx);
        app.refresh_memory_status();
        app.refresh_diagnostics();
        app
    }

    fn t<'a>(&self, zh: &'a str, en: &'a str) -> &'a str {
        translate_ui(self.language, zh, en)
    }

    fn execution_failure_details_window_id() -> egui::Id {
        egui::Id::new("execution_failure_details_window_open")
    }

    fn execution_failure_details_open(&self) -> bool {
        self.egui_ctx
            .data(|data| data.get_temp::<bool>(Self::execution_failure_details_window_id()))
            .unwrap_or(false)
    }

    fn set_execution_failure_details_open(&self, open: bool) {
        self.egui_ctx.data_mut(|data| {
            let id = Self::execution_failure_details_window_id();
            if open {
                data.insert_temp(id, true);
            } else {
                data.remove::<bool>(id);
            }
        });
    }

    fn set_language(&mut self, language: Lang) {
        self.language = language;
        let _ = self
            .cache
            .set_setting("language", lang_setting_value(language));
    }

    fn set_advanced_tools_enabled(&mut self, enabled: bool) {
        self.advanced_tools_enabled = enabled;
        let _ = self
            .cache
            .set_setting("advanced_tools", if enabled { "true" } else { "false" });
        self.refresh_diagnostics();
        if !enabled && matches!(self.page, Page::Errors | Page::Diagnostics) {
            self.page = Page::Dashboard;
        }
    }

    fn selected_scan_config(&self) -> ScanConfig {
        ScanConfig::for_mode(self.scan_mode)
    }

    fn scan_mode_title(&self, mode: ScanMode) -> &'static str {
        match mode {
            ScanMode::Quick => self.t("推荐策略", "Recommended strategy"),
            ScanMode::Deep => self.t("复杂目录", "Complex Directory"),
            ScanMode::LargeDisk => self.t("外置/超大硬盘", "External / Huge Drive"),
        }
    }

    fn scan_mode_description(&self, mode: ScanMode) -> &'static str {
        match mode {
            ScanMode::Quick => self.t(
                "使用默认的响应式节奏完整扫描，适合日常整理和大多数本地磁盘。",
                "Complete scanning with the default responsive pacing for daily cleanup and most local disks.",
            ),
            ScanMode::Deep => self.t(
                "放慢结果发布节奏，适合首次排查复杂目录树。",
                "Slow the publishing cadence for first-pass investigations of complex directory trees.",
            ),
            ScanMode::LargeDisk => self.t(
                "使用最保守的批处理和界面刷新节奏，适合外置盘、超大硬盘或文件数极多的目录。",
                "Use the most conservative batching and UI refresh cadence for external drives, very large disks, or extremely dense folders.",
            ),
        }
    }

    fn scan_mode_note(&self) -> &'static str {
        self.t(
            "所有节奏都会扫描同一范围并产出同一组结果，只改变批处理和界面刷新频率。",
            "All pacing options scan the same scope and produce the same result set. They only change batching and UI refresh cadence.",
        )
    }

    fn set_scan_mode(&mut self, mode: ScanMode) {
        self.scan_mode = mode;
        let _ = self
            .cache
            .set_setting("scan_mode", self.scan_mode.as_setting_value());
    }

    fn status_text(&self) -> &'static str {
        if self.duplicate_scan_session.is_some() && !self.delete_active() {
            return self.t("校验中", "Verifying");
        }
        if self.page == Page::Duplicates
            && self.duplicates.stopped
            && matches!(self.status, AppStatus::Completed)
        {
            return self.t("已停止", "Stopped");
        }
        match self.status {
            AppStatus::Idle => self.t("空闲", "Idle"),
            AppStatus::Scanning => self.t("扫描中", "Scanning"),
            AppStatus::Finalizing => self.t("整理结果中", "Finalizing"),
            AppStatus::Completed => self.t("完成", "Completed"),
            AppStatus::Deleting => self.t("删除中", "Deleting"),
            AppStatus::DeleteExecuted => self.t("删除已执行", "Delete executed"),
            AppStatus::DeleteFailed => self.t("删除失败", "Delete failed"),
            AppStatus::Cancelled => self.t("已取消", "Cancelled"),
        }
    }

    fn apply_theme(&self, ctx: &egui::Context) {
        let mut style = (*ctx.style()).clone();
        style.spacing.item_spacing = egui::vec2(10.0, 10.0);
        style.spacing.button_padding = egui::vec2(14.0, 8.0);
        style.spacing.window_margin = egui::Margin::same(16.0);
        style.spacing.menu_margin = egui::Margin::same(10.0);
        style.spacing.indent = 18.0;
        style.spacing.combo_width = 120.0;
        // 使用 theme.rs 中的主题系统
        let palette = if self.theme_dark {
            theme::ColorPalette::dark()
        } else {
            theme::ColorPalette::light()
        };
        let theme_mode = if self.theme_dark {
            theme::ThemeMode::Dark
        } else {
            theme::ThemeMode::Light
        };
        theme::apply_theme(&mut style.visuals, theme_mode, &palette);
        style.visuals.widgets.noninteractive.rounding = egui::Rounding::same(CONTROL_RADIUS as f32);
        style.visuals.widgets.inactive.rounding = egui::Rounding::same(CONTROL_RADIUS as f32);
        style.visuals.widgets.hovered.rounding = egui::Rounding::same(CONTROL_RADIUS as f32);
        style.visuals.widgets.active.rounding = egui::Rounding::same(CONTROL_RADIUS as f32);
        style.visuals.widgets.open.rounding = egui::Rounding::same(CONTROL_RADIUS as f32);
        style.visuals.widgets.noninteractive.expansion = 0.0;
        style.visuals.widgets.inactive.expansion = 0.0;
        style.visuals.widgets.hovered.expansion = 0.0;
        style.visuals.widgets.active.expansion = 0.0;
        style.visuals.widgets.open.expansion = 0.0;
        style.text_styles = [
            (
                egui::TextStyle::Heading,
                egui::FontId::new(24.0, egui::FontFamily::Proportional),
            ),
            (
                egui::TextStyle::Name("title".into()),
                egui::FontId::new(18.0, egui::FontFamily::Proportional),
            ),
            (
                egui::TextStyle::Body,
                egui::FontId::new(14.0, egui::FontFamily::Proportional),
            ),
            (
                egui::TextStyle::Button,
                egui::FontId::new(13.5, egui::FontFamily::Proportional),
            ),
            (
                egui::TextStyle::Monospace,
                egui::FontId::new(13.0, egui::FontFamily::Monospace),
            ),
            (
                egui::TextStyle::Small,
                egui::FontId::new(12.0, egui::FontFamily::Proportional),
            ),
        ]
        .into();
        ctx.set_style(style);
    }

    fn target_from_node_id(&self, node_id: NodeId) -> Option<SelectedTarget> {
        let store = self.store.as_ref()?;
        let node = store.nodes.get(node_id.0)?;
        Some(SelectedTarget {
            node_id: Some(node_id),
            name: store
                .resolve_string_arc(node.name_id)
                .unwrap_or_else(|| Arc::from("")),
            path: node.path.clone(),
            size_bytes: node.size_subtree.max(node.size_self),
            kind: node.kind,
            file_count: node.file_count,
            dir_count: node.dir_count,
        })
    }

    fn selected_target(&self) -> Option<SelectedTarget> {
        if let Some(node_id) = self.selection.selected_node {
            if let Some(target) = self.target_from_node_id(node_id) {
                return Some(target);
            }
        }

        let path = self.selection.selected_path.clone()?;
        let (kind, size_bytes) =
            self.selection
                .ranked
                .unwrap_or_else(|| match fs::metadata(&path) {
                    Ok(meta) if meta.is_dir() => (NodeKind::Dir, 0),
                    Ok(meta) => (NodeKind::File, meta.len()),
                    Err(_) => (NodeKind::File, 0),
                });
        let name = PathBuf::from(&path)
            .file_name()
            .and_then(|name| name.to_str())
            .map(Arc::<str>::from)
            .unwrap_or_else(|| Arc::<str>::from(path.as_str()));
        Some(SelectedTarget {
            node_id: None,
            name,
            path: Arc::<str>::from(path),
            size_bytes,
            kind,
            file_count: if kind == NodeKind::File { 1 } else { 0 },
            dir_count: if kind == NodeKind::Dir { 1 } else { 0 },
        })
    }

    fn delete_request_for_target(
        target: SelectedTarget,
        selection_origin: SelectionOrigin,
    ) -> DeleteRequestScope {
        DeleteRequestScope {
            label: target.path.to_string(),
            targets: vec![target],
            selection_origin,
        }
    }

    fn selection_matches_path(&self, path: &str) -> bool {
        self.selection.selected_path.as_deref() == Some(path)
    }

    fn cleanup_category_label(&self, category: CleanupCategory) -> &'static str {
        match category {
            CleanupCategory::Cache => self.t("缓存文件", "Cache"),
            CleanupCategory::Downloads => self.t("下载文件", "Downloads"),
            CleanupCategory::Video => self.t("视频文件", "Videos"),
            CleanupCategory::Archive => self.t("压缩包", "Archives"),
            CleanupCategory::Installer => self.t("安装包", "Installers"),
            CleanupCategory::Image => self.t("图片文件", "Images"),
            CleanupCategory::System => self.t("系统文件", "System"),
            CleanupCategory::Other => self.t("其他文件", "Other"),
        }
    }

    fn cleanup_risk_label(&self, risk: RiskLevel) -> &'static str {
        match risk {
            RiskLevel::Low => self.t("可清理", "Safe"),
            RiskLevel::Medium => self.t("谨慎", "Warning"),
            RiskLevel::High => self.t("手动处理", "Manual Review"),
        }
    }

    fn cleanup_reason_text(&self, item: &CleanupCandidate) -> &'static str {
        match item.category {
            CleanupCategory::Cache => self.t(
                "命中 AppData / Temp / Cache 路径规则。",
                "Matched AppData / Temp / Cache path rules.",
            ),
            CleanupCategory::Downloads => self.t(
                "位于 Downloads 目录，通常需要人工确认。",
                "Located under Downloads and usually needs human review.",
            ),
            CleanupCategory::Video => self.t("大体积视频文件。", "Large video file."),
            CleanupCategory::Archive => self.t("压缩包或归档文件。", "Archive package."),
            CleanupCategory::Installer => self.t("安装程序或安装包。", "Installer package."),
            CleanupCategory::Image => self.t("图片类文件。", "Image asset."),
            CleanupCategory::System => self.t(
                "系统目录或系统托管文件。请打开所在位置后再手动确认处理。",
                "System path or system-managed file. Open its location and review manually.",
            ),
            CleanupCategory::Other => self.t("大体积未分类文件。", "Large unclassified file."),
        }
    }

    fn cleanup_risk_color(&self, risk: RiskLevel) -> egui::Color32 {
        match risk {
            RiskLevel::Low => egui::Color32::from_rgb(0x4C, 0xB1, 0x7D),
            RiskLevel::Medium => egui::Color32::from_rgb(0xD9, 0xA4, 0x41),
            RiskLevel::High => danger_red(),
        }
    }

    fn duplicate_safety_label(&self, class: dirotter_dup::DuplicateSafetyClass) -> &'static str {
        match class {
            dirotter_dup::DuplicateSafetyClass::NeverAutoDelete => {
                self.t("手动处理", "Manual Review Only")
            }
            dirotter_dup::DuplicateSafetyClass::ManualReview => {
                self.t("请确认保留版本", "Review Needed")
            }
            dirotter_dup::DuplicateSafetyClass::CautiousAuto => {
                self.t("可谨慎处理", "Cautious Auto")
            }
            dirotter_dup::DuplicateSafetyClass::SafeAuto => self.t("可安全处理", "Safe Auto"),
        }
    }

    fn duplicate_safety_note(
        &self,
        decision: &dirotter_dup::DuplicateSafetyDecision,
    ) -> &'static str {
        match decision.class {
            dirotter_dup::DuplicateSafetyClass::NeverAutoDelete => self.t(
                "该组命中了系统目录、安装目录或运行依赖规则，不会自动选择删除项。",
                "This group matched system paths, installed app paths, or runtime dependency rules, so no files are auto-selected for deletion.",
            ),
            dirotter_dup::DuplicateSafetyClass::ManualReview => self.t(
                "该组位于用户资料或高价值目录，请确认你真正想保留的版本。",
                "This group lives in user content or other high-value locations. Confirm which version you truly want to keep.",
            ),
            dirotter_dup::DuplicateSafetyClass::CautiousAuto => self.t(
                "该组多见于下载副本或导出副本，可自动给出建议，但删除前仍需二次确认。",
                "This group usually comes from repeated downloads or exported copies. Suggestions can be auto-selected, but deletion still requires confirmation.",
            ),
            dirotter_dup::DuplicateSafetyClass::SafeAuto => self.t(
                "该组属于低风险重复文件，适合进入自动整理流程。",
                "This group is low-risk duplicate content and fits the automatic cleanup flow.",
            ),
        }
    }

    fn refresh_cleanup_analysis(&mut self) {
        self.apply_cleanup_analysis(self.store.as_ref().map(Self::build_cleanup_analysis));
    }

    fn apply_cleanup_analysis(&mut self, analysis: Option<CleanupAnalysis>) {
        self.cleanup.analysis = analysis;
        self.cleanup.detail_category = None;
        self.cleanup.selected_paths.clear();
        self.cleanup.pending_delete = None;
    }

    fn build_cleanup_analysis(store: &NodeStore) -> CleanupAnalysis {
        cleanup::build_cleanup_analysis(store)
    }

    fn cleanup_items_for_category(&self, category: CleanupCategory) -> Vec<CleanupCandidate> {
        let Some(analysis) = self.cleanup.analysis.as_ref() else {
            return Vec::new();
        };
        let mut items: Vec<_> = analysis
            .items
            .iter()
            .filter(|item| item.category == category)
            .cloned()
            .collect();
        items.sort_by(|a, b| {
            b.target
                .size_bytes
                .cmp(&a.target.size_bytes)
                .then_with(|| a.target.path.cmp(&b.target.path))
        });
        items
    }

    fn cleanup_delete_mode_for_category(category: CleanupCategory) -> ExecutionMode {
        cleanup::cleanup_delete_mode_for_category(category)
    }

    fn can_fast_purge_target(&self, target: &SelectedTarget) -> bool {
        cleanup::can_fast_purge_path(&target.path, target.kind)
    }

    fn selected_cleanup_totals(&self, category: CleanupCategory) -> (usize, u64) {
        self.cleanup_items_for_category(category)
            .into_iter()
            .filter(|item| {
                item.risk != RiskLevel::High
                    && self
                        .cleanup
                        .selected_paths
                        .contains(item.target.path.as_ref())
            })
            .fold((0usize, 0u64), |(count, bytes), item| {
                (count + 1, bytes.saturating_add(item.target.size_bytes))
            })
    }

    fn select_all_safe_cleanup_items(&mut self, category: CleanupCategory) {
        for item in self.cleanup_items_for_category(category) {
            if item.risk == RiskLevel::Low {
                self.cleanup.selected_paths.insert(item.target.path.clone());
            }
        }
    }

    fn clear_selected_cleanup_items(&mut self, category: CleanupCategory) {
        for item in self.cleanup_items_for_category(category) {
            self.cleanup
                .selected_paths
                .remove(item.target.path.as_ref());
        }
    }

    fn queue_cleanup_delete(&mut self, request: CleanupDeleteRequest) {
        if request.targets.is_empty() {
            return;
        }
        self.cleanup.pending_delete = Some(request);
        self.egui_ctx.request_repaint();
    }

    fn queue_cleanup_category_delete(&mut self, category: CleanupCategory) {
        self.queue_cleanup_category_delete_with_mode(
            category,
            Self::cleanup_delete_mode_for_category(category),
        );
    }

    fn queue_cleanup_category_delete_with_mode(
        &mut self,
        category: CleanupCategory,
        mode: ExecutionMode,
    ) {
        let selected_targets: Vec<SelectedTarget> = self
            .cleanup_items_for_category(category)
            .into_iter()
            .filter(|item| {
                item.risk != RiskLevel::High
                    && self
                        .cleanup
                        .selected_paths
                        .contains(item.target.path.as_ref())
            })
            .map(|item| item.target)
            .collect();
        let estimated_bytes = selected_targets
            .iter()
            .map(|target| target.size_bytes)
            .sum();
        let label = match mode {
            ExecutionMode::FastPurge => self.t("快速清理选中缓存", "Fast Cleanup Selected"),
            ExecutionMode::RecycleBin => self.t("移到回收站", "Move to Recycle Bin"),
            ExecutionMode::Permanent => self.t("永久删除选中项", "Delete Selected Permanently"),
        }
        .to_string();
        self.queue_cleanup_delete(CleanupDeleteRequest {
            category,
            label,
            targets: selected_targets,
            estimated_bytes,
            mode,
        });
    }

    fn queue_cleanup_cache_delete(&mut self) {
        let Some(analysis) = self.cleanup.analysis.as_ref() else {
            return;
        };
        let targets: Vec<SelectedTarget> = analysis
            .items
            .iter()
            .filter(|item| item.category == CleanupCategory::Cache && item.risk == RiskLevel::Low)
            .map(|item| item.target.clone())
            .collect();
        self.queue_cleanup_delete(CleanupDeleteRequest {
            category: CleanupCategory::Cache,
            label: self.t("一键清理缓存", "Quick Cache Cleanup").to_string(),
            estimated_bytes: analysis.quick_clean_bytes,
            targets,
            mode: ExecutionMode::FastPurge,
        });
    }

    fn reset_duplicate_review(&mut self) {
        let review_mode = self.duplicates.review_mode;
        self.duplicate_scan_session = None;
        self.duplicates = DuplicatePanelState {
            sort: Some(DuplicateSort::Waste),
            selection_totals_dirty: true,
            review_mode,
            review_completed: false,
            ..DuplicatePanelState::default()
        };
    }

    fn duplicate_dup_config(&self) -> dirotter_dup::DupConfig {
        let mut cfg = dirotter_dup::DupConfig::default();
        match self.duplicates.review_mode {
            DuplicateReviewMode::Quick => {
                cfg.min_candidate_size = 256 * 1024;
                cfg.min_candidate_total_waste = 1;
                cfg.quick_actionable_only = true;
            }
            DuplicateReviewMode::Full => {
                cfg.min_candidate_size = 1;
                cfg.min_candidate_total_waste = 1;
            }
        }
        cfg
    }

    fn set_duplicate_review_mode(&mut self, mode: DuplicateReviewMode) {
        if self.duplicates.review_mode == mode || self.delete_active() {
            return;
        }
        self.duplicates.review_mode = mode;
        self.reset_duplicate_review();
        self.start_duplicate_scan_if_needed();
        self.egui_ctx.request_repaint();
    }

    fn duplicate_group_auto_select_enabled(&self, group: &dirotter_dup::DuplicateGroup) -> bool {
        if !group.safety.auto_select_allowed
            || group.total_waste < DUPLICATE_AUTO_SELECT_MIN_WASTE_BYTES
        {
            return false;
        }

        let Some(newest_modified) = group
            .files
            .iter()
            .filter_map(|file| file.modified_unix_secs)
            .max()
        else {
            return true;
        };
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let min_age_secs = DUPLICATE_AUTO_SELECT_MIN_AGE_DAYS * 24 * 60 * 60;
        now.saturating_sub(newest_modified) >= min_age_secs
    }

    fn start_duplicate_scan_if_needed(&mut self) {
        if self.scan_active()
            || self.delete_active()
            || self.duplicate_scan_session.is_some()
            || self.duplicates.review_completed
            || !self.duplicates.groups.is_empty()
        {
            return;
        }
        let Some(store) = self.store.as_ref() else {
            return;
        };
        let cfg = self.duplicate_dup_config();
        self.duplicate_scan_session = Some(start_duplicate_scan_session(
            self.egui_ctx.clone(),
            store,
            cfg,
        ));
    }

    fn process_duplicate_scan_events(&mut self) {
        let Some(session) = self.duplicate_scan_session.as_ref() else {
            return;
        };
        if self.delete_active() || self.duplicates.pending_delete.is_some() {
            return;
        }
        if let Some(update) = take_duplicate_updates(session) {
            self.append_verified_groups(update.groups);
            if update.complete {
                self.finish_review(false);
            }
        }
    }

    fn finish_review(&mut self, stopped: bool) {
        self.duplicate_scan_session = None;
        self.duplicates.stopped = stopped;
        self.duplicates.review_completed = true;
        self.refresh_duplicate_rows();
    }

    #[cfg(test)]
    fn apply_duplicate_groups(&mut self, groups: Vec<dirotter_dup::DuplicateGroup>) {
        self.append_verified_groups(groups);
        self.finish_review(false);
    }

    fn append_verified_groups(&mut self, groups: Vec<dirotter_dup::DuplicateGroup>) {
        let panel = &mut self.duplicates;
        for group in groups {
            panel.total_duplicate_files += group.files.len();
            panel.total_reclaimable_bytes += group.total_waste;
            panel.selections.insert(
                group.id,
                DuplicateGroupSelection {
                    keep: group.recommended_keep_index,
                    delete: vec![false; group.files.len()],
                },
            );
            if !panel.collapse_new_groups {
                panel.expanded_group_ids.insert(group.id);
            }
            panel.groups.push(group);
            panel.append_rows(panel.groups.len() - 1);
        }
    }

    fn refresh_duplicate_rows(&mut self) {
        if self.duplicate_scan_session.is_none() {
            self.sort_duplicate_groups();
        }
        self.duplicates.rebuild_rows();
        self.duplicates.pending_delete = None;
        self.duplicates.total_duplicate_files = self
            .duplicates
            .groups
            .iter()
            .map(|group| group.files.len())
            .sum();
        self.duplicates.total_reclaimable_bytes = self
            .duplicates
            .groups
            .iter()
            .map(|group| group.total_waste)
            .sum();
        self.duplicates.selection_totals_dirty = true;
    }

    // A successful duplicate action only removes files from already verified groups.
    // Keep other groups, manual choices and the current mode without rereading the disk.
    fn remove_verified_copies(&mut self, removed: &HashSet<&str>) {
        let panel = &mut self.duplicates;
        panel.groups.retain_mut(|group| {
            if !group
                .files
                .iter()
                .any(|file| removed.contains(file.path.as_str()))
            {
                return true;
            };
            let selection = panel.selections.get_mut(&group.id).unwrap();
            let old_keep = selection.keep;
            let mut next_keep = 0;
            let mut choices = Vec::with_capacity(group.files.len());
            for (i, file) in group.files.iter().enumerate() {
                if removed.contains(file.path.as_str()) {
                    continue;
                }
                if i == old_keep {
                    next_keep = choices.len();
                }
                choices.push(selection.delete[i]);
            }
            if choices.len() < 2 {
                panel.expanded_group_ids.remove(&group.id);
                panel.selections.remove(&group.id);
                return false;
            }
            selection.keep = next_keep;
            selection.delete = choices;
            selection.delete[next_keep] = false;
            group
                .files
                .retain(|file| !removed.contains(file.path.as_str()));
            *group = dirotter_dup::group_from_verified_files(
                group.id,
                group.size,
                std::mem::take(&mut group.files),
            );
            true
        });
        self.refresh_duplicate_rows();
    }

    fn sort_duplicate_groups(&mut self) {
        match self.duplicates.sort.unwrap_or(DuplicateSort::Waste) {
            DuplicateSort::Waste => self.duplicates.groups.sort_by(|a, b| {
                b.total_waste
                    .cmp(&a.total_waste)
                    .then_with(|| b.size.cmp(&a.size))
                    .then_with(|| a.id.cmp(&b.id))
            }),
            DuplicateSort::Size => self.duplicates.groups.sort_by(|a, b| {
                b.size
                    .cmp(&a.size)
                    .then_with(|| b.total_waste.cmp(&a.total_waste))
                    .then_with(|| a.id.cmp(&b.id))
            }),
        }
    }

    fn reset_duplicate_selection_to_recommended(&mut self) {
        for group in &self.duplicates.groups {
            let enabled = (!self.duplicates.show_large_only || group.size >= LARGE_DUPLICATE)
                && self.duplicate_group_auto_select_enabled(group);
            let selection = self.duplicates.selections.get_mut(&group.id).unwrap();
            selection.keep = group.recommended_keep_index;
            selection.select_others(enabled);
        }
        self.duplicates.selection_totals_dirty = true;
    }

    fn clear_duplicate_selection(&mut self) {
        for selection in self.duplicates.selections.values_mut() {
            selection.delete.fill(false);
        }
        self.duplicates.selection_totals_dirty = true;
    }

    fn duplicate_delete_totals(&mut self) -> (usize, usize, u64) {
        if self.duplicates.selection_totals_dirty {
            let (groups, files, bytes) = self.duplicates.groups.iter().fold(
                (0usize, 0usize, 0u64),
                |(groups, files, bytes), group| {
                    let delete_count = self.duplicates.selected_files(group).count();
                    if delete_count == 0 {
                        return (groups, files, bytes);
                    }
                    (
                        groups + 1,
                        files + delete_count,
                        bytes.saturating_add(group.size.saturating_mul(delete_count as u64)),
                    )
                },
            );
            self.duplicates.selected_groups_cache = groups;
            self.duplicates.selected_files_cache = files;
            self.duplicates.selected_bytes_cache = bytes;
            self.duplicates.selection_totals_dirty = false;
        }
        (
            self.duplicates.selected_groups_cache,
            self.duplicates.selected_files_cache,
            self.duplicates.selected_bytes_cache,
        )
    }

    fn duplicate_target_from_path(&self, path: &str, size: u64) -> SelectedTarget {
        if let Some(store) = self.store.as_ref() {
            if let Some(node_id) = store.path_index.get(path).copied() {
                if let Some(target) = self.target_from_node_id(node_id) {
                    return target;
                }
            }
        }
        Self::file_target(path, size)
    }

    fn file_target(path: &str, size: u64) -> SelectedTarget {
        let name = PathBuf::from(path)
            .file_name()
            .and_then(|name| name.to_str())
            .map(Arc::<str>::from)
            .unwrap_or_else(|| Arc::<str>::from(path));
        SelectedTarget {
            node_id: None,
            name,
            path: Arc::<str>::from(path),
            size_bytes: size,
            kind: NodeKind::File,
            file_count: 1,
            dir_count: 0,
        }
    }

    fn queue_duplicate_delete_review(&mut self) {
        let mut targets = Vec::new();
        let mut group_count = 0usize;
        for group in &self.duplicates.groups {
            let mut any_selected = false;
            for file in self.duplicates.selected_files(group) {
                any_selected = true;
                targets.push(self.duplicate_target_from_path(&file.path, file.size));
            }
            if any_selected {
                group_count += 1;
            }
        }
        self.review_duplicate_targets(targets, group_count, self.t("删除选中", "Delete Selected"));
    }

    fn queue_duplicate_copy_review(&mut self, group_index: usize, copy: usize) {
        let group = &self.duplicates.groups[group_index];
        if !self.duplicates.can_delete_from(group)
            || self.duplicates.selections[&group.id].keep == copy
        {
            return;
        }
        let file = &group.files[copy];
        let target = self.duplicate_target_from_path(&file.path, file.size);
        self.review_duplicate_targets(vec![target], 1, self.t("删除此副本", "Delete this copy"));
    }

    fn review_duplicate_targets(
        &mut self,
        targets: Vec<SelectedTarget>,
        group_count: usize,
        label: &str,
    ) {
        if targets.is_empty() || self.delete_active() || self.duplicates.pending_delete.is_some() {
            return;
        }
        let estimated_bytes = targets.iter().map(|target| target.size_bytes).sum();
        self.duplicates.pending_delete = Some(DuplicateDeleteRequest {
            label: label.to_owned(),
            targets,
            estimated_bytes,
            group_count,
        });
    }

    fn handle_duplicate_delete_confirm_action(&mut self, action: DuplicateDeleteConfirmAction) {
        let Some(request) = self.duplicates.pending_delete.clone() else {
            return;
        };
        match action {
            DuplicateDeleteConfirmAction::RecycleBin => {
                self.queue_delete_request(
                    DeleteRequestScope {
                        label: request.label,
                        targets: request.targets,
                        selection_origin: SelectionOrigin::Duplicates,
                    },
                    ExecutionMode::RecycleBin,
                );
            }
            DuplicateDeleteConfirmAction::Permanent => {
                self.queue_delete_request(
                    DeleteRequestScope {
                        label: request.label,
                        targets: request.targets,
                        selection_origin: SelectionOrigin::Duplicates,
                    },
                    ExecutionMode::Permanent,
                );
            }
            DuplicateDeleteConfirmAction::Close => {}
        }
    }

    fn open_duplicate_file_location(&mut self, path: &str) {
        self.open_path_location(path);
    }

    fn open_path_location(&mut self, path: &str) {
        match dirotter_platform::select_in_explorer(path) {
            Ok(_) => {
                self.explorer_feedback = Some((
                    self.t(
                        "已在系统文件管理器中打开目标位置。",
                        "Opened the target location in the system file manager.",
                    )
                    .to_string(),
                    true,
                ));
            }
            Err(err) => {
                self.explorer_feedback = Some((
                    format!(
                        "{}: {}",
                        self.t("打开位置失败", "Failed to open location"),
                        err.message
                    ),
                    false,
                ));
            }
        }
    }

    fn selection_origin(&self) -> SelectionOrigin {
        match self.selection.source {
            Some(SelectionSource::Table) => SelectionOrigin::TopFiles,
            Some(SelectionSource::Duplicate) => SelectionOrigin::Duplicates,
            Some(SelectionSource::Error) | None => SelectionOrigin::Manual,
        }
    }

    fn risk_for_path(&self, path: &str) -> RiskLevel {
        let category = Self::cleanup_category_for_path(path, NodeKind::File);
        let risk = Self::cleanup_risk_for_path(path, category);
        if risk == RiskLevel::Low && path.to_ascii_lowercase().ends_with(":\\") {
            RiskLevel::Medium
        } else {
            risk
        }
    }

    fn cleanup_category_for_path(path: &str, kind: NodeKind) -> CleanupCategory {
        cleanup::cleanup_category_for_path(path, kind)
    }

    fn cleanup_risk_for_path(path: &str, category: CleanupCategory) -> RiskLevel {
        cleanup::cleanup_risk_for_path(path, category)
    }

    fn start_scan_for_root(&mut self, root: String) {
        if self.scan_active() || self.delete_active() {
            return;
        }
        self.root_input = root;
        self.start_scan();
    }

    fn delete_feedback_message(&self) -> Option<(String, String, bool)> {
        let report = self.execution_report.as_ref()?;
        let item = report.items.first()?;
        let removed_bytes: u64 = report.items.iter().map(|item| item.removed_bytes).sum();
        if removed_bytes > 0 {
            let title = if report.failed > 0 {
                self.t("部分项目已处理", "Cleanup Partially Completed")
            } else {
                self.t("删除已执行", "Delete executed")
            };
            return Some((
                title.to_string(),
                format!(
                    "{} · {}",
                    self.t("已永久删除", "Deleted Permanently"),
                    format_bytes(removed_bytes)
                ),
                report.failed == 0,
            ));
        }
        if report.succeeded > 0 && report.failed == 0 {
            return Some(match report.mode {
                ExecutionMode::RecycleBin => (
                    self.t("已移到回收站", "Moved to Recycle Bin").to_string(),
                    format!(
                        "{} {}",
                        format_count(report.succeeded as u64),
                        self.t(
                            "个项目已进入系统回收站，可从系统回收站恢复。",
                            "items were moved to the system recycle bin and can be restored there.",
                        )
                    ),
                    true,
                ),
                ExecutionMode::FastPurge => (
                    self.t("已快速移出", "Cleared from View").to_string(),
                    format!(
                        "{} {}",
                        format_count(report.succeeded as u64),
                        self.t(
                            "个项目已移入后台清理区，空间会在后台继续释放。",
                            "items were moved into the background cleanup area and disk space will continue to be reclaimed.",
                        )
                    ),
                    true,
                ),
                ExecutionMode::Permanent => (
                    self.t("已永久删除", "Deleted Permanently").to_string(),
                    format!(
                        "{} {}",
                        format_count(report.succeeded as u64),
                        self.t(
                            "个项目已永久删除，当前版本不提供撤销。",
                            "items were permanently deleted and cannot be undone in the current build.",
                        )
                    ),
                    true,
                ),
            });
        } else if report.failed > 0
            && (report.succeeded > 0
                || report
                    .items
                    .iter()
                    .any(|item| !item.removed_paths.is_empty()))
        {
            return Some((
                self.t("部分项目已处理", "Cleanup Partially Completed")
                    .to_string(),
                format!(
                    "{} {} / {} {}",
                    format_count(report.succeeded as u64),
                    self.t("成功", "succeeded"),
                    format_count(report.failed as u64),
                    self.t("失败", "failed")
                ),
                false,
            ));
        }

        let hint = match item.failure_kind {
            Some(ActionFailureKind::PermissionDenied) => self.t(
                "权限不足。请检查目标是否为系统目录，或使用更高权限重试。",
                "Permission denied. Check whether the target is protected or retry with higher privileges.",
            ),
            Some(ActionFailureKind::Protected) => self.t(
                "该目标被风险策略拦截，建议优先使用回收站删除或重新评估路径。",
                "This target was blocked by risk protection. Prefer recycle-bin deletion or review the path.",
            ),
            Some(ActionFailureKind::Io) => self.t(
                "文件或目录可能正被占用。关闭相关程序后重试。",
                "The file or directory may be in use. Close related programs and try again.",
            ),
            Some(ActionFailureKind::Missing) => self.t(
                "目标已不存在，界面会在下一次刷新后自动同步。",
                "The target no longer exists. The UI will synchronize on the next refresh.",
            ),
            Some(ActionFailureKind::PlatformUnavailable | ActionFailureKind::NotSupported) => {
                self.t(
                    "当前平台不支持该操作，建议改用回收站删除或系统文件管理器。",
                    "This operation is not supported on the current platform. Try recycle-bin deletion or the system file manager.",
                )
            }
            Some(ActionFailureKind::PrecheckMismatch) => self.t(
                "预检查与执行前状态不一致，建议重新选择该对象后重试。",
                "Precheck no longer matches current state. Re-select the item and try again.",
            ),
            Some(ActionFailureKind::UnsupportedType) => self.t(
                "当前只支持文件和目录，特殊对象请改用系统工具处理。",
                "Only files and directories are supported. Use system tools for special objects.",
            ),
            None => self.t(
                "删除执行失败，请查看下方消息并重试。",
                "Delete action failed. Review the message below and try again.",
            ),
        };

        Some((
            self.t("删除失败", "Delete Failed").to_string(),
            format!(
                "{} {}",
                self.t(
                    "删除执行失败，请查看下方消息并重试。",
                    "Delete action failed. Review the message below and try again.",
                ),
                hint
            ),
            false,
        ))
    }

    #[cfg(test)]
    fn path_matches_target(path: &str, target: &SelectedTarget) -> bool {
        if path == target.path.as_ref() {
            return true;
        }
        if target.kind != NodeKind::Dir {
            return false;
        }
        let Some(rest) = path.strip_prefix(target.path.as_ref()) else {
            return false;
        };
        rest.starts_with('\\') || rest.starts_with('/')
    }

    #[cfg(test)]
    fn path_matches_any_target(path: &str, targets: &[SelectedTarget]) -> bool {
        targets
            .iter()
            .any(|target| Self::path_matches_target(path, target))
    }

    #[cfg(test)]
    fn rebuild_store_without_targets(
        store: &NodeStore,
        targets: &[SelectedTarget],
    ) -> Option<NodeStore> {
        let mut next = NodeStore::default();
        let mut id_map: HashMap<NodeId, NodeId> = HashMap::new();

        for node in &store.nodes {
            let node_path = store.node_path(node);
            if Self::path_matches_any_target(node_path, targets) {
                continue;
            }
            let parent = node.parent.and_then(|old_id| id_map.get(&old_id).copied());
            let new_id = next.add_node(
                parent,
                store.node_name(node).to_string(),
                node_path.to_string(),
                node.kind,
                node.size_self,
            );
            id_map.insert(node.id, new_id);
        }

        if next.nodes.is_empty() {
            return None;
        }

        next.rollup();
        Some(next)
    }

    fn sync_summary_from_store(&mut self) {
        let summary = controller::summarize_store(self.store.as_ref()).unwrap_or_default();
        self.summary.scanned_files = summary.scanned_files;
        self.summary.scanned_dirs = summary.scanned_dirs;
        self.summary.bytes_observed = summary.bytes_observed;
    }

    fn sync_rankings_from_store(&mut self) {
        let Some(store) = self.store.as_ref() else {
            self.live_top_files.clear();
            self.live_top_dirs.clear();
            self.completed_top_files.clear();
            self.completed_top_dirs.clear();
            return;
        };

        let (top_files, top_dirs) = Self::result_rankings(store);
        self.set_result_rankings(top_files, top_dirs);
    }

    fn result_rankings(
        store: &NodeStore,
    ) -> (
        Vec<dirotter_scan::RankedPath>,
        Vec<dirotter_scan::RankedPath>,
    ) {
        let top_files = store
            .top_n_largest_files(32)
            .into_iter()
            .map(|node| (node.path.clone(), node.size_self))
            .collect();
        let top_dirs = store
            .largest_dirs(32)
            .into_iter()
            .map(|node| (node.path.clone(), node.size_subtree.max(node.size_self)))
            .collect();
        (top_files, top_dirs)
    }

    fn set_result_rankings(
        &mut self,
        top_files: Vec<dirotter_scan::RankedPath>,
        top_dirs: Vec<dirotter_scan::RankedPath>,
    ) {
        self.live_top_files = top_files.clone();
        self.live_top_dirs = top_dirs.clone();
        self.completed_top_files = top_files;
        self.completed_top_dirs = top_dirs;
    }

    fn can_release_system_memory(&self) -> bool {
        !self.system_memory_release_active()
            && !self.scan_active()
            && !self.delete_active()
            && self.queued_delete.is_none()
            && !self.result_store_load_active()
            && self.duplicate_scan_session.is_none()
    }

    fn start_system_memory_release(&mut self) {
        if !self.can_release_system_memory() {
            return;
        }

        let cached_store = self.take_idle_memory();
        self.maintenance_feedback = None;
        self.last_system_memory_release = None;
        self.memory_release_session = Some(start_memory_release_session(
            self.egui_ctx.clone(),
            cached_store,
        ));
    }

    fn process_memory_release_events(&mut self) {
        let Some(session) = self.memory_release_session.as_ref() else {
            return;
        };
        let Some(result) = take_finished_memory_release(session) else {
            return;
        };

        self.memory_release_session = None;
        self.last_auto_memory_release_at = Some(Instant::now());
        match result {
            Ok(report) => {
                self.last_system_memory_release =
                    Some(memory_followup::MemoryFollowup::new(report, Instant::now()));
                self.set_maintenance_feedback(
                    format!(
                        "{}  {}",
                        self.t("可用内存", "Available RAM"),
                        Self::memory_change(&report)
                    ),
                    true,
                );
            }
            Err(err) => self.set_maintenance_feedback(
                format!(
                    "{}: {}",
                    self.t("系统内存释放失败", "System memory release failed"),
                    err.message
                ),
                false,
            ),
        }
        if matches!(self.page, Page::Diagnostics) {
            self.refresh_diagnostics();
        } else {
            self.refresh_memory_status();
        }
    }

    fn execute_selected_delete(&mut self, mode: ExecutionMode) {
        let Some(target) = self.selected_target() else {
            return;
        };
        self.queue_delete_for_target(target, mode);
    }

    fn queue_delete_for_target(&mut self, target: SelectedTarget, mode: ExecutionMode) {
        let origin = if mode == ExecutionMode::FastPurge && self.can_fast_purge_target(&target) {
            SelectionOrigin::CacheCleanup
        } else {
            self.selection_origin()
        };
        self.queue_delete_request(Self::delete_request_for_target(target, origin), mode);
    }

    fn queue_delete_request(&mut self, request: DeleteRequestScope, mode: ExecutionMode) {
        self.pending_delete_confirmation = None;
        self.execution_report = None;
        self.queued_delete = Some(QueuedDeleteRequest { request, mode });
        self.egui_ctx.request_repaint();
    }

    fn process_queued_delete(&mut self) {
        if self.delete_active() {
            return;
        }
        let Some(request) = self.queued_delete.take() else {
            return;
        };
        self.execute_delete_request(request.request, request.mode);
    }

    fn execute_delete_request(&mut self, request: DeleteRequestScope, mode: ExecutionMode) {
        let mut plan = build_deletion_plan_with_origin(
            request
                .targets
                .iter()
                .map(|target| {
                    (
                        target.path.to_string(),
                        target.size_bytes,
                        if request.selection_origin == SelectionOrigin::CacheCleanup {
                            Self::cleanup_risk_for_path(&target.path, CleanupCategory::Cache)
                        } else {
                            self.risk_for_path(&target.path)
                        },
                    )
                })
                .collect(),
            request.selection_origin,
        );
        self.cleanup.quick = Default::default();
        self.cleanup.receipt = None;
        if request.selection_origin == SelectionOrigin::CacheCleanup {
            for (file, target) in plan.files.iter_mut().zip(&request.targets) {
                file.file_only = target.kind == NodeKind::File;
            }
        }
        self.pending_delete_confirmation = None;
        self.execution_report = None;
        self.explorer_feedback = None;
        self.status = AppStatus::Deleting;
        self.delete_session = Some(start_delete_session(
            self.egui_ctx.clone(),
            request,
            plan,
            mode,
        ));
        self.egui_ctx.request_repaint();
    }

    fn delete_active(&self) -> bool {
        self.delete_session.is_some() || self.delete_finalize_session.is_some()
    }

    fn system_memory_release_active(&self) -> bool {
        self.memory_release_session.is_some()
    }

    fn scan_finalizing(&self) -> bool {
        self.scan_finalize_session.is_some()
    }

    fn process_delete_events(&mut self) {
        let Some(session) = &self.delete_session else {
            return;
        };
        let session_snapshot = session.snapshot();

        let Some(payload) = take_finished_delete(session) else {
            return;
        };

        self.volume_monitor = Default::default();
        self.history
            .record(&self.cache, &payload, session_snapshot.started_at.elapsed());
        self.cleanup.receipt = payload.receipt;
        let report = payload.report;
        let cache_cleanup = payload.request.selection_origin == SelectionOrigin::CacheCleanup;
        let show_failures = (cache_cleanup
            || payload.request.selection_origin == SelectionOrigin::Duplicates)
            && report.failed > 0;
        let mut succeeded_targets = Vec::new();
        for item in &report.items {
            if item.success
                || (cache_cleanup && item.failure_kind == Some(ActionFailureKind::Missing))
            {
                if let Some(target) = payload
                    .request
                    .targets
                    .iter()
                    .find(|t| t.path.as_ref() == item.path)
                {
                    succeeded_targets.push(target.clone());
                }
                continue;
            }
            // A locked child does not undo removals of its siblings. Replay these
            // exact paths when the scan is reloaded from its original snapshot.
            for (path, is_dir, bytes) in &item.removed_paths {
                succeeded_targets.push(SelectedTarget {
                    node_id: None,
                    name: "".into(),
                    path: path.as_str().into(),
                    size_bytes: *bytes,
                    kind: if *is_dir {
                        NodeKind::Dir
                    } else {
                        NodeKind::File
                    },
                    file_count: u64::from(!is_dir),
                    dir_count: u64::from(*is_dir),
                });
            }
        }
        if cache_cleanup {
            // Account-wide discovery can include caches outside the current scan.
            let root = std::path::Path::new(self.result_root());
            succeeded_targets.retain(|t| {
                !root.as_os_str().is_empty()
                    && std::path::Path::new(t.path.as_ref()).starts_with(root)
            });
        }
        if !succeeded_targets.is_empty() {
            self.cleanup.growth = Growth::Hidden;
            self.result_store_load_session = None;
            if let Some(source) = self.scan_result_source.as_mut() {
                source
                    .deleted_targets
                    .extend(succeeded_targets.iter().cloned());
            }
            let can_use_saved_snapshot = self
                .scan_result_source
                .as_ref()
                .is_some_and(|source| source.snapshot_saved);
            let finalize_store =
                if session_snapshot.mode == ExecutionMode::FastPurge && can_use_saved_snapshot {
                    self.store = None;
                    None
                } else {
                    self.store.take()
                };
            self.delete_session = None;
            self.delete_finalize_session = Some(start_delete_finalize_session(
                self.egui_ctx.clone(),
                DeleteFinalizeInput {
                    duplicate_cleanup: payload.request.selection_origin
                        == SelectionOrigin::Duplicates,
                    started_at: session_snapshot.started_at,
                    label: session_snapshot.label,
                    target_count: session_snapshot.target_count,
                    mode: session_snapshot.mode,
                    succeeded_count: report.succeeded,
                    failed_count: report.failed,
                    show_failures,
                    report,
                    succeeded_targets,
                    summary: self.summary.clone(),
                    store: finalize_store,
                    cleanup_analysis: self.cleanup.analysis.clone(),
                    live_files: self.live_files.clone(),
                    live_top_files: self.live_top_files.clone(),
                    live_top_dirs: self.live_top_dirs.clone(),
                    completed_top_files: self.completed_top_files.clone(),
                    completed_top_dirs: self.completed_top_dirs.clone(),
                    errors: self.errors.clone(),
                },
            ));
            self.egui_ctx.request_repaint();
            return;
        } else if report.succeeded > 0 || report.items.iter().any(|i| i.removed_bytes > 0) {
            self.status = AppStatus::DeleteExecuted;
        } else {
            self.status = AppStatus::DeleteFailed;
        }
        self.set_execution_failure_details_open(show_failures);
        self.execution_report = Some(report);
        self.delete_session = None;
        self.refresh_diagnostics();
    }

    fn process_delete_finalize_events(&mut self) {
        let Some(session) = &self.delete_finalize_session else {
            return;
        };

        let Some(mut payload) = take_finished_delete_finalize(session) else {
            return;
        };

        payload.summary.error_count = payload.errors.len() as u64;
        self.live_files = payload.live_files;
        self.live_top_files = payload.live_top_files;
        self.live_top_dirs = payload.live_top_dirs;
        self.completed_top_files = payload.completed_top_files;
        self.completed_top_dirs = payload.completed_top_dirs;
        self.errors = payload.errors;
        self.store = payload.store;
        self.result_store_load_session = None;
        self.missing_result_store_root = None;
        self.summary = payload.summary;
        self.apply_cleanup_analysis(payload.cleanup_analysis);
        if payload.duplicate_cleanup
            && (self.duplicates.review_completed || self.duplicate_scan_session.is_some())
            && payload.report.failed == 0
        {
            let removed = payload
                .report
                .items
                .iter()
                .filter(|item| item.success)
                .map(|item| item.path.as_str())
                .collect();
            self.remove_verified_copies(&removed);
        } else {
            self.reset_duplicate_review();
        }
        self.selection = SelectionState::default();
        self.status = if payload.report.succeeded > 0
            || payload
                .report
                .items
                .iter()
                .any(|item| item.removed_bytes > 0)
        {
            AppStatus::DeleteExecuted
        } else {
            AppStatus::DeleteFailed
        };
        self.set_execution_failure_details_open(payload.show_failures);
        self.execution_report = Some(payload.report);
        self.delete_finalize_session = None;
        self.refresh_diagnostics();
    }

    fn select_path(&mut self, path: &str, source: SelectionSource) {
        self.selection = SelectionState::default();
        self.selection.selected_path = Some(path.to_string());
        self.selection.source = Some(source);
        self.selection.selected_node = self
            .store
            .as_ref()
            .and_then(|store| store.path_index.get(path).copied());
        self.execution_report = None;
        self.pending_delete_confirmation = None;
        self.explorer_feedback = None;
    }

    fn select_node(&mut self, node_id: NodeId, source: SelectionSource) {
        self.selection = SelectionState::default();
        self.selection.selected_node = Some(node_id);
        self.selection.selected_path = self
            .store
            .as_ref()
            .and_then(|store| store.nodes.get(node_id.0))
            .map(|node| node.path.to_string());
        self.selection.source = Some(source);
        self.execution_report = None;
        self.pending_delete_confirmation = None;
        self.explorer_feedback = None;
    }

    fn result_root(&self) -> &str {
        self.scan_result_source
            .as_ref()
            .map_or(self.root_input.as_str(), |source| source.root.as_str())
    }

    fn current_volume_info(&self) -> Option<dirotter_platform::VolumeInfo> {
        self.volume_monitor.current(self.result_root()).cloned()
    }

    fn volume_numbers(&self) -> Option<(u64, u64, u64)> {
        let volume = self.current_volume_info()?;
        let used = volume.total_bytes.saturating_sub(volume.available_bytes);
        Some((used, volume.available_bytes, volume.total_bytes))
    }

    fn scanned_coverage_ratio(&self) -> Option<f32> {
        let (used, _, _) = self.volume_numbers()?;
        if used == 0 {
            return None;
        }
        Some(self.summary.bytes_observed as f32 / used as f32)
    }

    fn scan_active(&self) -> bool {
        self.scan_session.is_some() || self.scan_finalizing()
    }

    fn finish_cancelled_scan(&mut self) {
        self.status = AppStatus::Cancelled;
        self.scan_current_path = None;
        self.scan_last_event_at = None;
        self.scan_cancel_requested = false;
        self.pending_batch_events.clear();
        self.pending_snapshots.clear();
        self.live_files.clear();
        self.completed_top_files = self.live_top_files.clone();
        self.completed_top_dirs = self.live_top_dirs.clone();
        self.execution_report = None;
        self.cleanup = CleanupPanelState::default();
        self.reset_duplicate_review();
        self.refresh_diagnostics();
        self.scan_session = None;
        self.scan_finalize_session = None;
    }

    fn process_scan_finalize_events(&mut self) {
        let Some(session) = &self.scan_finalize_session else {
            return;
        };

        let finished = {
            let mut relay = session.relay.lock().expect("scan finalize relay lock");
            relay.finished.take()
        };

        let Some(payload) = finished else {
            return;
        };

        let released_result_store = payload.store.is_none();
        if let Some(source) = self.scan_result_source.as_mut() {
            source.snapshot_saved = released_result_store;
        }
        self.store = payload.store;
        self.result_store_load_session = None;
        self.missing_result_store_root = None;
        self.summary = payload.summary;
        self.errors = payload.errors;
        self.set_result_rankings(payload.top_files, payload.top_dirs);
        self.cleanup.growth = payload.growth;
        self.apply_cleanup_analysis(Some(payload.cleanup_analysis));
        if released_result_store {
            self.selection = SelectionState::default();
        }
        self.reset_duplicate_review();
        self.status = AppStatus::Completed;
        self.scan_current_path = None;
        self.scan_last_event_at = None;
        self.scan_cancel_requested = false;
        self.execution_report = None;
        self.scan_finalize_session = None;
        if released_result_store {
            let _ = dirotter_platform::trim_process_memory();
            self.refresh_memory_status();
        }
        self.refresh_diagnostics();
    }

    fn refresh_diagnostics(&mut self) {
        self.refresh_memory_status();
        let telemetry_snapshot = telemetry::snapshot();
        let system_snapshot = telemetry::system_snapshot();
        let metrics = telemetry::metric_descriptors();
        let path_access = dirotter_platform::assess_path_access(self.result_root())
            .map(|a| {
                serde_json::json!({
                    "normalized_path": a.normalized_path,
                    "is_dir": a.is_dir,
                    "is_reparse_point": a.is_reparse_point,
                    "boundary": format!("{:?}", a.boundary),
                })
            })
            .unwrap_or_else(
                |e| serde_json::json!({"error": format!("{:?}: {}", e.kind, e.message)}),
            );

        self.diagnostics_json = serde_json::to_string_pretty(&serde_json::json!({
            "bundle_structure_version": 2,
            "settings_path": self.cache.settings_path().display().to_string(),
            "ephemeral_settings_fallback": self.cache.uses_ephemeral_settings(),
            "session_snapshot_root": self.cache.session_root().display().to_string(),
            "telemetry_snapshot": telemetry_snapshot,
            "system_snapshot": system_snapshot,
            "process_memory": self.process_memory,
            "system_memory": self.system_memory,
            "last_system_memory_release": self.last_system_memory_release.as_ref().map(|release| release.report),
            "result_store_resident": self.store.is_some(),
            "metrics": metrics,
            "current_errors": self.errors.len(),
            "path_access": path_access,
        }))
        .unwrap_or_else(|_| "{}".to_string());
    }

    fn set_maintenance_feedback(&mut self, message: String, success: bool) {
        self.maintenance_feedback = Some((message, success));
    }

    fn refresh_memory_status(&mut self) {
        self.process_memory = dirotter_platform::process_memory_stats().ok();
        self.system_memory = dirotter_platform::system_memory_stats().ok();
        let now = Instant::now();
        if let (Some(release), Some(memory)) =
            (&mut self.last_system_memory_release, self.system_memory)
        {
            release.sample(now, memory.available_phys_bytes);
        }
        self.last_memory_status_refresh = Some(now);
    }

    fn maybe_refresh_memory_status(&mut self) {
        let stale = self
            .last_memory_status_refresh
            .is_none_or(|at| at.elapsed() >= Duration::from_millis(MEMORY_STATUS_REFRESH_MS));
        if stale {
            self.refresh_memory_status();
        }
    }

    fn system_memory_pressure_active(&self) -> bool {
        self.system_memory.as_ref().is_some_and(|memory| {
            memory.low_memory_signal == Some(true)
                || memory.memory_load_percent >= HIGH_MEMORY_LOAD_PERCENT
        })
    }

    // The recent files and errors are user-visible results. Only discard spare
    // capacity and an index that can be reconstructed from this session's snapshot.
    fn take_idle_memory(&mut self) -> Option<NodeStore> {
        self.pending_batch_events.shrink_to_fit();
        self.pending_snapshots.shrink_to_fit();
        self.live_files.shrink_to_fit();
        self.errors.shrink_to_fit();
        if self.store.is_none()
            || self.result_store_is_in_active_use()
            || !self.scan_result_source.as_ref().is_some_and(|source| {
                source.snapshot_saved && self.cache.has_snapshot(&source.root)
            })
        {
            return None;
        }
        self.selection.selected_node = None;
        self.selection.folder = None;
        self.store.take()
    }

    fn clear_runtime_results(&mut self) {
        self.pending_batch_events.clear();
        self.pending_batch_events.shrink_to_fit();
        self.pending_snapshots.clear();
        self.pending_snapshots.shrink_to_fit();
        self.live_files.clear();
        self.live_files.shrink_to_fit();
        self.live_top_files.clear();
        self.live_top_files.shrink_to_fit();
        self.live_top_dirs.clear();
        self.live_top_dirs.shrink_to_fit();
        self.diagnostics_json.clear();
        self.diagnostics_json.shrink_to_fit();
        self.errors.clear();
        self.errors.shrink_to_fit();
    }

    fn save_snapshot_before_memory_release(&mut self) -> bool {
        let Some(store) = self.store.as_ref() else {
            return false;
        };
        let root = self.result_root().to_owned();
        let snapshot_saved = self.cache.save_snapshot(&root, store).is_ok();
        self.scan_result_source = Some(ScanResultSource {
            root,
            snapshot_saved,
            deleted_targets: Vec::new(),
        });
        snapshot_saved
    }

    fn release_result_store_to_snapshot(&mut self) -> bool {
        if self.store.is_none()
            || self.result_store_load_session.is_some()
            || self.duplicate_scan_session.is_some()
        {
            return false;
        }
        if !self.save_snapshot_before_memory_release() {
            return false;
        }
        self.store = None;
        self.result_store_load_session = None;
        self.missing_result_store_root = None;
        self.selection = SelectionState::default();
        self.reset_duplicate_review();
        true
    }

    #[cfg(test)]
    fn ensure_store_loaded_from_cache(&mut self) -> bool {
        if self.store.is_some() {
            return true;
        }
        match self.cache.load_latest_snapshot(self.result_root()) {
            Ok(Some(snapshot)) => {
                self.store = Some(snapshot);
                self.sync_summary_from_store();
                self.sync_rankings_from_store();
                if self.cleanup.analysis.is_none() {
                    self.refresh_cleanup_analysis();
                }
                self.reset_duplicate_review();
                self.refresh_memory_status();
                true
            }
            _ => false,
        }
    }

    fn can_reload_result_store_from_cache(&self) -> bool {
        self.store.is_none()
            && (!self.duplicates.review_completed || self.selection.ranked.is_some())
            && self
                .scan_result_source
                .as_ref()
                .is_some_and(|source| source.snapshot_saved)
            && (self.summary.bytes_observed > 0
                || !self.completed_top_files.is_empty()
                || !self.completed_top_dirs.is_empty())
    }

    fn result_store_is_in_active_use(&self) -> bool {
        self.result_store_load_session.is_some()
            || self.duplicate_scan_session.is_some()
            || matches!(self.page, Page::Duplicates)
            || (self.selection.ranked.is_some()
                && matches!(self.page, Page::Dashboard | Page::CurrentScan))
    }

    fn result_store_load_active(&self) -> bool {
        self.result_store_load_session.is_some()
    }

    fn navigate_to(&mut self, page: Page) {
        if matches!(page, Page::Dashboard | Page::CurrentScan) && self.selection.ranked.is_some() {
            self.begin_result_store_load_if_needed();
        }
        if page == Page::Duplicates && self.page != page {
            self.missing_result_store_root = None;
        }
        self.page = page;
    }

    fn begin_result_store_load_if_needed(&mut self) {
        let Some(source) = self.scan_result_source.as_ref() else {
            return;
        };
        if self.result_store_load_session.is_some()
            || self.scan_active()
            || self.delete_active()
            || !self.can_reload_result_store_from_cache()
            || self.missing_result_store_root.as_deref() == Some(source.root.as_str())
        {
            return;
        }

        self.result_store_load_session = Some(start_result_store_load_session(
            self.egui_ctx.clone(),
            self.cache.session_root().to_path_buf(),
            source.root.clone(),
            source.deleted_targets.clone(),
            self.selection.ranked.is_some(),
        ));
        self.egui_ctx.request_repaint();
    }

    fn process_result_store_load_events(&mut self) {
        let Some(session) = &self.result_store_load_session else {
            return;
        };

        let Some(payload) = take_finished_result_store_load(session) else {
            return;
        };

        let directory_only = session.directory_only;
        self.result_store_load_session = None;
        let keep_loaded_store = matches!(self.page, Page::Duplicates);
        if let Some(store) = payload.store {
            // A single load can serve several successive clicks. Resolve the latest path
            // against the post-deletion index without replacing the current review state.
            if directory_only && self.selection.ranked.is_none() && !keep_loaded_store {
                std::thread::spawn(move || drop(store));
                return;
            }
            if directory_only || self.selection.ranked.is_some() {
                self.selection.selected_node = self
                    .selection
                    .selected_path
                    .as_deref()
                    .and_then(|path| store.path_index.get(path).copied());
                self.store = Some(store);
                self.missing_result_store_root = None;
                self.refresh_memory_status();
                return;
            }
            if keep_loaded_store {
                self.store = Some(store);
            } else {
                self.store = None;
            }
            if let Some(summary) = payload.summary {
                self.summary.scanned_files = summary.scanned_files;
                self.summary.scanned_dirs = summary.scanned_dirs;
                self.summary.bytes_observed = summary.bytes_observed;
            }
            self.set_result_rankings(payload.top_files, payload.top_dirs);
            self.apply_cleanup_analysis(payload.cleanup_analysis);
            self.reset_duplicate_review();
            self.refresh_memory_status();
            self.missing_result_store_root = None;
        } else {
            self.missing_result_store_root = Some(payload.root);
        }
    }

    fn maybe_auto_release_memory(&mut self) {
        if !self.can_release_system_memory() || self.result_store_is_in_active_use() {
            return;
        }
        if self.last_user_activity.elapsed() < Duration::from_secs(IDLE_MEMORY_RELEASE_SECS) {
            return;
        }
        if self
            .last_auto_memory_release_at
            .is_some_and(|at| at.elapsed() < Duration::from_secs(AUTO_MEMORY_RELEASE_COOLDOWN_SECS))
        {
            return;
        }
        if !self.system_memory_pressure_active() {
            return;
        }

        drop(self.take_idle_memory());
        if matches!(self.status, AppStatus::Completed)
            && !self.duplicates.review_completed
            && self.store.is_some()
        {
            let _ = self.release_result_store_to_snapshot();
        }
        let _ = dirotter_platform::trim_process_memory();
        if matches!(self.page, Page::Diagnostics) {
            self.refresh_diagnostics();
        } else {
            self.refresh_memory_status();
        }
        self.last_auto_memory_release_at = Some(Instant::now());
    }

    fn recommended_boost_action(&self) -> BoostAction {
        if self
            .cleanup
            .analysis
            .as_ref()
            .is_some_and(|analysis| analysis.quick_clean_bytes > 0)
        {
            BoostAction::QuickCacheCleanup
        } else if self.summary.bytes_observed == 0 {
            BoostAction::StartScan
        } else if self
            .cleanup
            .analysis
            .as_ref()
            .is_some_and(|analysis| analysis.reclaimable_bytes > 0)
        {
            BoostAction::ReviewSuggestions
        } else {
            BoostAction::NoImmediateAction
        }
    }

    fn execute_recommended_boost(&mut self) {
        match self.recommended_boost_action() {
            BoostAction::StartScan => self.start_scan(),
            BoostAction::QuickCacheCleanup => self.queue_cleanup_cache_delete(),
            BoostAction::ReviewSuggestions => {
                let default_category =
                    self.cleanup.analysis.as_ref().and_then(|analysis| {
                        analysis.categories.first().map(|entry| entry.category)
                    });
                self.cleanup.detail_category = default_category;
                self.navigate_to(Page::Cleanup);
            }
            BoostAction::NoImmediateAction => self.focus_largest_items(),
        }
    }

    fn release_dir_otter_memory(&mut self) {
        let before_process = dirotter_platform::process_memory_stats().ok();
        self.result_store_load_session = None;
        self.missing_result_store_root = None;
        self.clear_runtime_results();
        self.completed_top_files.clear();
        self.completed_top_files.shrink_to_fit();
        self.completed_top_dirs.clear();
        self.completed_top_dirs.shrink_to_fit();
        self.cleanup = CleanupPanelState::default();
        self.execution_report = None;
        self.explorer_feedback = None;
        self.selection = SelectionState::default();
        self.store = None;
        self.scan_result_source = None;
        self.summary = ScanSummary::default();
        self.scan_current_path = None;
        self.scan_last_event_at = None;
        self.status = AppStatus::Idle;
        self.reset_duplicate_review();
        let trimmed = dirotter_platform::trim_process_memory();
        self.refresh_diagnostics();
        let reclaimed = before_process
            .zip(self.process_memory)
            .map(|(before, after)| {
                before
                    .working_set_bytes
                    .saturating_sub(after.working_set_bytes)
            });
        match trimmed {
            Ok(()) => {
                let mut message = self
                    .t(
                        "已清空当前结果并优化 DirOtter 内存占用。",
                        "Cleared the current result and optimized DirOtter memory usage.",
                    )
                    .to_string();
                if let Some(bytes) = reclaimed {
                    message.push(' ');
                    message.push_str(
                        format!(
                            "{} {}。",
                            self.t("工作集回收约", "Working set reclaimed about"),
                            format_bytes(bytes)
                        )
                        .as_str(),
                    );
                }
                self.set_maintenance_feedback(message, true);
            }
            Err(err) => self.set_maintenance_feedback(
                format!(
                    "{}: {}",
                    self.t(
                        "已清空当前结果，但 Windows 工作集收缩失败",
                        "Cleared current results, but Windows working-set trimming failed"
                    ),
                    err.message
                ),
                false,
            ),
        }
    }

    fn purge_staging_manually(&mut self) {
        match dirotter_platform::purge_all_staging_roots() {
            Ok(()) => self.set_maintenance_feedback(
                self.t(
                    "已清理异常中断后残留的临时删除区内容。",
                    "Cleaned leftover items from the interrupted cleanup area.",
                )
                .to_string(),
                true,
            ),
            Err(err) => self.set_maintenance_feedback(
                format!(
                    "{}: {}",
                    self.t(
                        "清理异常中断的临时删除区失败",
                        "Failed to clean the interrupted cleanup area",
                    ),
                    err.message
                ),
                false,
            ),
        }
    }

    fn start_scan(&mut self) {
        // Finalization owns this session's snapshot until its result has been delivered.
        if self.scan_active() || self.delete_active() {
            return;
        }
        self.scan_result_source = Some(ScanResultSource {
            root: self.root_input.clone(),
            snapshot_saved: false,
            deleted_targets: Vec::new(),
        });
        self.page = Page::CurrentScan;
        self.status = AppStatus::Scanning;
        self.scan_current_path = None;
        self.scan_last_event_at = Some(Instant::now());
        self.scan_cancel_requested = false;
        self.scan_dropped_batches = 0;
        self.scan_dropped_snapshots = 0;
        self.scan_dropped_progress = 0;
        self.pending_batch_events.clear();
        self.pending_snapshots.clear();
        self.live_files.clear();
        self.live_top_files.clear();
        self.live_top_dirs.clear();
        self.completed_top_files.clear();
        self.completed_top_dirs.clear();
        self.selection = SelectionState::default();
        self.store = None;
        self.result_store_load_session = None;
        self.missing_result_store_root = None;
        self.cleanup = CleanupPanelState::default();
        self.reset_duplicate_review();
        self.queued_delete = None;
        self.pending_delete_confirmation = None;
        self.execution_report = None;
        self.last_coalesce_commit = Instant::now();
        let scan_config = self.selected_scan_config();

        let handle = start_scan(PathBuf::from(self.result_root()), scan_config);
        let (events, cancel) = handle.into_parts();
        let relay = Arc::new(Mutex::new(ScanRelayState::default()));
        let relay_thread_state = Arc::clone(&relay);
        let ctx = self.egui_ctx.clone();
        std::thread::spawn(move || {
            while let Ok(event) = events.recv() {
                let mut state = relay_thread_state.lock().expect("scan relay lock");
                state.last_event_at = Instant::now();
                match event {
                    ScanEvent::Progress(progress) => {
                        if state.latest_progress.is_some() {
                            state.dropped_progress = state.dropped_progress.saturating_add(1);
                        }
                        state.latest_progress = Some(progress);
                    }
                    ScanEvent::Batch(batch) => {
                        state.pending_batches.push_back(batch);
                        if state.pending_batches.len() > MAX_PENDING_BATCH_EVENTS {
                            let drop_n = state.pending_batches.len() - MAX_PENDING_BATCH_EVENTS;
                            state.pending_batches.drain(0..drop_n);
                            state.dropped_batches =
                                state.dropped_batches.saturating_add(drop_n as u64);
                        }
                    }
                    ScanEvent::Snapshot { delta, view } => {
                        if state.latest_snapshot.is_some() {
                            state.dropped_snapshots = state.dropped_snapshots.saturating_add(1);
                        }
                        state.latest_snapshot = Some((delta, view));
                    }
                    ScanEvent::Finished {
                        summary,
                        store,
                        errors,
                    } => {
                        state.finished = Some(FinishedPayload {
                            summary,
                            store,
                            errors,
                        });
                    }
                }
                drop(state);
                ctx.request_repaint();
            }
        });
        self.scan_session = Some(ScanSession {
            mode: self.scan_mode,
            cancel,
            relay,
        });
        self.page = Page::CurrentScan;
    }

    fn process_scan_events(&mut self) {
        let mut finished: Option<FinishedPayload> = None;

        if let Some(session) = &self.scan_session {
            let (
                progress,
                batches,
                snapshot,
                relay_finished,
                last_event_at,
                dropped_batches,
                dropped_snapshots,
                dropped_progress,
            ) = {
                let mut relay = session.relay.lock().expect("scan relay lock");
                (
                    relay.latest_progress.take(),
                    std::mem::take(&mut relay.pending_batches),
                    relay.latest_snapshot.take(),
                    relay.finished.take(),
                    relay.last_event_at,
                    relay.dropped_batches,
                    relay.dropped_snapshots,
                    relay.dropped_progress,
                )
            };

            self.scan_last_event_at = Some(last_event_at);
            self.scan_dropped_batches = dropped_batches;
            self.scan_dropped_snapshots = dropped_snapshots;
            self.scan_dropped_progress = dropped_progress;

            if let Some(progress) = progress {
                self.scan_current_path = progress.current_path;
                self.summary = progress.summary;
                self.perf.snapshot_queue_depth = progress
                    .queue_depth
                    .max(progress.metadata_backlog)
                    .max(progress.publisher_lag);
            }

            for batch in batches {
                self.pending_batch_events.push_back(batch);
                if self.pending_batch_events.len() > MAX_PENDING_BATCH_EVENTS {
                    let drop_n = self.pending_batch_events.len() - MAX_PENDING_BATCH_EVENTS;
                    self.pending_batch_events.drain(0..drop_n);
                    telemetry::record_ui_backpressure(drop_n as u64, 0);
                }
            }

            if let Some((delta, view)) = snapshot {
                let (top_files, top_dirs) = view.into_rankings();
                self.live_top_files = top_files;
                self.live_top_dirs = top_dirs;
                self.pending_snapshots.push_back(delta);
                // Keep live scan snapshots lightweight on the UI thread.
                // The full result store is delivered once the scan finishes.
                if self.pending_snapshots.len() > MAX_PENDING_SNAPSHOTS {
                    let drop_n = self.pending_snapshots.len() - MAX_PENDING_SNAPSHOTS;
                    self.pending_snapshots.drain(0..drop_n);
                    telemetry::record_ui_backpressure(0, drop_n as u64);
                }
            }

            finished = relay_finished;
        }

        // Coalesce UI updates according to the active scan mode cadence.
        if self.last_coalesce_commit.elapsed()
            >= Duration::from_millis(self.selected_scan_config().effective_snapshot_ms())
        {
            while let Some(batch) = self.pending_batch_events.pop_front() {
                for item in batch {
                    if !item.is_dir {
                        self.live_files.push((item.path, item.size));
                    }
                }
            }
            if self.live_files.len() > MAX_LIVE_FILES {
                let drop_n = self.live_files.len() - MAX_LIVE_FILES;
                self.live_files.drain(0..drop_n);
            }
            while let Some(snapshot) = self.pending_snapshots.pop_front() {
                self.summary = snapshot.summary;
            }
            self.last_coalesce_commit = Instant::now();
        }

        if let Some(finished) = finished {
            if self.scan_cancel_requested {
                self.errors = finished.errors;
                self.finish_cancelled_scan();
                return;
            }

            self.status = AppStatus::Finalizing;
            self.summary = finished.summary.clone();
            self.scan_current_path = Some(Arc::<str>::from(
                self.t("正在整理最终结果…", "Finalizing final results...")
                    .to_string(),
            ));
            self.scan_last_event_at = Some(Instant::now());
            self.completed_top_files = self.live_top_files.clone();
            self.completed_top_dirs = self.live_top_dirs.clone();
            self.execution_report = None;
            let mode = self.scan_session.take().expect("active scan").mode;
            let relay = Arc::new(Mutex::new(ScanFinalizeRelayState::default()));
            let relay_state = Arc::clone(&relay);
            let ctx = self.egui_ctx.clone();
            let cache = Arc::clone(&self.cache);
            let root = self.result_root().to_owned();
            std::thread::spawn(move || {
                let scope = format!("{}|{}", mode.as_setting_value(), root);
                let growth = match cache.folder_growth(&scope, &finished.store, &finished.errors) {
                    Ok(None) => Growth::Baseline,
                    Ok(Some(rows)) => Growth::Compared(
                        rows.into_iter()
                            .map(|(id, delta)| {
                                let node = &finished.store.nodes[id.0];
                                (
                                    node.path.clone(),
                                    node.size_self.max(node.size_subtree),
                                    delta,
                                )
                            })
                            .collect(),
                    ),
                    Err(e) => Growth::Error(e.to_string()),
                };
                let cleanup_analysis = Self::build_cleanup_analysis(&finished.store);
                let (top_files, top_dirs) = Self::result_rankings(&finished.store);
                let store = if cache.save_snapshot(&root, &finished.store).is_ok() {
                    drop(finished.store);
                    None
                } else {
                    Some(finished.store)
                };
                let mut state = relay_state.lock().expect("scan finalize relay lock");
                state.finished = Some(ScanFinalizePayload {
                    growth,
                    summary: finished.summary,
                    store,
                    errors: finished.errors,
                    cleanup_analysis,
                    top_files,
                    top_dirs,
                });
                drop(state);
                ctx.request_repaint();
            });
            self.scan_finalize_session = Some(ScanFinalizeSession { relay });
            self.refresh_diagnostics();
        }

        let t = telemetry::snapshot();
        self.perf.avg_snapshot_commit_ms = t.avg_snapshot_commit_ms;
        self.perf.avg_scan_batch_size = t.avg_scan_batch_size;
    }

    #[allow(dead_code)]
    fn ui_nav(&mut self, ui: &mut egui::Ui) {
        ui.add_space(24.0);

        // 品牌区域 - 更清晰的层次
        ui.vertical(|ui| {
            ui.add_space(8.0);
            ui.heading("DirOtter");
            ui.add_space(12.0);
            ui.label(
                egui::RichText::new(self.t(
                    "冷静地理解目录树，而不是急着清理一切。",
                    "A calmer way to understand your file tree.",
                ))
                .text_style(egui::TextStyle::Small)
                .color(ui.visuals().text_color()),
            );
        });
        ui.add_space(32.0);

        // 导航标题 - 使用品牌色和更好的间距
        ui.label(
            egui::RichText::new(self.t("导航", "Navigation"))
                .text_style(egui::TextStyle::Small)
                .color(river_teal())
                .strong(),
        );
        ui.add_space(16.0);

        // 主导航项 - 更大的点击区域和更好的视觉反馈
        for (p, label_zh, label_en) in [
            (Page::Dashboard, "概览", "Overview"),
            (Page::CurrentScan, "扫描进行中", "Live Scan"),
            (Page::Duplicates, "重复文件", "Duplicate Files"),
            (Page::Settings, "偏好设置", "Settings"),
        ] {
            let selected = self.page == p;
            let text = egui::RichText::new(self.t(label_zh, label_en))
                .size(15.0)
                .color(ui.visuals().text_color());
            let response = ui.add_sized(
                [ui.available_width(), NAV_ITEM_HEIGHT],
                egui::SelectableLabel::new(selected, text),
            );
            if response.clicked() {
                self.page = p;
            }
        }

        // 高级工具区域
        if self.advanced_tools_enabled {
            ui.add_space(24.0);
            ui.separator();
            ui.add_space(12.0);
            ui.label(
                egui::RichText::new(self.t("高级工具", "Advanced Tools"))
                    .text_style(egui::TextStyle::Small)
                    .color(river_teal())
                    .strong(),
            );
            ui.add_space(12.0);
            for (p, label_zh, label_en) in [
                (Page::Errors, "错误中心", "Errors"),
                (Page::Diagnostics, "诊断信息", "Diagnostics"),
            ] {
                let selected = self.page == p;
                let text = egui::RichText::new(self.t(label_zh, label_en))
                    .size(14.0)
                    .color(if selected {
                        ui.visuals().selection.bg_fill
                    } else {
                        ui.visuals().text_color()
                    });
                let response = ui.add_sized(
                    [ui.available_width(), NAV_ITEM_HEIGHT],
                    egui::SelectableLabel::new(selected, text),
                );
                if response.clicked() {
                    self.page = p;
                }
            }
        }
    }

    fn ui_dashboard(&mut self, ui: &mut egui::Ui) {
        self.ui_dashboard_header(ui);
        if !self.scan_active() {
            dashboard::render_scan_target_card(self, ui);
        }
        self.ui_cleanup_receipt(ui);
        let mut selected = None;
        match &self.cleanup.growth {
            Growth::Hidden => {}
            Growth::Baseline => {
                ui.weak(self.t(
                    "已记录目录大小，下次同模式扫描可对比增长。",
                    "Folder sizes saved for comparison on the next scan in this mode.",
                ));
            }
            Growth::Error(e) => {
                ui.label(format!("{} · {}", self.t("失败", "failed"), e));
            }
            Growth::Compared(rows) if rows.is_empty() => {}
            Growth::Compared(rows) => {
                surface_frame(ui).show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.strong(self.t(
                        "较上次扫描增长的目录",
                        "Folders that grew since the last scan",
                    ));
                    for (path, size, delta) in rows {
                        ui.horizontal(|ui| {
                            if ui
                                .link(truncate_middle(path, 60))
                                .on_hover_text(path.as_ref())
                                .clicked()
                            {
                                selected = Some((path.clone(), *size));
                            }
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.colored_label(
                                        warning_amber(),
                                        format!("+{}", format_bytes(*delta)),
                                    );
                                    ui.label(format_bytes(*size));
                                },
                            );
                        });
                    }
                });
            }
        }
        if let Some((path, size)) = selected {
            self.select_ranked_item(&path, NodeKind::Dir, size);
        }
        dashboard::ui_dashboard(self, ui);
    }

    fn ui_current_scan(&mut self, ui: &mut egui::Ui) {
        result_pages::ui_current_scan(self, ui);
    }

    fn ui_duplicates(&mut self, ui: &mut egui::Ui) {
        duplicates_pages::ui_duplicates(self, ui);
    }

    fn ui_errors(&mut self, ui: &mut egui::Ui) {
        advanced_pages::ui_errors(self, ui);
    }

    fn ui_diagnostics(&mut self, ui: &mut egui::Ui) {
        settings_pages::ui_diagnostics(self, ui);
    }

    fn ui_settings(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        settings_pages::ui_settings(self, ui, ctx);
    }

    #[allow(dead_code)]
    fn ui_toolbar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new("DirOtter")
                    .size(22.0)
                    .strong()
                    .color(ui.visuals().text_color()),
            );
            ui.add_space(10.0);
            let scanning = self.scan_session.is_some();
            let finalizing = self.scan_finalizing();
            status_badge(
                ui,
                self.status_text(),
                scanning || finalizing || self.delete_active(),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let active = scanning;
                let deleting = self.delete_active();
                let stop_label = if self.scan_cancel_requested {
                    self.t("正在停止", "Stopping")
                } else if active {
                    self.t("停止扫描", "Stop Scan")
                } else if finalizing {
                    self.t("整理中", "Finalizing")
                } else {
                    self.t("取消", "Cancel")
                };
                if ui
                    .add_enabled_ui(active && !self.scan_cancel_requested, |ui| {
                        sized_button(ui, 108.0, stop_label)
                    })
                    .inner
                    .clicked()
                {
                    if let Some(session) = &self.scan_session {
                        session.cancel.store(true, Ordering::SeqCst);
                        self.scan_cancel_requested = true;
                        self.status = AppStatus::Cancelled;
                        self.scan_current_path = None;
                    }
                }
                let start_label = if active {
                    self.t("扫描中", "Scanning")
                } else if finalizing {
                    self.t("整理中", "Finalizing")
                } else if deleting {
                    self.t("删除中", "Deleting")
                } else {
                    self.t("开始扫描", "Start Scan")
                };
                if ui
                    .add_enabled_ui(!active && !finalizing && !deleting, |ui| {
                        sized_button(ui, 108.0, start_label)
                    })
                    .inner
                    .clicked()
                {
                    self.start_scan();
                }
            });
        });
    }

    #[allow(dead_code)]
    fn ui_inspector(&mut self, ui: &mut egui::Ui) {
        let selected_target = self.selected_target();
        let selected_target_view = selected_target
            .as_ref()
            .map(|target| self.inspector_target_view_model(target));
        let delete_task_view = self.delete_task_view_model();
        let inspector_actions_view = self.inspector_actions_view_model(selected_target.as_ref());
        let explorer_feedback_view = self.inspector_explorer_feedback_view_model();
        let delete_feedback_view = self.inspector_delete_feedback_view_model();
        let execution_report_view = self.inspector_execution_report_view_model();
        let memory_status_view = self.inspector_memory_status_view_model();
        let maintenance_feedback_view = self.inspector_maintenance_feedback_view_model();
        ui.add_space(8.0);
        ui.label(
            egui::RichText::new(self.t("检查器", "Inspector"))
                .text_style(egui::TextStyle::Name("title".into())),
        );
        ui.label(
            egui::RichText::new(self.t("当前聚焦对象详情", "Details for the current selection"))
                .text_style(egui::TextStyle::Small)
                .color(ui.visuals().weak_text_color()),
        );
        ui.add_space(10.0);
        egui::ScrollArea::vertical()
            .id_source("inspector-scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                surface_panel(ui, |ui| {
                    if let Some(target) = selected_target_view.as_ref() {
                        stat_row(
                            ui,
                            self.t("名称", "Name"),
                            target.name_value.as_ref(),
                            target.name_hint,
                        );
                        stat_row(
                            ui,
                            self.t("路径", "Path"),
                            &target.path_value,
                            target.path_hint,
                        );
                        stat_row(
                            ui,
                            self.t("大小", "Size"),
                            &target.size_value,
                            &target.size_hint,
                        );
                    } else {
                        ui.label(self.t(
                            "尚未选择任何文件或目录。可以从实时列表、重复文件或错误中心点选对象。",
                            "No file or folder is selected yet. Pick one from the live list, duplicate review, or errors.",
                        ));
                    }
                });

                if let Some(snapshot) = delete_task_view.as_ref() {
                    ui.add_space(10.0);
                    surface_panel(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new(snapshot.title)
                                    .text_style(egui::TextStyle::Name("title".into())),
                            );
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                ui.add(egui::Spinner::new().size(18.0));
                            });
                        });
                        ui.label(
                            egui::RichText::new(snapshot.description)
                                .text_style(egui::TextStyle::Small)
                                .color(ui.visuals().weak_text_color()),
                        );
                        ui.add_space(8.0);
                        stat_row(
                            ui,
                            self.t("目标", "Target"),
                            &snapshot.target_value,
                            &snapshot.target_hint,
                        );
                        stat_row(
                            ui,
                            &snapshot.progress_title,
                            &snapshot.progress_value,
                            &snapshot.progress_hint,
                        );
                        stat_row(
                            ui,
                            self.t("已耗时", "Elapsed"),
                            &snapshot.elapsed_value,
                            snapshot.elapsed_hint,
                        );
                        if let (Some(current_title), Some(current_target)) = (
                            snapshot.current_target_title.as_ref(),
                            snapshot.current_target_value.as_ref(),
                        ) {
                            stat_row(
                                ui,
                                current_title,
                                current_target,
                                snapshot.current_target_hint.unwrap_or(""),
                            );
                        }
                    });
                }

                ui.add_space(10.0);
                surface_panel(ui, |ui| {
                    ui.label(
                        egui::RichText::new(self.t("快速操作", "Quick Actions"))
                            .text_style(egui::TextStyle::Name("title".into())),
                    );
                    ui.label(
                        egui::RichText::new(&inspector_actions_view.section_description)
                            .text_style(egui::TextStyle::Small)
                            .color(ui.visuals().weak_text_color()),
                    );
                    ui.add_space(8.0);
                    ui.vertical(|ui| {
                        if ui
                            .add_enabled_ui(inspector_actions_view.can_open_location, |ui| {
                                sized_button(
                                    ui,
                                    ui.available_width(),
                                    &inspector_actions_view.open_location_label,
                                )
                            })
                            .inner
                            .clicked()
                        {
                            if let Some(target) = selected_target.as_ref() {
                                self.open_path_location(target.path.as_ref());
                            }
                        }
                        if inspector_actions_view.show_fast_cleanup
                            && ui
                                .add_enabled_ui(inspector_actions_view.can_fast_cleanup, |ui| {
                                    sized_primary_button(
                                        ui,
                                        ui.available_width(),
                                        &inspector_actions_view.fast_cleanup_label,
                                    )
                                })
                                .inner
                                .clicked()
                        {
                            if let Some(target) = selected_target.clone() {
                                self.queue_delete_for_target(target, ExecutionMode::FastPurge);
                            }
                        }
                        if ui
                            .add_enabled_ui(inspector_actions_view.can_recycle, |ui| {
                                sized_button(
                                    ui,
                                    ui.available_width(),
                                    &inspector_actions_view.recycle_label,
                                )
                            })
                            .inner
                            .clicked()
                        {
                            self.execute_selected_delete(ExecutionMode::RecycleBin);
                        }
                        let permanent = egui::Button::new(&inspector_actions_view.permanent_label)
                            .fill(danger_red());
                        if ui
                            .add_enabled_ui(inspector_actions_view.can_permanent_delete, |ui| {
                                ui.add_sized([ui.available_width(), CONTROL_HEIGHT], permanent)
                            })
                            .inner
                            .clicked()
                        {
                            if let Some(target) = selected_target.clone() {
                                self.pending_delete_confirmation = Some(PendingDeleteConfirmation {
                                    request: Self::delete_request_for_target(
                                        target.clone(),
                                        self.selection_origin(),
                                    ),
                                    risk: self.risk_for_path(target.path.as_ref()),
                                });
                            }
                        }
                        ui.add_space(6.0);
                        ui.separator();
                        ui.add_space(6.0);
                        if ui
                            .add_enabled_ui(inspector_actions_view.can_release_memory, |ui| {
                                sized_primary_button(
                                    ui,
                                    ui.available_width(),
                                    &inspector_actions_view.release_memory_label,
                                )
                            })
                            .inner
                            .on_hover_text(&inspector_actions_view.release_memory_tooltip)
                            .clicked()
                        {
                            self.start_system_memory_release();
                        }
                    });
                    if let Some(message) = inspector_actions_view.info_message.as_ref() {
                        ui.label(
                            egui::RichText::new(message)
                                .text_style(egui::TextStyle::Small)
                                .color(ui.visuals().weak_text_color()),
                        );
                    }
                    if let Some(feedback) = explorer_feedback_view.as_ref() {
                        ui.add_space(8.0);
                        tone_banner(ui, &feedback.title, &feedback.message);
                    }
                    if let Some((feedback, success)) = delete_feedback_view.as_ref() {
                        ui.add_space(10.0);
                        tone_banner(ui, &feedback.title, &feedback.message);
                        if !success {
                            ui.add_space(6.0);
                        }
                    }
                    if let Some(report) = execution_report_view.as_ref() {
                        ui.add_space(10.0);
                        stat_row(
                            ui,
                            &report.title,
                            &report.summary_value,
                            &report.summary_hint,
                        );
                        if let Some(label) = report.failure_detail_label.as_ref() {
                            ui.add_space(8.0);
                            let response = ui.add_sized(
                                [ui.available_width(), CONTROL_HEIGHT],
                                egui::Button::new(label),
                            );
                            let response = if let Some(hint) = report.failure_detail_hint.as_ref()
                            {
                                response.on_hover_text(hint)
                            } else {
                                response
                            };
                            if response.clicked() {
                                self.set_execution_failure_details_open(true);
                            }
                        }
                    }
                });

                ui.add_space(10.0);
                surface_panel(ui, |ui| {
                    ui.label(
                        egui::RichText::new(self.t("一键释放系统内存", "Release System Memory"))
                            .text_style(egui::TextStyle::Name("title".into())),
                    );
                    ui.add_space(10.0);
                    if let Some(system_free) = memory_status_view.system_free_value.as_ref() {
                        ui.label(egui::RichText::new(system_free).size(28.0).strong());
                        ui.add_space(8.0);
                    }

                    if let Some(load_value) = memory_status_view.load_value.as_ref() {
                        stat_row(
                            ui,
                            self.t("内存负载", "load"),
                            load_value,
                            "",
                        );
                        ui.add_space(6.0);
                    }
                    if let Some(process_memory) =
                        memory_status_view.process_working_set_value.as_ref()
                    {
                        stat_row(ui, "DirOtter", process_memory, "");
                    }

                    if let Some(active_message) = memory_status_view.active_message.as_ref() {
                        ui.add_space(10.0);
                        tone_banner(
                            ui,
                            self.t("一键释放系统内存", "Release System Memory"),
                            active_message,
                        );
                    }

                    if let Some(delta) = memory_status_view.release_delta_value.as_ref() {
                        ui.add_space(10.0);
                        ui.separator();
                        ui.add_space(10.0);
                        ui.label(
                            egui::RichText::new(self.t("最近执行", "Last Action"))
                                .text_style(egui::TextStyle::Small)
                                .color(ui.visuals().weak_text_color()),
                        );
                        ui.add_space(6.0);
                        stacked_stat_block(
                            ui,
                            self.t("可用内存", "Available RAM"),
                            delta,
                            memory_status_view
                                .release_delta_hint
                                .as_deref()
                                .unwrap_or(""),
                        );
                    }
                    if let Some((feedback, success)) = maintenance_feedback_view.as_ref() {
                        if !success {
                            ui.add_space(10.0);
                            tone_banner(ui, &feedback.title, &feedback.message);
                        }
                    }
                });
                ui.add_space(20.0);
            });
    }

    #[allow(dead_code)]
    fn ui_delete_confirm_dialog(&mut self, ctx: &egui::Context) {
        let Some(pending) = self.pending_delete_confirmation.clone() else {
            return;
        };
        let Some(view_model) = self.delete_confirmation_view_model(&pending) else {
            self.pending_delete_confirmation = None;
            return;
        };

        let mut keep_open = true;
        let mut actions = Vec::new();
        egui::Window::new(self.t("确认永久删除", "Confirm Permanent Delete"))
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .show(ctx, |ui| {
                ui.set_min_width(420.0);
                ui.label(egui::RichText::new(view_model.intro).strong());
                ui.add_space(8.0);
                stat_row(
                    ui,
                    self.t("目标", "Target"),
                    &view_model.target_value,
                    view_model.target_hint,
                );
                stat_row(
                    ui,
                    self.t("大小", "Size"),
                    &view_model.size_value,
                    &view_model.size_hint,
                );
                ui.add_space(8.0);
                ui.label(
                    egui::RichText::new(view_model.recommendation)
                        .text_style(egui::TextStyle::Small)
                        .color(ui.visuals().weak_text_color()),
                );
                ui.add_space(12.0);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let confirm = egui::Button::new(self.t("确认永久删除", "Delete Permanently"))
                        .fill(danger_red());
                    if ui.add(confirm).clicked() {
                        actions.push(DeleteConfirmAction::Confirm);
                    }
                    if ui.button(self.t("取消", "Cancel")).clicked() {
                        actions.push(DeleteConfirmAction::Close);
                    }
                });
            });

        for action in actions {
            if matches!(
                action,
                DeleteConfirmAction::Close | DeleteConfirmAction::Confirm
            ) {
                keep_open = false;
            }
            self.handle_delete_confirm_action(pending.request.clone(), action);
        }
        if !keep_open {
            self.pending_delete_confirmation = None;
        }
    }

    fn ui_cleanup_center(&mut self, ui: &mut egui::Ui) {
        self.ui_dashboard_header(ui);
        self.ui_cleanup_receipt(ui);
        let default = self.cleanup.analysis.as_ref().and_then(|a| {
            a.categories
                .iter()
                .find(|c| c.category == CleanupCategory::Cache)
                .or_else(|| a.categories.first())
                .map(|c| c.category)
        });
        let Some(category) = self.cleanup.detail_category.or(default) else {
            surface_frame(ui).show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                if self.scan_active() {
                    ui.spinner();
                    if ui.link(self.t("实时扫描", "Live Scan")).clicked() {
                        self.navigate_to(Page::CurrentScan);
                    }
                } else {
                    ui.heading(self.t("还没有建议项", "No Suggestions Yet"));
                    ui.label(self.t(
                        "上方可直接检测缓存。要按类别检查文件，请先扫描磁盘或目录。",
                        "Scan caches above, or scan a drive or folder to review files by category.",
                    ));
                }
            });
            return;
        };
        self.cleanup.detail_category = Some(category);
        let items = self.cleanup_items_for_category(category);
        let model = self.cleanup_details_window_view_model(category, &items);
        let mut actions = Vec::new();
        let height = (ui.available_height() - 78.).max(180.);
        ui.allocate_ui_with_layout(
            egui::vec2(ui.available_width(), height),
            egui::Layout::left_to_right(egui::Align::Min),
            |ui| {
                ui.allocate_ui_with_layout(
                    egui::vec2(224., height),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        ui.set_width(224.);
                        ui.set_min_height(height);
                        egui::ScrollArea::vertical()
                            .id_source("categories")
                            .max_height(height)
                            .show(ui, |ui| {
                                ui.strong(self.t("清理建议", "Cleanup Suggestions"));
                                ui.small(truncate_middle(self.result_root(), 26))
                                    .on_hover_text(self.result_root());
                                ui.separator();
                                for tab in &model.category_tabs {
                                    if sized_selectable(
                                        ui,
                                        ui.available_width(),
                                        tab.selected,
                                        &tab.label,
                                    )
                                    .clicked()
                                    {
                                        actions.push(CleanupDetailsAction::SelectCategory(
                                            tab.category,
                                        ));
                                    }
                                }
                            });
                    },
                );
                ui.separator();
                ui.allocate_ui_with_layout(
                    egui::vec2(ui.available_width(), height),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        ui.set_width(ui.available_width());
                        ui.set_height(height);
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new(&model.banner_title).size(19.).strong());
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui
                                        .add_enabled(
                                            model.open_selected_enabled,
                                            egui::Button::new(&model.open_selected_label),
                                        )
                                        .clicked()
                                    {
                                        actions.push(CleanupDetailsAction::OpenSelectedLocation);
                                    }
                                    if ui
                                        .add_enabled(
                                            model.clear_selected_enabled
                                                && model.header_primary_enabled,
                                            egui::Button::new(&model.clear_selected_label),
                                        )
                                        .clicked()
                                    {
                                        actions.push(CleanupDetailsAction::ClearSelected);
                                    }
                                    if model.select_safe_enabled
                                        && ui.button(&model.select_safe_label).clicked()
                                    {
                                        actions.push(CleanupDetailsAction::SelectAllSafe);
                                    }
                                },
                            );
                        });
                        ui.small(&model.banner_message);
                        ui.separator();
                        egui::ScrollArea::vertical()
                            .id_source(("cleanup_items", category))
                            .max_height(ui.available_height().max(80.))
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                ui.spacing_mut().item_spacing.y = 5.;
                                for item in &model.items {
                                    let fill = if item.selected {
                                        ui.visuals().widgets.inactive.bg_fill
                                    } else {
                                        ui.visuals().faint_bg_color
                                    };
                                    surface_frame(ui)
                                        .fill(fill)
                                        .inner_margin(egui::Margin::symmetric(14., 10.))
                                        .show(ui, |ui| {
                                            ui.set_min_width(ui.available_width());
                                            ui.horizontal(|ui| {
                                                let mut checked = item.checked;
                                                ui.spacing_mut().icon_width = 18.;
                                                let inactive =
                                                    &mut ui.visuals_mut().widgets.inactive;
                                                inactive.bg_stroke =
                                                    egui::Stroke::new(1., egui::Color32::GRAY);
                                                if checked {
                                                    inactive.bg_fill = river_teal();
                                                    inactive.fg_stroke.color = egui::Color32::WHITE;
                                                }
                                                if ui
                                                    .add_enabled_ui(item.enabled, |ui| {
                                                        ui.checkbox(&mut checked, "")
                                                    })
                                                    .inner
                                                    .changed()
                                                {
                                                    actions.push(
                                                        CleanupDetailsAction::ToggleTarget {
                                                            path: item.target.path.clone(),
                                                            checked,
                                                        },
                                                    );
                                                }
                                                if ui
                                                    .add(
                                                        egui::Label::new(
                                                            egui::RichText::new(truncate_middle(
                                                                &item.target.name,
                                                                54,
                                                            ))
                                                            .size(16.)
                                                            .strong(),
                                                        )
                                                        .truncate()
                                                        .sense(egui::Sense::click()),
                                                    )
                                                    .on_hover_text(item.target.path.as_ref())
                                                    .clicked()
                                                {
                                                    actions.push(
                                                        CleanupDetailsAction::FocusTarget(
                                                            item.target.clone(),
                                                        ),
                                                    );
                                                }
                                                ui.with_layout(
                                                    egui::Layout::right_to_left(
                                                        egui::Align::Center,
                                                    ),
                                                    |ui| {
                                                        ui.strong(&item.size_value);
                                                    },
                                                );
                                            });
                                            ui.horizontal(|ui| {
                                                ui.colored_label(
                                                    self.cleanup_risk_color(item.risk),
                                                    item.risk_label,
                                                )
                                                .on_hover_text(item.reason_text);
                                                if item.category_label != model.banner_title {
                                                    ui.label(item.category_label);
                                                }
                                                if ui
                                                    .add(
                                                        egui::Label::new(item.path_value.as_str())
                                                            .truncate()
                                                            .sense(egui::Sense::click()),
                                                    )
                                                    .on_hover_text(item.target.path.as_ref())
                                                    .clicked()
                                                {
                                                    actions.push(
                                                        CleanupDetailsAction::FocusTarget(
                                                            item.target.clone(),
                                                        ),
                                                    );
                                                }
                                            });
                                        });
                                }
                            });
                    },
                );
            },
        );
        ui.separator();
        ui.horizontal(|ui| {
            ui.label(self.t("已选项目", "Selected"));
            ui.strong(&model.selected_count_value);
            ui.separator();
            ui.label(self.t("预计释放", "Estimated Reclaim"));
            ui.label(
                egui::RichText::new(&model.selected_bytes_value)
                    .strong()
                    .size(20.),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .add_enabled_ui(model.header_primary_enabled, |ui| {
                        sized_primary_button(ui, 218., &model.header_primary_label)
                    })
                    .inner
                    .clicked()
                {
                    actions.push(CleanupDetailsAction::TriggerPrimary);
                }
                if ui
                    .add_enabled_ui(model.permanent_enabled, |ui| {
                        sized_button(ui, 175., &model.permanent_label)
                    })
                    .inner
                    .clicked()
                {
                    actions.push(CleanupDetailsAction::TriggerPermanent);
                }
            });
        });
        for action in actions {
            self.handle_cleanup_details_action(category, action);
        }
    }

    #[allow(dead_code)]
    fn handle_cleanup_details_action(
        &mut self,
        category: CleanupCategory,
        action: CleanupDetailsAction,
    ) {
        match action {
            CleanupDetailsAction::SelectCategory(category) => {
                self.cleanup.detail_category = Some(category);
            }
            CleanupDetailsAction::ToggleTarget { path, checked } => {
                if checked {
                    self.select_path(&path, SelectionSource::Table);
                    self.cleanup.selected_paths.insert(path);
                } else {
                    self.cleanup.selected_paths.remove(path.as_ref());
                }
            }
            CleanupDetailsAction::FocusTarget(target) => {
                self.select_path(&target.path, SelectionSource::Table);
                self.clear_selected_cleanup_items(category);
                if Self::cleanup_risk_for_path(&target.path, category) != RiskLevel::High {
                    self.cleanup.selected_paths.insert(target.path);
                }
            }
            CleanupDetailsAction::SelectAllSafe => self.select_all_safe_cleanup_items(category),
            CleanupDetailsAction::ClearSelected => self.clear_selected_cleanup_items(category),
            CleanupDetailsAction::OpenSelectedLocation => {
                self.open_selected_cleanup_target_location();
            }
            CleanupDetailsAction::TriggerPrimary => self.trigger_cleanup_details_primary(category),
            CleanupDetailsAction::TriggerPermanent => {
                self.queue_cleanup_category_delete_with_mode(category, ExecutionMode::Permanent);
            }
            CleanupDetailsAction::Close => {}
        }
    }

    #[allow(dead_code)]
    fn handle_delete_confirm_action(
        &mut self,
        request: DeleteRequestScope,
        action: DeleteConfirmAction,
    ) {
        match action {
            DeleteConfirmAction::Confirm => {
                self.queue_delete_request(request, ExecutionMode::Permanent);
            }
            DeleteConfirmAction::Close => {}
        }
    }

    #[allow(dead_code)]
    #[allow(dead_code)]
    fn handle_cleanup_delete_confirm_action(
        &mut self,
        request: CleanupDeleteRequest,
        action: CleanupDeleteConfirmAction,
    ) {
        match action {
            CleanupDeleteConfirmAction::Confirm => {
                self.cleanup.quick.open = false;
                self.queue_delete_request(
                    DeleteRequestScope {
                        label: request.label,
                        targets: request.targets,
                        selection_origin: if request.category == CleanupCategory::Cache {
                            SelectionOrigin::CacheCleanup
                        } else {
                            SelectionOrigin::Manual
                        },
                    },
                    request.mode,
                );
            }
            CleanupDeleteConfirmAction::Close => {}
        }
    }

    fn trigger_cleanup_details_primary(&mut self, category: CleanupCategory) {
        if category == CleanupCategory::Cache {
            self.queue_cleanup_category_delete(category);
        } else {
            self.queue_cleanup_category_delete_with_mode(category, ExecutionMode::RecycleBin);
        }
    }

    fn open_selected_cleanup_target_location(&mut self) {
        let Some(target) = self.selected_target() else {
            return;
        };
        self.open_path_location(target.path.as_ref());
    }

    #[allow(dead_code)]
    fn ui_cleanup_delete_confirm_dialog(&mut self, ctx: &egui::Context) {
        let Some(request) = self.cleanup.pending_delete.clone() else {
            return;
        };
        let view_model = self.cleanup_delete_confirmation_view_model(&request);

        let mut action = None;
        let screen = ctx.screen_rect().size();
        egui::Window::new(&request.label)
            .id(egui::Id::new("cleanup_confirmation"))
            .order(egui::Order::Foreground)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .show(ctx, |ui| {
                ui.set_width((screen.x - 100.).clamp(320., 960.));
                ui.spacing_mut().item_spacing.y = 8.;
                ui.label(egui::RichText::new(view_model.intro).strong());
                ui.label(view_model.estimated_reclaim_hint);
                ui.horizontal(|ui| {
                    ui.strong(&view_model.preview_title)
                        .on_hover_text(&view_model.preview_hint);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            egui::RichText::new(&view_model.estimated_reclaim_value)
                                .size(22.)
                                .strong(),
                        );
                        ui.label(self.t("预计释放", "Estimated Reclaim"));
                        ui.separator();
                        ui.strong(&view_model.item_count_value);
                        ui.label(self.t("项目数", "Items"))
                            .on_hover_text(view_model.item_count_hint);
                    });
                });
                ui.separator();
                egui::ScrollArea::vertical()
                    .id_source("confirmed_paths")
                    .max_height((screen.y - 355.).clamp(125., 475.))
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 4.;
                        for item in &view_model.preview_items {
                            surface_frame(ui)
                                .inner_margin(egui::Margin::symmetric(14., 10.))
                                .show(ui, |ui| {
                                    ui.set_min_width(ui.available_width());
                                    ui.horizontal_top(|ui| {
                                        ui.allocate_ui_with_layout(
                                            egui::vec2(92., 18.),
                                            egui::Layout::left_to_right(egui::Align::Center),
                                            |ui| {
                                                ui.set_min_width(92.);
                                                ui.strong(&item.size_value);
                                            },
                                        );
                                        ui.add(egui::Label::new(&item.path_value).wrap());
                                    });
                                });
                        }
                    });
                ui.separator();
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add_enabled_ui(!self.delete_active(), |ui| {
                            if request.mode == ExecutionMode::Permanent {
                                sized_danger_button(ui, 200., view_model.confirm_label)
                            } else {
                                sized_primary_button(ui, 200., view_model.confirm_label)
                            }
                        })
                        .inner
                        .clicked()
                    {
                        action = Some(CleanupDeleteConfirmAction::Confirm);
                    }
                    if sized_button(ui, 104., self.t("取消", "Cancel")).clicked()
                        || ctx.input(|i| i.key_pressed(egui::Key::Escape))
                    {
                        action = Some(CleanupDeleteConfirmAction::Close);
                    }
                });
            });
        if let Some(action) = action {
            self.cleanup.pending_delete = None;
            self.handle_cleanup_delete_confirm_action(request, action);
        }
    }

    #[allow(dead_code)]
    fn ui_duplicate_delete_confirm_dialog(&mut self, ctx: &egui::Context) {
        let Some(request) = self.duplicates.pending_delete.as_ref() else {
            return;
        };

        let mut keep_open = true;
        let mut actions = Vec::new();
        egui::Window::new(&request.label)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .show(ctx, |ui| {
                ui.set_width((ctx.screen_rect().width() - 100.0).clamp(320.0, 720.0));
                ui.horizontal_wrapped(|ui| {
                    ui.strong(format!("{}  {}    ·    {}  {}    ·    {}  {}",
                        self.t("重复组数","Duplicate Groups"), request.group_count,
                        self.t("项目数", "Items"),request.targets.len(),
                        self.t("预计释放", "Estimated Reclaim"),format_bytes(request.estimated_bytes)));
                });
                ui.separator();
                egui::ScrollArea::vertical().max_height(ctx.screen_rect().height()*0.45)
                    .auto_shrink([false,true])
                    .show(ui, |ui| {
                        for target in &request.targets {
                            ui.horizontal_top(|ui| {
                                ui.strong(format_bytes(target.size_bytes));
                                ui.add(egui::Label::new(target.path.as_ref()).wrap());
                            });
                        }
                    });
                ui.separator();
                ui.add_space(8.0);
                ui.label(
                    egui::RichText::new(self.t(
                        "建议：日常清理优先移到回收站。只有在你非常确定时才使用永久删除。",
                        "Recommendation: prefer recycle-bin deletion for routine cleanup. Use permanent delete only when you are certain.",
                    ))
                    .text_style(egui::TextStyle::Small)
                    .color(ui.visuals().weak_text_color()),
                );
                ui.add_space(12.0);
                ui.allocate_ui_with_layout(egui::vec2(ui.available_width(),CONTROL_HEIGHT),egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let permanent =
                        egui::Button::new(self.t("永久删除", "Delete Permanently")).fill(danger_red());
                    if ui.add_enabled(!self.delete_active(), permanent).clicked() {
                        actions.push(DuplicateDeleteConfirmAction::Permanent);
                    }
                    if ui
                        .add_enabled(
                            !self.delete_active(),
                            egui::Button::new(self.t("移到回收站", "Move to Recycle Bin")),
                        )
                        .clicked()
                    {
                        actions.push(DuplicateDeleteConfirmAction::RecycleBin);
                    }
                    if ui.button(self.t("取消", "Cancel")).clicked() {
                        actions.push(DuplicateDeleteConfirmAction::Close);
                    }
                });
            });

        for action in actions {
            if matches!(
                action,
                DuplicateDeleteConfirmAction::Close
                    | DuplicateDeleteConfirmAction::RecycleBin
                    | DuplicateDeleteConfirmAction::Permanent
            ) {
                keep_open = false;
            }
            self.handle_duplicate_delete_confirm_action(action);
        }
        if !keep_open {
            self.duplicates.pending_delete = None;
        }
    }

    #[allow(dead_code)]
    fn ui_execution_failure_details_dialog(&mut self, ctx: &egui::Context) {
        if !self.execution_failure_details_open() {
            return;
        }
        let Some(view_model) = self.execution_failure_details_view_model() else {
            self.set_execution_failure_details_open(false);
            return;
        };

        let mut keep_open = true;
        let mut requested_close = false;
        let screen_size = ctx.input(|i| i.screen_rect().size());
        egui::Window::new(&view_model.title)
            .open(&mut keep_open)
            .collapsible(false)
            .resizable(true)
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .default_size(egui::vec2(720.0, 560.0))
            .max_size(egui::vec2(
                (screen_size.x - 48.0).max(680.0),
                (screen_size.y - 48.0).max(500.0),
            ))
            .show(ctx, |ui| {
                ui.set_min_size(egui::vec2(640.0, 440.0));
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.label(
                            egui::RichText::new(&view_model.title)
                                .text_style(egui::TextStyle::Name("title".into())),
                        );
                        ui.label(
                            egui::RichText::new(&view_model.intro)
                                .text_style(egui::TextStyle::Small)
                                .color(ui.visuals().weak_text_color()),
                        );
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                        if ui
                            .button(&view_model.close_label)
                            .on_hover_text(&view_model.close_hint)
                            .clicked()
                        {
                            requested_close = true;
                        }
                    });
                });
                ui.add_space(10.0);
                surface_panel(ui, |ui| {
                    stat_row(
                        ui,
                        &view_model.summary_title,
                        &view_model.summary_value,
                        &view_model.summary_hint,
                    );
                });
                ui.add_space(10.0);
                if self.ui_retry_cache_files(ui) {
                    requested_close = true;
                }
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        for item in &view_model.items {
                            ui.allocate_ui_with_layout(
                                egui::vec2(ui.available_width(), 0.0),
                                egui::Layout::top_down(egui::Align::Min),
                                |ui| {
                                    surface_panel(ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        ui.colored_label(
                                            danger_red(),
                                            egui::RichText::new(&item.failure_title).strong(),
                                        );
                                        ui.add_space(4.0);
                                        ui.horizontal_top(|ui| {
                                            let button_width = 160.0;
                                            let path_width =
                                                (ui.available_width() - button_width - 8.0)
                                                    .max(180.0);
                                            ui.add_sized(
                                                [path_width, 0.0],
                                                egui::Label::new(
                                                    egui::RichText::new(&item.path_value)
                                                        .monospace()
                                                        .color(ui.visuals().text_color()),
                                                )
                                                .wrap_mode(egui::TextWrapMode::Wrap),
                                            );
                                            if ui
                                                .add_sized(
                                                    [button_width, CONTROL_HEIGHT],
                                                    egui::Button::new(
                                                        &view_model.open_location_label,
                                                    ),
                                                )
                                                .clicked()
                                            {
                                                self.open_path_location(&item.path_value);
                                            }
                                        });
                                        ui.add_space(6.0);
                                        ui.add(
                                            egui::Label::new(
                                                egui::RichText::new(&item.failure_body)
                                                    .text_style(egui::TextStyle::Small),
                                            )
                                            .wrap_mode(egui::TextWrapMode::Wrap),
                                        );
                                        ui.add_space(6.0);
                                        ui.label(
                                            egui::RichText::new(&item.suggestion_title)
                                                .text_style(egui::TextStyle::Small)
                                                .color(river_teal()),
                                        );
                                        ui.add(
                                            egui::Label::new(
                                                egui::RichText::new(&item.suggestion_value)
                                                    .text_style(egui::TextStyle::Small)
                                                    .color(ui.visuals().weak_text_color()),
                                            )
                                            .wrap_mode(egui::TextWrapMode::Wrap),
                                        );
                                        if let Some(detail) = item.technical_detail_value.as_ref() {
                                            ui.add_space(6.0);
                                            ui.label(
                                                egui::RichText::new(&item.technical_detail_title)
                                                    .text_style(egui::TextStyle::Small)
                                                    .color(ui.visuals().weak_text_color()),
                                            );
                                            ui.add(
                                                egui::Label::new(
                                                    egui::RichText::new(detail)
                                                        .text_style(egui::TextStyle::Small)
                                                        .monospace()
                                                        .color(ui.visuals().weak_text_color()),
                                                )
                                                .wrap_mode(egui::TextWrapMode::Wrap),
                                            );
                                        }
                                    });
                                },
                            );
                            ui.add_space(8.0);
                        }
                    });
            });

        if requested_close {
            keep_open = false;
        }
        if !keep_open {
            self.set_execution_failure_details_open(false);
        }
    }

    #[allow(dead_code)]
    fn ui_statusbar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new(format!(
                    "{} {}  |  {} {}  |  {} {}  |  {} {}",
                    format_count(self.summary.scanned_files),
                    self.t("文件", "files"),
                    format_count(self.summary.scanned_dirs),
                    self.t("目录", "dirs"),
                    format_bytes(self.summary.bytes_observed),
                    self.t("扫描体积", "scanned"),
                    format_count(self.summary.error_count),
                    self.t("错误", "errors")
                ))
                .text_style(egui::TextStyle::Small),
            );
            if let Some(volume) = self.current_volume_info() {
                let used = volume.total_bytes.saturating_sub(volume.available_bytes);
                ui.separator();
                ui.label(
                    egui::RichText::new(format!(
                        "{} {} / {} {}",
                        format_bytes(used),
                        self.t("已用", "used"),
                        format_bytes(volume.total_bytes),
                        self.t("总量", "total")
                    ))
                    .text_style(egui::TextStyle::Small),
                );
            }
            if self.scan_active() {
                ui.separator();
                ui.label(
                    egui::RichText::new(self.scan_health_short())
                        .text_style(egui::TextStyle::Small)
                        .color(ui.visuals().weak_text_color()),
                );
            }
            if let Some(session) = self.delete_session.as_ref() {
                let snapshot = session.snapshot();
                ui.separator();
                ui.label(
                    egui::RichText::new(format!(
                        "{} {:.1}s  |  {}  |  {} {}",
                        self.t("删除中", "Deleting"),
                        snapshot.started_at.elapsed().as_secs_f32(),
                        truncate_middle(&snapshot.label, 32),
                        format_count(snapshot.target_count as u64),
                        self.t("项", "items")
                    ))
                    .text_style(egui::TextStyle::Small)
                    .color(ui.visuals().weak_text_color()),
                );
            }
        });
    }

    #[allow(dead_code)]
    fn ui_delete_activity_banner(&mut self, ui: &mut egui::Ui) {
        if let Some(session) = self.delete_session.as_ref() {
            let snapshot = session.snapshot();
            let phase = snapshot.started_at.elapsed().as_secs_f32();

            tone_banner(
                ui,
                match snapshot.mode {
                    ExecutionMode::RecycleBin => {
                        self.t("正在后台移到回收站", "Moving to Recycle Bin in Background")
                    }
                    ExecutionMode::FastPurge => {
                        self.t("正在后台释放空间", "Reclaiming Space in Background")
                    }
                    ExecutionMode::Permanent => {
                        self.t("正在后台永久删除", "Deleting Permanently in Background")
                    }
                },
                &format!(
                    "{}  |  {} / {}  |  {} {} / {} {}  |  {} {:.1}s  |  {}",
                    truncate_middle(&snapshot.label, 56),
                    format_count(snapshot.completed_count as u64),
                    format_count(snapshot.target_count as u64),
                    format_count(snapshot.succeeded_count as u64),
                    self.t("成功", "succeeded"),
                    format_count(snapshot.failed_count as u64),
                    self.t("失败", "failed"),
                    self.t("已耗时", "Elapsed"),
                    phase,
                    self.t(
                        "你可以继续浏览扫描结果，删除完成后界面会自动同步。",
                        "You can keep browsing scan results. The UI will synchronize automatically when deletion finishes.",
                    )
                ),
            );
            ui.add_space(6.0);
            if snapshot.files.processed > 0 {
                ui.label(self.file_progress_text(snapshot.files));
            } else {
                ui.spinner();
            }
            if let Some(current_path) = snapshot.current_path.as_ref() {
                ui.add_space(6.0);
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(truncate_middle(current_path, 72))
                            .text_style(egui::TextStyle::Small)
                            .color(ui.visuals().weak_text_color()),
                    )
                    .wrap(),
                );
            }
            return;
        }

        let Some(snapshot) = self
            .delete_finalize_session
            .as_ref()
            .and_then(|session| session.snapshot())
        else {
            return;
        };
        let phase = snapshot.started_at.elapsed().as_secs_f32();
        tone_banner(
            ui,
            self.t("正在同步删除结果", "Synchronizing Cleanup Results"),
            &format!(
                "{}  |  {} {} / {} {}  |  {} {:.1}s  |  {}",
                truncate_middle(&snapshot.label, 56),
                format_count(snapshot.succeeded_count as u64),
                self.t("成功", "succeeded"),
                format_count(snapshot.failed_count as u64),
                self.t("失败", "failed"),
                self.t("已耗时", "Elapsed"),
                phase,
                self.t(
                    "删除已经完成，正在后台整理清理建议和重复文件数据。",
                    "Deletion finished. Cleanup suggestions and duplicate data are being synchronized in the background.",
                )
            ),
        );
        ui.add_space(6.0);
        ui.spinner();
    }
}

impl eframe::App for DirOtterNativeApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let frame_start = Instant::now();
        if ctx.input(|i| !i.events.is_empty() || i.pointer.delta() != egui::Vec2::ZERO) {
            self.last_user_activity = Instant::now();
        }
        self.process_scan_events();
        self.process_scan_finalize_events();
        self.process_delete_events();
        self.process_delete_finalize_events();
        self.process_duplicate_scan_events();
        self.process_result_store_load_events();
        self.process_memory_release_events();
        self.process_queued_delete();
        let root = self.result_root().to_owned();
        self.volume_monitor
            .refresh(ctx, &root, &mut self.available_volumes);
        self.maybe_refresh_memory_status();
        self.maybe_auto_release_memory();
        if !self.advanced_tools_enabled && matches!(self.page, Page::Errors | Page::Diagnostics) {
            self.page = Page::Dashboard;
        }
        self.apply_theme(ctx);
        let delete_active = self.delete_active();
        ctx.send_viewport_cmd(egui::ViewportCommand::Title(format!(
            "DirOtter {}",
            self.status_text()
        )));
        if self.scan_active() || delete_active || self.system_memory_release_active() {
            ctx.request_repaint_after(Duration::from_millis(50));
        } else if self.duplicate_scan_session.is_some() {
            ctx.request_repaint_after(Duration::from_millis(120));
        } else {
            ctx.request_repaint_after(Duration::from_millis(MEMORY_STATUS_REFRESH_MS));
        }

        egui::TopBottomPanel::top("top_bar")
            .exact_height(TOOLBAR_HEIGHT)
            .show_separator_line(false)
            .frame(toolbar_frame(ctx))
            .show(ctx, |ui| ui_shell::ui_toolbar(self, ui));

        egui::TopBottomPanel::bottom("status_bar")
            .exact_height(STATUSBAR_HEIGHT)
            .show_separator_line(false)
            .frame(statusbar_frame(ctx))
            .show(ctx, |ui| ui_shell::ui_statusbar(self, ui));

        egui::SidePanel::left("nav")
            .exact_width(NAV_WIDTH)
            .resizable(false)
            .show_separator_line(false)
            .frame(panel_frame(ctx))
            .show(ctx, |ui| ui_shell::ui_nav(self, ui));

        if !matches!(self.page, Page::Cleanup | Page::Settings | Page::Duplicates) {
            egui::SidePanel::right("inspector")
                .exact_width(INSPECTOR_WIDTH)
                .resizable(true)
                .show_separator_line(false)
                .frame(panel_frame(ctx))
                .show(ctx, |ui| ui_shell::ui_inspector(self, ui));
        }

        egui::CentralPanel::default()
            .frame(
                egui::Frame::default()
                    .fill(ctx.style().visuals.window_fill)
                    .stroke(egui::Stroke::NONE)
                    .inner_margin(egui::Margin::same(24.0)),
            )
            .show(ctx, |ui| {
                if delete_active {
                    self.ui_delete_activity_banner(ui);
                    ui.add_space(12.0);
                }
                match self.page {
                    Page::Dashboard => {
                        with_scrollable_page_width(ui, DASHBOARD_PAGE_MAX_WIDTH, |ui| {
                            self.ui_dashboard(ui)
                        })
                    }
                    Page::Cleanup => self.ui_cleanup_center(ui),
                    Page::CurrentScan => {
                        with_scrollable_page_width(ui, PAGE_MAX_WIDTH + 40.0, |ui| {
                            self.ui_current_scan(ui)
                        })
                    }
                    Page::Duplicates => self.ui_duplicates(ui),
                    Page::Errors => with_page_width_fill_height(ui, PAGE_MAX_WIDTH + 20.0, |ui| {
                        self.ui_errors(ui)
                    }),
                    Page::Diagnostics => {
                        with_scrollable_page_width(ui, PAGE_MAX_WIDTH + 20.0, |ui| {
                            self.ui_diagnostics(ui)
                        })
                    }
                    Page::Settings => {
                        with_scrollable_page_width(ui, SETTINGS_PAGE_MAX_WIDTH, |ui| {
                            self.ui_settings(ui, ctx)
                        })
                    }
                }
            });

        if self.cleanup.pending_delete.is_some() || self.cleanup.quick.open || self.history.open {
            let screen = ctx.screen_rect();
            egui::Area::new(egui::Id::new("review_backdrop"))
                .order(egui::Order::Middle)
                .fixed_pos(screen.min)
                .show(ctx, |ui| {
                    ui.allocate_rect(screen, egui::Sense::click_and_drag());
                    ui.painter()
                        .rect_filled(screen, 0., egui::Color32::from_black_alpha(145));
                });
        }
        if self.cleanup.pending_delete.is_some() {
            self.ui_cleanup_delete_confirm_dialog(ctx);
        } else if self.history.open {
            self.ui_history_window(ctx);
        } else if self.cleanup.quick.open {
            self.ui_quick_cache_window(ctx);
        }
        self.ui_execution_failure_details_dialog(ctx);
        self.ui_duplicate_delete_confirm_dialog(ctx);
        self.ui_delete_confirm_dialog(ctx);

        self.perf.frame_ms = frame_start.elapsed().as_secs_f32() * 1000.0;
        self.perf.last_update = Some(Instant::now());
        telemetry::record_ui_frame();
    }
}

fn configure_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    if let Some(data) = load_primary_ui_font_bytes() {
        fonts
            .font_data
            .insert("brand-ui".to_string(), egui::FontData::from_owned(data));
        fonts
            .families
            .entry(egui::FontFamily::Proportional)
            .or_default()
            .insert(0, "brand-ui".to_string());
    }
    for (font_name, data) in load_system_font_fallbacks() {
        fonts
            .font_data
            .insert(font_name.clone(), egui::FontData::from_owned(data));
        fonts
            .families
            .entry(egui::FontFamily::Proportional)
            .or_default()
            .push(font_name.clone());
        fonts
            .families
            .entry(egui::FontFamily::Monospace)
            .or_default()
            .push(font_name);
    }
    ctx.set_fonts(fonts);
}

fn load_primary_ui_font_bytes() -> Option<Vec<u8>> {
    let candidates: &[&str] = if cfg!(target_os = "windows") {
        &[
            "C:\\Windows\\Fonts\\segoeui.ttf",
            "C:\\Windows\\Fonts\\seguisb.ttf",
            "C:\\Windows\\Fonts\\segoeuib.ttf",
        ]
    } else if cfg!(target_os = "macos") {
        &[
            "/System/Library/Fonts/SFNS.ttf",
            "/System/Library/Fonts/Supplemental/Arial Unicode.ttf",
        ]
    } else {
        &[
            "/usr/share/fonts/truetype/inter/Inter-Regular.ttf",
            "/usr/share/fonts/truetype/inter-vf/Inter.var.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        ]
    };

    candidates.iter().find_map(|path| fs::read(path).ok())
}

fn load_system_font_fallbacks() -> Vec<(String, Vec<u8>)> {
    let candidates: &[(&str, &str)] = if cfg!(target_os = "windows") {
        &[
            ("cjk-fallback-msyh", "C:\\Windows\\Fonts\\msyh.ttc"),
            ("indic-fallback-nirmala", "C:\\Windows\\Fonts\\Nirmala.ttf"),
            (
                "thai-fallback-leelawadee",
                "C:\\Windows\\Fonts\\LeelawUI.ttf",
            ),
        ]
    } else if cfg!(target_os = "macos") {
        &[
            (
                "cjk-fallback-pingfang",
                "/System/Library/Fonts/PingFang.ttc",
            ),
            (
                "cjk-fallback-hiragino",
                "/System/Library/Fonts/Hiragino Sans GB.ttc",
            ),
            (
                "kr-fallback-applegothic",
                "/System/Library/Fonts/AppleSDGothicNeo.ttc",
            ),
            (
                "thai-fallback-thonburi",
                "/System/Library/Fonts/Thonburi.ttc",
            ),
            (
                "indic-fallback-kohinoor",
                "/System/Library/Fonts/Kohinoor.ttc",
            ),
        ]
    } else {
        &[
            (
                "cjk-fallback-noto",
                "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
            ),
            (
                "cjk-fallback-noto-ttc",
                "/usr/share/fonts/truetype/noto/NotoSansCJK-Regular.ttc",
            ),
            (
                "cjk-fallback-noto-otf",
                "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.otf",
            ),
            (
                "arabic-fallback-noto",
                "/usr/share/fonts/truetype/noto/NotoSansArabic-Regular.ttf",
            ),
            (
                "hebrew-fallback-noto",
                "/usr/share/fonts/truetype/noto/NotoSansHebrew-Regular.ttf",
            ),
            (
                "indic-fallback-noto",
                "/usr/share/fonts/truetype/noto/NotoSansDevanagari-Regular.ttf",
            ),
            (
                "thai-fallback-noto",
                "/usr/share/fonts/truetype/noto/NotoSansThai-Regular.ttf",
            ),
        ]
    };

    candidates
        .iter()
        .filter_map(|(font_name, path)| {
            fs::read(path)
                .ok()
                .map(|data| ((*font_name).to_string(), data))
        })
        .collect()
}

pub fn river_teal() -> egui::Color32 {
    egui::Color32::from_rgb(0x2F, 0x7F, 0x86)
}

pub fn river_teal_hover() -> egui::Color32 {
    egui::Color32::from_rgb(0x27, 0x6D, 0x73)
}

pub fn river_teal_active() -> egui::Color32 {
    egui::Color32::from_rgb(0x1F, 0x5C, 0x61)
}

pub fn danger_red() -> egui::Color32 {
    egui::Color32::from_rgb(0xD5, 0x4E, 0x56)
}

pub fn success_green() -> egui::Color32 {
    egui::Color32::from_rgb(0x2E, 0x8B, 0x57)
}

pub fn warning_amber() -> egui::Color32 {
    egui::Color32::from_rgb(0xC9, 0x8B, 0x2E)
}

pub fn info_blue() -> egui::Color32 {
    egui::Color32::from_rgb(0x4B, 0x7B, 0xEC)
}

// Frame builder functions
pub fn panel_frame(ctx: &egui::Context) -> egui::Frame {
    egui::Frame::default()
        .fill(ctx.style().visuals.panel_fill)
        .stroke(egui::Stroke::new(
            1.0,
            ctx.style().visuals.widgets.noninteractive.bg_fill,
        ))
        .rounding(egui::Rounding::same(0.0))
        .inner_margin(egui::Margin::symmetric(16.0, 14.0))
}

pub fn toolbar_frame(ctx: &egui::Context) -> egui::Frame {
    egui::Frame::default()
        .fill(ctx.style().visuals.widgets.noninteractive.bg_fill)
        .stroke(egui::Stroke::new(
            1.0,
            ctx.style().visuals.widgets.noninteractive.bg_fill,
        ))
        .rounding(egui::Rounding::same(0.0))
        .inner_margin(egui::Margin::symmetric(16.0, 8.0))
}

pub fn statusbar_frame(ctx: &egui::Context) -> egui::Frame {
    egui::Frame::default()
        .fill(ctx.style().visuals.widgets.noninteractive.bg_fill)
        .stroke(egui::Stroke::new(
            1.0,
            ctx.style().visuals.widgets.noninteractive.bg_fill,
        ))
        .rounding(egui::Rounding::same(0.0))
        .inner_margin(egui::Margin::symmetric(16.0, 4.0))
}

pub fn surface_panel<R>(ui: &mut egui::Ui, f: impl FnOnce(&mut egui::Ui) -> R) -> R {
    egui::Frame::default()
        .inner_margin(egui::Margin::same(24.0))
        .stroke(egui::Stroke::new(
            1.0,
            ui.visuals().widgets.noninteractive.bg_fill,
        ))
        .rounding(egui::Rounding::same(0.0))
        .fill(ui.visuals().widgets.inactive.bg_fill)
        .show(ui, f)
        .inner
}

// build_dark_visuals() 已移至 theme.rs 中的 ColorPalette::dark()

// Layout helper functions
pub fn with_scrollable_page_width<R>(
    ui: &mut egui::Ui,
    width: f32,
    f: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    let available = ui.available_width();
    let content_width = available.min(width).max(320.0);
    let half_margin = ((available - content_width).max(0.0) * 0.5).floor();

    egui::ScrollArea::vertical()
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.add_space(half_margin);
                ui.vertical(|ui| {
                    ui.set_width(content_width);
                    f(ui)
                })
            })
            .inner
        })
        .inner
        .inner
}

pub fn with_page_width_fill_height<R>(
    ui: &mut egui::Ui,
    width: f32,
    f: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    let available = ui.available_width();
    let content_width = available.min(width).max(320.0);
    let half_margin = ((available - content_width).max(0.0) * 0.5).floor();

    ui.horizontal(|ui| {
        ui.add_space(half_margin);
        ui.vertical(|ui| {
            ui.set_width(content_width);
            f(ui)
        })
    })
    .inner
    .inner
}

// build_light_visuals() 已移至 theme.rs 中的 ColorPalette::light()

pub fn surface_frame(ui: &egui::Ui) -> egui::Frame {
    let visuals = ui.visuals();
    egui::Frame::default()
        .fill(visuals.faint_bg_color)
        .outer_margin(egui::Margin::same(0.0))
        .inner_margin(egui::Margin::same(CARD_PADDING))
        .rounding(egui::Rounding::same(0.0))
        .stroke(egui::Stroke::new(CARD_STROKE_WIDTH, border_color(visuals)))
}

fn show_frame_with_relaxed_clip<R>(
    ui: &mut egui::Ui,
    frame: egui::Frame,
    add_contents: impl FnOnce(&mut egui::Ui) -> R,
) -> egui::InnerResponse<R> {
    let clip_rect = ui.clip_rect();
    ui.scope(|ui| {
        ui.set_clip_rect(clip_rect.expand(6.0));
        frame.show(ui, add_contents)
    })
    .inner
}

fn border_color(visuals: &egui::Visuals) -> egui::Color32 {
    if visuals.dark_mode {
        egui::Color32::from_rgb(0x2B, 0x38, 0x3E)
    } else {
        egui::Color32::from_rgb(0xC8, 0xD0, 0xCE)
    }
}

pub fn with_page_width<R>(
    ui: &mut egui::Ui,
    max_width: f32,
    add_contents: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    let available = ui.available_width();
    let width = (available - PAGE_SIDE_GUTTER).max(320.0).min(max_width);
    ui.allocate_ui_with_layout(
        egui::vec2(available, 0.0),
        egui::Layout::top_down(egui::Align::Center),
        |ui| {
            ui.set_width(width);
            ui.set_max_width(width);
            add_contents(ui)
        },
    )
    .inner
}

fn page_header(ui: &mut egui::Ui, eyebrow: &str, title: &str, subtitle: &str) {
    ui.add_space(16.0);
    ui.label(
        egui::RichText::new(eyebrow)
            .text_style(egui::TextStyle::Small)
            .color(river_teal()),
    );
    ui.add_space(12.0);
    ui.label(
        egui::RichText::new(title)
            .text_style(egui::TextStyle::Heading)
            .strong(),
    );
    ui.add_space(10.0);
    ui.label(
        egui::RichText::new(subtitle)
            .text_style(egui::TextStyle::Small)
            .color(ui.visuals().weak_text_color()),
    );
    ui.add_space(20.0);
}

fn settings_section(
    ui: &mut egui::Ui,
    title: &str,
    subtitle: &str,
    add_contents: impl FnOnce(&mut egui::Ui),
) {
    surface_panel(ui, |ui| {
        ui.set_min_width(ui.available_width());
        ui.add_space(12.0);
        ui.label(egui::RichText::new(title).text_style(egui::TextStyle::Name("title".into())));
        ui.add_space(10.0);
        ui.label(
            egui::RichText::new(subtitle)
                .text_style(egui::TextStyle::Small)
                .color(ui.visuals().weak_text_color()),
        );
        ui.add_space(20.0);
        add_contents(ui);
        ui.add_space(12.0);
    });
}

fn dashboard_panel<R>(
    ui: &mut egui::Ui,
    add_contents: impl FnOnce(&mut egui::Ui) -> R,
) -> egui::InnerResponse<R> {
    let mut frame = surface_frame(ui);
    frame.outer_margin = egui::Margin::same(0.0);
    frame.inner_margin = egui::Margin::same(CARD_PADDING + 8.0);
    frame.show(ui, add_contents)
}

fn dashboard_split(
    ui: &mut egui::Ui,
    min_column_width: f32,
    gap: f32,
    left: impl FnOnce(&mut egui::Ui),
    right: impl FnOnce(&mut egui::Ui),
) {
    let width = ui.available_width();
    if width < min_column_width * 2.0 + gap {
        left(ui);
        ui.add_space(gap);
        right(ui);
        return;
    }

    let left_width = ((width - gap) / 2.0).floor();
    let right_width = (width - gap - left_width).max(min_column_width);
    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = 0.;
        ui.allocate_ui_with_layout(
            egui::vec2(left_width, 0.0),
            egui::Layout::top_down(egui::Align::Min),
            left,
        );
        ui.add_space(gap);
        ui.allocate_ui_with_layout(
            egui::vec2(right_width, 0.0),
            egui::Layout::top_down(egui::Align::Min),
            right,
        );
    });
}

fn dashboard_metric_tile(
    ui: &mut egui::Ui,
    title: &str,
    value: &str,
    subtitle: &str,
    accent: egui::Color32,
) {
    surface_frame(ui)
        .inner_margin(egui::Margin::same(18.))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.colored_label(accent, egui::RichText::new(title).strong());
            ui.label(egui::RichText::new(value).size(24.).strong())
                .on_hover_text(subtitle);
            ui.add(egui::Label::new(egui::RichText::new(subtitle).small()).truncate())
                .on_hover_text(subtitle);
        });
}

fn dashboard_metric_row(ui: &mut egui::Ui, cards: &[(&str, String, String, egui::Color32)]) {
    let gap = 16.0;
    let width = ui.available_width();
    let card_width =
        ((width - gap * (cards.len().saturating_sub(1) as f32)) / cards.len() as f32).max(160.0);
    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = 0.;
        for (idx, card) in cards.iter().enumerate() {
            ui.allocate_ui_with_layout(
                egui::vec2(card_width, 0.0),
                egui::Layout::top_down(egui::Align::Min),
                |ui| dashboard_metric_tile(ui, card.0, &card.1, &card.2, card.3),
            );
            if idx + 1 < cards.len() {
                ui.add_space(gap);
            }
        }
    });
}

fn empty_state_panel(ui: &mut egui::Ui, title: &str, body: &str) {
    let visuals = ui.visuals();
    let frame = egui::Frame::default()
        .fill(if visuals.dark_mode {
            egui::Color32::from_rgb(0x1A, 0x24, 0x29)
        } else {
            egui::Color32::from_rgb(0xEC, 0xF1, 0xEF)
        })
        .rounding(egui::Rounding::same(12.0))
        .inner_margin(egui::Margin::same(14.0))
        .stroke(egui::Stroke::new(1.0, border_color(visuals)));
    show_frame_with_relaxed_clip(ui, frame, |ui| {
        ui.label(
            egui::RichText::new(title)
                .text_style(egui::TextStyle::Small)
                .color(river_teal()),
        );
        ui.add_space(4.0);
        ui.label(
            egui::RichText::new(body)
                .text_style(egui::TextStyle::Small)
                .color(ui.visuals().weak_text_color()),
        );
    });
}

fn settings_row(
    ui: &mut egui::Ui,
    title: &str,
    subtitle: &str,
    add_controls: impl FnOnce(&mut egui::Ui),
) {
    let row_width = ui.available_width();
    let label_width = (row_width * 0.34).clamp(180.0, 280.0);
    let control_width = (row_width - label_width - 18.0).max(240.0);
    ui.horizontal_top(|ui| {
        ui.allocate_ui_with_layout(
            egui::vec2(label_width, 0.0),
            egui::Layout::top_down(egui::Align::Min),
            |ui| {
                ui.label(egui::RichText::new(title).strong());
                ui.label(
                    egui::RichText::new(subtitle)
                        .text_style(egui::TextStyle::Small)
                        .color(ui.visuals().weak_text_color()),
                );
            },
        );
        ui.add_space(18.0);
        ui.allocate_ui_with_layout(
            egui::vec2(control_width, 0.0),
            egui::Layout::top_down(egui::Align::Min),
            add_controls,
        );
    });
}

fn metric_card(ui: &mut egui::Ui, title: &str, value: &str, subtitle: &str, accent: egui::Color32) {
    surface_frame(ui)
        .inner_margin(egui::Margin::same(14.))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.colored_label(accent, egui::RichText::new(title).strong());
            ui.label(egui::RichText::new(value).size(22.).strong());
            ui.add(egui::Label::new(egui::RichText::new(subtitle).small()).truncate())
                .on_hover_text(subtitle);
        });
}

#[allow(clippy::too_many_arguments)]
fn render_ranked_size_list(
    ui: &mut egui::Ui,
    title: &str,
    subtitle: &str,
    empty_body: &str,
    items: &[dirotter_scan::RankedPath],
    app: &mut DirOtterNativeApp,
    list_kind: NodeKind,
) {
    surface_panel(ui, |ui| {
        ui.set_min_width(ui.available_width());
        ui.push_id(("ranked-panel", title), |ui| {
            ui.label(egui::RichText::new(title).text_style(egui::TextStyle::Name("title".into())));
            ui.label(
                egui::RichText::new(subtitle)
                    .text_style(egui::TextStyle::Small)
                    .color(ui.visuals().weak_text_color()),
            );
            ui.add_space(8.0);

            let scoped = list_kind == NodeKind::File && app.selection.folder.is_some();
            let offset = app
                .selection
                .folder
                .as_ref()
                .map_or(0, |folder| folder.offset);
            let total = if scoped || (list_kind == NodeKind::File && app.selection.ranked.is_some())
            {
                app.render_folder_navigation(ui)
            } else {
                app.summary.bytes_observed
            };
            if items.is_empty() {
                let body =
                    if scoped || (list_kind == NodeKind::File && app.selection.ranked.is_some()) {
                        app.folder_empty_message()
                    } else {
                        empty_body
                    };
                empty_state_panel(ui, title, body);
                return;
            }

            let denom = total
                .max(items.iter().map(|(_, size)| *size).max().unwrap_or(1))
                .max(1);
            let visuals = ui.visuals().clone();
            let active_bg = if visuals.dark_mode {
                egui::Color32::from_rgb(0x22, 0x2D, 0x33)
            } else {
                egui::Color32::from_rgb(0xF4, 0xF8, 0xF7)
            };
            let progress_bg = if visuals.dark_mode {
                egui::Color32::from_rgb(0x17, 0x1F, 0x24)
            } else {
                egui::Color32::from_rgb(0xE1, 0xE8, 0xE6)
            };
            let accent = river_teal();
            let border = border_color(&visuals);

            for (idx, (path, size)) in items.iter().enumerate() {
                let selected = app.selection_matches_path(path);
                let kind = if scoped {
                    app.store
                        .as_ref()
                        .and_then(|store| {
                            store
                                .path_index
                                .get(path.as_ref())
                                .map(|id| store.nodes[id.0].kind)
                        })
                        .unwrap_or(list_kind)
                } else {
                    list_kind
                };
                let label = if scoped {
                    path.rsplit(['\\', '/']).next().unwrap_or(path)
                } else {
                    path.as_ref()
                };
                let bg = if selected {
                    visuals.selection.bg_fill
                } else {
                    active_bg
                };
                let response = egui::Frame::default()
                    .fill(bg)
                    .stroke(egui::Stroke::new(1.0, border))
                    .rounding(egui::Rounding::same(0.0))
                    .inner_margin(egui::Margin::symmetric(14.0, 10.0))
                    .show(ui, |ui| {
                        ui.set_min_height(58.0);
                        ui.horizontal(|ui| {
                            let w = (ui.available_width() - 98.).max(50.);
                            let name = format!(
                                "{}. {}{}",
                                idx + 1 + if scoped { offset } else { 0 },
                                if kind == NodeKind::Dir { "› " } else { "" },
                                truncate_middle(label, (w / 8.) as usize)
                            );
                            ui.allocate_ui_with_layout(
                                egui::vec2(w, 20.),
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    ui.set_width(w);
                                    ui.add(
                                        egui::Label::new(egui::RichText::new(name).strong())
                                            .truncate(),
                                    );
                                },
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.strong(format_bytes(*size));
                                },
                            );
                        });
                        ui.add_space(7.0);
                        let ratio = (*size as f32 / denom as f32).clamp(0.0, 1.0);
                        let (rect, _) = ui.allocate_exact_size(
                            egui::vec2(ui.available_width(), 14.0),
                            egui::Sense::hover(),
                        );
                        let painter = ui.painter_at(rect);
                        painter.rect_filled(rect, 0.0, progress_bg);
                        painter.rect_filled(
                            egui::Rect::from_min_size(
                                rect.min,
                                egui::vec2((rect.width() * ratio).max(2.0), rect.height()),
                            ),
                            0.0,
                            accent,
                        );
                        painter.text(
                            rect.right_center() - egui::vec2(4.0, 0.0),
                            egui::Align2::RIGHT_CENTER,
                            format!("{:.0}%", ratio * 100.0),
                            egui::FontId::proportional(11.0),
                            visuals.strong_text_color(),
                        );
                    })
                    .response;
                if response
                    .interact(egui::Sense::click())
                    .on_hover_text(path.as_ref())
                    .clicked()
                {
                    app.select_ranked_item(path, kind, *size);
                }
                ui.add_space(10.0);
            }
        });
    });
}

pub fn stat_row(ui: &mut egui::Ui, title: &str, value: &str, subtitle: &str) {
    ui.horizontal(|ui| {
        ui.vertical(|ui| {
            ui.label(egui::RichText::new(title).strong());
            ui.label(
                egui::RichText::new(subtitle)
                    .text_style(egui::TextStyle::Small)
                    .color(ui.visuals().weak_text_color()),
            );
        });
        ui.add_space(8.0);
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let response = ui.add_sized(
                [ui.available_width().max(96.0), 22.0],
                egui::Label::new(egui::RichText::new(value).strong()).truncate(),
            );
            if value.chars().count() > 24 {
                response.on_hover_text(value);
            }
        });
    });
}

pub fn stacked_stat_block(ui: &mut egui::Ui, title: &str, value: &str, subtitle: &str) {
    ui.label(egui::RichText::new(title).strong());
    ui.add_space(4.0);
    ui.label(egui::RichText::new(value).size(20.0).strong());
    if !subtitle.is_empty() {
        ui.add_space(4.0);
        ui.label(
            egui::RichText::new(subtitle)
                .text_style(egui::TextStyle::Small)
                .color(ui.visuals().weak_text_color()),
        );
    }
}

// Formatting helper functions
pub fn truncate_middle(input: &str, max_chars: usize) -> String {
    if input.chars().count() <= max_chars {
        return input.to_string();
    }
    let half = max_chars / 2;
    let start = input.chars().take(half).collect::<String>();
    let end = input
        .chars()
        .rev()
        .take(max_chars - half - 1)
        .collect::<String>()
        .chars()
        .rev()
        .collect::<String>();
    format!("{}…{}", start, end)
}

pub fn format_count(value: u64) -> String {
    let mut result = String::new();
    let digits = value.to_string().chars().rev().collect::<Vec<_>>();
    for (i, digit) in digits.iter().enumerate() {
        if i > 0 && i % 3 == 0 {
            result.push(',');
        }
        result.push(*digit);
    }
    result.chars().rev().collect()
}

pub fn format_bytes(bytes: u64) -> String {
    const UNITS: &[(&str, u64)] = &[
        ("PB", 1 << 50),
        ("TB", 1 << 40),
        ("GB", 1 << 30),
        ("MB", 1 << 20),
        ("KB", 1 << 10),
    ];
    for &(unit, threshold) in UNITS {
        if bytes >= threshold {
            return format!("{:.1} {}", bytes as f64 / threshold as f64, unit);
        }
    }
    format!("{} B", bytes)
}

// UI component helper functions
pub fn status_badge(ui: &mut egui::Ui, status: &str, active: bool) {
    let fill = if active {
        river_teal()
    } else {
        ui.visuals().widgets.inactive.bg_fill
    };
    let text_color = if active {
        egui::Color32::WHITE
    } else {
        ui.visuals().text_color()
    };
    let mut button = egui::Button::new(egui::RichText::new(status).color(text_color));
    button = button
        .fill(fill)
        .min_size(egui::vec2(140.0, STATUS_BADGE_HEIGHT));
    ui.add(button);
}

pub fn compact_stat_chip(ui: &mut egui::Ui, label: &str, value: &str) {
    ui.vertical(|ui| {
        ui.label(
            egui::RichText::new(label)
                .text_style(egui::TextStyle::Small)
                .color(ui.visuals().weak_text_color()),
        );
        ui.add_space(4.0);
        ui.label(egui::RichText::new(value).text_style(egui::TextStyle::Name("title".into())));
    });
}

pub fn sized_selectable(
    ui: &mut egui::Ui,
    width: f32,
    selected: bool,
    label: &str,
) -> egui::Response {
    let fill = if selected {
        river_teal()
    } else {
        ui.visuals().widgets.inactive.bg_fill
    };
    let text_color = if selected {
        egui::Color32::WHITE
    } else {
        ui.visuals().text_color()
    };
    ui.add_sized(
        [width, CONTROL_HEIGHT],
        egui::Button::new(egui::RichText::new(label).color(text_color))
            .fill(fill)
            .stroke(ui.visuals().widgets.inactive.bg_stroke),
    )
}

pub fn sized_button(ui: &mut egui::Ui, width: f32, label: &str) -> egui::Response {
    ui.add_sized(
        [width, CONTROL_HEIGHT],
        egui::Button::new(egui::RichText::new(label).color(ui.visuals().text_color()))
            .fill(ui.visuals().widgets.inactive.bg_fill)
            .stroke(ui.visuals().widgets.inactive.bg_stroke),
    )
}

pub fn sized_primary_button(ui: &mut egui::Ui, width: f32, label: &str) -> egui::Response {
    ui.add_sized(
        [width, CONTROL_HEIGHT],
        egui::Button::new(egui::RichText::new(label).color(egui::Color32::WHITE))
            .fill(river_teal()),
    )
}

pub fn sized_danger_button(ui: &mut egui::Ui, width: f32, label: &str) -> egui::Response {
    ui.add_sized(
        [width, CONTROL_HEIGHT],
        egui::Button::new(egui::RichText::new(label).color(egui::Color32::WHITE))
            .fill(danger_red()),
    )
}

pub fn tone_banner(ui: &mut egui::Ui, title: &str, body: &str) {
    surface_panel(ui, |ui| {
        ui.vertical(|ui| {
            ui.label(egui::RichText::new(title).text_style(egui::TextStyle::Name("title".into())));
            ui.add_space(6.0);
            ui.label(
                egui::RichText::new(body)
                    .text_style(egui::TextStyle::Small)
                    .color(ui.visuals().weak_text_color()),
            );
        });
    });
}

fn short_volume_label(volume: &dirotter_platform::VolumeInfo) -> String {
    #[cfg(target_os = "windows")]
    {
        volume.mount_point.trim_end_matches(['\\', '/']).to_string()
    }

    #[cfg(not(target_os = "windows"))]
    {
        if volume.mount_point == "/" {
            volume.name.clone()
        } else {
            volume.mount_point.clone()
        }
    }
}

fn preferred_root_from_volumes(volumes: &[dirotter_platform::VolumeInfo]) -> String {
    #[cfg(target_os = "windows")]
    {
        if let Ok(system_drive) = std::env::var("SystemDrive") {
            let system_root = format!("{}\\", system_drive.trim_end_matches(['\\', '/']));
            if volumes
                .iter()
                .any(|volume| volume.mount_point.eq_ignore_ascii_case(&system_root))
            {
                return system_root;
            }
        }
    }

    if let Some(first) = volumes.first() {
        return first.mount_point.clone();
    }

    std::env::current_dir()
        .ok()
        .map(|cwd| cwd.display().to_string())
        .unwrap_or_else(|| ".".to_string())
}

#[cfg(target_os = "windows")]
fn detect_system_locale_name() -> Option<String> {
    #[link(name = "Kernel32")]
    unsafe extern "system" {
        fn GetUserDefaultLocaleName(locale_name: *mut u16, cch_locale_name: i32) -> i32;
        fn GetUserPreferredUILanguages(
            flags: u32,
            num_languages: *mut u32,
            languages_buffer: *mut u16,
            buffer_length: *mut u32,
        ) -> i32;
    }

    const MUI_LANGUAGE_NAME: u32 = 0x8;
    const LOCALE_NAME_MAX_LENGTH: usize = 85;

    unsafe {
        let mut num_languages = 0u32;
        let mut buffer_length = 0u32;
        if GetUserPreferredUILanguages(
            MUI_LANGUAGE_NAME,
            &mut num_languages,
            std::ptr::null_mut(),
            &mut buffer_length,
        ) != 0
            && buffer_length > 1
        {
            let mut buffer = vec![0u16; buffer_length as usize];
            if GetUserPreferredUILanguages(
                MUI_LANGUAGE_NAME,
                &mut num_languages,
                buffer.as_mut_ptr(),
                &mut buffer_length,
            ) != 0
            {
                let end = buffer
                    .iter()
                    .position(|&ch| ch == 0)
                    .unwrap_or(buffer.len());
                if end > 0 {
                    if let Ok(locale) = String::from_utf16(&buffer[..end]) {
                        return Some(locale);
                    }
                }
            }
        }

        let mut buffer = vec![0u16; LOCALE_NAME_MAX_LENGTH];
        let len = GetUserDefaultLocaleName(buffer.as_mut_ptr(), buffer.len() as i32);
        if len > 1 {
            return String::from_utf16(&buffer[..(len - 1) as usize]).ok();
        }
    }

    None
}

#[cfg(not(target_os = "windows"))]
fn detect_system_locale_name() -> Option<String> {
    std::env::var("LC_ALL")
        .ok()
        .filter(|value| !value.is_empty())
        .or_else(|| {
            std::env::var("LANGUAGE")
                .ok()
                .filter(|value| !value.is_empty())
        })
        .or_else(|| std::env::var("LANG").ok().filter(|value| !value.is_empty()))
}

fn detect_lang() -> Lang {
    let locale = detect_system_locale_name()
        .unwrap_or_default()
        .to_lowercase();

    detect_lang_from_locale(&locale)
}

#[cfg(test)]
mod ui_tests {
    use super::*;
    use dirotter_core::{NodeId, NodeKind, NodeStore};

    fn make_test_app() -> DirOtterNativeApp {
        DirOtterNativeApp {
            egui_ctx: egui::Context::default(),
            page: Page::Dashboard,
            available_volumes: Vec::new(),
            history: Default::default(),
            volume_monitor: Default::default(),
            root_input: "d:\\".into(),
            scan_result_source: None,
            status: AppStatus::Idle,
            summary: ScanSummary::default(),
            store: None,
            scan_session: None,
            scan_finalize_session: None,
            delete_session: None,
            delete_finalize_session: None,
            duplicate_scan_session: None,
            result_store_load_session: None,
            memory_release_session: None,
            scan_mode: ScanMode::Quick,
            scan_current_path: None,
            scan_last_event_at: None,
            scan_cancel_requested: false,
            scan_dropped_batches: 0,
            scan_dropped_snapshots: 0,
            scan_dropped_progress: 0,
            pending_batch_events: VecDeque::new(),
            pending_snapshots: VecDeque::new(),
            live_files: Vec::new(),
            live_top_files: Vec::new(),
            live_top_dirs: Vec::new(),
            completed_top_files: Vec::new(),
            completed_top_dirs: Vec::new(),
            last_coalesce_commit: Instant::now(),
            cleanup: CleanupPanelState::default(),
            duplicates: DuplicatePanelState {
                sort: Some(DuplicateSort::Waste),
                ..DuplicatePanelState::default()
            },
            execution_report: None,
            pending_delete_confirmation: None,
            queued_delete: None,
            explorer_feedback: None,
            maintenance_feedback: None,
            last_system_memory_release: None,
            process_memory: None,
            system_memory: None,
            last_memory_status_refresh: None,
            last_user_activity: Instant::now(),
            last_auto_memory_release_at: None,
            errors: Vec::new(),
            language: Lang::En,
            theme_dark: true,
            advanced_tools_enabled: false,
            cache: Arc::new(CacheStore::for_tests().expect("cache")),
            perf: PerfMetrics::default(),
            diagnostics_json: String::new(),
            selection: SelectionState::default(),
            error_filter: ErrorFilter::All,
            missing_result_store_root: None,
        }
    }

    #[test]
    fn format_bytes_is_human_readable() {
        assert_eq!(format_bytes(999), "999 B");
        assert_eq!(format_bytes(1_536), "1.5 KB");
        assert_eq!(format_bytes(5 * 1024 * 1024), "5.0 MB");
    }

    #[test]
    fn format_count_adds_grouping() {
        assert_eq!(format_count(12), "12");
        assert_eq!(format_count(1_234_567), "1,234,567");
    }

    #[test]
    fn ranked_items_do_not_depend_on_live_filesystem_metadata() {
        let items = vec![
            ("z:\\snapshot-only\\folder".into(), 2048),
            ("z:\\snapshot-only\\file.bin".into(), 1024),
        ];

        assert_eq!(
            DirOtterNativeApp::materialize_ranked_items(&items, 8, true),
            items
        );
    }

    #[test]
    fn full_review_includes_small_files_and_only_queues_checked_copies() {
        use dirotter_dup::{
            DuplicateFileEntry, DuplicateGroup, DuplicateLocation, DuplicateSafetyClass,
            DuplicateSafetyDecision,
        };
        let mut app = make_test_app();
        let cfg = app.duplicate_dup_config();
        assert_eq!(
            (cfg.min_candidate_size, cfg.min_candidate_total_waste),
            (1, 1)
        );
        assert!(!cfg.quick_actionable_only);
        let group = DuplicateGroup {
            id: 42,
            size: 3,
            total_waste: 6,
            recommended_keep_index: 0,
            risk: RiskLevel::Medium,
            files: ["a", "b", "c"]
                .into_iter()
                .map(|path| DuplicateFileEntry {
                    path: path.to_owned(),
                    size: 3,
                    modified_unix_secs: None,
                    location: DuplicateLocation::Other,
                    hidden: false,
                    system: false,
                    keep_score: 0,
                })
                .collect(),
            safety: DuplicateSafetyDecision {
                class: DuplicateSafetyClass::ManualReview,
                suggested_keep_allowed: true,
                auto_select_allowed: false,
                delete_allowed_by_default: false,
                reason_tags: Vec::new(),
            },
        };
        app.apply_duplicate_groups(vec![group]);
        assert_eq!(app.duplicates.rows.len(), 4);
        assert_eq!(app.duplicate_delete_totals(), (0, 0, 0));
        let selection = app.duplicates.selections.get_mut(&42).unwrap();
        selection.select_others(true);
        selection.keep_copy(2);
        selection.delete[1] = false;
        app.duplicates.selection_totals_dirty = true;
        assert_eq!(app.duplicate_delete_totals(), (1, 1, 3));
        app.queue_duplicate_delete_review();
        let request = app.duplicates.pending_delete.take().unwrap();
        assert_eq!(request.targets.len(), 1);
        assert_eq!(request.targets[0].path.as_ref(), "a");
        app.queue_duplicate_copy_review(0, 2);
        assert!(app.duplicates.pending_delete.is_none());
        app.queue_duplicate_copy_review(0, 1);
        let single = app.duplicates.pending_delete.take().unwrap();
        assert_ne!(single.label, request.label);
        assert_eq!(single.targets.len(), 1);
        assert_eq!(single.targets[0].path.as_ref(), "b");
        assert_eq!(app.duplicate_delete_totals(), (1, 1, 3));
        app.duplicates.show_large_only = true;
        app.duplicates.rebuild_rows();
        assert!(app.duplicates.rows.is_empty());
        app.queue_duplicate_delete_review();
        assert!(app.duplicates.pending_delete.is_none());
        app.duplicates.show_large_only = false;
        app.duplicates.groups[0].safety.class = DuplicateSafetyClass::NeverAutoDelete;
        app.queue_duplicate_copy_review(0, 1);
        assert!(app.duplicates.pending_delete.is_none());
        app.queue_duplicate_delete_review();
        assert!(app.duplicates.pending_delete.is_none());
    }

    #[test]
    fn streamed_review_keeps_manual_choices_and_can_stop_with_partial_results() {
        use dirotter_dup::{group_from_verified_files, DuplicateFileEntry, DuplicateLocation};
        let mut app = make_test_app();
        let group = |id: u64| {
            group_from_verified_files(
                id,
                id,
                (0..2)
                    .map(|copy| DuplicateFileEntry {
                        path: format!("photo-{id}-{copy}.jpg"),
                        size: id,
                        modified_unix_secs: None,
                        location: DuplicateLocation::Pictures,
                        hidden: false,
                        system: false,
                        keep_score: 0,
                    })
                    .collect(),
            )
        };
        let relay = Arc::new(Mutex::new(controller::DuplicateScanRelayState::default()));
        app.duplicate_scan_session = Some(controller::DuplicateScanSession {
            relay: relay.clone(),
        });
        relay.lock().unwrap().updates.groups.push(group(1));
        app.process_duplicate_scan_events();
        assert!(!app.duplicates.review_completed);
        assert_eq!(app.duplicates.rows.len(), 3);
        app.duplicates
            .selections
            .get_mut(&1)
            .unwrap()
            .select_others(true);
        app.duplicates.selection_totals_dirty = true;
        app.duplicates.collapse_new_groups = true;
        relay.lock().unwrap().updates.groups.push(group(2));
        app.process_duplicate_scan_events();
        assert_eq!(app.duplicates.rows.len(), 4);
        assert_eq!(app.duplicate_delete_totals(), (1, 1, 1));
        app.status = AppStatus::Completed;
        app.page = Page::Duplicates;
        app.finish_review(true);
        assert_eq!(app.status_text(), app.t("已停止", "Stopped"));
        relay.lock().unwrap().updates.groups.push(group(3));
        app.process_duplicate_scan_events();
        assert_eq!(app.duplicates.groups.len(), 2);
        assert_eq!(app.duplicates.total_reclaimable_bytes, 3);
        assert_eq!(app.duplicate_delete_totals(), (1, 1, 1));
        assert!(app.duplicates.stopped);
        assert!(app.duplicate_scan_session.is_none());
    }

    #[test]
    fn duplicate_delete_removes_only_confirmed_copies_without_restarting_review() {
        let mut app = make_test_app();
        let root = std::env::temp_dir().join(format!("duplicate-ui-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let mut store = NodeStore::default();
        let paths: Vec<_> = (0..4)
            .map(|i| root.join(format!("photo-{i}.jpg")))
            .collect();
        for path in &paths {
            fs::write(path, b"same").unwrap();
            store.add_node(
                None,
                path.file_name().unwrap().to_string_lossy().into_owned(),
                path.display().to_string(),
                NodeKind::File,
                4,
            );
        }
        app.root_input = root.display().to_string();
        app.page = Page::Duplicates;
        app.store = Some(store);
        app.start_duplicate_scan_if_needed();
        wait_for_test_task(|| {
            app.process_duplicate_scan_events();
            app.duplicates.review_completed
        });
        let id = app.duplicates.groups[0].id;
        let selection = app.duplicates.selections.get_mut(&id).unwrap();
        selection.keep_copy(3);
        selection.delete[0] = true;
        selection.delete[2] = true;
        app.duplicates.selection_totals_dirty = true;
        let confirm = |app: &mut DirOtterNativeApp| {
            app.handle_duplicate_delete_confirm_action(DuplicateDeleteConfirmAction::Permanent);
            app.duplicates.pending_delete = None;
            app.process_queued_delete();
            wait_for_test_task(|| {
                app.process_delete_events();
                app.process_delete_finalize_events();
                !app.delete_active()
            });
            assert_eq!(app.execution_report.as_ref().unwrap().failed, 0);
            assert!(app.duplicates.review_completed);
            app.start_duplicate_scan_if_needed();
            assert!(app.duplicate_scan_session.is_none());
        };
        app.queue_duplicate_copy_review(0, 1);
        confirm(&mut app);
        assert!(!paths[1].exists());
        assert_eq!(app.duplicates.total_duplicate_files, 3);
        assert_eq!(app.duplicate_delete_totals(), (1, 2, 8));
        app.queue_duplicate_delete_review();
        confirm(&mut app);
        assert!(app.duplicates.groups.is_empty());
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
        assert_eq!(fs::read(&paths[3]).unwrap(), b"same");
        fs::remove_file(&paths[3]).unwrap();
        fs::remove_dir(root).unwrap();
    }

    #[test]
    fn quick_review_includes_normal_folders_and_smaller_pairs() {
        let mut app = make_test_app();
        app.duplicates.review_mode = DuplicateReviewMode::Quick;

        let cfg = app.duplicate_dup_config();

        let files = [
            (262144, Arc::from(r"D:\Photos\one.jpg")),
            (262144, Arc::from(r"E:\Backup\two.jpg")),
            (262143, Arc::from(r"D:\Photos\three.jpg")),
            (262143, Arc::from(r"D:\Backup\four.jpg")),
            (262144, Arc::from(r"D:\Windows\System32\five.dll")),
        ];
        let candidates = dirotter_dup::collect_review_candidates_from_files(files, cfg);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].size, 262144);
        assert_eq!(candidates[0].paths.len(), 2);
    }

    #[test]
    fn cleanup_rules_keep_unverified_cache_roots_for_manual_review() {
        for path in [
            "c:\\Users\\Carter\\AppData\\Local\\Microsoft\\Windows\\INetCache",
            "c:\\Users\\Carter\\AppData\\Local\\Packages\\app\\LocalCache",
            "c:\\Users\\Carter\\AppData\\Roaming\\douyin\\Cache",
            "c:\\repo\\pkg\\__pycache__",
        ] {
            assert_eq!(
                cleanup::cleanup_category_for_path(path, NodeKind::Dir),
                CleanupCategory::Cache
            );
            assert_eq!(
                cleanup::cleanup_risk_for_path(path, CleanupCategory::Cache),
                RiskLevel::Medium
            );
        }
    }

    #[test]
    fn light_theme_resets_visual_mode_and_control_colors() {
        let mut visuals = egui::Visuals::dark();
        theme::apply_theme(
            &mut visuals,
            theme::ThemeMode::Light,
            &theme::ColorPalette::light(),
        );

        assert!(!visuals.dark_mode);
        assert_eq!(
            visuals.widgets.inactive.bg_fill,
            theme::ColorPalette::light().widget_inactive_fill
        );
        assert_eq!(
            visuals.widgets.inactive.fg_stroke.color,
            theme::ColorPalette::light().text
        );
    }

    #[test]
    fn locale_detection_supports_all_shipped_languages() {
        assert_eq!(detect_lang_from_locale("ar_SA"), Lang::Ar);
        assert_eq!(detect_lang_from_locale("de_DE"), Lang::De);
        assert_eq!(detect_lang_from_locale("fr_FR"), Lang::Fr);
        assert_eq!(detect_lang_from_locale("es_ES.UTF-8"), Lang::Es);
        assert_eq!(detect_lang_from_locale("he_IL"), Lang::He);
        assert_eq!(detect_lang_from_locale("hi_IN"), Lang::Hi);
        assert_eq!(detect_lang_from_locale("id_ID"), Lang::Id);
        assert_eq!(detect_lang_from_locale("it_IT"), Lang::It);
        assert_eq!(detect_lang_from_locale("ja_JP"), Lang::Ja);
        assert_eq!(detect_lang_from_locale("ko_KR"), Lang::Ko);
        assert_eq!(detect_lang_from_locale("nl_NL"), Lang::Nl);
        assert_eq!(detect_lang_from_locale("pl_PL"), Lang::Pl);
        assert_eq!(detect_lang_from_locale("ru_RU"), Lang::Ru);
        assert_eq!(detect_lang_from_locale("th_TH"), Lang::Th);
        assert_eq!(detect_lang_from_locale("tr_TR"), Lang::Tr);
        assert_eq!(detect_lang_from_locale("uk_UA"), Lang::Uk);
        assert_eq!(detect_lang_from_locale("vi_VN"), Lang::Vi);
        assert_eq!(detect_lang_from_locale("zh_CN"), Lang::Zh);
        assert_eq!(detect_lang_from_locale("en_US"), Lang::En);
    }

    #[test]
    fn live_snapshot_updates_rankings_without_building_store_on_ui_thread() {
        let mut app = make_test_app();
        app.status = AppStatus::Scanning;
        app.scan_session = Some(ScanSession {
            mode: app.scan_mode,
            cancel: Arc::new(AtomicBool::new(false)),
            relay: Arc::new(Mutex::new(ScanRelayState {
                latest_progress: None,
                pending_batches: VecDeque::new(),
                latest_snapshot: Some((
                    SnapshotDelta {
                        changed_nodes: vec![NodeId(0)],
                        summary: ScanSummary::default(),
                        top_files_delta: Vec::new(),
                        top_dirs_delta: Vec::new(),
                    },
                    dirotter_scan::SnapshotView::Live(dirotter_scan::LiveSnapshotView {
                        changed_node_count: 1,
                        top_files: vec![("d:\\huge.bin".into(), 64)],
                        top_dirs: vec![("d:\\Users".into(), 128)],
                        selection: dirotter_scan::SelectionState {
                            focused: None,
                            expanded: Vec::new(),
                        },
                    }),
                )),
                finished: None,
                last_event_at: Instant::now(),
                dropped_batches: 0,
                dropped_snapshots: 0,
                dropped_progress: 0,
            })),
        });

        app.process_scan_events();

        assert!(app.store.is_none());
        assert_eq!(app.live_top_files, vec![("d:\\huge.bin".into(), 64)]);
        assert_eq!(app.live_top_dirs, vec![("d:\\Users".into(), 128)]);
    }

    #[test]
    fn result_store_reloads_only_current_session_results() {
        let mut app = make_test_app();
        app.summary.bytes_observed = 42;
        assert!(!app.can_reload_result_store_from_cache());

        seed_result_snapshot(&mut app);
        assert!(app.can_reload_result_store_from_cache());

        app.summary.bytes_observed = 0;
        app.completed_top_files.push(("d:\\sdk.zip".into(), 42));
        assert!(app.can_reload_result_store_from_cache());

        app.store = Some(NodeStore::default());
        assert!(!app.can_reload_result_store_from_cache());
    }

    fn seed_result_snapshot(app: &mut DirOtterNativeApp) {
        let mut store = NodeStore::default();
        store.add_node(
            None,
            "root".into(),
            app.root_input.clone(),
            NodeKind::Dir,
            0,
        );
        app.store = Some(store);
        assert!(app.release_result_store_to_snapshot());
    }

    fn create_test_scan_root(path: PathBuf) -> String {
        fs::create_dir_all(&path).expect("create scan root");
        fs::write(path.join("data.bin"), [0; 64]).expect("write scan fixture");
        path.to_string_lossy().into_owned()
    }

    fn wait_for_test_task(mut poll: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !poll() {
            assert!(Instant::now() < deadline, "background task timed out");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn finish_test_scan(app: &mut DirOtterNativeApp) {
        wait_for_test_task(|| {
            app.process_scan_events();
            app.process_scan_finalize_events();
            !app.scan_active()
        });
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "requires an isolated user profile with a known cache and unrelated files"]
    fn compare_cache_discovery_with_scan() {
        let root = std::env::var("DIROTTER_BENCH_PROFILE").unwrap();
        for key in ["LOCALAPPDATA", "APPDATA", "USERPROFILE"] {
            assert_eq!(std::env::var(key).unwrap(), root);
        }
        let mut app = make_test_app();
        app.root_input = root;
        let mut timings = [Vec::new(), Vec::new()];
        for pass in 0..6 {
            let mut matched = [0, 0];
            for kind in [pass % 2, 1 - pass % 2] {
                let start = Instant::now();
                matched[kind] = if kind == 0 {
                    quick_cache::detected_bytes()
                } else {
                    app.start_scan();
                    finish_test_scan(&mut app);
                    app.cleanup.analysis.as_ref().unwrap().quick_clean_bytes
                };
                timings[kind].push(start.elapsed());
            }
            assert!(matched[0] > 0);
            assert_eq!(matched[0], matched[1]);
            println!(
                "files={} cache_bytes={}",
                app.summary.scanned_files, matched[0]
            );
        }
        println!("targeted={:?} general_quick={:?}", timings[0], timings[1]);
    }

    #[test]
    fn quick_cache_clean_preserves_unrelated_scan_and_unchecked_folders() {
        let mut app = make_test_app();
        let root = app.cache.session_root().join("unrelated");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("personal"), b"private").unwrap();
        app.root_input = root.display().to_string();
        app.start_scan();
        finish_test_scan(&mut app);
        assert_eq!(app.summary.bytes_observed, 7);
        let parent = std::env::temp_dir().join(format!("quick-selected-{}", std::process::id()));
        fs::create_dir(&parent).unwrap();
        let cache = parent.join("Cache");
        let review = parent.join("build-cache-1");
        for dir in [&cache, &review] {
            fs::create_dir(dir).unwrap();
            fs::write(dir.join("item"), b"data").unwrap();
        }
        let request = quick_cache::test_selection(cache.clone(), review.clone());
        assert_eq!(request.targets.len(), 1);
        assert_eq!(request.estimated_bytes, 4);
        app.handle_cleanup_delete_confirm_action(request, CleanupDeleteConfirmAction::Confirm);
        app.process_queued_delete();
        wait_for_test_task(|| {
            app.process_delete_events();
            app.process_delete_finalize_events();
            !app.delete_active()
        });
        assert!(cache.is_dir() && !cache.join("item").exists());
        assert_eq!(fs::read(review.join("item")).unwrap(), b"data");
        assert_eq!(app.summary.bytes_observed, 7);
        assert_eq!(
            app.cache.cleanup_history().unwrap()[0].deleted_bytes,
            Some(4)
        );
        fs::remove_dir_all(parent).unwrap();
    }

    #[test]
    fn folder_growth_matches_same_scope_across_scans() {
        let mut app = make_test_app();
        let root = app.cache.session_root().join("growth");
        let dir = root.join("changing");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("a"), b"first").unwrap();
        app.root_input = root.display().to_string();
        app.start_scan();
        finish_test_scan(&mut app);
        assert!(matches!(app.cleanup.growth, Growth::Baseline));
        fs::write(dir.join("b"), b"more").unwrap();
        app.start_scan();
        finish_test_scan(&mut app);
        let Growth::Compared(rows) = &app.cleanup.growth else {
            panic!("comparison missing")
        };
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].1, rows[0].2), (9, 4));
        app.start_scan();
        finish_test_scan(&mut app);
        assert!(matches!(&app.cleanup.growth,Growth::Compared(rows) if rows.is_empty()));
    }

    #[test]
    fn finalized_scan_persists_and_reloads_the_root_it_scanned() {
        let mut app = make_test_app();
        let scan_root = create_test_scan_root(app.cache.session_root().join("scan-root"));
        let next_root = app.cache.session_root().join("next-root");
        let next_root = next_root.to_string_lossy().into_owned();
        app.root_input = scan_root.clone();
        app.start_scan();
        app.root_input = next_root.clone();
        wait_for_test_task(|| {
            app.process_scan_events();
            app.scan_finalizing()
        });
        app.start_scan();
        assert!(
            app.scan_session.is_none(),
            "finalization still owns the result"
        );
        wait_for_test_task(|| {
            app.scan_finalize_session
                .as_ref()
                .unwrap()
                .relay
                .lock()
                .unwrap()
                .finished
                .is_some()
        });
        assert!(app
            .cache
            .load_latest_snapshot(&scan_root)
            .unwrap()
            .is_some());
        finish_test_scan(&mut app);

        assert!(app.status == AppStatus::Completed);
        assert!(app.store.is_none());
        assert_eq!(app.summary.bytes_observed, 64);
        assert!(app
            .cache
            .load_latest_snapshot(&next_root)
            .unwrap()
            .is_none());

        app.page = Page::Duplicates;
        app.begin_result_store_load_if_needed();
        wait_for_test_task(|| {
            app.process_result_store_load_events();
            !app.result_store_load_active()
        });
        assert!(app
            .store
            .as_ref()
            .unwrap()
            .path_index
            .contains_key(scan_root.as_str()));
        assert_eq!(app.root_input, next_root);
    }

    #[test]
    fn cancelled_rescan_keeps_partial_results_without_reloading_old_snapshot() {
        let mut app = make_test_app();
        app.root_input = create_test_scan_root(app.cache.session_root().join("scan-root"));
        app.start_scan();
        finish_test_scan(&mut app);
        assert!(app.can_reload_result_store_from_cache());

        app.start_scan();
        let session = app.scan_session.as_ref().expect("scan session");
        // Stop was clicked before the UI handled the final event.
        wait_for_test_task(|| session.relay.lock().unwrap().finished.is_some());
        session.cancel.store(true, Ordering::SeqCst);
        app.scan_cancel_requested = true;
        finish_test_scan(&mut app);

        assert!(app.status == AppStatus::Cancelled);
        assert!(!app.completed_top_files.is_empty());
        app.page = Page::Duplicates;
        app.begin_result_store_load_if_needed();
        assert!(!app.result_store_load_active());
        assert!(app.store.is_none());
    }

    #[test]
    fn automatic_snapshot_write_failure_keeps_the_complete_result_resident() {
        let fixture = CacheStore::for_tests().expect("test fixture");
        let mut app = make_test_app();
        let scan_root = create_test_scan_root(fixture.session_root().join("scan-root"));
        let blocked_session_root = fixture.session_root().join("blocked-session");
        app.cache = Arc::new(
            CacheStore::from_paths(
                fixture.session_root().join("settings.json"),
                &blocked_session_root,
            )
            .expect("cache"),
        );
        fs::remove_dir(&blocked_session_root).expect("replace the empty session directory");
        fs::write(&blocked_session_root, b"plain file").expect("block snapshot writes");
        app.root_input = scan_root.clone();
        app.start_scan();
        finish_test_scan(&mut app);

        assert!(app.status == AppStatus::Completed);
        assert!(!app.can_reload_result_store_from_cache());
        assert_eq!(app.summary.bytes_observed, 64);
        assert!(app
            .store
            .as_ref()
            .unwrap()
            .path_index
            .contains_key(scan_root.as_str()));
        assert_eq!(app.completed_top_files.len(), 1);
        assert!(app.cleanup.analysis.is_some());

        let path = PathBuf::from(&scan_root).join("data.bin");
        let target = app.duplicate_target_from_path(path.to_string_lossy().as_ref(), 64);
        deliver_test_delete_results(&mut app, vec![(target, true)]);
        app.process_delete_events();
        wait_for_test_task(|| {
            app.process_delete_finalize_events();
            !app.delete_active()
        });
        let store = app.store.as_ref().expect("remaining result store");
        assert!(!store
            .path_index
            .contains_key(path.to_string_lossy().as_ref()));
        assert_eq!(app.summary.bytes_observed, 0);
    }

    #[test]
    fn language_settings_round_trip_for_all_supported_languages() {
        assert_eq!(parse_lang_setting("ar"), Some(Lang::Ar));
        assert_eq!(parse_lang_setting("de"), Some(Lang::De));
        assert_eq!(parse_lang_setting("en"), Some(Lang::En));
        assert_eq!(parse_lang_setting("he"), Some(Lang::He));
        assert_eq!(parse_lang_setting("hi"), Some(Lang::Hi));
        assert_eq!(parse_lang_setting("id"), Some(Lang::Id));
        assert_eq!(parse_lang_setting("it"), Some(Lang::It));
        assert_eq!(parse_lang_setting("ja"), Some(Lang::Ja));
        assert_eq!(parse_lang_setting("ko"), Some(Lang::Ko));
        assert_eq!(parse_lang_setting("nl"), Some(Lang::Nl));
        assert_eq!(parse_lang_setting("pl"), Some(Lang::Pl));
        assert_eq!(parse_lang_setting("ru"), Some(Lang::Ru));
        assert_eq!(parse_lang_setting("zh"), Some(Lang::Zh));
        assert_eq!(parse_lang_setting("fr"), Some(Lang::Fr));
        assert_eq!(parse_lang_setting("es"), Some(Lang::Es));
        assert_eq!(parse_lang_setting("th"), Some(Lang::Th));
        assert_eq!(parse_lang_setting("tr"), Some(Lang::Tr));
        assert_eq!(parse_lang_setting("uk"), Some(Lang::Uk));
        assert_eq!(parse_lang_setting("vi"), Some(Lang::Vi));
        assert_eq!(lang_setting_value(Lang::Ar), "ar");
        assert_eq!(lang_setting_value(Lang::De), "de");
        assert_eq!(lang_setting_value(Lang::Fr), "fr");
        assert_eq!(lang_setting_value(Lang::Es), "es");
        assert_eq!(lang_setting_value(Lang::Vi), "vi");
        assert_eq!(supported_languages().len(), 19);
    }

    #[test]
    fn missing_key_patch_does_not_override_chinese_source_text() {
        assert_eq!(
            translate_ui(
                Lang::Zh,
                "尚未选择任何文件或目录。可以从实时列表、重复文件或错误中心点选对象。",
                "No file or folder is selected yet. Pick one from the live list, duplicate review, or errors.",
            ),
            "尚未选择任何文件或目录。可以从实时列表、重复文件或错误中心点选对象。"
        );
    }

    #[test]
    fn recent_multilingual_patch_keys_do_not_fall_back_to_english() {
        let keys = [
            "Click a path to select just that item, or use the checkboxes to select several. Red items can only be inspected.",
            "Only the contents of cache folders are removed. Files in use may remain. This bypasses the recycle bin.",
            "Available RAM",
            "DirOtter working set",
            "Folder contents",
            "No items in this folder.",
            "Directory details unavailable. Scan again to refresh.",
            "Top-level folders that grew since the last scan",
            "Folder sizes saved for comparison on the next scan in this mode.",
            "Cleanup history",
            "Deleted cache file sizes",
            "Elapsed since cleanup",
            "Clear cleanup history",
            "Developer caches may need to be downloaded or rebuilt before offline use.",
            "View cache results",
            "Scan again",
            "Cleanup center",
            "Scan results",
            "Folders that grew since the last scan",
            "System memory",
            "Scan caches above, or scan a drive or folder to review files by category.",
            "Scan current user caches",
            "Ready to clean",
            "Review manually",
            "Free disk space",
            "Files processed",
            "Deleted file sizes",
            "Retry failed files",
            "Clear results and trim DirOtter memory",
            "Trims DirOtter first. Under memory pressure, it also trims large background processes in this session. The system file cache is only trimmed on a Windows low-memory signal.",
            "Scan Strategy",
            "Default strategy is enough for normal cleanup. Open advanced pacing only for huge folders, external drives, or stress testing.",
            "Advanced scan pacing",
            "Start a scan to see which directories consume the most space.",
            "Start a scan to surface the largest files worth reviewing first.",
            "Deletion has finished. Cleanup suggestions and duplicate data are synchronizing in the background and will refresh automatically.",
            "Synchronizing cleanup suggestions and duplicate data after deletion",
            "Select a file or folder from the live list, duplicate review, or errors first.",
        ];

        for &lang in supported_languages() {
            if matches!(lang, Lang::Zh | Lang::En) {
                continue;
            }
            for key in keys {
                assert_ne!(
                    translate_ui(lang, "中文占位", key),
                    key,
                    "{lang:?} fell back to English for {key}"
                );
            }
        }
    }

    #[test]
    fn french_and_spanish_translations_cover_primary_actions() {
        assert_eq!(translate_fr("Start Scan"), "Démarrer l'analyse");
        assert_eq!(translate_es("Start Scan"), "Iniciar escaneo");
        assert_eq!(translate_fr("Open File Location"), "Ouvrir l'emplacement");
        assert_eq!(translate_es("Open File Location"), "Abrir ubicación");
        assert_eq!(translate_fr("Failure Details"), "Détails des échecs");
        assert_eq!(translate_es("Failure Details"), "Detalles del fallo");
        assert_eq!(
            translate_fr("failed, view details"),
            "échecs, voir le détail"
        );
        assert_eq!(translate_es("failed, view details"), "fallos, ver detalles");
    }

    fn extract_english_translation_keys(source: &str) -> Vec<String> {
        let bytes = source.as_bytes();
        let needle = b"self.t(";
        let mut keys = Vec::new();
        let mut i = 0usize;

        while i + needle.len() <= bytes.len() {
            if &bytes[i..i + needle.len()] != needle {
                i += 1;
                continue;
            }

            let start = i + needle.len();
            let mut j = start;
            let mut depth = 1usize;
            let mut in_string = false;
            let mut escape = false;

            while j < bytes.len() && depth > 0 {
                let b = bytes[j];
                if in_string {
                    if escape {
                        escape = false;
                    } else if b == b'\\' {
                        escape = true;
                    } else if b == b'"' {
                        in_string = false;
                    }
                } else if b == b'"' {
                    in_string = true;
                } else if b == b'(' {
                    depth += 1;
                } else if b == b')' {
                    depth -= 1;
                }
                j += 1;
            }

            let inner = &source[start..j.saturating_sub(1)];
            let mut literals = Vec::new();
            let inner_bytes = inner.as_bytes();
            let mut k = 0usize;

            while k < inner_bytes.len() {
                if inner_bytes[k] != b'"' {
                    k += 1;
                    continue;
                }

                k += 1;
                let mut literal = String::new();
                let mut inner_escape = false;

                while k < inner_bytes.len() {
                    let b = inner_bytes[k];
                    if inner_escape {
                        match b {
                            b'n' => literal.push('\n'),
                            b'r' => literal.push('\r'),
                            b't' => literal.push('\t'),
                            b'\\' => literal.push('\\'),
                            b'"' => literal.push('"'),
                            _ => literal.push(b as char),
                        }
                        inner_escape = false;
                    } else if b == b'\\' {
                        inner_escape = true;
                    } else if b == b'"' {
                        break;
                    } else {
                        literal.push(b as char);
                    }
                    k += 1;
                }

                literals.push(literal);
                k += 1;
            }

            if let Some(en) = literals.last() {
                if !keys.iter().any(|existing| existing == en) {
                    keys.push(en.clone());
                }
            }

            i = j;
        }

        keys
    }

    fn assert_translations_cover_source(source: &str, label: &str) {
        let keys = extract_english_translation_keys(source);
        for &lang in supported_languages() {
            let missing: Vec<_> = keys
                .iter()
                .filter(|key| !has_translation(lang, key))
                .cloned()
                .collect();
            assert!(
                missing.is_empty(),
                "missing {label} translations for {lang:?}: {missing:?}"
            );
        }
    }

    #[test]
    fn shipped_translations_cover_all_current_ui_english_keys() {
        let source = include_str!("lib.rs");
        let source = source
            .split("mod ui_tests")
            .next()
            .expect("source before tests");
        assert_translations_cover_source(source, "lib");
    }

    #[test]
    fn all_supported_languages_cover_view_models_failure_detail_keys() {
        assert_translations_cover_source(include_str!("view_models.rs"), "view-model");
        assert_translations_cover_source(include_str!("ranked.rs"), "ranking");
    }

    #[test]
    fn all_supported_languages_cover_result_pages_keys() {
        assert_translations_cover_source(include_str!("result_pages.rs"), "result-page");
    }

    #[test]
    fn all_supported_languages_cover_dashboard_keys() {
        assert_translations_cover_source(include_str!("dashboard_impl.rs"), "dashboard");
    }

    #[test]
    fn all_supported_languages_cover_duplicates_pages_keys() {
        assert_translations_cover_source(include_str!("duplicates_pages.rs"), "duplicates-page");
    }

    #[test]
    fn all_supported_languages_cover_settings_pages_keys() {
        assert_translations_cover_source(include_str!("settings_pages.rs"), "settings-page");
    }

    #[test]
    fn truncate_middle_keeps_ends() {
        let truncated = truncate_middle("very-long-file-name.iso", 10);
        assert!(truncated.starts_with("very"));
        assert!(truncated.ends_with(".iso"));
    }

    #[test]
    fn preferred_root_uses_first_volume_when_available() {
        let volumes = vec![dirotter_platform::VolumeInfo {
            mount_point: "D:\\".to_string(),
            name: "Data".to_string(),
            total_bytes: 10,
            available_bytes: 5,
        }];
        assert_eq!(preferred_root_from_volumes(&volumes), "D:\\");
    }

    #[test]
    fn rebuild_store_without_target_removes_subtree_and_updates_rollup() {
        let mut store = NodeStore::default();
        let root = store.add_node(None, "e:\\".into(), "e:\\".into(), NodeKind::Dir, 0);
        let keep = store.add_node(
            Some(root),
            "keep".into(),
            "e:\\keep".into(),
            NodeKind::Dir,
            0,
        );
        store.add_node(
            Some(keep),
            "file.bin".into(),
            "e:\\keep\\file.bin".into(),
            NodeKind::File,
            10,
        );
        let drop_dir = store.add_node(
            Some(root),
            "drop".into(),
            "e:\\drop".into(),
            NodeKind::Dir,
            0,
        );
        store.add_node(
            Some(drop_dir),
            "trash.bin".into(),
            "e:\\drop\\trash.bin".into(),
            NodeKind::File,
            20,
        );
        store.rollup();

        let target = SelectedTarget {
            node_id: None,
            name: "drop".into(),
            path: "e:\\drop".into(),
            size_bytes: 20,
            kind: NodeKind::Dir,
            file_count: 1,
            dir_count: 1,
        };

        let rebuilt = DirOtterNativeApp::rebuild_store_without_targets(&store, &[target])
            .expect("rebuilt store");
        let root_node = rebuilt
            .nodes
            .iter()
            .find(|node| node.parent.is_none())
            .expect("root node");

        assert!(!rebuilt.path_index.contains_key("e:\\drop"));
        assert!(!rebuilt.path_index.contains_key("e:\\drop\\trash.bin"));
        assert_eq!(root_node.size_subtree, 10);
        assert_eq!(root_node.file_count, 1);
    }

    #[test]
    fn ranked_folder_reloads_direct_children_and_preserves_review_state() {
        let mut app = make_test_app();
        let mut store = NodeStore::default();
        let root = store.add_node(
            None,
            "root".into(),
            app.root_input.clone(),
            NodeKind::Dir,
            0,
        );
        let folder = store.add_node(
            Some(root),
            "folder".into(),
            r"d:\folder".into(),
            NodeKind::Dir,
            0,
        );
        let subdir = store.add_node(
            Some(folder),
            "sub".into(),
            r"d:\folder\sub".into(),
            NodeKind::Dir,
            0,
        );
        store.add_node(
            Some(subdir),
            "data".into(),
            r"d:\folder\sub\data".into(),
            NodeKind::File,
            20,
        );
        store.add_node(
            Some(folder),
            "other".into(),
            r"d:\folder\other".into(),
            NodeKind::File,
            10,
        );
        for i in 0..40 {
            let name = format!("large-{i}");
            store.add_node(
                Some(root),
                name.clone(),
                format!(r"d:\{name}"),
                NodeKind::File,
                100,
            );
        }
        store.rollup();
        app.store = Some(store);
        app.sync_summary_from_store();
        app.sync_rankings_from_store();
        assert!(app.release_result_store_to_snapshot());
        app.apply_duplicate_groups(Vec::new());
        app.cleanup.selected_paths.insert("keep-selection".into());
        app.execute_recommended_boost();
        assert!(app.selection.scroll_to_rankings);
        assert!(app.result_store_load_active());
        // Change the selection before the first load completes.
        app.select_ranked_item(r"d:\folder", NodeKind::Dir, 30);
        assert_eq!(app.selected_target().unwrap().size_bytes, 30);
        assert!(app.contextual_ranked_files_panel(10).2.is_empty());
        wait_for_test_task(|| {
            app.process_result_store_load_events();
            !app.result_store_load_active()
        });
        assert!(app.duplicates.review_completed);
        assert!(app.cleanup.selected_paths.contains("keep-selection"));
        assert_eq!(app.selected_target().unwrap().file_count, 2);
        assert_eq!(
            app.contextual_ranked_files_panel(10).2,
            vec![
                (r"d:\folder\sub".into(), 20),
                (r"d:\folder\other".into(), 10)
            ]
        );
        app.select_ranked_item(r"d:\folder\sub", NodeKind::Dir, 20);
        assert_eq!(
            app.contextual_ranked_files_panel(10).2,
            vec![(r"d:\folder\sub\data".into(), 20)]
        );
        assert!(!app.result_store_load_active());
        app.open_parent_folder();
        assert_eq!(app.selected_target().unwrap().path.as_ref(), r"d:\folder");
        assert_eq!(app.contextual_ranked_files_panel(10).2.len(), 2);
        app.leave_ranked_folder();
        assert!(app.store.is_none());
        assert!(app.duplicates.review_completed);
        assert_eq!(app.contextual_ranked_files_panel(10).2.len(), 10);
    }

    #[test]
    fn ranked_folder_replays_deletions_and_never_substitutes_global_files() {
        let mut app = make_test_app();
        let fixture = app.cache.session_root().join("scan-root");
        app.root_input = create_test_scan_root(fixture.clone());
        let folder = fixture.join("folder");
        fs::create_dir(&folder).unwrap();
        let removed = folder.join("removed.bin");
        fs::write(&removed, [0; 42]).unwrap();
        app.start_scan();
        finish_test_scan(&mut app);
        let target = app.duplicate_target_from_path(removed.to_str().unwrap(), 42);
        app.scan_result_source
            .as_mut()
            .unwrap()
            .deleted_targets
            .push(target);
        app.select_ranked_item(folder.to_str().unwrap(), NodeKind::Dir, 42);
        wait_for_test_task(|| {
            app.process_result_store_load_events();
            !app.result_store_load_active()
        });
        assert_eq!(app.selected_target().unwrap().size_bytes, 0);
        assert!(app.contextual_ranked_files_panel(10).2.is_empty());
        assert_eq!(app.folder_empty_message(), "No items in this folder.");
    }

    #[test]
    fn contextual_ranked_files_panel_uses_selected_directory_scope() {
        let mut store = NodeStore::default();
        let root = store.add_node(None, "d:\\".into(), "d:\\".into(), NodeKind::Dir, 0);
        let sdk = store.add_node(
            Some(root),
            "sdk".into(),
            "d:\\appdata\\local\\sdk".into(),
            NodeKind::Dir,
            0,
        );
        store.add_node(
            Some(sdk),
            "system.img".into(),
            "d:\\appdata\\local\\sdk\\system.img".into(),
            NodeKind::File,
            20,
        );
        store.add_node(
            Some(sdk),
            "userdata.img".into(),
            "d:\\appdata\\local\\sdk\\userdata.img".into(),
            NodeKind::File,
            10,
        );
        store.add_node(
            Some(root),
            "other.bin".into(),
            "d:\\other.bin".into(),
            NodeKind::File,
            100,
        );
        store.rollup();

        let mut app = DirOtterNativeApp {
            egui_ctx: egui::Context::default(),
            page: Page::CurrentScan,
            available_volumes: Vec::new(),
            history: Default::default(),
            volume_monitor: Default::default(),
            root_input: "d:\\".into(),
            scan_result_source: None,
            status: AppStatus::Completed,
            summary: ScanSummary::default(),
            store: Some(store),
            scan_session: None,
            scan_finalize_session: None,
            delete_session: None,
            delete_finalize_session: None,
            duplicate_scan_session: None,
            result_store_load_session: None,
            memory_release_session: None,
            scan_mode: ScanMode::Quick,
            scan_current_path: None,
            scan_last_event_at: None,
            scan_cancel_requested: false,
            scan_dropped_batches: 0,
            scan_dropped_snapshots: 0,
            scan_dropped_progress: 0,
            pending_batch_events: VecDeque::new(),
            pending_snapshots: VecDeque::new(),
            live_files: Vec::new(),
            live_top_files: Vec::new(),
            live_top_dirs: Vec::new(),
            completed_top_files: Vec::new(),
            completed_top_dirs: Vec::new(),
            last_coalesce_commit: Instant::now(),
            cleanup: CleanupPanelState::default(),
            duplicates: DuplicatePanelState {
                sort: Some(DuplicateSort::Waste),
                ..DuplicatePanelState::default()
            },
            execution_report: None,
            pending_delete_confirmation: None,
            queued_delete: None,
            explorer_feedback: None,
            maintenance_feedback: None,
            last_system_memory_release: None,
            process_memory: None,
            system_memory: None,
            last_memory_status_refresh: None,
            last_user_activity: Instant::now(),
            last_auto_memory_release_at: None,
            errors: Vec::new(),
            language: Lang::En,
            theme_dark: true,
            advanced_tools_enabled: false,
            cache: Arc::new(CacheStore::for_tests().expect("cache")),
            perf: PerfMetrics::default(),
            diagnostics_json: String::new(),
            selection: SelectionState {
                selected_node: Some(sdk),
                selected_path: Some("d:\\appdata\\local\\sdk".into()),
                source: Some(SelectionSource::Table),
                ..Default::default()
            },
            error_filter: ErrorFilter::All,
            missing_result_store_root: None,
        };

        let (_, _, files) = app.contextual_ranked_files_panel(8);
        assert_eq!(files.len(), 2);
        assert!(files
            .iter()
            .all(|(path, _)| path.as_ref().starts_with("d:\\appdata\\local\\sdk\\")));
        assert_eq!(files[0].0.as_ref(), "d:\\appdata\\local\\sdk\\system.img");
    }

    #[test]
    fn select_path_replaces_previous_node_selection_for_error_items() {
        let mut store = NodeStore::default();
        let root = store.add_node(None, "c:\\".into(), "c:\\".into(), NodeKind::Dir, 0);
        let windows = store.add_node(
            Some(root),
            "Windows".into(),
            "c:\\Windows".into(),
            NodeKind::Dir,
            0,
        );
        let servicing = store.add_node(
            Some(windows),
            "servicing".into(),
            "c:\\Windows\\servicing".into(),
            NodeKind::Dir,
            0,
        );
        store.rollup();

        let mut app = DirOtterNativeApp {
            egui_ctx: egui::Context::default(),
            page: Page::Errors,
            available_volumes: Vec::new(),
            history: Default::default(),
            volume_monitor: Default::default(),
            root_input: "c:\\".into(),
            scan_result_source: None,
            status: AppStatus::Completed,
            summary: ScanSummary::default(),
            store: Some(store),
            scan_session: None,
            scan_finalize_session: None,
            delete_session: None,
            delete_finalize_session: None,
            duplicate_scan_session: None,
            result_store_load_session: None,
            memory_release_session: None,
            scan_mode: ScanMode::Quick,
            scan_current_path: None,
            scan_last_event_at: None,
            scan_cancel_requested: false,
            scan_dropped_batches: 0,
            scan_dropped_snapshots: 0,
            scan_dropped_progress: 0,
            pending_batch_events: VecDeque::new(),
            pending_snapshots: VecDeque::new(),
            live_files: Vec::new(),
            live_top_files: Vec::new(),
            live_top_dirs: Vec::new(),
            completed_top_files: Vec::new(),
            completed_top_dirs: Vec::new(),
            last_coalesce_commit: Instant::now(),
            cleanup: CleanupPanelState::default(),
            duplicates: DuplicatePanelState {
                sort: Some(DuplicateSort::Waste),
                ..DuplicatePanelState::default()
            },
            execution_report: None,
            pending_delete_confirmation: None,
            queued_delete: None,
            explorer_feedback: None,
            maintenance_feedback: None,
            last_system_memory_release: None,
            process_memory: None,
            system_memory: None,
            last_memory_status_refresh: None,
            last_user_activity: Instant::now(),
            last_auto_memory_release_at: None,
            errors: Vec::new(),
            language: Lang::En,
            theme_dark: true,
            advanced_tools_enabled: false,
            cache: Arc::new(CacheStore::for_tests().expect("cache")),
            perf: PerfMetrics::default(),
            diagnostics_json: String::new(),
            selection: SelectionState {
                selected_node: Some(servicing),
                selected_path: Some("c:\\Windows\\servicing".into()),
                source: Some(SelectionSource::Table),
                ..Default::default()
            },
            error_filter: ErrorFilter::All,
            missing_result_store_root: None,
        };

        app.select_path("c:\\$Recycle.Bin\\S-1-5-18", SelectionSource::Error);

        let target = app.selected_target().expect("selected target");
        assert!(matches!(app.selection.source, Some(SelectionSource::Error)));
        assert_eq!(app.selection.selected_node, None);
        assert_eq!(target.path.as_ref(), "c:\\$Recycle.Bin\\S-1-5-18");
        assert_eq!(target.name.as_ref(), "S-1-5-18");
    }

    #[cfg(windows)]
    #[test]
    fn inspector_fast_cleanup_only_appears_for_low_risk_cache_targets() {
        let app = make_test_app();
        let cache_target = SelectedTarget {
            node_id: None,
            name: Arc::from("Cache"),
            path: Arc::from(format!(
                r"{}\Microsoft\Edge\User Data\Default\Cache",
                std::env::var("LOCALAPPDATA").unwrap()
            )),
            size_bytes: 1024,
            kind: NodeKind::Dir,
            file_count: 0,
            dir_count: 1,
        };
        let system_target = SelectedTarget {
            node_id: None,
            name: Arc::from("EdgeCore"),
            path: Arc::from("c:\\program files (x86)\\microsoft\\edgecore"),
            size_bytes: 1024,
            kind: NodeKind::Dir,
            file_count: 0,
            dir_count: 1,
        };

        let cache_actions = app.inspector_actions_view_model(Some(&cache_target));
        assert!(cache_actions.show_fast_cleanup);
        assert!(cache_actions.can_fast_cleanup);
        assert!(cache_actions.info_message.is_none());

        let system_actions = app.inspector_actions_view_model(Some(&system_target));
        assert!(!system_actions.show_fast_cleanup);
        assert!(!system_actions.can_fast_cleanup);
        assert!(system_actions.info_message.is_some());
    }

    #[test]
    fn released_store_can_reload_from_snapshot() {
        let mut store = NodeStore::default();
        let root = store.add_node(None, "d:\\".into(), "d:\\".into(), NodeKind::Dir, 0);
        store.add_node(
            Some(root),
            "sdk.zip".into(),
            "d:\\sdk.zip".into(),
            NodeKind::File,
            42,
        );
        store.rollup();

        let mut app = DirOtterNativeApp {
            egui_ctx: egui::Context::default(),
            page: Page::Dashboard,
            available_volumes: Vec::new(),
            history: Default::default(),
            volume_monitor: Default::default(),
            root_input: "d:\\".into(),
            scan_result_source: None,
            status: AppStatus::Completed,
            summary: ScanSummary::default(),
            store: Some(store),
            scan_session: None,
            scan_finalize_session: None,
            delete_session: None,
            delete_finalize_session: None,
            duplicate_scan_session: None,
            result_store_load_session: None,
            memory_release_session: None,
            scan_mode: ScanMode::Quick,
            scan_current_path: None,
            scan_last_event_at: None,
            scan_cancel_requested: false,
            scan_dropped_batches: 0,
            scan_dropped_snapshots: 0,
            scan_dropped_progress: 0,
            pending_batch_events: VecDeque::new(),
            pending_snapshots: VecDeque::new(),
            live_files: Vec::new(),
            live_top_files: Vec::new(),
            live_top_dirs: Vec::new(),
            completed_top_files: Vec::new(),
            completed_top_dirs: Vec::new(),
            last_coalesce_commit: Instant::now(),
            cleanup: CleanupPanelState::default(),
            duplicates: DuplicatePanelState {
                sort: Some(DuplicateSort::Waste),
                ..DuplicatePanelState::default()
            },
            execution_report: None,
            pending_delete_confirmation: None,
            queued_delete: None,
            explorer_feedback: None,
            maintenance_feedback: None,
            last_system_memory_release: None,
            process_memory: None,
            system_memory: None,
            last_memory_status_refresh: None,
            last_user_activity: Instant::now(),
            last_auto_memory_release_at: None,
            errors: Vec::new(),
            language: Lang::En,
            theme_dark: true,
            advanced_tools_enabled: false,
            cache: Arc::new(CacheStore::for_tests().expect("cache")),
            perf: PerfMetrics::default(),
            diagnostics_json: String::new(),
            selection: SelectionState::default(),
            error_filter: ErrorFilter::All,
            missing_result_store_root: None,
        };
        app.sync_summary_from_store();
        app.sync_rankings_from_store();
        app.refresh_cleanup_analysis();

        assert!(app.release_result_store_to_snapshot());
        assert!(app.store.is_none());
        assert_eq!(app.summary.bytes_observed, 42);

        assert!(app.ensure_store_loaded_from_cache());
        assert!(app.store.is_some());
        assert_eq!(app.summary.bytes_observed, 42);
        assert!(app
            .completed_top_files
            .iter()
            .any(|(path, size)| path.as_ref() == "d:\\sdk.zip" && *size == 42));
    }

    #[test]
    fn cleanup_analysis_groups_cache_downloads_and_blocked_system_files() {
        let mut store = NodeStore::default();
        let root = store.add_node(None, "c:\\".into(), "c:\\".into(), NodeKind::Dir, 0);
        let temp = store.add_node(
            Some(root),
            "Temp".into(),
            "c:\\Users\\Carter\\AppData\\Local\\Temp".into(),
            NodeKind::Dir,
            0,
        );
        store.add_node(
            Some(temp),
            "cache.bin".into(),
            "c:\\Users\\Carter\\AppData\\Local\\Temp\\cache.bin".into(),
            NodeKind::File,
            512 * 1024 * 1024,
        );
        let downloads = store.add_node(
            Some(root),
            "Downloads".into(),
            "c:\\Users\\Carter\\Downloads".into(),
            NodeKind::Dir,
            0,
        );
        store.add_node(
            Some(downloads),
            "setup.exe".into(),
            "c:\\Users\\Carter\\Downloads\\setup.exe".into(),
            NodeKind::File,
            2 * 1024 * 1024 * 1024,
        );
        let windows = store.add_node(
            Some(root),
            "Windows".into(),
            "c:\\Windows".into(),
            NodeKind::Dir,
            0,
        );
        store.add_node(
            Some(windows),
            "system.dll".into(),
            "c:\\Windows\\System32\\system.dll".into(),
            NodeKind::File,
            900 * 1024 * 1024,
        );
        store.rollup();

        let analysis = DirOtterNativeApp::build_cleanup_analysis(&store);
        assert!(analysis.reclaimable_bytes >= (512 + 2048) * 1024 * 1024);
        assert_eq!(analysis.quick_clean_bytes, 0);
        assert!(analysis
            .categories
            .iter()
            .any(|category| category.category == CleanupCategory::Cache));
        assert!(analysis
            .categories
            .iter()
            .any(|category| category.category == CleanupCategory::Downloads));
        let system = analysis
            .categories
            .iter()
            .find(|category| category.category == CleanupCategory::System)
            .expect("system category");
        assert_eq!(system.reclaimable_bytes, 0);
        assert_eq!(system.blocked_bytes, 900 * 1024 * 1024);
    }

    #[test]
    fn cleanup_risk_rules_keep_loose_temp_files_and_appdata_non_cache_warning() {
        let cache_category = DirOtterNativeApp::cleanup_category_for_path(
            "c:\\Users\\Carter\\AppData\\Local\\Temp\\cache.bin",
            NodeKind::File,
        );
        let cache_risk = DirOtterNativeApp::cleanup_risk_for_path(
            "c:\\Users\\Carter\\AppData\\Local\\Temp\\cache.bin",
            cache_category,
        );
        assert_eq!(cache_category, CleanupCategory::Other);
        assert_eq!(cache_risk, RiskLevel::Medium);

        let installer_category = DirOtterNativeApp::cleanup_category_for_path(
            "c:\\Users\\Carter\\AppData\\Roaming\\installer.msi",
            NodeKind::File,
        );
        let installer_risk = DirOtterNativeApp::cleanup_risk_for_path(
            "c:\\Users\\Carter\\AppData\\Roaming\\installer.msi",
            installer_category,
        );
        assert_eq!(installer_category, CleanupCategory::Installer);
        assert_eq!(installer_risk, RiskLevel::Medium);
    }

    #[test]
    fn cleanup_cache_scopes_respect_path_boundaries_and_keep_other_candidates() {
        const GIB: u64 = 1024 * 1024 * 1024;
        let mut store = NodeStore::default();
        let root = store.add_node(None, "資料".into(), r"C:\資料".into(), NodeKind::Dir, 0);
        let cache = store.add_node(
            Some(root),
            "cache".into(),
            r"C:\資料\cache".into(),
            NodeKind::Dir,
            0,
        );
        let nested = store.add_node(
            Some(cache),
            "cache".into(),
            r"C:\資料\cache\nested\cache".into(),
            NodeKind::Dir,
            0,
        );
        for (parent, name, path, size) in [
            (
                nested,
                "child.mkv",
                r"C:\資料\cache\nested\cache\child.mkv",
                2 * GIB,
            ),
            (cache, "mixed.mkv", r"C:\資料\cache/mixed.mkv", 3 * GIB),
            (root, "sibling.mkv", r"C:\資料\cache2\sibling.mkv", 4 * GIB),
            (root, "case.mkv", r"C:\資料\CACHE\case.mkv", 2 * GIB),
        ] {
            store.add_node(Some(parent), name.into(), path.into(), NodeKind::File, size);
        }

        let analysis = cleanup::build_cleanup_analysis(&store);
        let ranked_items: Vec<_> = analysis
            .items
            .iter()
            .map(|item| {
                (
                    item.target.path.as_ref(),
                    item.category,
                    item.risk,
                    item.target.size_bytes,
                )
            })
            .collect();
        assert_eq!(
            ranked_items,
            [
                (
                    r"C:\資料\cache",
                    CleanupCategory::Cache,
                    RiskLevel::Medium,
                    5 * GIB
                ),
                (
                    r"C:\資料\cache2\sibling.mkv",
                    CleanupCategory::Video,
                    RiskLevel::Medium,
                    4 * GIB
                ),
                (
                    r"C:\資料\CACHE\case.mkv",
                    CleanupCategory::Cache,
                    RiskLevel::Medium,
                    2 * GIB
                ),
            ]
        );
        assert_eq!(analysis.quick_clean_bytes, 0);
        assert_eq!(analysis.reclaimable_bytes, 11 * GIB);
    }

    #[cfg(windows)]
    #[test]
    fn cleanup_details_use_only_current_checks_and_show_every_recommendation() {
        let mut app = make_test_app();
        let mut store = NodeStore::default();
        let local = std::env::var("LOCALAPPDATA").unwrap();
        for i in 0..60 {
            let path = format!(r"{local}\Google\Chrome\User Data\Profile {i}\Cache");
            let dir = store.add_node(None, "Cache".into(), path.clone(), NodeKind::Dir, 0);
            store.add_node(
                Some(dir),
                "x".into(),
                format!(r"{path}\x"),
                NodeKind::File,
                MIN_CACHE_DIR_BYTES,
            );
        }
        store.rollup();
        app.apply_cleanup_analysis(Some(cleanup::build_cleanup_analysis(&store)));
        let category = CleanupCategory::Cache;
        let items = app.cleanup_items_for_category(category);
        assert_eq!(items.len(), 60);
        assert_eq!(app.selected_cleanup_totals(category), (0, 0));
        app.execute_recommended_boost();
        assert_eq!(app.cleanup.pending_delete.take().unwrap().targets.len(), 60);
        app.handle_cleanup_details_action(category, CleanupDetailsAction::SelectAllSafe);
        app.handle_cleanup_details_action(
            category,
            CleanupDetailsAction::FocusTarget(items[52].target.clone()),
        );
        assert_eq!(
            app.selected_cleanup_totals(category),
            (1, MIN_CACHE_DIR_BYTES)
        );
        assert_eq!(app.selected_target().unwrap().path, items[52].target.path);
        app.handle_cleanup_details_action(
            category,
            CleanupDetailsAction::ToggleTarget {
                path: items[4].target.path.clone(),
                checked: true,
            },
        );
        app.handle_cleanup_details_action(
            category,
            CleanupDetailsAction::ToggleTarget {
                path: items[52].target.path.clone(),
                checked: false,
            },
        );
        assert_eq!(app.selected_target().unwrap().path, items[4].target.path);
        for (action, mode) in [
            (
                CleanupDetailsAction::TriggerPrimary,
                ExecutionMode::FastPurge,
            ),
            (
                CleanupDetailsAction::TriggerPermanent,
                ExecutionMode::Permanent,
            ),
        ] {
            app.handle_cleanup_details_action(category, action);
            let request = app.cleanup.pending_delete.take().unwrap();
            assert_eq!(request.mode, mode);
            assert_eq!(request.targets.len(), 1);
            assert_eq!(request.targets[0].path, items[4].target.path);
            assert_eq!(request.estimated_bytes, MIN_CACHE_DIR_BYTES);
            app.handle_cleanup_delete_confirm_action(request, CleanupDeleteConfirmAction::Close);
            assert!(app.queued_delete.is_none());
        }
    }

    #[cfg(windows)]
    #[test]
    fn cleanup_locked_cache_updates_scan_snapshot_and_retries_only_the_remainder() {
        check_locked_cache(false);
    }

    #[cfg(windows)]
    #[test]
    fn cleanup_retry_leaves_new_files_untouched() {
        check_locked_cache(true);
    }

    #[cfg(windows)]
    fn check_locked_cache(retry: bool) {
        use std::os::windows::fs::OpenOptionsExt;
        let mut app = make_test_app();
        let root = std::env::temp_dir().join(format!("cleanup-ui-{retry}-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let cache = root.join("app").join("Temp");
        let other = root.join("other").join("Temp");
        fs::create_dir_all(&cache).unwrap();
        fs::create_dir_all(&other).unwrap();
        let locked = cache.join("locked.bin");
        let free = cache.join("free.bin");
        let keep = other.join("keep.bin");
        for file in [&locked, &free, &keep] {
            fs::File::create(file)
                .unwrap()
                .set_len(MIN_CACHE_DIR_BYTES)
                .unwrap();
        }
        app.root_input = root.display().to_string();
        app.start_scan();
        finish_test_scan(&mut app);
        assert!(app.store.is_none());
        let lock = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&locked)
            .unwrap();
        let category = CleanupCategory::Cache;
        app.select_all_safe_cleanup_items(category);
        assert_eq!(app.selected_cleanup_totals(category), (0, 0));
        let confirm = |app: &mut DirOtterNativeApp| {
            let request = app.cleanup.pending_delete.take().unwrap();
            app.handle_cleanup_delete_confirm_action(request, CleanupDeleteConfirmAction::Confirm);
            app.process_queued_delete();
            wait_for_test_task(|| {
                app.process_delete_events();
                app.process_delete_finalize_events();
                !app.delete_active()
            });
        };
        let clean = |app: &mut DirOtterNativeApp, action| {
            let item = app
                .cleanup_items_for_category(category)
                .into_iter()
                .find(|item| item.target.path.as_ref() == cache.to_str().unwrap())
                .unwrap();
            app.handle_cleanup_details_action(
                category,
                CleanupDetailsAction::FocusTarget(item.target),
            );
            app.handle_cleanup_details_action(category, action);
            confirm(app);
        };
        clean(&mut app, CleanupDetailsAction::TriggerPrimary);
        assert!(!free.exists());
        assert!(locked.exists() && keep.exists());
        assert!(app.execution_failure_details_open());
        assert!(app.delete_feedback_message().unwrap().1.contains("16.0 MB"));
        assert_eq!(app.summary.bytes_observed, 2 * MIN_CACHE_DIR_BYTES);
        assert!(app.completed_top_dirs.iter().any(|(path, bytes)| {
            path.as_ref() == cache.to_str().unwrap() && *bytes == MIN_CACHE_DIR_BYTES
        }));
        assert_eq!(app.cleanup_items_for_category(category).len(), 2);
        assert!(app
            .cleanup_items_for_category(category)
            .iter()
            .all(|item| item.target.size_bytes == MIN_CACHE_DIR_BYTES));
        app.page = Page::Duplicates;
        app.begin_result_store_load_if_needed();
        wait_for_test_task(|| {
            app.process_result_store_load_events();
            !app.result_store_load_active()
        });
        assert!(!app
            .store
            .as_ref()
            .unwrap()
            .path_index
            .contains_key(free.to_str().unwrap()));
        let receipt = app.cleanup.receipt.as_ref().unwrap();
        assert_eq!(receipt.files.processed, 2);
        assert_eq!(receipt.files.failed, 1);
        assert_eq!(receipt.files.bytes, MIN_CACHE_DIR_BYTES);
        assert_eq!(receipt.estimated, 2 * MIN_CACHE_DIR_BYTES);
        drop(lock);
        if retry {
            let fresh = cache.join("new.bin");
            fs::write(&fresh, b"new").unwrap();
            app.set_execution_failure_details_open(false);
            app.queue_failed_cache_files();
            let pending = app.cleanup.pending_delete.as_ref().unwrap();
            assert_eq!(pending.mode, ExecutionMode::FastPurge);
            assert_eq!(pending.targets.len(), 1);
            assert_eq!(pending.targets[0].path.as_ref(), locked.to_str().unwrap());
            assert!(locked.exists());
            confirm(&mut app);
            assert_eq!(fs::read(&fresh).unwrap(), b"new");
            fs::remove_file(fresh).unwrap();
        } else {
            clean(&mut app, CleanupDetailsAction::TriggerPermanent);
        }
        assert!(cache.is_dir() && !locked.exists() && keep.exists());
        assert!(app.delete_feedback_message().unwrap().1.contains("16.0 MB"));
        assert_eq!(app.summary.bytes_observed, MIN_CACHE_DIR_BYTES);
        assert_eq!(app.cleanup_items_for_category(category).len(), 1);
        app.start_scan();
        finish_test_scan(&mut app);
        assert_eq!(app.summary.bytes_observed, MIN_CACHE_DIR_BYTES);
        assert_eq!(app.cleanup_items_for_category(category).len(), 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cleanup_confirmation_lists_all_targets_with_full_paths() {
        let app = make_test_app();
        let targets: Vec<_> = (0..7)
            .map(|idx| SelectedTarget {
                node_id: None,
                name: format!("cache-{idx}.tmp").into(),
                path: format!("d:\\cache\\nested\\item-{idx}\\cache-{idx}.tmp").into(),
                size_bytes: ((idx + 1) as u64) * 1024,
                kind: NodeKind::File,
                file_count: 1,
                dir_count: 0,
            })
            .collect();
        let request = CleanupDeleteRequest {
            category: CleanupCategory::Cache,
            label: "Fast cleanup".into(),
            targets,
            estimated_bytes: 28 * 1024,
            mode: ExecutionMode::FastPurge,
        };

        let view_model = app.cleanup_delete_confirmation_view_model(&request);

        assert_eq!(view_model.preview_items.len(), 7);
        assert_eq!(
            view_model.preview_items[6].path_value,
            "d:\\cache\\nested\\item-6\\cache-6.tmp"
        );
        assert!(view_model.preview_hint.contains("full paths"));
    }

    #[test]
    fn cleanup_confirmation_makes_permanent_delete_explicit() {
        let app = make_test_app();
        let request = CleanupDeleteRequest {
            category: CleanupCategory::Archive,
            label: "Delete Selected Permanently".into(),
            targets: vec![SelectedTarget {
                node_id: None,
                name: "archive.zip".into(),
                path: "d:\\downloads\\archive.zip".into(),
                size_bytes: 128 * 1024 * 1024,
                kind: NodeKind::File,
                file_count: 1,
                dir_count: 0,
            }],
            estimated_bytes: 128 * 1024 * 1024,
            mode: ExecutionMode::Permanent,
        };

        let view_model = app.cleanup_delete_confirmation_view_model(&request);

        assert_eq!(view_model.confirm_label, "Delete Permanently");
        assert!(view_model.intro.contains("without using the recycle bin"));
        assert_eq!(view_model.item_count_hint, "Permanent delete");
        assert!(view_model
            .estimated_reclaim_hint
            .contains("prefer recycle-bin deletion"));
        assert!(!view_model.confirm_label.contains("Recycle Bin"));
    }

    #[test]
    fn execution_report_view_model_exposes_failure_details_action() {
        let mut app = make_test_app();
        app.execution_report = Some(ExecutionReport {
            mode: ExecutionMode::FastPurge,
            attempted: 3,
            succeeded: 1,
            failed: 2,
            items: vec![
                dirotter_actions::ExecutionResultItem {
                    failed_files: Vec::new(),
                    removed_paths: Vec::new(),
                    removed_bytes: 0,
                    path: "d:\\cache\\ok.tmp".into(),
                    success: true,
                    message: "staged for background purge".into(),
                    failure_kind: None,
                    retries: 0,
                    platform_kind: None,
                    io_kind: None,
                    path_kind: Some("file".into()),
                },
                dirotter_actions::ExecutionResultItem {
                    failed_files: Vec::new(),
                    removed_paths: Vec::new(),
                    removed_bytes: 0,
                    path: "d:\\cache\\locked.tmp".into(),
                    success: false,
                    message: "execute failed after 3 attempt(s): Io".into(),
                    failure_kind: Some(ActionFailureKind::Io),
                    retries: 2,
                    platform_kind: None,
                    io_kind: Some("permission_denied".into()),
                    path_kind: Some("file".into()),
                },
                dirotter_actions::ExecutionResultItem {
                    failed_files: Vec::new(),
                    removed_paths: Vec::new(),
                    removed_bytes: 0,
                    path: "d:\\cache\\protected.tmp".into(),
                    success: false,
                    message: "validation failed: Protected".into(),
                    failure_kind: Some(ActionFailureKind::Protected),
                    retries: 0,
                    platform_kind: None,
                    io_kind: None,
                    path_kind: Some("file".into()),
                },
            ],
        });

        let view_model = app
            .inspector_execution_report_view_model()
            .expect("execution report view model");

        assert_eq!(view_model.summary_value, "Fast cleanup");
        assert_eq!(
            view_model.failure_detail_label.as_deref(),
            Some("2 failed, view details")
        );
    }

    #[test]
    fn delete_task_view_model_shows_background_result_sync_phase() {
        let mut app = make_test_app();
        app.delete_finalize_session = Some(controller::DeleteFinalizeSession {
            relay: Arc::new(Mutex::new(controller::DeleteFinalizeRelayState {
                finished: None,
                snapshot: Some(controller::DeleteFinalizeState {
                    started_at: Instant::now(),
                    label: "Quick Cache Cleanup".into(),
                    target_count: 22,
                    mode: ExecutionMode::FastPurge,
                    succeeded_count: 15,
                    failed_count: 7,
                }),
            })),
        });

        let view_model = app
            .delete_task_view_model()
            .expect("delete task view model");

        assert_eq!(view_model.title, "Background Task: Sync Results");
        assert_eq!(view_model.progress_value, "Syncing in background");
        assert!(view_model
            .description
            .contains("synchronizing in the background"));
        assert!(view_model.progress_hint.contains("15 succeeded / 7 failed"));
    }

    #[test]
    fn result_store_load_is_deferred_while_delete_sync_is_active() {
        let mut app = make_test_app();
        seed_result_snapshot(&mut app);
        app.summary.bytes_observed = 42;
        app.delete_finalize_session = Some(controller::DeleteFinalizeSession {
            relay: Arc::new(Mutex::new(controller::DeleteFinalizeRelayState {
                finished: None,
                snapshot: Some(controller::DeleteFinalizeState {
                    started_at: Instant::now(),
                    label: "Quick Cache Cleanup".into(),
                    target_count: 3,
                    mode: ExecutionMode::FastPurge,
                    succeeded_count: 1,
                    failed_count: 2,
                }),
            })),
        });

        app.begin_result_store_load_if_needed();

        assert!(app.result_store_load_session.is_none());

        app.start_scan_for_root("e:\\".into());
        assert!(app.delete_finalize_session.is_some());
        assert!(app.scan_session.is_none());
        assert_eq!(app.root_input, "d:\\");
    }

    #[test]
    fn result_store_load_uses_background_session_instead_of_sync_cache_load() {
        let mut app = make_test_app();
        seed_result_snapshot(&mut app);
        app.summary.bytes_observed = 42;

        app.begin_result_store_load_if_needed();

        assert!(app.store.is_none());
        assert!(app.result_store_load_session.is_some());
    }

    fn deliver_test_delete_results(
        app: &mut DirOtterNativeApp,
        outcomes: Vec<(SelectedTarget, bool)>,
    ) {
        let request = DeleteRequestScope {
            label: "Test batch".into(),
            targets: outcomes.iter().map(|(target, _)| target.clone()).collect(),
            selection_origin: SelectionOrigin::TopFiles,
        };
        let items: Vec<_> = outcomes
            .into_iter()
            .map(|(target, success)| dirotter_actions::ExecutionResultItem {
                failed_files: Vec::new(),
                removed_paths: Vec::new(),
                removed_bytes: 0,
                path: target.path.to_string(),
                success,
                message: String::new(),
                failure_kind: (!success).then_some(ActionFailureKind::PermissionDenied),
                retries: 0,
                platform_kind: None,
                io_kind: None,
                path_kind: None,
            })
            .collect();
        let mode = ExecutionMode::FastPurge;
        let succeeded = items.iter().filter(|item| item.success).count();
        let mut state = controller::DeleteRelayState::new(&request, mode);
        state.finished = Some(controller::DeleteFinishedPayload {
            receipt: None,
            request,
            report: ExecutionReport {
                mode,
                attempted: items.len(),
                succeeded,
                failed: items.len() - succeeded,
                items,
            },
        });
        app.delete_session = Some(DeleteSession {
            relay: Arc::new(Mutex::new(state)),
        });
    }

    #[test]
    fn reloading_after_partial_delete_keeps_only_the_remaining_scan_results() {
        let mut app = make_test_app();
        let fixture = app.cache.session_root().join("scan-root");
        app.root_input = create_test_scan_root(fixture.clone());
        let kept = fixture.join("data.bin");
        let removed = fixture.join("cache");
        let child = removed.join("child.bin");
        fs::create_dir(&removed).expect("create cache folder");
        fs::write(&child, [0; 32]).expect("write cache file");
        app.start_scan();
        finish_test_scan(&mut app);
        assert!(app.store.is_none());
        assert_eq!(app.summary.scanned_dirs, 1);

        app.page = Page::Duplicates;
        app.begin_result_store_load_if_needed();
        let session = app
            .result_store_load_session
            .as_ref()
            .expect("load session");
        wait_for_test_task(|| session.relay.lock().unwrap().finished.is_some());
        app.page = Page::Dashboard;
        let kept_target = app.duplicate_target_from_path(kept.to_string_lossy().as_ref(), 64);
        deliver_test_delete_results(
            &mut app,
            vec![
                (
                    SelectedTarget {
                        node_id: None,
                        name: "cache".into(),
                        path: removed.to_string_lossy().as_ref().into(),
                        size_bytes: 32,
                        kind: NodeKind::Dir,
                        file_count: 1,
                        dir_count: 1,
                    },
                    true,
                ),
                (kept_target, false),
            ],
        );
        app.start_scan();
        assert!(app.delete_session.is_some());
        assert!(app.scan_session.is_none());
        app.process_delete_events();
        assert!(!app.result_store_load_active());
        wait_for_test_task(|| {
            app.process_delete_finalize_events();
            !app.delete_active()
        });
        assert_eq!(app.summary.bytes_observed, 64);
        assert_eq!(app.summary.scanned_dirs, 0);
        assert!(app.store.is_none());

        app.page = Page::Duplicates;
        app.begin_result_store_load_if_needed();
        wait_for_test_task(|| {
            app.process_result_store_load_events();
            !app.result_store_load_active()
        });
        let store = app.store.as_ref().expect("remaining result store");
        assert!(!store
            .path_index
            .contains_key(removed.to_string_lossy().as_ref()));
        assert!(!store
            .path_index
            .contains_key(child.to_string_lossy().as_ref()));
        assert!(store
            .path_index
            .contains_key(kept.to_string_lossy().as_ref()));
        assert_eq!(app.summary.bytes_observed, 64);
        assert_eq!(app.summary.scanned_dirs, 0);

        // A later scan of this root can discover the same paths again.
        app.start_scan();
        finish_test_scan(&mut app);
        app.navigate_to(Page::Duplicates);
        app.begin_result_store_load_if_needed();
        wait_for_test_task(|| {
            app.process_result_store_load_events();
            !app.result_store_load_active()
        });
        let store = app.store.as_ref().expect("rescanned result store");
        assert!(store
            .path_index
            .contains_key(child.to_string_lossy().as_ref()));
    }

    #[test]
    fn clearing_results_discards_a_completed_load_waiting_for_delivery() {
        let mut app = make_test_app();
        app.root_input = create_test_scan_root(app.cache.session_root().join("scan-root"));
        app.start_scan();
        finish_test_scan(&mut app);
        app.page = Page::Duplicates;
        app.begin_result_store_load_if_needed();
        let session = app
            .result_store_load_session
            .as_ref()
            .expect("load session");
        wait_for_test_task(|| session.relay.lock().unwrap().finished.is_some());

        app.release_dir_otter_memory();
        app.process_result_store_load_events();
        assert!(app.store.is_none());
        assert_eq!(app.summary.scanned_files, 0);
        assert!(app.completed_top_files.is_empty());
    }

    #[test]
    fn reopening_duplicates_retries_a_failed_snapshot_load() {
        let mut app = make_test_app();
        seed_result_snapshot(&mut app);
        app.summary.bytes_observed = 42;
        let path = fs::read_dir(app.cache.session_root())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                path.extension()
                    .is_some_and(|extension| extension == "snapshot")
            })
            .expect("snapshot file");
        let hidden = path.with_extension("hidden");
        fs::rename(&path, &hidden).expect("make the snapshot temporarily unavailable");

        app.navigate_to(Page::Duplicates);
        app.begin_result_store_load_if_needed();
        wait_for_test_task(|| {
            app.process_result_store_load_events();
            !app.result_store_load_active()
        });
        assert!(app.store.is_none());
        fs::rename(&hidden, &path).expect("restore the snapshot");

        app.begin_result_store_load_if_needed();
        assert!(!app.result_store_load_active());
        app.navigate_to(Page::Dashboard);
        app.navigate_to(Page::Duplicates);
        app.begin_result_store_load_if_needed();
        wait_for_test_task(|| {
            app.process_result_store_load_events();
            !app.result_store_load_active()
        });
        assert!(app.store.is_some());
    }

    #[test]
    fn completed_zero_duplicate_review_does_not_restart() {
        let mut app = make_test_app();
        app.store = Some(NodeStore::default());

        app.apply_duplicate_groups(Vec::new());
        app.start_duplicate_scan_if_needed();

        assert!(app.duplicates.review_completed);
        assert!(app.duplicate_scan_session.is_none());
        assert!(app.duplicates.groups.is_empty());
    }

    #[test]
    fn memory_release_preserves_review_errors_and_recent_files() {
        let mut app = make_test_app();
        app.root_input = create_test_scan_root(app.cache.session_root().join("memory-review"));
        app.start_scan();
        finish_test_scan(&mut app);
        assert!(app.ensure_store_loaded_from_cache());
        app.apply_duplicate_groups(Vec::new());
        app.live_files = vec![("example.bin".into(), 64)];
        app.errors.push(ScanErrorRecord {
            path: "unreadable".into(),
            reason: "denied".into(),
            kind: ErrorKind::User,
        });
        app.diagnostics_json = "diagnostics".into();
        let selected = app.completed_top_files[0].0.clone();
        app.select_path(&selected, SelectionSource::Table);
        assert!(app.take_idle_memory().is_some());
        assert!(app.store.is_none());
        assert!(app.duplicates.review_completed);
        assert!(!app.can_reload_result_store_from_cache());
        assert_eq!(
            app.selection.selected_path.as_deref(),
            Some(selected.as_ref())
        );
        assert_eq!(app.summary.bytes_observed, 64);
        assert_eq!(app.completed_top_files[0].0, selected);
        assert_eq!(app.live_files.len(), 1);
        assert_eq!(app.errors.len(), 1);
        assert_eq!(app.diagnostics_json, "diagnostics");
        app.reset_duplicate_review();
        assert!(app.can_reload_result_store_from_cache());
        assert!(app.ensure_store_loaded_from_cache());
        assert_eq!(app.summary.bytes_observed, 64);
    }

    #[test]
    fn memory_release_keeps_unsaved_results_and_blocks_busy_tasks() {
        let mut app = make_test_app();
        app.store = Some(NodeStore::default());
        app.scan_result_source = Some(ScanResultSource {
            root: app.root_input.clone(),
            snapshot_saved: true,
            deleted_targets: Vec::new(),
        });
        assert!(app.take_idle_memory().is_none());
        assert!(app.store.is_some());
        app.duplicate_scan_session = Some(controller::DuplicateScanSession {
            relay: Arc::new(Mutex::new(controller::DuplicateScanRelayState::default())),
        });
        assert!(!app.inspector_actions_view_model(None).can_release_memory);
        app.start_system_memory_release();
        assert!(!app.system_memory_release_active());
        assert!(app.store.is_some());
    }

    #[test]
    fn memory_release_displays_actual_signed_change_and_process_samples() {
        let mut app = make_test_app();
        for (after, expected) in [(1024, "−1.0 KB"), (2048, "0 B"), (3072, "+1.0 KB")] {
            let report = dirotter_platform::SystemMemoryReleaseReport {
                before_working_set_bytes: Some(4096),
                after_working_set_bytes: Some(2048),
                before_available_phys_bytes: 2048,
                after_available_phys_bytes: after,
                before_memory_load_percent: 71,
                after_memory_load_percent: 70,
                trimmed_current_process: true,
                trimmed_process_count: 0,
                scanned_process_count: 0,
                trimmed_system_file_cache: false,
            };
            app.memory_release_session = Some(controller::MemoryReleaseSession {
                relay: Arc::new(Mutex::new(controller::MemoryReleaseRelayState {
                    finished: Some(Ok(report)),
                })),
            });
            assert!(!app.can_release_system_memory());
            app.process_memory_release_events();
            let view = app.inspector_memory_status_view_model();
            assert_eq!(view.release_delta_value.as_deref(), Some(expected));
            assert!(view
                .release_delta_hint
                .unwrap()
                .contains("DirOtter working set 4.0 KB → 2.0 KB"));
            assert!(app
                .maintenance_feedback
                .as_ref()
                .unwrap()
                .0
                .contains(expected));
            assert!(app.can_release_system_memory());
        }
    }

    #[test]
    fn auto_release_skips_duplicate_page_even_under_memory_pressure() {
        let mut app = make_test_app();
        let mut store = NodeStore::default();
        let root = store.add_node(None, "d:\\".into(), "d:\\".into(), NodeKind::Dir, 0);
        store.add_node(
            Some(root),
            "archive.zip".into(),
            "d:\\archive.zip".into(),
            NodeKind::File,
            42,
        );
        store.rollup();
        app.store = Some(store);
        app.status = AppStatus::Completed;
        app.page = Page::Duplicates;
        app.last_user_activity = Instant::now() - Duration::from_secs(IDLE_MEMORY_RELEASE_SECS + 5);
        app.system_memory = Some(dirotter_platform::SystemMemoryStats {
            memory_load_percent: HIGH_MEMORY_LOAD_PERCENT,
            total_phys_bytes: 16,
            available_phys_bytes: 1,
            low_memory_signal: Some(true),
        });

        app.maybe_auto_release_memory();

        assert!(app.store.is_some());
    }

    #[test]
    fn auto_release_skips_while_duplicate_verification_is_running() {
        let mut app = make_test_app();
        let mut store = NodeStore::default();
        let root = store.add_node(None, "d:\\".into(), "d:\\".into(), NodeKind::Dir, 0);
        store.add_node(
            Some(root),
            "archive.zip".into(),
            "d:\\archive.zip".into(),
            NodeKind::File,
            42,
        );
        store.rollup();
        app.store = Some(store);
        app.status = AppStatus::Completed;
        app.last_user_activity = Instant::now() - Duration::from_secs(IDLE_MEMORY_RELEASE_SECS + 5);
        app.system_memory = Some(dirotter_platform::SystemMemoryStats {
            memory_load_percent: HIGH_MEMORY_LOAD_PERCENT,
            total_phys_bytes: 16,
            available_phys_bytes: 1,
            low_memory_signal: Some(true),
        });
        app.duplicate_scan_session = Some(controller::DuplicateScanSession {
            relay: Arc::new(Mutex::new(controller::DuplicateScanRelayState::default())),
        });

        app.maybe_auto_release_memory();

        assert!(app.store.is_some());
        assert!(app.duplicate_scan_session.is_some());
    }

    #[test]
    fn execution_failure_details_include_full_path_reason_and_suggestion() {
        let mut app = make_test_app();
        app.execution_report = Some(ExecutionReport {
            mode: ExecutionMode::Permanent,
            attempted: 1,
            succeeded: 0,
            failed: 1,
            items: vec![dirotter_actions::ExecutionResultItem {
                failed_files: Vec::new(),
                removed_paths: Vec::new(),
                removed_bytes: 0,
                path: "d:\\very\\long\\path\\that\\should\\stay\\fully\\visible\\locked.tmp".into(),
                success: false,
                message: "execute failed after 3 attempt(s): Io".into(),
                failure_kind: Some(ActionFailureKind::Io),
                retries: 2,
                platform_kind: None,
                io_kind: Some("would_block".into()),
                path_kind: Some("file".into()),
            }],
        });

        let view_model = app
            .execution_failure_details_view_model()
            .expect("failure details view model");

        assert_eq!(view_model.items.len(), 1);
        assert_eq!(
            view_model.items[0].path_value,
            "d:\\very\\long\\path\\that\\should\\stay\\fully\\visible\\locked.tmp"
        );
        assert_eq!(
            view_model.items[0].failure_title,
            "Still Failed After Retries"
        );
        assert_eq!(view_model.open_location_label, "Open File Location");
        assert!(view_model.items[0]
            .failure_body
            .contains("retried this operation"));
        assert!(view_model.items[0]
            .suggestion_value
            .contains("may be in use"));
        assert_eq!(
            view_model.items[0].technical_detail_value.as_deref(),
            Some("execute failed after 3 attempt(s): Io")
        );
    }

    #[test]
    fn delete_feedback_banner_hides_raw_failure_reason_text() {
        let mut app = make_test_app();
        app.execution_report = Some(ExecutionReport {
            mode: ExecutionMode::FastPurge,
            attempted: 1,
            succeeded: 0,
            failed: 1,
            items: vec![dirotter_actions::ExecutionResultItem {
                failed_files: Vec::new(),
                removed_paths: Vec::new(),
                removed_bytes: 0,
                path: "d:\\cache\\locked.tmp".into(),
                success: false,
                message: "execute failed after 3 attempt(s): Io".into(),
                failure_kind: Some(ActionFailureKind::Io),
                retries: 2,
                platform_kind: None,
                io_kind: Some("would_block".into()),
                path_kind: Some("file".into()),
            }],
        });

        let (_, hint, success) = app.delete_feedback_message().expect("delete feedback");

        assert!(!success);
        assert!(!hint.contains("execute failed after 3 attempt(s): Io"));
        assert!(hint.contains("Delete action failed"));
    }
}
