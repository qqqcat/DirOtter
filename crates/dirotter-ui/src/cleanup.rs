use crate::{
    SelectedTarget, MAX_BLOCKED_ITEMS_PER_CATEGORY, MAX_CACHE_CLEANUP_ITEMS,
    MAX_CLEANUP_ITEMS_PER_CATEGORY, MAX_CLEANUP_TOTAL_ITEMS, MIN_CACHE_DIR_BYTES,
    MIN_CLEANUP_BYTES,
};
use dirotter_actions::{is_internal_cleanup_name, ExecutionMode};
use dirotter_core::{NodeKind, NodeStore, RiskLevel};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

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
    if is_system_path(&lower) {
        return CleanupCategory::System;
    }
    if is_cache_path(&lower, kind) {
        return CleanupCategory::Cache;
    }
    if lower.contains("\\downloads\\") || lower.ends_with("\\downloads") {
        return CleanupCategory::Downloads;
    }
    let extension = PathBuf::from(path)
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| format!(".{}", ext.to_ascii_lowercase()))
        .unwrap_or_default();
    if matches!(
        extension.as_str(),
        ".mp4" | ".mkv" | ".avi" | ".mov" | ".wmv" | ".flv" | ".webm"
    ) {
        return CleanupCategory::Video;
    }
    if matches!(extension.as_str(), ".zip" | ".rar" | ".7z" | ".tar" | ".gz") {
        return CleanupCategory::Archive;
    }
    if matches!(extension.as_str(), ".exe" | ".msi" | ".pkg" | ".dmg") {
        return CleanupCategory::Installer;
    }
    if matches!(
        extension.as_str(),
        ".jpg" | ".jpeg" | ".png" | ".gif" | ".bmp" | ".webp" | ".heic"
    ) {
        return CleanupCategory::Image;
    }
    CleanupCategory::Other
}

pub(crate) fn cleanup_risk_for_path(path: &str, category: CleanupCategory) -> RiskLevel {
    let lower = cleanup_rule_path(path);
    if is_system_path(&lower)
        || lower.ends_with("\\hiberfil.sys")
        || lower.ends_with("\\pagefile.sys")
        || lower.ends_with("\\swapfile.sys")
    {
        RiskLevel::High
    } else if lower.split('\\').any(|part| matches!(part, "temp" | "tmp")) {
        // Temp often contains active installers, build tools, and user projects.
        RiskLevel::Medium
    } else if category == CleanupCategory::Cache {
        // A project or backup can also contain folders named Cache.
        if lower.contains("\\appdata\\local\\")
            || lower.contains("\\appdata\\locallow\\")
            || lower.contains("\\appdata\\roaming\\")
            || lower.ends_with("\\__pycache__")
            || lower.contains("\\__pycache__\\")
        {
            RiskLevel::Low
        } else {
            RiskLevel::Medium
        }
    } else if lower.contains("\\appdata\\") {
        RiskLevel::Medium
    } else {
        RiskLevel::Low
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
            let path = store.node_path(node);
            node.kind == NodeKind::Dir
                && node.size_subtree.max(node.size_self) >= MIN_CACHE_DIR_BYTES
                && cleanup_category_for_path(path, node.kind) == CleanupCategory::Cache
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
        if size_bytes < MIN_CACHE_DIR_BYTES {
            continue;
        }
        cache_scope_paths.insert(node_path);
        let risk = cleanup_risk_for_path(node_path, CleanupCategory::Cache);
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

        let category = cleanup_category_for_path(node_path, node.kind);
        if category == CleanupCategory::System && is_internal_path(&cleanup_rule_path(node_path)) {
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
        if risk != RiskLevel::High && score < 1.0 {
            continue;
        }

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
    let category = cleanup_category_for_path(path, kind);
    let risk = cleanup_risk_for_path(path, category);
    category == CleanupCategory::Cache && risk == RiskLevel::Low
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

fn rank_cleanup_candidate(candidate: &CleanupCandidate) -> (i64, i64) {
    let score_key = (candidate.cleanup_score * 10.0).round() as i64;
    (score_key, candidate.target.size_bytes as i64)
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
        let safe = r"C:\Users\A\AppData\Roaming\douyin\Cache";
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
            r"C:\projects\Temp",
            r"C:\projects\tmp",
            r"C:\projects\.cache",
        ];
        let templates = r"C:\Users\A\AppData\Local\Templates";
        for path in protected
            .into_iter()
            .chain(ambiguous)
            .chain([templates, safe])
        {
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
        assert_eq!(analysis.quick_clean_bytes, MIN_CACHE_DIR_BYTES);
        assert!(analysis
            .items
            .iter()
            .any(|item| item.target.path.as_ref() == safe && item.risk == RiskLevel::Low));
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
}
