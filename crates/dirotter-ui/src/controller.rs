use crate::{cleanup, CleanupAnalysis, DeleteRequestScope, SelectedTarget};
use dirotter_actions::{
    execute_plan_with_file_progress, DeletionPlan, ExecutionMode, ExecutionProgress,
    ExecutionReport,
};
use dirotter_core::{NodeId, NodeKind, NodeStore, ScanErrorRecord, ScanSummary};
use dirotter_scan::RankedPath;
use eframe::egui;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub(crate) struct DeleteSession {
    pub(crate) relay: Arc<Mutex<DeleteRelayState>>,
}

pub(crate) struct DeleteFinalizeSession {
    pub(crate) relay: Arc<Mutex<DeleteFinalizeRelayState>>,
}

pub(crate) struct MemoryReleaseSession {
    pub(crate) relay: Arc<Mutex<MemoryReleaseRelayState>>,
}

pub(crate) struct ResultStoreLoadSession {
    pub(crate) directory_only: bool,
    pub(crate) relay: Arc<Mutex<ResultStoreLoadRelayState>>,
}

pub(crate) struct DuplicateScanSession {
    pub(crate) relay: Arc<Mutex<DuplicateScanRelayState>>,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct FileStats {
    pub(crate) processed: usize,
    pub(crate) failed: usize,
    pub(crate) bytes: u64,
}

pub(crate) struct CleanupReceipt {
    pub(crate) files: FileStats,
    pub(crate) elapsed: Duration,
    pub(crate) free_space: Option<(String, u64, u64)>,
    pub(crate) estimated: u64,
}

pub(crate) struct DeleteRelayState {
    pub(crate) files: FileStats,
    pub(crate) started_at: Instant,
    pub(crate) label: String,
    pub(crate) target_count: usize,
    pub(crate) mode: ExecutionMode,
    pub(crate) completed_count: usize,
    pub(crate) succeeded_count: usize,
    pub(crate) failed_count: usize,
    pub(crate) current_path: Option<String>,
    pub(crate) finished: Option<DeleteFinishedPayload>,
}

pub(crate) struct DeleteFinalizeState {
    pub(crate) started_at: Instant,
    pub(crate) label: String,
    pub(crate) target_count: usize,
    pub(crate) mode: ExecutionMode,
    pub(crate) succeeded_count: usize,
    pub(crate) failed_count: usize,
}

#[derive(Clone)]
pub(crate) struct MemoryReleaseRelayState {
    pub(crate) finished: Option<
        Result<dirotter_platform::SystemMemoryReleaseReport, dirotter_platform::PlatformError>,
    >,
}

pub(crate) struct DeleteFinishedPayload {
    pub(crate) receipt: Option<CleanupReceipt>,
    pub(crate) request: DeleteRequestScope,
    pub(crate) report: ExecutionReport,
}

pub(crate) struct DeleteFinalizePayload {
    pub(crate) duplicate_cleanup: bool,
    pub(crate) show_failures: bool,
    pub(crate) report: ExecutionReport,
    pub(crate) store: Option<NodeStore>,
    pub(crate) summary: ScanSummary,
    pub(crate) cleanup_analysis: Option<CleanupAnalysis>,
    pub(crate) live_files: Vec<RankedPath>,
    pub(crate) live_top_files: Vec<RankedPath>,
    pub(crate) live_top_dirs: Vec<RankedPath>,
    pub(crate) completed_top_files: Vec<RankedPath>,
    pub(crate) completed_top_dirs: Vec<RankedPath>,
    pub(crate) errors: Vec<ScanErrorRecord>,
}

#[derive(Default)]
pub(crate) struct DeleteFinalizeRelayState {
    pub(crate) finished: Option<DeleteFinalizePayload>,
    pub(crate) snapshot: Option<DeleteFinalizeState>,
}

pub(crate) struct ResultStoreLoadPayload {
    pub(crate) root: String,
    pub(crate) store: Option<NodeStore>,
    pub(crate) summary: Option<ScanSummary>,
    pub(crate) cleanup_analysis: Option<CleanupAnalysis>,
    pub(crate) top_files: Vec<RankedPath>,
    pub(crate) top_dirs: Vec<RankedPath>,
}

#[derive(Default)]
pub(crate) struct ResultStoreLoadRelayState {
    pub(crate) finished: Option<ResultStoreLoadPayload>,
}

#[derive(Default)]
pub(crate) struct DuplicateScanPayload {
    pub(crate) complete: bool,
    pub(crate) groups: Vec<dirotter_dup::DuplicateGroup>,
}

#[derive(Clone, Default)]
pub(crate) struct DuplicateScanState {
    pub(crate) candidate_groups_total: usize,
    pub(crate) candidate_groups_processed: usize,
    pub(crate) candidate_bytes_total: u64,
    pub(crate) candidate_bytes_processed: u64,
    pub(crate) candidate_files_total: usize,
    pub(crate) candidate_files_processed: usize,
}

#[derive(Default)]
pub(crate) struct DuplicateScanRelayState {
    pub(crate) updates: DuplicateScanPayload,
    pub(crate) processed: Arc<AtomicUsize>,
    pub(crate) snapshot: DuplicateScanState,
}

pub(crate) struct QueuedDeleteRequest {
    pub(crate) request: DeleteRequestScope,
    pub(crate) mode: ExecutionMode,
}

impl DeleteRelayState {
    pub(crate) fn new(request: &DeleteRequestScope, mode: ExecutionMode) -> Self {
        Self {
            files: FileStats::default(),
            started_at: Instant::now(),
            label: request.label.clone(),
            target_count: request.targets.len(),
            mode,
            completed_count: 0,
            succeeded_count: 0,
            failed_count: 0,
            current_path: None,
            finished: None,
        }
    }
}

impl DeleteSession {
    pub(crate) fn snapshot(&self) -> DeleteRelayState {
        let relay = self.relay.lock().expect("delete relay lock");
        DeleteRelayState {
            files: relay.files,
            started_at: relay.started_at,
            label: relay.label.clone(),
            target_count: relay.target_count,
            mode: relay.mode,
            completed_count: relay.completed_count,
            succeeded_count: relay.succeeded_count,
            failed_count: relay.failed_count,
            current_path: relay.current_path.clone(),
            finished: None,
        }
    }
}

impl DeleteFinalizeSession {
    pub(crate) fn snapshot(&self) -> Option<DeleteFinalizeState> {
        let relay = self.relay.lock().expect("delete finalize relay lock");
        relay.snapshot.as_ref().map(|snapshot| DeleteFinalizeState {
            started_at: snapshot.started_at,
            label: snapshot.label.clone(),
            target_count: snapshot.target_count,
            mode: snapshot.mode,
            succeeded_count: snapshot.succeeded_count,
            failed_count: snapshot.failed_count,
        })
    }
}

impl DuplicateScanSession {
    pub(crate) fn snapshot(&self) -> DuplicateScanState {
        let relay = self.relay.lock().expect("duplicate scan relay lock");
        let mut snapshot = relay.snapshot.clone();
        snapshot.candidate_files_processed = relay.processed.load(Ordering::Relaxed);
        snapshot
    }
}

pub(crate) fn start_memory_release_session(
    ctx: egui::Context,
    cached_store: Option<NodeStore>,
) -> MemoryReleaseSession {
    let relay = Arc::new(Mutex::new(MemoryReleaseRelayState { finished: None }));
    let relay_state = Arc::clone(&relay);
    std::thread::spawn(move || {
        // Dropping a large index can take longer than a frame.
        let baseline = cached_store.as_ref().map(|_| {
            (
                dirotter_platform::system_memory_stats().ok(),
                dirotter_platform::process_memory_stats().ok(),
            )
        });
        drop(cached_store);
        let mut result = dirotter_platform::release_system_memory();
        if let (Some((system, process)), Ok(report)) = (baseline, &mut result) {
            if let Some(stats) = system {
                report.before_available_phys_bytes = stats.available_phys_bytes;
                report.before_memory_load_percent = stats.memory_load_percent;
            }
            if let Some(stats) = process {
                report.before_working_set_bytes = Some(stats.working_set_bytes);
            }
        }
        let mut state = relay_state.lock().expect("memory release relay lock");
        state.finished = Some(result);
        drop(state);
        ctx.request_repaint();
    });
    MemoryReleaseSession { relay }
}

pub(crate) fn take_finished_memory_release(
    session: &MemoryReleaseSession,
) -> Option<Result<dirotter_platform::SystemMemoryReleaseReport, dirotter_platform::PlatformError>>
{
    let mut relay = session.relay.lock().expect("memory release relay lock");
    relay.finished.take()
}

pub(crate) fn start_delete_session(
    ctx: egui::Context,
    request: DeleteRequestScope,
    plan: DeletionPlan,
    mode: ExecutionMode,
) -> DeleteSession {
    let relay = Arc::new(Mutex::new(DeleteRelayState::new(&request, mode)));
    let relay_state = Arc::clone(&relay);
    let progress_relay = Arc::clone(&relay);
    let progress_ctx = ctx.clone();
    std::thread::spawn(move || {
        let started = Instant::now();
        let cache = request.selection_origin == dirotter_actions::SelectionOrigin::CacheCleanup;
        let before = request
            .targets
            .first()
            .filter(|_| cache)
            .and_then(|target| dirotter_platform::volume_info(&target.path).ok());
        let mut files = FileStats::default();
        let mut last_update = None;
        let report = execute_plan_with_file_progress(
            &plan,
            mode,
            |progress: ExecutionProgress| {
                let mut state = progress_relay.lock().expect("delete relay lock");
                state.completed_count = progress.completed;
                state.succeeded_count = progress.succeeded;
                state.failed_count = progress.failed;
                state.current_path = Some(progress.item.path);
                drop(state);
                progress_ctx.request_repaint();
            },
            |progress| {
                files = FileStats {
                    processed: progress.processed_files,
                    failed: progress.failed_files,
                    bytes: progress.removed_bytes,
                };
                if last_update.is_some_and(|at: Instant| at.elapsed() < Duration::from_millis(100))
                {
                    return;
                }
                let mut state = progress_relay.lock().expect("delete relay lock");
                state.files = files;
                state.current_path = Some(progress.path.to_owned());
                drop(state);
                last_update = Some(Instant::now());
                progress_ctx.request_repaint();
            },
        );
        let receipt = cache.then(|| CleanupReceipt {
            files,
            estimated: plan.reclaimable_bytes,
            elapsed: started.elapsed(),
            free_space: before.and_then(|volume| {
                let after = dirotter_platform::volume_info(&volume.mount_point).ok()?;
                (after.mount_point == volume.mount_point).then_some((
                    volume.mount_point,
                    volume.available_bytes,
                    after.available_bytes,
                ))
            }),
        });
        let mut state = relay_state.lock().expect("delete relay lock");
        state.files = files;
        state.finished = Some(DeleteFinishedPayload {
            request,
            report,
            receipt,
        });
        drop(state);
        ctx.request_repaint();
    });
    DeleteSession { relay }
}

pub(crate) fn take_finished_delete(session: &DeleteSession) -> Option<DeleteFinishedPayload> {
    let mut relay = session.relay.lock().expect("delete relay lock");
    relay.finished.take()
}

pub(crate) struct DeleteFinalizeInput {
    pub(crate) duplicate_cleanup: bool,
    pub(crate) show_failures: bool,
    pub(crate) started_at: Instant,
    pub(crate) label: String,
    pub(crate) target_count: usize,
    pub(crate) mode: ExecutionMode,
    pub(crate) succeeded_count: usize,
    pub(crate) failed_count: usize,
    pub(crate) report: ExecutionReport,
    pub(crate) succeeded_targets: Vec<SelectedTarget>,
    pub(crate) summary: ScanSummary,
    pub(crate) store: Option<NodeStore>,
    pub(crate) cleanup_analysis: Option<CleanupAnalysis>,
    pub(crate) live_files: Vec<RankedPath>,
    pub(crate) live_top_files: Vec<RankedPath>,
    pub(crate) live_top_dirs: Vec<RankedPath>,
    pub(crate) completed_top_files: Vec<RankedPath>,
    pub(crate) completed_top_dirs: Vec<RankedPath>,
    pub(crate) errors: Vec<ScanErrorRecord>,
}

pub(crate) fn start_delete_finalize_session(
    ctx: egui::Context,
    input: DeleteFinalizeInput,
) -> DeleteFinalizeSession {
    let relay = Arc::new(Mutex::new(DeleteFinalizeRelayState {
        finished: None,
        snapshot: Some(DeleteFinalizeState {
            started_at: input.started_at,
            label: input.label.clone(),
            target_count: input.target_count,
            mode: input.mode,
            succeeded_count: input.succeeded_count,
            failed_count: input.failed_count,
        }),
    }));
    let relay_state = Arc::clone(&relay);
    std::thread::spawn(move || {
        let summary_before = input.summary.clone();
        let targets = input.succeeded_targets;
        let removed = RemovedPaths::new(&targets);
        let (
            store,
            summary,
            cleanup_analysis,
            live_top_files,
            live_top_dirs,
            completed_top_files,
            completed_top_dirs,
        ) = if let Some(store) = input.store {
            let store = rebuild_store_without_targets(&store, &targets);
            let summary = summarize_store(store.as_ref())
                .unwrap_or_else(|| subtract_summary(summary_before.clone(), &targets));
            let cleanup_analysis = store.as_ref().map(cleanup::build_cleanup_analysis);
            let (live_top_files, live_top_dirs, completed_top_files, completed_top_dirs) =
                if let Some(store) = store.as_ref() {
                    let top_files: Vec<RankedPath> = store
                        .top_n_largest_files(32)
                        .into_iter()
                        .map(|node| (node.path.clone(), node.size_self))
                        .collect();
                    let top_dirs: Vec<RankedPath> = store
                        .largest_dirs(32)
                        .into_iter()
                        .map(|node| (node.path.clone(), node.size_subtree.max(node.size_self)))
                        .collect();
                    (top_files.clone(), top_dirs.clone(), top_files, top_dirs)
                } else {
                    (Vec::new(), Vec::new(), Vec::new(), Vec::new())
                };
            (
                store,
                summary,
                cleanup_analysis,
                live_top_files,
                live_top_dirs,
                completed_top_files,
                completed_top_dirs,
            )
        } else {
            (
                None,
                subtract_summary(summary_before, &targets),
                prune_cleanup_analysis(input.cleanup_analysis, &removed, &targets),
                filter_ranked_paths(input.live_top_files, &removed),
                update_ranked_dirs(input.live_top_dirs, &removed, &targets),
                filter_ranked_paths(input.completed_top_files, &removed),
                update_ranked_dirs(input.completed_top_dirs, &removed, &targets),
            )
        };

        let payload = DeleteFinalizePayload {
            duplicate_cleanup: input.duplicate_cleanup,
            show_failures: input.show_failures,
            report: input.report,
            store,
            summary,
            cleanup_analysis,
            live_files: filter_ranked_paths(input.live_files, &removed),
            live_top_files,
            live_top_dirs,
            completed_top_files,
            completed_top_dirs,
            errors: input
                .errors
                .into_iter()
                .filter(|error| !removed.contains(&error.path))
                .collect(),
        };
        let mut state = relay_state.lock().expect("delete finalize relay lock");
        state.finished = Some(payload);
        drop(state);
        ctx.request_repaint();
    });
    DeleteFinalizeSession { relay }
}

pub(crate) fn take_finished_delete_finalize(
    session: &DeleteFinalizeSession,
) -> Option<DeleteFinalizePayload> {
    let mut relay = session.relay.lock().expect("delete finalize relay lock");
    relay.finished.take()
}

pub(crate) fn start_result_store_load_session(
    ctx: egui::Context,
    session_root: PathBuf,
    root: String,
    deleted_targets: Vec<SelectedTarget>,
    directory_only: bool,
) -> ResultStoreLoadSession {
    let relay = Arc::new(Mutex::new(ResultStoreLoadRelayState::default()));
    let relay_state = Arc::clone(&relay);
    std::thread::spawn(move || {
        let loaded =
            dirotter_cache::CacheStore::load_snapshot_from_session_root(&session_root, &root);
        let payload = match loaded {
            Ok(Some(store)) => {
                let store = if deleted_targets.is_empty() {
                    store
                } else {
                    let remaining =
                        rebuild_store_without_targets(&store, &deleted_targets).unwrap_or_default();
                    drop(store);
                    remaining
                };
                if directory_only {
                    ResultStoreLoadPayload {
                        root,
                        store: Some(store),
                        summary: None,
                        cleanup_analysis: None,
                        top_files: Vec::new(),
                        top_dirs: Vec::new(),
                    }
                } else {
                    let summary = Some(summarize_store(Some(&store)).unwrap_or_default());
                    let top_files: Vec<RankedPath> = store
                        .top_n_largest_files(32)
                        .into_iter()
                        .map(|node| (node.path.clone(), node.size_self))
                        .collect();
                    let top_dirs: Vec<RankedPath> = store
                        .largest_dirs(32)
                        .into_iter()
                        .map(|node| (node.path.clone(), node.size_subtree.max(node.size_self)))
                        .collect();
                    ResultStoreLoadPayload {
                        root,
                        cleanup_analysis: Some(cleanup::build_cleanup_analysis(&store)),
                        store: Some(store),
                        summary,
                        top_files,
                        top_dirs,
                    }
                }
            }
            _ => ResultStoreLoadPayload {
                root,
                store: None,
                summary: None,
                cleanup_analysis: None,
                top_files: Vec::new(),
                top_dirs: Vec::new(),
            },
        };
        let mut state = relay_state.lock().expect("result store load relay lock");
        state.finished = Some(payload);
        drop(state);
        ctx.request_repaint();
    });
    ResultStoreLoadSession {
        relay,
        directory_only,
    }
}

pub(crate) fn take_finished_result_store_load(
    session: &ResultStoreLoadSession,
) -> Option<ResultStoreLoadPayload> {
    let mut relay = session.relay.lock().expect("result store load relay lock");
    relay.finished.take()
}

pub(crate) fn start_duplicate_scan_session(
    ctx: egui::Context,
    store: &NodeStore,
    cfg: dirotter_dup::DupConfig,
) -> DuplicateScanSession {
    let processed = Arc::new(AtomicUsize::new(0));
    let relay = Arc::new(Mutex::new(DuplicateScanRelayState {
        processed: processed.clone(),
        ..Default::default()
    }));
    // Only the active review owns the relay. Switching modes cancels the old worker.
    let relay_state = Arc::downgrade(&relay);
    // Live scan batches may be dropped. Snapshot paths from the finished index,
    // without cloning its other tables onto the UI thread.
    let files: Vec<_> = store
        .nodes
        .iter()
        .filter(|node| node.kind == NodeKind::File && node.size_self >= cfg.min_candidate_size)
        .map(|node| (node.size_self, Arc::clone(&node.path)))
        .collect();
    std::thread::spawn(move || {
        let running = || relay_state.strong_count() != 0;
        let candidates = dirotter_dup::collect_review_candidates_from_files(
            files.into_iter().take_while(|_| running()),
            cfg,
        );
        let mut snapshot = DuplicateScanState {
            candidate_groups_total: candidates.len(),
            candidate_files_total: candidates.iter().map(|c| c.paths.len()).sum(),
            ..Default::default()
        };
        let sizes: Vec<_> = candidates
            .iter()
            .map(|c| c.size.saturating_mul(c.paths.len() as u64))
            .collect();
        snapshot.candidate_bytes_total = sizes.iter().copied().fold(0u64, u64::saturating_add);
        let mut batch = Vec::new();
        let publish = |snapshot: &DuplicateScanState,
                       batch: &mut Vec<dirotter_dup::DuplicateGroup>,
                       complete: bool| {
            if let Some(relay) = relay_state.upgrade() {
                let mut state = relay.lock().expect("duplicate scan relay lock");
                state.snapshot = snapshot.clone();
                state.updates.groups.append(batch);
                state.updates.complete = complete;
                drop(state);
                ctx.request_repaint();
            }
        };
        publish(&snapshot, &mut batch, false);
        let mut last_emit = Instant::now();
        let complete = dirotter_dup::stream_duplicate_groups(
            candidates,
            cfg,
            running,
            &processed,
            |progress, mut groups| {
                snapshot.candidate_groups_processed = progress.candidate_groups_processed;
                snapshot.candidate_bytes_processed = snapshot
                    .candidate_bytes_processed
                    .saturating_add(sizes[progress.candidate_groups_processed - 1]);
                let first = !groups.is_empty() && progress.groups_found == groups.len();
                batch.append(&mut groups);
                if first || last_emit.elapsed() >= Duration::from_millis(120) {
                    publish(&snapshot, &mut batch, false);
                    last_emit = Instant::now();
                }
            },
        );
        if complete {
            publish(&snapshot, &mut batch, true);
        }
    });
    DuplicateScanSession { relay }
}

pub(crate) fn take_duplicate_updates(
    session: &DuplicateScanSession,
) -> Option<DuplicateScanPayload> {
    let mut relay = session.relay.lock().expect("duplicate scan relay lock");
    (relay.updates.complete || !relay.updates.groups.is_empty())
        .then(|| std::mem::take(&mut relay.updates))
}

fn filter_ranked_paths(items: Vec<RankedPath>, removed: &RemovedPaths<'_>) -> Vec<RankedPath> {
    items
        .into_iter()
        .filter(|(path, _)| !removed.contains(path))
        .collect()
}

fn update_ranked_dirs(
    items: Vec<RankedPath>,
    removed: &RemovedPaths<'_>,
    targets: &[SelectedTarget],
) -> Vec<RankedPath> {
    let mut items = filter_ranked_paths(items, removed);
    for (dir, bytes) in &mut items {
        for target in targets {
            if target
                .path
                .strip_prefix(dir.as_ref())
                .is_some_and(|rest| dir.ends_with(['\\', '/']) || rest.starts_with(['\\', '/']))
            {
                *bytes = bytes.saturating_sub(target.size_bytes);
            }
        }
    }
    items.sort_by_key(|(_, bytes)| std::cmp::Reverse(*bytes));
    items
}

// Partial cache cleanup may report thousands of individual files.
struct RemovedPaths<'a> {
    paths: HashSet<&'a str>,
    dirs: HashSet<&'a str>,
}

