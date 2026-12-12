use crate::{
    SelectedTarget, MAX_BLOCKED_ITEMS_PER_CATEGORY, MAX_CACHE_CLEANUP_ITEMS,
    MAX_CLEANUP_ITEMS_PER_CATEGORY, MAX_CLEANUP_TOTAL_ITEMS, MIN_CACHE_DIR_BYTES,
    MIN_CLEANUP_BYTES,
};
use dirotter_actions::{is_internal_cleanup_name, ExecutionMode};
use dirotter_core::{NodeKind, NodeStore, RiskLevel};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum CleanupCategory {
    Cache,
    Downloads,
    Video,
    Archive,
    Installer,
    Image,
    System,
    Other,
}

#[derive(Clone)]
pub(crate) struct CleanupCandidate {
    pub(crate) target: SelectedTarget,
    pub(crate) category: CleanupCategory,
    pub(crate) risk: RiskLevel,
    pub(crate) cleanup_score: f32,
    pub(crate) unused_days: Option<u64>,
}

#[derive(Clone)]
pub(crate) struct CleanupCategorySummary {
    pub(crate) category: CleanupCategory,
    pub(crate) total_bytes: u64,
    pub(crate) reclaimable_bytes: u64,
    pub(crate) blocked_bytes: u64,
    pub(crate) item_count: usize,
}

#[derive(Clone, Default)]
pub(crate) struct CleanupAnalysis {
    pub(crate) reclaimable_bytes: u64,
    pub(crate) quick_clean_bytes: u64,
    pub(crate) categories: Vec<CleanupCategorySummary>,
    pub(crate) items: Vec<CleanupCandidate>,
}

fn cleanup_rule_path(path: &str) -> String {
    let mut lower = path.to_ascii_lowercase();
    if lower.contains('/') && lower.contains(':') {
        lower = lower.replace('/', "\\");
    }
    lower
}

pub(crate) fn cleanup_category_for_path(path: &str, kind: NodeKind) -> CleanupCategory {
    let lower = cleanup_rule_path(path);
    category_for_normalized_path(&lower, kind)
}

// An executable is normally part of an application. Only standalone downloads
// with a setup marker in the filename are eligible for manual review.
fn standalone_setup(lower: &str) -> bool {
    let Some((dir, name)) = lower.rsplit_once('\\') else {
        return false;
    };
    if !matches!(
        dir.rsplit('\\').next(),
        Some("downloads" | "desktop" | "installers" | "安装包")
    ) || is_system_path(lower)
        || dir
            .split('\\')
            .any(|part| matches!(part, "appdata" | "node_modules" | "bin" | "dist"))
    {
        return false;
    }
    let stem = name.trim_end_matches(".exe");
    !stem.contains("uninstall")
        && stem
            .split(['-', '_', '.', ' '])
            .any(|word| word.ends_with("setup") || word.ends_with("installer"))
}

fn category_for_normalized_path(lower: &str, kind: NodeKind) -> CleanupCategory {
    if is_system_path(lower) {
        return CleanupCategory::System;
    }
    if is_cache_path(lower, kind) {
        return CleanupCategory::Cache;
    }
    if lower.contains("\\downloads\\") || lower.ends_with("\\downloads") {
        return CleanupCategory::Downloads;
    }
    let extension = lower.rsplit_once('.').map_or("", |(_, ext)| ext);
    if matches!(
        extension,
        "mp4" | "mkv" | "avi" | "mov" | "wmv" | "flv" | "webm"
    ) {
        return CleanupCategory::Video;
    }
    if matches!(extension, "zip" | "rar" | "7z" | "tar" | "gz") {
        return CleanupCategory::Archive;
    }
    if kind == NodeKind::File
        && (matches!(
            extension,
            "msi" | "msix" | "msixbundle" | "appx" | "appxbundle" | "pkg" | "dmg"
        ) || (extension == "exe" && standalone_setup(lower)))
    {
        return CleanupCategory::Installer;
    }
    if matches!(extension, "jpg" | "jpeg" | "png" | "gif" | "webp" | "heic") {
        return CleanupCategory::Image;
    }
    CleanupCategory::Other
}

#[path = "cache_rules.rs"]
mod cache_rules;
use cache_rules::is_app_cache_name;
pub(crate) use cache_rules::{cache_label, known_cache_app, quick_cache_paths};

