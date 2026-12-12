use dirotter_core::{NodeKind, NodeStore, RiskLevel};
use dirotter_platform::{open_regular_file, stable_file_identity, FileIdentity};
use rayon::{prelude::*, ThreadPool, ThreadPoolBuilder};
use std::cell::RefCell;
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

thread_local! {
    static SMALL_IO_BUFFER: RefCell<Vec<u8>> = RefCell::new(vec![0u8; 64 * 1024]);
    static LARGE_IO_BUFFER: RefCell<Vec<u8>> = RefCell::new(vec![0u8; 256 * 1024]);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DuplicateLocation {
    Documents,
    Downloads,
    Desktop,
    Pictures,
    Videos,
    Music,
    Temp,
    Cache,
    ProgramFiles,
    Windows,
    AppData,
    UserData,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DuplicateSafetyClass {
    NeverAutoDelete,
    ManualReview,
    CautiousAuto,
    SafeAuto,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SafetyReasonTag {
    SystemPath,
    InstalledApp,
    RuntimeDependency,
    UserContent,
    Downloads,
    TempOrCache,
    HiddenOrSystem,
    InstallerPackage,
    ArchivePackage,
    ExecutableBinary,
    DatabaseOrDiskImage,
    ProjectSource,
    DuplicateName,
    SyncFolder,
}

#[derive(Debug, Clone)]
pub struct DuplicateSafetyDecision {
    pub class: DuplicateSafetyClass,
    pub suggested_keep_allowed: bool,
    pub auto_select_allowed: bool,
    pub delete_allowed_by_default: bool,
    pub reason_tags: Vec<SafetyReasonTag>,
}

#[derive(Debug, Clone)]
pub struct DuplicateFileEntry {
    pub path: String,
    pub size: u64,
    pub modified_unix_secs: Option<u64>,
    pub location: DuplicateLocation,
    pub hidden: bool,
    pub system: bool,
    pub keep_score: i32,
}

#[derive(Debug, Clone)]
pub struct DuplicateGroup {
    pub id: u64,
    pub size: u64,
    pub files: Vec<DuplicateFileEntry>,
    pub total_waste: u64,
    pub risk: RiskLevel,
    pub safety: DuplicateSafetyDecision,
    pub recommended_keep_index: usize,
}

#[derive(Debug, Clone)]
pub struct DuplicateSizeCandidate {
    pub size: u64,
    pub paths: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct DuplicateProgress {
    pub candidate_groups_total: usize,
    pub candidate_groups_processed: usize,
    pub groups_found: usize,
    pub latest_groups_found: usize,
    pub latest_duplicate_files_found: usize,
    pub latest_reclaimable_bytes_found: u64,
}

#[derive(Debug, Clone, Copy)]
pub struct DupConfig {
    pub partial_bytes: usize,
    pub sample_bytes: usize,
    pub min_candidate_size: u64,
    pub min_candidate_total_waste: u64,
    pub quick_actionable_only: bool,
    pub small_file_full_hash_max: u64,
    pub large_file_sample_threshold: u64,
    pub large_file_sample_points: usize,
    pub full_hash_min_size: u64,
}

impl Default for DupConfig {
    fn default() -> Self {
        Self {
            partial_bytes: 32 * 1024,
            sample_bytes: 64 * 1024,
            min_candidate_size: 256 * 1024,
            min_candidate_total_waste: 8 * 1024 * 1024,
            quick_actionable_only: false,
            small_file_full_hash_max: 1024 * 1024,
            large_file_sample_threshold: 128 * 1024 * 1024,
            large_file_sample_points: 5,
            full_hash_min_size: 512 * 1024,
        }
    }
}

pub fn collect_size_candidates(store: &NodeStore) -> Vec<DuplicateSizeCandidate> {
    let mut candidates = collect_review_candidates(
        store,
        DupConfig {
            min_candidate_size: 1,
            min_candidate_total_waste: 1,
            ..DupConfig::default()
        },
    );
    candidates.retain_mut(|candidate| {
        candidate.paths = prune_same_identity_paths(std::mem::take(&mut candidate.paths));
        candidate.paths.len() >= 2
    });
    sort_size_candidates(&mut candidates);
    candidates
}

pub fn collect_review_candidates(store: &NodeStore, cfg: DupConfig) -> Vec<DuplicateSizeCandidate> {
    collect_review_candidates_from_files(
        store
            .nodes
            .iter()
            .filter(|node| node.kind == NodeKind::File)
            .map(|node| (node.size_self, node.path.clone())),
        cfg,
    )
}

/// Group paths without filesystem I/O. Resolve hard links only for actual content matches.
pub fn collect_review_candidates_from_files(
    files: impl IntoIterator<Item = (u64, Arc<str>)>,
    cfg: DupConfig,
) -> Vec<DuplicateSizeCandidate> {
    let mut by_size: HashMap<u64, Vec<Arc<str>>> = HashMap::new();
    for (size, path) in files {
        if size >= cfg.min_candidate_size.max(1)
            && (!cfg.quick_actionable_only || allow_fast_review_path(&path))
        {
            by_size.entry(size).or_default().push(path);
        }
    }

    let mut candidates: Vec<_> = by_size
        .into_iter()
        .filter_map(|(size, paths)| {
            let total_waste = size.saturating_mul(paths.len().saturating_sub(1) as u64);
            (paths.len() >= 2 && total_waste >= cfg.min_candidate_total_waste).then(|| {
                DuplicateSizeCandidate {
                    size,
                    paths: paths.into_iter().map(|p| p.to_string()).collect(),
                }
            })
        })
        .collect();
    sort_size_candidates(&mut candidates);
    candidates
}

pub fn sort_size_candidates(candidates: &mut [DuplicateSizeCandidate]) {
    // Give the UI useful groups early without excluding a single small file.
    candidates.sort_by(|a, b| {
        (a.size < 256 * 1024)
            .cmp(&(b.size < 256 * 1024))
            .then_with(|| a.paths.len().cmp(&b.paths.len()))
            .then_with(|| candidate_work_hint(a).cmp(&candidate_work_hint(b)))
            .then_with(|| a.size.cmp(&b.size))
    });
}

pub fn detect_duplicates(store: &NodeStore, cfg: DupConfig) -> Vec<DuplicateGroup> {
    resolve_duplicates_with_progress(collect_review_candidates(store, cfg), cfg, |_| {})
}

pub fn resolve_duplicates_with_progress<F>(
    candidates: Vec<DuplicateSizeCandidate>,
    cfg: DupConfig,
    on_progress: F,
) -> Vec<DuplicateGroup>
where
    F: FnMut(DuplicateProgress),
{
    resolve_duplicates_while(candidates, cfg, || true, on_progress)
}

/// A cancelled review never publishes a partial result as a completed review.
pub fn resolve_duplicates_while(
    candidates: Vec<DuplicateSizeCandidate>,
    cfg: DupConfig,
    should_continue: impl Fn() -> bool + Sync,
    mut on_progress: impl FnMut(DuplicateProgress),
) -> Vec<DuplicateGroup> {
    let mut groups = Vec::new();
    if !stream_duplicate_groups(
        candidates,
        cfg,
        should_continue,
        &Default::default(),
        |progress, matches| {
            groups.extend(matches);
            on_progress(progress);
        },
    ) {
        return Vec::new();
    }
    groups.sort_by(|a, b| {
        b.total_waste
            .cmp(&a.total_waste)
            .then_with(|| b.size.cmp(&a.size))
            .then_with(|| a.id.cmp(&b.id))
    });
    groups
}

/// Deliver verified groups without copying their paths or waiting for the entire drive.
/// Returns false if the caller cancelled the review.
pub fn stream_duplicate_groups(
    candidates: Vec<DuplicateSizeCandidate>,
    cfg: DupConfig,
    should_continue: impl Fn() -> bool + Sync,
    processed_files: &AtomicUsize,
    mut publish: impl FnMut(DuplicateProgress, Vec<DuplicateGroup>),
) -> bool {
    let total = candidates.len();
    let mut groups_found = 0;
    let hash_pool = duplicate_hash_pool();
    let mut candidates = candidates.into_iter().enumerate();
    // Parallelise across sizes as well as within a bucket. Bound the amount of
    // work in flight so a large bucket cannot hold up all progress updates.
    while candidates.len() > 0 {
        let mut batch = Vec::with_capacity(128);
        let mut bytes = 0;
        let mut files = 0;
        for (index, candidate) in candidates.by_ref().take(128) {
            bytes = candidate_work_hint(&candidate).saturating_add(bytes);
            files += candidate.paths.len();
            batch.push((index, candidate));
            if bytes >= 32 * 1024 * 1024 || files >= 1024 {
                break;
            }
        }
        let results: Vec<_> = hash_pool.install(|| {
            batch
                .into_par_iter()
                .map(|(index, candidate)| {
                    let matches = resolve_candidate_group(
                        candidate,
                        cfg,
                        hash_pool,
                        &should_continue,
                        processed_files,
                    );
                    (index, matches)
                })
                .collect()
        });
        // Indexed collection keeps IDs and callbacks in candidate order.
        for (candidate_index, mut new_groups) in results {
            if !should_continue() {
                return false;
            }
            for (offset, group) in new_groups.iter_mut().enumerate() {
                group.id = (groups_found + offset + 1) as u64;
            }
            let latest_groups_found = new_groups.len();
            let latest_duplicate_files_found =
                new_groups.iter().map(|group| group.files.len()).sum();
            let latest_reclaimable_bytes_found =
                new_groups.iter().map(|group| group.total_waste).sum();
            groups_found += latest_groups_found;
            publish(
                DuplicateProgress {
                    candidate_groups_total: total,
                    candidate_groups_processed: candidate_index + 1,
                    groups_found,
                    latest_groups_found,
                    latest_duplicate_files_found,
                    latest_reclaimable_bytes_found,
                },
                new_groups,
            );
        }
    }

    should_continue()
}

fn resolve_candidate_group(
    candidate: DuplicateSizeCandidate,
    cfg: DupConfig,
    hash_pool: &ThreadPool,
    should_continue: &(dyn Fn() -> bool + Sync),
    processed: &AtomicUsize,
) -> Vec<DuplicateGroup> {
    let size = candidate.size;
    let mut groups = Vec::new();
    if !should_continue() {
        return groups;
    }
    if let [left, right] = candidate.paths.as_slice() {
        let result = compare_pair(left, right, size, should_continue);
        if let Ok(Some(group)) = result {
            groups.push(group);
        }
        processed.fetch_add(2, Ordering::Relaxed);
        return groups;
    }

    // Small files need just one open and one sequential pass. For larger files
    // discard unique samples first. Never hold a handle per file in huge buckets.
    let mut paths = candidate.paths;
    let initial_count = paths.len();
    if size > cfg.small_file_full_hash_max {
        let samples: Vec<_> = hash_pool.install(|| {
            paths
                .into_par_iter()
                .filter_map(|path| {
                    if !should_continue() {
                        return None;
                    }
                    let hash = sample_fingerprint(Path::new(&path), size, cfg).ok()?;
                    Some((hash, path))
                })
                .collect()
        });
        let mut buckets = HashMap::<_, Vec<String>>::new();
        for (hash, path) in samples {
            buckets.entry(hash).or_default().push(path);
        }
        paths = buckets
            .into_values()
            .filter(|bucket| bucket.len() > 1)
            .flatten()
            .collect();
        processed.fetch_add(initial_count - paths.len(), Ordering::Relaxed);
    }
    let verified: Vec<_> = hash_pool.install(|| {
        paths
            .into_par_iter()
            .filter_map(|path| {
                if !should_continue() {
                    return None;
                }
                let result = hash_candidate(path, size, should_continue);
                processed.fetch_add(1, Ordering::Relaxed);
                result.ok()
            })
            .collect()
    });
    let mut by_hash: HashMap<_, Vec<VerifiedCopy>> = HashMap::new();
    for (hash, copy) in verified {
        by_hash.entry(hash).or_default().push(copy);
    }
    for copies in by_hash.into_values().filter(|copies| copies.len() > 1) {
        if !should_continue() {
            break;
        }
        let mut seen = std::collections::HashSet::new();
        let mut files: Vec<_> = copies
            .into_iter()
            .filter(|copy| seen.insert((copy.identity.dev, copy.identity.inode)))
            .map(|copy| copy.entry(size))
            .collect();
        if files.len() >= 2 {
            files.sort_by(|a, b| a.path.cmp(&b.path));
            groups.push(group_from_verified_files(0, size, files));
        }
    }
    groups
}

struct VerifiedCopy {
    path: String,
    metadata: std::fs::Metadata,
    identity: FileIdentity,
}

impl VerifiedCopy {
    fn entry(self, size: u64) -> DuplicateFileEntry {
        file_entry(self.path, size, Some(&self.metadata))
    }
}

fn compare_pair(
    left: &str,
    right: &str,
    size: u64,
    should_continue: &dyn Fn() -> bool,
) -> io::Result<Option<DuplicateGroup>> {
    let (mut a, meta_a, id_a) = open_regular_file(Path::new(left))?;
    let (mut b, meta_b, id_b) = open_regular_file(Path::new(right))?;
    if id_a == id_b
        || meta_a.len() != size
        || meta_b.len() != size
        || !files_are_identical(&mut a, &mut b, size, should_continue)?
    {
        return Ok(None);
    }
    let mut files = vec![
        file_entry(left.to_owned(), size, Some(&meta_a)),
        file_entry(right.to_owned(), size, Some(&meta_b)),
    ];
    files.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(Some(group_from_verified_files(0, size, files)))
}

fn duplicate_hash_pool() -> &'static ThreadPool {
    static POOL: OnceLock<ThreadPool> = OnceLock::new();
    POOL.get_or_init(|| {
        let threads = std::thread::available_parallelism()
            // Small files often spend most of their time waiting for the filesystem.
            // Keep enough reads in flight to overlap that latency, with a fixed ceiling.
            .map(|n| (n.get() * 2).clamp(4, 16))
            .unwrap_or(2);
        ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(|index| format!("dirotter-dup-{index}"))
            .build()
            .expect("duplicate hash thread pool")
    })
}

fn candidate_work_hint(candidate: &DuplicateSizeCandidate) -> u64 {
    candidate
        .size
        .saturating_mul(candidate.paths.len().saturating_sub(1) as u64)
}

fn prune_same_identity_paths(paths: Vec<String>) -> Vec<String> {
    if paths.len() < 2 {
        return paths;
    }

    let mut kept = Vec::with_capacity(paths.len());
    let mut seen = std::collections::HashSet::new();
    for path in paths {
        if let Ok(identity) = stable_file_identity(&path) {
            if !seen.insert((identity.dev, identity.inode)) {
                continue;
            }
        }
        kept.push(path);
    }
    kept
}

fn sample_point_count(size: u64, cfg: DupConfig) -> usize {
    if size >= cfg.large_file_sample_threshold {
        cfg.large_file_sample_points.max(3)
    } else {
        3
    }
}

#[cfg(test)]
fn build_file_entry(path: &str, size: u64) -> DuplicateFileEntry {
    file_entry(path.to_owned(), size, None)
}

fn file_entry(path: String, size: u64, metadata: Option<&std::fs::Metadata>) -> DuplicateFileEntry {
    let modified_unix_secs = metadata
        .and_then(|meta| meta.modified().ok())
        .and_then(system_time_to_unix);
    let (hidden, system) = file_attribute_flags(&path, metadata);
    let location = classify_location(&path);

    let mut entry = DuplicateFileEntry {
        path,
        size,
        modified_unix_secs,
        location,
        hidden,
        system,
        keep_score: 0,
    };
    entry.keep_score = keep_score(&entry);
    entry
}

fn system_time_to_unix(stamp: SystemTime) -> Option<u64> {
    stamp
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|duration| duration.as_secs())
}

fn file_attribute_flags(_path: &str, metadata: Option<&std::fs::Metadata>) -> (bool, bool) {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::fs::MetadataExt;

        let attributes = metadata.map(|meta| meta.file_attributes()).unwrap_or(0);
        let hidden = (attributes & 0x2) != 0;
        let system = (attributes & 0x4) != 0;
        (hidden, system)
    }

    #[cfg(not(target_os = "windows"))]
    {
        let hidden = Path::new(_path)
            .file_name()
            .and_then(|name| name.to_str())
            .map(|name| name.starts_with('.'))
            .unwrap_or(false);
        let _ = metadata;
        (hidden, false)
    }
}

fn classify_location(path: &str) -> DuplicateLocation {
    let lower = path.to_ascii_lowercase();
    if lower.contains("\\windows") {
        DuplicateLocation::Windows
    } else if lower.contains("\\program files") {
        DuplicateLocation::ProgramFiles
    } else if lower.contains("\\users\\") && lower.contains("\\pictures\\") {
        DuplicateLocation::Pictures
    } else if lower.contains("\\users\\") && lower.contains("\\videos\\") {
        DuplicateLocation::Videos
    } else if lower.contains("\\users\\") && lower.contains("\\music\\") {
        DuplicateLocation::Music
    } else if lower.contains("\\users\\") && lower.contains("\\documents\\") {
        DuplicateLocation::Documents
    } else if lower.contains("\\users\\") && lower.contains("\\downloads\\") {
        DuplicateLocation::Downloads
    } else if lower.contains("\\users\\") && lower.contains("\\desktop\\") {
        DuplicateLocation::Desktop
    } else if lower.contains("\\appdata\\local\\temp")
        || lower.contains("\\temp\\")
        || lower.ends_with("\\temp")
    {
        DuplicateLocation::Temp
    } else if lower.contains("\\cache\\") || lower.ends_with("\\cache") {
        DuplicateLocation::Cache
    } else if lower.contains("\\appdata\\") {
        DuplicateLocation::AppData
    } else if lower.contains("\\users\\") {
        DuplicateLocation::UserData
    } else {
        DuplicateLocation::Other
    }
}

fn keep_score(file: &DuplicateFileEntry) -> i32 {
    let mut score = match file.location {
        DuplicateLocation::Documents => 180,
        DuplicateLocation::Desktop => 160,
        DuplicateLocation::Pictures => 170,
        DuplicateLocation::Videos => 170,
        DuplicateLocation::Music => 150,
        DuplicateLocation::Downloads => 130,
        DuplicateLocation::UserData => 110,
        DuplicateLocation::Other => 70,
        DuplicateLocation::AppData => 10,
        DuplicateLocation::Cache => -120,
        DuplicateLocation::Temp => -160,
        DuplicateLocation::ProgramFiles => -220,
        DuplicateLocation::Windows => -260,
    };

    if file.hidden {
        score -= 40;
    } else {
        score += 20;
    }

    if file.system {
        score -= 120;
    } else {
        score += 20;
    }

    if let Some(modified) = file.modified_unix_secs {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let age_days = ((now.saturating_sub(modified)) / 86_400).min(365);
        score += (365u64.saturating_sub(age_days)) as i32;
    }

    let path_bonus = (80 - file.path.len().min(120) as i32).max(-40);
    score += path_bonus;
    score
}

fn recommend_keep_index(files: &[DuplicateFileEntry]) -> usize {
    files
        .iter()
        .enumerate()
        .max_by(|(_, left), (_, right)| {
            left.keep_score
                .cmp(&right.keep_score)
                .then_with(|| left.modified_unix_secs.cmp(&right.modified_unix_secs))
                .then_with(|| right.path.len().cmp(&left.path.len()))
                .then_with(|| right.path.cmp(&left.path))
        })
        .map(|(index, _)| index)
        .unwrap_or(0)
}

// Discovery includes personal data, but never relaxes the stricter auto-selection policy.
fn allow_fast_review_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase().replace('/', "\\");
    let ext = file_extension(path);
    !is_never_auto_path(&lower)
        && !is_runtime_extension(ext.as_deref())
        && !lower.contains("\\node_modules\\")
        && !lower.contains("\\site-packages\\")
        && (!matches!(ext.as_deref(), Some("msi" | "msp" | "cab"))
            || lower.contains("\\downloads\\"))
}