impl<'a> RemovedPaths<'a> {
    fn new(targets: &'a [SelectedTarget]) -> Self {
        Self {
            paths: targets.iter().map(|target| target.path.as_ref()).collect(),
            dirs: targets
                .iter()
                .filter(|target| target.kind == NodeKind::Dir)
                .map(|target| target.path.as_ref())
                .collect(),
        }
    }

    fn contains(&self, path: &str) -> bool {
        self.paths.contains(path)
            || (!self.dirs.is_empty()
                && path
                    .match_indices(['\\', '/'])
                    .any(|(offset, _)| self.dirs.contains(&path[..offset])))
    }
}

fn rebuild_store_without_targets(
    store: &NodeStore,
    targets: &[SelectedTarget],
) -> Option<NodeStore> {
    let removed = RemovedPaths::new(targets);
    let mut next = NodeStore::default();
    let mut id_map: std::collections::HashMap<NodeId, NodeId> = std::collections::HashMap::new();

    for node in &store.nodes {
        let node_path = store.node_path(node);
        if removed.contains(node_path) {
            continue;
        }
        let parent = if let Some(old_id) = node.parent {
            let Some(parent) = id_map.get(&old_id).copied() else {
                continue;
            };
            Some(parent)
        } else {
            None
        };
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

pub(crate) fn summarize_store(store: Option<&NodeStore>) -> Option<ScanSummary> {
    let store = store?;
    let root = store.nodes.iter().find(|node| node.parent.is_none())?;
    Some(ScanSummary {
        scanned_files: root.file_count,
        scanned_dirs: root
            .dir_count
            .saturating_sub(u64::from(root.kind == NodeKind::Dir)),
        bytes_observed: root.size_subtree.max(root.size_self),
        error_count: 0,
    })
}

fn subtract_summary(summary: ScanSummary, targets: &[SelectedTarget]) -> ScanSummary {
    let released_bytes = targets.iter().map(|target| target.size_bytes).sum();
    let released_files = targets.iter().map(|target| target.file_count).sum();
    let released_dirs = targets.iter().map(|target| target.dir_count).sum();
    ScanSummary {
        scanned_files: summary.scanned_files.saturating_sub(released_files),
        scanned_dirs: summary.scanned_dirs.saturating_sub(released_dirs),
        bytes_observed: summary.bytes_observed.saturating_sub(released_bytes),
        error_count: summary.error_count,
    }
}

fn prune_cleanup_analysis(
    analysis: Option<CleanupAnalysis>,
    removed: &RemovedPaths<'_>,
    targets: &[SelectedTarget],
) -> Option<CleanupAnalysis> {
    let mut analysis = analysis?;
    // A retry can target a file inside a previously partially cleared folder.
    for item in analysis
        .items
        .iter_mut()
        .filter(|i| i.target.kind == NodeKind::Dir)
    {
        let parent = &mut item.target;
        for child in targets {
            if child
                .path
                .strip_prefix(parent.path.as_ref())
                .is_some_and(|rest| rest.starts_with(['\\', '/']))
            {
                parent.size_bytes = parent.size_bytes.saturating_sub(child.size_bytes);
                parent.file_count = parent.file_count.saturating_sub(child.file_count);
                parent.dir_count = parent.dir_count.saturating_sub(child.dir_count);
            }
        }
    }
    analysis
        .items
        .retain(|item| item.target.size_bytes > 0 && !removed.contains(&item.target.path));
    let mut category_map: std::collections::HashMap<
        crate::cleanup::CleanupCategory,
        crate::cleanup::CleanupCategorySummary,
    > = std::collections::HashMap::new();
    let mut reclaimable_bytes = 0u64;
    let mut quick_clean_bytes = 0u64;
    for item in &analysis.items {
        let summary = category_map.entry(item.category).or_insert_with(|| {
            crate::cleanup::CleanupCategorySummary {
                category: item.category,
                total_bytes: 0,
                reclaimable_bytes: 0,
                blocked_bytes: 0,
                item_count: 0,
            }
        });
        summary.total_bytes = summary.total_bytes.saturating_add(item.target.size_bytes);
        summary.item_count += 1;
        if item.risk == dirotter_core::RiskLevel::High {
            summary.blocked_bytes = summary.blocked_bytes.saturating_add(item.target.size_bytes);
        } else {
            summary.reclaimable_bytes = summary
                .reclaimable_bytes
                .saturating_add(item.target.size_bytes);
            reclaimable_bytes = reclaimable_bytes.saturating_add(item.target.size_bytes);
            if item.category == crate::cleanup::CleanupCategory::Cache
                && item.risk == dirotter_core::RiskLevel::Low
            {
                quick_clean_bytes = quick_clean_bytes.saturating_add(item.target.size_bytes);
            }
        }
    }
    let mut categories: Vec<_> = category_map.into_values().collect();
    categories.sort_by(|a, b| {
        b.reclaimable_bytes
            .cmp(&a.reclaimable_bytes)
            .then_with(|| b.total_bytes.cmp(&a.total_bytes))
    });
    analysis.categories = categories;
    analysis.reclaimable_bytes = reclaimable_bytes;
    analysis.quick_clean_bytes = quick_clean_bytes;
    Some(analysis)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn duplicate_worker_uses_the_completed_index_and_reports_confirmed_copies_only() {
        let root = std::env::temp_dir().join(format!("dirotter-dup-worker-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let mut store = NodeStore::default();
        for (name, contents) in [("a", "same"), ("b", "else"), ("c", "same")] {
            let path = root.join(name);
            fs::write(&path, contents).unwrap();
            store.add_node(
                None,
                name.into(),
                path.to_string_lossy().into_owned(),
                NodeKind::File,
                4,
            );
        }
        let cfg = dirotter_dup::DupConfig {
            min_candidate_size: 1,
            min_candidate_total_waste: 1,
            ..Default::default()
        };
        let session = start_duplicate_scan_session(egui::Context::default(), &store, cfg);
        drop(store);
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut groups = Vec::new();
        loop {
            if let Some(result) = take_duplicate_updates(&session) {
                groups.extend(result.groups);
                if result.complete {
                    break;
                }
            }
            assert!(
                Instant::now() < deadline,
                "duplicate verification timed out"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        for name in ["a", "b", "c"] {
            fs::remove_file(root.join(name)).unwrap();
        }
        fs::remove_dir(root).unwrap();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].files.len(), 2);
        assert!(take_duplicate_updates(&session).is_none());
        let progress = session.snapshot();
        assert_eq!(progress.candidate_groups_total, 1);
        assert_eq!(progress.candidate_groups_processed, 1);
        assert_eq!(progress.candidate_files_processed, 3);
        assert_eq!(progress.candidate_files_total, 3);
        assert_eq!(progress.candidate_bytes_total, 12);
        assert_eq!(progress.candidate_bytes_processed, 12);
        assert_eq!(groups[0].total_waste, 4);
    }
}