pub(crate) fn cleanup_risk_for_path(path: &str, category: CleanupCategory) -> RiskLevel {
    let lower = cleanup_rule_path(path);
    if is_system_path(&lower)
        || lower.ends_with("\\hiberfil.sys")
        || lower.ends_with("\\pagefile.sys")
        || lower.ends_with("\\swapfile.sys")
    {
        RiskLevel::High
    } else if category == CleanupCategory::Cache && known_cache_app(path).is_some() {
        RiskLevel::Low
    } else {
        RiskLevel::Medium
    }
}

fn covered_by_cache_scope(path: &str, cache_scopes: &HashSet<&str>) -> bool {
    if cache_scopes.is_empty() {
        return false;
    }
    cache_scopes.contains(path)
        || path
            .match_indices(['\\', '/'])
            .any(|(offset, _)| cache_scopes.contains(&path[..offset]))
}

pub(crate) fn build_cleanup_analysis(store: &NodeStore) -> CleanupAnalysis {
    let mut cache_dirs: Vec<&dirotter_core::Node> = store
        .nodes
        .iter()
        .filter(|node| {
            let size = node.size_subtree.max(node.size_self);
            node.kind == NodeKind::Dir
                && size > 0
                && (size >= MIN_CACHE_DIR_BYTES || is_app_cache_name(store.node_name(node)))
                && cleanup_category_for_path(store.node_path(node), node.kind)
                    == CleanupCategory::Cache
        })
        .collect();
    cache_dirs.sort_by(|a, b| {
        store
            .node_path(a)
            .len()
            .cmp(&store.node_path(b).len())
            .then_with(|| b.size_subtree.cmp(&a.size_subtree))
    });

    let mut cache_scope_paths = HashSet::new();
    let mut category_candidates: HashMap<CleanupCategory, Vec<CleanupCandidate>> = HashMap::new();

    for node in cache_dirs {
        let node_path = store.node_path(node);
        if covered_by_cache_scope(node_path, &cache_scope_paths) {
            continue;
        }

        // Session snapshots and staging live directly in Temp/cache directories.
        // The executor skips them, so they must not inflate the estimate.
        let excluded_bytes: u64 = store
            .children
            .get(&node.id)
            .into_iter()
            .flatten()
            .map(|id| &store.nodes[id.0])
            .filter(|child| is_internal_cleanup_name(store.node_name(child).as_ref()))
            .map(|child| child.size_subtree.max(child.size_self))
            .sum();
        let size_bytes = node
            .size_subtree
            .max(node.size_self)
            .saturating_sub(excluded_bytes);
        let risk = cleanup_risk_for_path(node_path, CleanupCategory::Cache);
        if size_bytes == 0 || (size_bytes < MIN_CACHE_DIR_BYTES && cache_label(node_path).is_none())
        {
            continue;
        }
        cache_scope_paths.insert(node_path);
        let target = SelectedTarget {
            node_id: Some(node.id),
            name: store
                .resolve_string_arc(node.name_id)
                .unwrap_or_else(|| std::sync::Arc::from("")),
            path: node.path.clone(),
            size_bytes,
            kind: node.kind,
            file_count: node.file_count,
            dir_count: node.dir_count,
        };
        let unused_days = None;
        push_ranked_cleanup_candidate(
            &mut category_candidates,
            CleanupCandidate {
                cleanup_score: cleanup_score(
                    target.size_bytes,
                    unused_days,
                    CleanupCategory::Cache,
                    risk,
                ),
                target,
                category: CleanupCategory::Cache,
                risk,
                unused_days,
            },
        );
    }

    for node in store
        .nodes
        .iter()
        .filter(|node| node.kind == NodeKind::File)
    {
        let node_path = store.node_path(node);
        if covered_by_cache_scope(node_path, &cache_scope_paths) {
            continue;
        }

        let lower = cleanup_rule_path(node_path);
        // Filter before grouping: changing the category alone would leak large
        // application binaries into Downloads, Cache or Other instead.
        if lower.ends_with(".exe") && !standalone_setup(&lower) {
            continue;
        }
        let category = category_for_normalized_path(&lower, node.kind);
        if category == CleanupCategory::System && is_internal_path(&lower) {
            continue;
        }
        if category == CleanupCategory::Other && node.size_self < MIN_CLEANUP_BYTES * 4 {
            continue;
        }
        if category != CleanupCategory::System && node.size_self < MIN_CLEANUP_BYTES {
            continue;
        }

        let risk = if category == CleanupCategory::System {
            RiskLevel::High
        } else {
            cleanup_risk_for_path(node_path, category)
        };
        let unused_days = None;
        let score = cleanup_score(node.size_self, unused_days, category, risk);

        push_ranked_cleanup_candidate(
            &mut category_candidates,
            CleanupCandidate {
                target: SelectedTarget {
                    node_id: Some(node.id),
                    name: store
                        .resolve_string_arc(node.name_id)
                        .unwrap_or_else(|| std::sync::Arc::from("")),
                    path: node.path.clone(),
                    size_bytes: node.size_self,
                    kind: node.kind,
                    file_count: node.file_count,
                    dir_count: node.dir_count,
                },
                category,
                risk,
                cleanup_score: score,
                unused_days,
            },
        );
    }

    let mut items: Vec<CleanupCandidate> = category_candidates.into_values().flatten().collect();
    items.sort_by(|a, b| {
        rank_cleanup_candidate(b)
            .cmp(&rank_cleanup_candidate(a))
            .then_with(|| cleanup_sort_priority(a.category).cmp(&cleanup_sort_priority(b.category)))
            .then_with(|| a.target.path.cmp(&b.target.path))
    });
    if items.len() > MAX_CLEANUP_TOTAL_ITEMS {
        items.truncate(MAX_CLEANUP_TOTAL_ITEMS);
    }

    let mut category_map: HashMap<CleanupCategory, CleanupCategorySummary> = HashMap::new();
    let mut reclaimable_bytes = 0u64;
    let mut quick_clean_bytes = 0u64;
    for item in &items {
        let summary = category_map
            .entry(item.category)
            .or_insert_with(|| CleanupCategorySummary {
                category: item.category,
                total_bytes: 0,
                reclaimable_bytes: 0,
                blocked_bytes: 0,
                item_count: 0,
            });
        summary.total_bytes = summary.total_bytes.saturating_add(item.target.size_bytes);
        summary.item_count += 1;
        if item.risk == RiskLevel::High {
            summary.blocked_bytes = summary.blocked_bytes.saturating_add(item.target.size_bytes);
        } else {
            summary.reclaimable_bytes = summary
                .reclaimable_bytes
                .saturating_add(item.target.size_bytes);
            reclaimable_bytes = reclaimable_bytes.saturating_add(item.target.size_bytes);
            if item.category == CleanupCategory::Cache && item.risk == RiskLevel::Low {
                quick_clean_bytes = quick_clean_bytes.saturating_add(item.target.size_bytes);
            }
        }
    }

    let mut categories: Vec<_> = category_map.into_values().collect();
    categories.sort_by(|a, b| {
        b.reclaimable_bytes
            .cmp(&a.reclaimable_bytes)
            .then_with(|| b.total_bytes.cmp(&a.total_bytes))
            .then_with(|| cleanup_sort_priority(a.category).cmp(&cleanup_sort_priority(b.category)))
    });

    CleanupAnalysis {
        reclaimable_bytes,
        quick_clean_bytes,
        categories,
        items,
    }
}