pub fn allow_quick_duplicate_candidate_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let ext = file_extension(path);
    if is_never_auto_path(&lower) || is_runtime_extension(ext.as_deref()) {
        return false;
    }

    if matches!(
        ext.as_deref(),
        Some("db" | "sqlite" | "sqlite3" | "pst" | "ost" | "vhd" | "vhdx" | "vmdk" | "qcow2")
    ) {
        return false;
    }

    if matches!(
        ext.as_deref(),
        Some("psd" | "ai" | "aep" | "prproj" | "blend" | "max" | "skp" | "dwg" | "cad")
    ) {
        return false;
    }

    lower.contains("\\downloads\\")
        || lower.contains("\\temp\\")
        || lower.contains("\\cache\\")
        || looks_like_duplicate_copy_name(path)
}

fn safety_decision_for_group(files: &[DuplicateFileEntry]) -> DuplicateSafetyDecision {
    let mut reason_tags = Vec::new();
    let mut has_never = false;
    let mut has_manual = false;
    let mut has_cautious = false;
    let mut has_safe = false;

    for file in files {
        let lower = file.path.to_ascii_lowercase();
        let ext = file_extension(&file.path);

        if file.hidden || file.system {
            push_reason(&mut reason_tags, SafetyReasonTag::HiddenOrSystem);
            has_never = true;
        }
        if is_never_auto_path(&lower) {
            push_reason(
                &mut reason_tags,
                if lower.contains("\\windows") {
                    SafetyReasonTag::SystemPath
                } else {
                    SafetyReasonTag::InstalledApp
                },
            );
            has_never = true;
        }
        if is_runtime_extension(ext.as_deref()) {
            push_reason(
                &mut reason_tags,
                if matches!(ext.as_deref(), Some("exe")) {
                    SafetyReasonTag::ExecutableBinary
                } else {
                    SafetyReasonTag::RuntimeDependency
                },
            );
            has_never = true;
        }
        if matches!(ext.as_deref(), Some("msi" | "msp" | "cab")) && !lower.contains("\\downloads\\")
        {
            push_reason(&mut reason_tags, SafetyReasonTag::InstallerPackage);
            has_never = true;
        }

        if matches!(
            file.location,
            DuplicateLocation::Documents
                | DuplicateLocation::Desktop
                | DuplicateLocation::Pictures
                | DuplicateLocation::Videos
                | DuplicateLocation::Music
        ) {
            push_reason(&mut reason_tags, SafetyReasonTag::UserContent);
            has_manual = true;
        }
        if lower.contains("\\onedrive\\")
            || lower.contains("\\dropbox\\")
            || lower.contains("\\google drive\\")
            || lower.contains("\\icloud drive\\")
            || lower.contains("\\syncthing\\")
        {
            push_reason(&mut reason_tags, SafetyReasonTag::SyncFolder);
            has_manual = true;
        }
        if matches!(
            ext.as_deref(),
            Some("db" | "sqlite" | "sqlite3" | "pst" | "ost" | "vhd" | "vhdx" | "vmdk" | "qcow2")
        ) {
            push_reason(&mut reason_tags, SafetyReasonTag::DatabaseOrDiskImage);
            has_manual = true;
        }
        if matches!(
            ext.as_deref(),
            Some("psd" | "ai" | "aep" | "prproj" | "blend" | "max" | "skp" | "dwg" | "cad")
        ) {
            push_reason(&mut reason_tags, SafetyReasonTag::ProjectSource);
            has_manual = true;
        }

        if file.location == DuplicateLocation::Downloads {
            push_reason(&mut reason_tags, SafetyReasonTag::Downloads);
            has_cautious = true;
        }
        if matches!(ext.as_deref(), Some("zip" | "rar" | "7z")) {
            push_reason(&mut reason_tags, SafetyReasonTag::ArchivePackage);
            has_cautious = true;
        }
        if matches!(ext.as_deref(), Some("msi" | "msp" | "cab")) && lower.contains("\\downloads\\")
        {
            push_reason(&mut reason_tags, SafetyReasonTag::InstallerPackage);
            has_cautious = true;
        }

        if matches!(
            file.location,
            DuplicateLocation::Temp | DuplicateLocation::Cache
        ) {
            push_reason(&mut reason_tags, SafetyReasonTag::TempOrCache);
            has_safe = true;
        }
        if looks_like_duplicate_copy_name(&file.path) {
            push_reason(&mut reason_tags, SafetyReasonTag::DuplicateName);
            has_safe = true;
        }
    }

    let class = if has_never {
        DuplicateSafetyClass::NeverAutoDelete
    } else if has_manual
        || !files
            .iter()
            .all(|file| allow_quick_duplicate_candidate_path(&file.path))
    {
        DuplicateSafetyClass::ManualReview
    } else if has_cautious {
        DuplicateSafetyClass::CautiousAuto
    } else if has_safe {
        DuplicateSafetyClass::SafeAuto
    } else {
        DuplicateSafetyClass::ManualReview
    };

    DuplicateSafetyDecision {
        class,
        suggested_keep_allowed: !matches!(class, DuplicateSafetyClass::NeverAutoDelete),
        auto_select_allowed: matches!(
            class,
            DuplicateSafetyClass::CautiousAuto | DuplicateSafetyClass::SafeAuto
        ),
        delete_allowed_by_default: matches!(class, DuplicateSafetyClass::SafeAuto),
        reason_tags,
    }
}