pub(crate) fn cleanup_delete_mode_for_category(category: CleanupCategory) -> ExecutionMode {
    if category == CleanupCategory::Cache {
        ExecutionMode::FastPurge
    } else {
        ExecutionMode::RecycleBin
    }
}

pub(crate) fn can_fast_purge_path(path: &str, kind: NodeKind) -> bool {
    kind == NodeKind::Dir && known_cache_app(path).is_some()
}

fn cleanup_sort_priority(category: CleanupCategory) -> usize {
    match category {
        CleanupCategory::Cache => 0,
        CleanupCategory::Downloads => 1,
        CleanupCategory::Installer => 2,
        CleanupCategory::Archive => 3,
        CleanupCategory::Video => 4,
        CleanupCategory::Image => 5,
        CleanupCategory::Other => 6,
        CleanupCategory::System => 7,
    }
}

fn is_system_path(lower_path: &str) -> bool {
    lower_path.contains(":\\windows\\")
        || lower_path.ends_with(":\\windows")
        || lower_path.contains("\\program files")
        || lower_path.contains("\\programdata")
        || lower_path.contains("\\system volume information")
        || lower_path.contains("\\$recycle.bin")
        || is_internal_path(lower_path)
}

fn is_internal_path(lower_path: &str) -> bool {
    lower_path.contains("dirotter-")
        && lower_path
            .split(['\\', '/'])
            .any(|part| is_internal_cleanup_name(part.as_ref()))
}

fn is_cache_path(lower_path: &str, kind: NodeKind) -> bool {
    // A scan may start inside Temp. Its ordinary descendants are not cache roots.
    let directory = match kind {
        NodeKind::Dir => lower_path.trim_end_matches('\\'),
        NodeKind::File => match lower_path.rsplit_once('\\') {
            Some((parent, _)) => parent,
            None => return false,
        },
    };
    match directory.rsplit('\\').next() {
        Some(
            "cache2" | "_cacache" | "build-cache-1" | "dawncache" | "dawngraphitecache"
            | "dawnwebgpucache" | "graphitedawncache" | "grshadercache",
        ) => kind == NodeKind::Dir && cache_label(directory).is_some(),
        Some("temp" | "tmp") => kind == NodeKind::Dir,
        Some(
            "cache" | ".cache" | "localcache" | "inetcache" | "__pycache__" | "gpucache"
            | "shadercache" | "code cache" | "cached data",
        ) => true,
        _ => false,
    }
}

fn cleanup_score(
    size_bytes: u64,
    unused_days: Option<u64>,
    category: CleanupCategory,
    risk: RiskLevel,
) -> f32 {
    if risk == RiskLevel::High {
        return -100.0;
    }
    let size_gb = size_bytes as f32 / 1024.0 / 1024.0 / 1024.0;
    let mut score = size_gb * 0.7 + unused_days.unwrap_or(0) as f32 * 0.3;
    match category {
        CleanupCategory::Cache => score += 0.5,
        CleanupCategory::Installer => score += 0.3,
        CleanupCategory::System => score -= 100.0,
        _ => {}
    }
    score
}

fn cleanup_candidate_limit(risk: RiskLevel) -> usize {
    if risk == RiskLevel::High {
        MAX_BLOCKED_ITEMS_PER_CATEGORY
    } else {
        MAX_CLEANUP_ITEMS_PER_CATEGORY
    }
}

fn rank_cleanup_candidate(candidate: &CleanupCandidate) -> (bool, i64, u64) {
    let score_key = (candidate.cleanup_score * 10.0).round() as i64;
    (
        candidate.risk == RiskLevel::Low,
        score_key,
        candidate.target.size_bytes,
    )
}