fn push_reason(tags: &mut Vec<SafetyReasonTag>, tag: SafetyReasonTag) {
    if !tags.contains(&tag) {
        tags.push(tag);
    }
}

fn is_never_auto_path(lower: &str) -> bool {
    lower.contains("\\windows\\")
        || lower.contains("\\program files\\")
        || lower.contains("\\program files (x86)\\")
        || lower.contains("\\programdata\\package cache\\")
        || lower.contains("\\windows\\installer\\")
        || lower.contains("\\windows\\winsxs\\")
}

fn is_runtime_extension(ext: Option<&str>) -> bool {
    matches!(
        ext,
        Some("exe" | "dll" | "sys" | "drv" | "com" | "ocx" | "cpl")
    )
}

fn file_extension(path: &str) -> Option<String> {
    Path::new(path)
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.to_ascii_lowercase())
}

fn looks_like_duplicate_copy_name(path: &str) -> bool {
    let lower = Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    lower.contains(" copy")
        || lower.contains(" - copy")
        || lower.contains("副本")
        || lower.contains("(1)")
        || lower.contains("(2)")
}

fn sample_fingerprint(path: &Path, len: u64, cfg: DupConfig) -> io::Result<[u8; 32]> {
    let (mut file, meta, _) = open_regular_file(path)?;
    if meta.len() != len {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let sample_points = if len >= cfg.full_hash_min_size {
        sample_point_count(len, cfg)
    } else {
        2
    };
    let n = cfg.partial_bytes.min(cfg.sample_bytes);
    let mut hasher = blake3::Hasher::new();
    hasher.update(&len.to_le_bytes());

    let chunk_len = (n.max(1024) as u64).min(len.max(1));
    let mut offsets = sample_offsets(len, chunk_len, sample_points);
    offsets.sort_unstable();
    offsets.dedup();

    with_small_io_buffer(chunk_len as usize, |buf| -> io::Result<()> {
        for offset in offsets {
            file.seek(SeekFrom::Start(offset))?;
            file.read_exact(&mut buf[..chunk_len as usize])?;
            hasher.update(&buf[..chunk_len as usize]);
        }
        Ok(())
    })?;

    let mut out = [0u8; 32];
    out.copy_from_slice(hasher.finalize().as_bytes());
    Ok(out)
}

fn sample_offsets(len: u64, chunk_len: u64, sample_points: usize) -> Vec<u64> {
    if len <= chunk_len {
        return vec![0];
    }

    let points = sample_points.max(2);
    let span = len.saturating_sub(chunk_len);
    (0..points)
        .map(|index| {
            if index + 1 == points {
                span
            } else {
                span.saturating_mul(index as u64) / (points.saturating_sub(1) as u64)
            }
        })
        .collect()
}

fn hash_candidate(
    path: String,
    size: u64,
    should_continue: &dyn Fn() -> bool,
) -> io::Result<([u8; 32], VerifiedCopy)> {
    let (mut file, metadata, identity) = open_regular_file(Path::new(&path))?;
    if metadata.len() != size {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut hasher = blake3::Hasher::new();
    with_large_io_buffer(256 * 1024, |buf| -> io::Result<()> {
        let mut remaining = size;
        while remaining > 0 {
            if !should_continue() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let chunk = remaining.min(buf.len() as u64) as usize;
            file.read_exact(&mut buf[..chunk])?;
            hasher.update(&buf[..chunk]);
            remaining -= chunk as u64;
        }
        if file.read(&mut [0])? != 0 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(())
    })?;
    Ok((
        *hasher.finalize().as_bytes(),
        VerifiedCopy {
            path,
            metadata,
            identity,
        },
    ))
}

fn files_are_identical(
    left_file: &mut File,
    right_file: &mut File,
    size: u64,
    should_continue: &dyn Fn() -> bool,
) -> io::Result<bool> {
    const BLOCK: usize = 256 * 1024;
    with_large_io_buffer(2 * BLOCK, |buffer| {
        let (left_buf, right_buf) = buffer.split_at_mut(BLOCK);
        let mut compare = |left: &mut File, right: &mut File, n: usize| -> io::Result<bool> {
            left.read_exact(&mut left_buf[..n])?;
            right.read_exact(&mut right_buf[..n])?;
            Ok(left_buf[..n] == right_buf[..n])
        };
        if size > 1024 * 1024 {
            // Reject differing headers, trailers and middles on the same handles.
            // Successful samples never replace exact comparison.
            const SAMPLE: u64 = 32 * 1024;
            for offset in [0, size - SAMPLE, size / 2] {
                if !should_continue() {
                    return Ok(false);
                }
                left_file.seek(SeekFrom::Start(offset))?;
                right_file.seek(SeekFrom::Start(offset))?;
                if !compare(left_file, right_file, SAMPLE as usize)? {
                    return Ok(false);
                }
            }
            left_file.rewind()?;
            right_file.rewind()?;
        }
        let mut remaining = size;
        while remaining > 0 {
            if !should_continue() {
                return Ok(false);
            }
            let chunk = remaining.min(BLOCK as u64) as usize;
            if !compare(left_file, right_file, chunk)? {
                return Ok(false);
            }
            remaining -= chunk as u64;
        }
        Ok(left_file.read(&mut [0])? == 0 && right_file.read(&mut [0])? == 0)
    })
}

fn with_small_io_buffer<T>(size: usize, f: impl FnOnce(&mut Vec<u8>) -> T) -> T {
    SMALL_IO_BUFFER.with(|cell| {
        let mut buf = cell.borrow_mut();
        if buf.len() < size {
            buf.resize(size, 0);
        }
        f(&mut buf)
    })
}

fn with_large_io_buffer<T>(size: usize, f: impl FnOnce(&mut Vec<u8>) -> T) -> T {
    LARGE_IO_BUFFER.with(|cell| {
        let mut buf = cell.borrow_mut();
        if buf.len() < size {
            buf.resize(size, 0);
        }
        f(&mut buf)
    })
}

/// Recalculate the recommendation and risk after removing confirmed deletions.
pub fn group_from_verified_files(
    id: u64,
    size: u64,
    files: Vec<DuplicateFileEntry>,
) -> DuplicateGroup {
    debug_assert!(files.len() >= 2);
    let recommended_keep_index = recommend_keep_index(&files);
    let total_waste = size.saturating_mul((files.len() as u64).saturating_sub(1));
    let safety = safety_decision_for_group(&files);
    let risk = match safety.class {
        DuplicateSafetyClass::NeverAutoDelete => RiskLevel::High,
        DuplicateSafetyClass::ManualReview => RiskLevel::Medium,
        DuplicateSafetyClass::CautiousAuto => RiskLevel::Medium,
        DuplicateSafetyClass::SafeAuto => RiskLevel::Low,
    };
    DuplicateGroup {
        id,
        size,
        files,
        total_waste,
        risk,
        safety,
        recommended_keep_index,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dirotter_core::NodeStore;

    #[test]
    fn duplicate_by_size_collects_candidates() {
        let mut store = NodeStore::default();
        let root = store.add_node(None, "r".into(), "/r".into(), NodeKind::Dir, 0);
        store.add_node(Some(root), "a".into(), "/r/a".into(), NodeKind::File, 7);
        store.add_node(Some(root), "b".into(), "/r/b".into(), NodeKind::File, 7);
        let candidates = collect_size_candidates(&store);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].size, 7);
        assert_eq!(candidates[0].paths.len(), 2);
    }

    #[test]
    fn duplicate_detection_with_real_files_returns_product_groups() {
        let fixture = dirotter_testkit::FixtureTree::duplicate_file_set().expect("fixture");
        let mut store = NodeStore::default();
        let root = store.add_node(
            None,
            "r".into(),
            fixture.root.display().to_string(),
            NodeKind::Dir,
            0,
        );

        for entry in std::fs::read_dir(fixture.root.join("set")).expect("readdir") {
            let entry = entry.expect("entry");
            let meta = entry.metadata().expect("meta");
            if meta.is_file() {
                store.add_node(
                    Some(root),
                    entry.file_name().to_string_lossy().to_string(),
                    entry.path().display().to_string(),
                    NodeKind::File,
                    meta.len(),
                );
            }
        }

        let full = DupConfig {
            min_candidate_size: 1,
            min_candidate_total_waste: 1,
            ..DupConfig::default()
        };
        assert!(detect_duplicates(&store, DupConfig::default()).is_empty());
        let groups = detect_duplicates(&store, full);
        assert_eq!(groups.len(), 2);
        assert!(groups.iter().all(|group| group.files.len() >= 2));
        assert!(groups.iter().all(|group| group.total_waste >= group.size));
    }

    #[test]
    fn multistage_review_counts_each_candidate_once_and_only_keeps_exact_copies() {
        let fixture = dirotter_testkit::FixtureTree::sample().expect("fixture");
        let size = 2 * 1024 * 1024;
        let paths: Vec<_> = (0..5)
            .map(|i| {
                let path = fixture.root.join(format!("candidate-{i}"));
                let mut data = vec![0; size];
                match i {
                    2 => data[size / 4] = 1, // Same samples, different full hash.
                    3 => data[0] = 1,        // No sample match.
                    4 => data.truncate(10),  // Snapshot is stale.
                    _ => {}
                }
                std::fs::write(&path, data).unwrap();
                path.display().to_string()
            })
            .collect();
        let processed = AtomicUsize::new(0);
        let groups = resolve_candidate_group(
            DuplicateSizeCandidate {
                size: size as u64,
                paths,
            },
            DupConfig::default(),
            duplicate_hash_pool(),
            &|| true,
            &processed,
        );
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].files.len(), 2);
        assert_eq!(processed.load(Ordering::Relaxed), 5);
    }

    #[test]
    fn prebuilt_candidates_ignore_aliases_and_keep_the_recommended_file_after_sort() {
        let fixture = dirotter_testkit::FixtureTree::sample().expect("fixture");
        let first = fixture.root.join("z");
        let alias = fixture.root.join("link");
        let copy = fixture.root.join("a-much-longer-copy");
        std::fs::write(&first, b"abc").unwrap();
        std::fs::hard_link(&first, &alias).unwrap();
        std::fs::copy(&first, &copy).unwrap();
        let candidate = DuplicateSizeCandidate {
            size: 3,
            paths: [&first, &alias, &copy]
                .map(|p| p.display().to_string())
                .into(),
        };
        let groups =
            resolve_duplicates_with_progress(vec![candidate], DupConfig::default(), |_| {});
        assert_eq!(groups.len(), 1);
        let group = &groups[0];
        assert_eq!(group.files.len(), 2);
        assert_eq!(group.total_waste, 3);
        assert_eq!(
            group.recommended_keep_index,
            recommend_keep_index(&group.files)
        );
    }

    #[test]
    fn inaccessible_or_resized_candidates_cannot_match_readable_files() {
        let fixture = dirotter_testkit::FixtureTree::sample().expect("fixture");
        let missing = fixture.root.join("missing").display().to_string();
        let copy = fixture.root.join("copy");
        let resized = fixture.root.join("resized");
        std::fs::write(&copy, &missing).unwrap();
        std::fs::write(&resized, b"other").unwrap();
        let candidate = DuplicateSizeCandidate {
            size: missing.len() as u64,
            paths: vec![
                missing,
                copy.display().to_string(),
                resized.display().to_string(),
                fixture.root.join("also-resized").display().to_string(),
            ],
        };
        std::fs::write(&candidate.paths[3], b"other").unwrap();
        assert!(
            resolve_duplicates_with_progress(vec![candidate], DupConfig::default(), |_| {})
                .is_empty()
        );
    }

    #[test]
    fn a_single_download_does_not_make_an_unrelated_archive_safe_to_auto_select() {
        let files = [
            build_file_entry(r"D:\Downloads\backup.zip", 10),
            build_file_entry(r"D:\private\backup.zip", 10),
        ];
        assert_eq!(
            safety_decision_for_group(&files).class,
            DuplicateSafetyClass::ManualReview
        );
    }

    #[test]
    fn fast_review_includes_personal_files_without_expanding_auto_selection() {
        let personal = [r"D:\Photos\sunset.jpg", r"D:\Archive\sunset.jpg"];
        let protected = [
            r"D:\App\Tool.exe",
            r"C:\WINDOWS\package.zip",
            r"D:\Program Files\Tool\assets.png",
            r"D:\Project\node_modules\tool\readme.md",
            "D:/env/site-packages/library/docs.pdf",
        ];
        let cfg = DupConfig {
            quick_actionable_only: true,
            min_candidate_size: 256 * 1024,
            min_candidate_total_waste: 1,
            ..Default::default()
        };
        let candidates = collect_review_candidates_from_files(
            personal
                .into_iter()
                .chain(protected)
                .map(|path| (256 * 1024, Arc::from(path))),
            cfg,
        );
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].paths, personal);
        let files = personal.map(|path| build_file_entry(path, 256 * 1024));
        assert!(!safety_decision_for_group(&files).auto_select_allowed);
    }

    #[test]
    fn concurrent_candidates_report_in_order_across_batches() {
        let fixture = dirotter_testkit::FixtureTree::sample().unwrap();
        let candidates = (1..=67)
            .map(|size| {
                let paths = (0..2)
                    .map(|copy| {
                        let path = fixture.root.join(format!("pair-{size}-{copy}"));
                        let value = if size % 2 == 0 { copy } else { 0 };
                        std::fs::write(&path, vec![value; size]).unwrap();
                        path.display().to_string()
                    })
                    .collect();
                DuplicateSizeCandidate {
                    size: size as u64,
                    paths,
                }
            })
            .collect();
        let mut seen = 0;
        let groups =
            resolve_duplicates_with_progress(candidates, DupConfig::default(), |progress| {
                seen += 1;
                assert_eq!(progress.candidate_groups_processed, seen);
                assert_eq!(
                    progress.latest_reclaimable_bytes_found,
                    if seen % 2 == 1 { seen as u64 } else { 0 }
                );
            });
        assert_eq!(seen, 67);
        assert_eq!(groups.len(), 34);
        assert!(groups.iter().all(|g| g.size == 2 * g.id - 1));
    }

    #[test]
    fn cancelling_drops_partial_results() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let fixture = dirotter_testkit::FixtureTree::duplicate_file_set().unwrap();
        let candidates: Vec<_> = [("a", 512 * 1024), ("b", 128 * 1024)]
            .into_iter()
            .map(|(name, size)| DuplicateSizeCandidate {
                size,
                paths: (1..=2)
                    .map(|i| {
                        fixture
                            .root
                            .join(format!("set/{name}-{i}.bin"))
                            .display()
                            .to_string()
                    })
                    .collect(),
            })
            .collect();
        let running = AtomicBool::new(true);
        let groups = resolve_duplicates_while(
            candidates,
            DupConfig::default(),
            || running.load(Ordering::Relaxed),
            |progress| {
                assert_eq!(progress.groups_found, 1);
                running.store(false, Ordering::Relaxed);
            },
        );
        assert!(!running.load(Ordering::Relaxed));
        assert!(groups.is_empty());
    }

    #[test]
    fn sampling_does_not_replace_exact_comparison_for_large_files() {
        let fixture = dirotter_testkit::FixtureTree::sample().unwrap();
        let mut payload = vec![0_u8; 2 * 1024 * 1024];
        let mut paths = Vec::new();
        for i in 0..3 {
            let path = fixture.root.join(format!("file-{i}.bin"));
            if i == 2 {
                // Outside the head, middle and tail samples.
                payload[512 * 1024] = 1;
            }
            std::fs::write(&path, &payload).unwrap();
            paths.push(path.display().to_string());
        }
        for (indices, expected) in [(vec![0, 1, 2], 1), (vec![0, 2], 0), (vec![0, 1], 1)] {
            let candidate = DuplicateSizeCandidate {
                size: payload.len() as u64,
                paths: indices
                    .into_iter()
                    .map(|i: usize| paths[i].clone())
                    .collect(),
            };
            let groups =
                resolve_duplicates_with_progress(vec![candidate], DupConfig::default(), |_| {});
            assert_eq!(groups.len(), expected);
            assert!(groups.iter().all(|group| group.files.len() == 2));
        }
    }

    #[test]
    fn recommendation_prefers_documents_over_temp() {
        let documents = DuplicateFileEntry {
            path: "c:\\Users\\alice\\Documents\\report.docx".into(),
            size: 42,
            modified_unix_secs: Some(1_700_000_000),
            location: DuplicateLocation::Documents,
            hidden: false,
            system: false,
            keep_score: 0,
        };
        let temp = DuplicateFileEntry {
            path: "c:\\Users\\alice\\AppData\\Local\\Temp\\report.docx".into(),
            size: 42,
            modified_unix_secs: Some(1_700_000_100),
            location: DuplicateLocation::Temp,
            hidden: false,
            system: false,
            keep_score: 0,
        };
        let mut files = vec![documents, temp];
        for file in &mut files {
            file.keep_score = keep_score(file);
        }

        assert_eq!(recommend_keep_index(&files), 0);
    }

    #[test]
    fn pairwise_compare_detects_non_identical_files_without_hashing_groups() {
        let fixture = dirotter_testkit::FixtureTree::sample().expect("fixture");
        let left = fixture.root.join("left.bin");
        let right = fixture.root.join("right.bin");
        std::fs::write(&left, vec![1u8; 256 * 1024]).expect("write left");
        let mut right_bytes = vec![1u8; 256 * 1024];
        right_bytes[4096] = 7;
        std::fs::write(&right, right_bytes).expect("write right");

        assert!(
            !files_are_identical(
                &mut File::open(&left).unwrap(),
                &mut File::open(&right).unwrap(),
                256 * 1024,
                &|| true
            )
            .expect("compare files"),
            "different files should not compare as identical"
        );
    }

    #[test]
    fn size_candidates_collapse_same_identity_hardlinks() {
        let fixture = dirotter_testkit::FixtureTree::sample().expect("fixture");
        let left = fixture.root.join("left.txt");
        let right = fixture.root.join("right.txt");
        std::fs::write(&left, b"same-data").expect("write left");
        std::fs::hard_link(&left, &right).expect("hard link");

        let mut store = NodeStore::default();
        let root = store.add_node(
            None,
            "r".into(),
            fixture.root.display().to_string(),
            NodeKind::Dir,
            0,
        );
        store.add_node(
            Some(root),
            "left.txt".into(),
            left.display().to_string(),
            NodeKind::File,
            9,
        );
        store.add_node(
            Some(root),
            "right.txt".into(),
            right.display().to_string(),
            NodeKind::File,
            9,
        );

        let candidates = collect_size_candidates(&store);
        assert!(
            candidates.is_empty(),
            "hardlinks to the same file should be collapsed before duplicate hashing"
        );
    }
}