fn push_ranked_cleanup_candidate(
    category_candidates: &mut HashMap<CleanupCategory, Vec<CleanupCandidate>>,
    candidate: CleanupCandidate,
) {
    let limit = cleanup_candidate_limit(candidate.risk);
    let limit = if candidate.category == CleanupCategory::Cache && candidate.risk != RiskLevel::High
    {
        MAX_CACHE_CLEANUP_ITEMS
    } else {
        limit
    };
    let bucket = category_candidates.entry(candidate.category).or_default();
    bucket.push(candidate);
    bucket.sort_by(|a, b| {
        rank_cleanup_candidate(b)
            .cmp(&rank_cleanup_candidate(a))
            .then_with(|| a.target.path.cmp(&b.target.path))
    });
    if bucket.len() > limit {
        bucket.truncate(limit);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scanning_inside_temp_does_not_recommend_the_scan_root_or_internal_snapshots() {
        let mut store = NodeStore::default();
        let path = r"C:\Users\A\AppData\Local\Temp\project";
        let root = store.add_node(None, "project".into(), path.into(), NodeKind::Dir, 0);
        for name in ["source", "dirotter-session-123", ".dirotter-staging"] {
            let directory = format!(r"{path}\{name}");
            let dir = store.add_node(Some(root), name.into(), directory.clone(), NodeKind::Dir, 0);
            store.add_node(
                Some(dir),
                "file.bin".into(),
                format!(r"{directory}\file.bin"),
                NodeKind::File,
                2 * 1024 * 1024 * 1024,
            );
        }
        let analysis = build_cleanup_analysis(&store);
        assert_eq!(analysis.quick_clean_bytes, 0);
        assert_eq!(analysis.items.len(), 1);
        assert_eq!(analysis.items[0].risk, RiskLevel::Medium);
        assert_eq!(analysis.items[0].target.kind, NodeKind::File);
    }

    #[test]
    fn temp_estimate_excludes_session_and_staging_bytes() {
        let mut store = NodeStore::default();
        let path = r"C:\Users\A\AppData\Local\Temp";
        let root = store.add_node(None, "Temp".into(), path.into(), NodeKind::Dir, 0);
        for name in ["data", "dirotter-session-123", ".dirotter-staging"] {
            store.add_node(
                Some(root),
                name.into(),
                format!(r"{path}\{name}"),
                NodeKind::Dir,
                MIN_CACHE_DIR_BYTES,
            );
        }
        let analysis = build_cleanup_analysis(&store);
        assert_eq!(analysis.reclaimable_bytes, MIN_CACHE_DIR_BYTES);
        assert_eq!(analysis.quick_clean_bytes, 0);
    }

    #[test]
    fn quick_cleanup_excludes_system_and_ambiguous_cache_directories() {
        let mut store = NodeStore::default();
        let root = store.add_node(None, "C:".into(), r"C:\".into(), NodeKind::Dir, 0);
        let protected = [
            r"C:\Windows\WinSxS\Temp",
            r"C:\Windows\assembly\temp",
            r"C:/Windows/System32/Cache",
            r"C:\ProgramData\vendor\Cache",
            r"C:\Program Files\vendor\Temp",
            r"C:\$Recycle.Bin\Cache",
        ];
        let ambiguous = [
            r"C:\Users\A\AppData\Local\Temp",
            r"C:\Users\A\AppData\Local\unknown\Cache",
            r"C:\Users\A\AppData\Roaming\douyin\Cache",
            r"C:\projects\Temp",
            r"C:\projects\tmp",
            r"C:\projects\.cache",
        ];
        let templates = r"C:\Users\A\AppData\Local\Templates";
        for path in protected.into_iter().chain(ambiguous).chain([templates]) {
            let dir = store.add_node(Some(root), "dir".into(), path.into(), NodeKind::Dir, 0);
            store.add_node(
                Some(dir),
                "data".into(),
                format!(r"{path}\data"),
                NodeKind::File,
                MIN_CACHE_DIR_BYTES,
            );
        }

        let analysis = build_cleanup_analysis(&store);
        assert_eq!(analysis.quick_clean_bytes, 0);
        for path in protected {
            assert!(
                analysis.items.iter().any(|item| {
                    item.target.path.starts_with(path)
                        && item.category == CleanupCategory::System
                        && item.risk == RiskLevel::High
                }),
                "{path}"
            );
        }
        for path in ambiguous {
            assert!(
                analysis.items.iter().any(|item| {
                    item.target.path.as_ref() == path
                        && item.category == CleanupCategory::Cache
                        && item.risk == RiskLevel::Medium
                }),
                "{path}"
            );
        }
        assert!(!analysis
            .items
            .iter()
            .any(|item| item.target.path.starts_with(templates)));
    }

    #[test]
    fn installed_programs_are_absent_from_all_cleanup_categories() {
        let mut store = NodeStore::default();
        for path in [
            r"D:\JobAssistant\node_modules\electron\dist\electron.exe",
            r"D:\Telegram Desktop\Telegram.exe",
            r"D:\Douyin\5.6.1\douyin.exe",
            r"D:\Downloads\portable.EXE",
            r"D:\Downloads\portable\setup.exe",
            r"D:\Downloads\Uninstaller.exe",
            r"D:\Apps\Tool\Setup.exe",
            r"D:\Apps\Tool\unins000.exe",
            r"D:\Apps\Tool\Cache\helper.exe",
            r"D:\node_modules\example\installers\setup.exe",
            r"C:\Program Files\App\Installer.exe",
            r"C:\Users\A\AppData\Local\Downloads\Setup.exe",
        ] {
            store.add_node(
                None,
                path.rsplit('\\').next().unwrap().into(),
                path.into(),
                NodeKind::File,
                MIN_CLEANUP_BYTES * 8,
            );
        }
        let analysis = build_cleanup_analysis(&store);
        assert!(
            analysis.items.is_empty(),
            "{:?}",
            analysis
                .items
                .iter()
                .map(|i| &i.target.path)
                .collect::<Vec<_>>()
        );
        assert_eq!(analysis.reclaimable_bytes, 0);
    }

    #[test]
    fn standalone_installers_remain_manual_review_only() {
        let mut store = NodeStore::default();
        for path in [
            r"C:\Downloads\setup.exe",
            r"C:/Users/A/Desktop/VSCodeUserSetup-x64-1.99.0.EXE",
            r"D:\Installers\App-Installer.exe",
            r"D:\Bundles\app.msi",
            r"D:\Bundles\app.msix",
        ] {
            store.add_node(
                None,
                "item".into(),
                path.into(),
                NodeKind::File,
                MIN_CLEANUP_BYTES,
            );
        }
        let analysis = build_cleanup_analysis(&store);
        assert_eq!(analysis.items.len(), 5);
        assert_eq!(
            analysis
                .items
                .iter()
                .filter(|i| i.category == CleanupCategory::Installer)
                .count(),
            4
        );
        assert!(analysis.items.iter().all(|i| i.risk == RiskLevel::Medium));
        assert_eq!(analysis.quick_clean_bytes, 0);
    }

    #[test]
    fn personal_files_meeting_size_thresholds_are_review_only_even_with_low_scores() {
        let mut store = NodeStore::default();
        for (path, multiple) in [
            (r"C:\Downloads\setup.exe", 1),
            (r"C:\Pictures\family.jpg", 1),
            (r"C:\Documents\archive.zip", 1),
            (r"C:\Desktop\recording.mkv", 1),
            (r"C:\Desktop\installer.msi", 1),
            (r"C:\Documents\design.psd", 4),
            (r"C:\projects\cache\notes.bin", 1),
        ] {
            store.add_node(
                None,
                "file".into(),
                path.into(),
                NodeKind::File,
                multiple * MIN_CLEANUP_BYTES,
            );
        }
        let analysis = build_cleanup_analysis(&store);
        assert_eq!(analysis.items.len(), 7);
        assert_eq!(analysis.quick_clean_bytes, 0);
        assert!(analysis
            .items
            .iter()
            .all(|item| item.risk == RiskLevel::Medium));
    }

    #[cfg(windows)]
    #[test]
    fn only_exact_app_cache_leaves_under_current_profile_are_automatic() {
        let local = std::env::var("LOCALAPPDATA").unwrap();
        let roaming = std::env::var("APPDATA").unwrap();
        let profile = format!(r"{local}\Google\Chrome\User Data\Default");
        for (path, name) in [
            (format!(r"{profile}\Cache"), "Google Chrome"),
            (
                format!(r"{local}\Microsoft\Edge\User Data\Profile 12\Code Cache"),
                "Microsoft Edge",
            ),
            (format!(r"{roaming}\Code\GPUCache"), "Visual Studio Code"),
            (format!(r"{roaming}\douyin\Code Cache"), "Douyin"),
        ] {
            assert_eq!(known_cache_app(&path), Some(name));
            assert!(can_fast_purge_path(&path, NodeKind::Dir));
            assert!(!can_fast_purge_path(&path, NodeKind::File));
        }
        for path in [
            profile.clone(),
            format!(r"{profile}\Cache\notes.pdf"),
            format!(r"{profile}\Service Worker\Cache"),
            format!(r"{local}\Google\Chrome\User Data\Profile backup\Cache"),
            format!(r"{local}\backup\Google\Chrome\User Data\Default\Cache"),
            format!(r"{local}\unknown\Cache"),
            format!(r"{roaming}\Code\User\Cache"),
            format!(r"{roaming}\Code\CachedData"),
            format!(r"{roaming}\douyin\Cache"),
        ] {
            assert_eq!(known_cache_app(&path), None, "{path}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn small_known_caches_survive_ranking_without_promoting_their_parent() {
        let local = std::env::var("LOCALAPPDATA").unwrap();
        let profile = format!(r"{local}\Google\Chrome\User Data\Default");
        let mut store = NodeStore::default();
        let root = store.add_node(None, "Default".into(), profile.clone(), NodeKind::Dir, 0);
        for leaf in ["Cache", "Code Cache", "GPUCache"] {
            store.add_node(
                Some(root),
                leaf.into(),
                format!(r"{profile}\{leaf}"),
                NodeKind::Dir,
                1024,
            );
        }
        for i in 0..MAX_CACHE_CLEANUP_ITEMS {
            store.add_node(
                None,
                "Cache".into(),
                format!(r"C:\projects\{i}\Cache"),
                NodeKind::Dir,
                MIN_CACHE_DIR_BYTES,
            );
        }
        let analysis = build_cleanup_analysis(&store);
        assert_eq!(analysis.quick_clean_bytes, 3 * 1024);
        assert_eq!(analysis.items.len(), MAX_CACHE_CLEANUP_ITEMS);
        assert!(analysis
            .items
            .iter()
            .all(|item| item.target.node_id != Some(root)));
    }
}
