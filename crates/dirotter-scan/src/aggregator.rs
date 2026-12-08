use crate::walker::EntryEvent;
use crate::{
    BatchEntry, FullSnapshotView, LiveSnapshotView, RankedPath, SelectionState, SnapshotView,
};
use dirotter_core::{
    Node, NodeId, NodeKind, NodeStore, ScanErrorRecord, ScanSummary, SnapshotDelta,
};
use std::cmp::Reverse;
use std::collections::HashMap;
use std::sync::Arc;

#[derive(Debug, Clone)]
pub struct Aggregator {
    store: NodeStore,
    pub summary: ScanSummary,
    pub errors: Vec<ScanErrorRecord>,
    changed_since_snapshot: Vec<NodeId>,
    pending_by_parent: HashMap<Arc<str>, Vec<EntryEvent>>,
}

impl Aggregator {
    pub fn new(root_name: String, root_path: String) -> Self {
        let mut store = NodeStore::default();
        let _ = store.append_scanned_node(None, &root_name, root_path.into(), NodeKind::Dir, 0);
        Self {
            store,
            summary: ScanSummary::default(),
            errors: Vec::new(),
            changed_since_snapshot: Vec::new(),
            pending_by_parent: HashMap::new(),
        }
    }

    pub fn on_error(&mut self, error: ScanErrorRecord) {
        self.summary.error_count += 1;
        self.errors.push(error);
    }

    pub fn on_entry(&mut self, event: EntryEvent) -> Vec<BatchEntry> {
        let Some(&parent) = self.store.path_index.get(event.parent_path.as_ref()) else {
            if !self.store.path_index.contains_key(event.path.as_ref()) {
                self.pending_by_parent
                    .entry(Arc::clone(&event.parent_path))
                    .or_default()
                    .push(event);
            }
            return Vec::new();
        };

        let mut emitted = Vec::new();
        let mut queue = Vec::new();
        let mut next = Some((event, parent));
        while let Some((event, parent)) = next {
            let kind = if event.is_dir {
                NodeKind::Dir
            } else {
                NodeKind::File
            };
            if let Some(node_id) = self.store.append_scanned_node(
                Some(parent),
                &event.name,
                Arc::clone(&event.path),
                kind,
                event.size,
            ) {
                if event.is_dir {
                    self.summary.scanned_dirs += 1;
                } else {
                    self.summary.scanned_files += 1;
                    self.summary.bytes_observed += event.size;
                }
                self.changed_since_snapshot.push(node_id);
                if let Some(children) = self.pending_by_parent.remove(event.path.as_ref()) {
                    queue.extend(children.into_iter().map(|child| (child, node_id)));
                }
                emitted.push(BatchEntry {
                    path: event.path,
                    is_dir: event.is_dir,
                    size: event.size,
                });
            }
            next = queue.pop();
        }

        emitted
    }

    fn snapshot_ranked_paths(
        &self,
        ranked: &[NodeId],
        score: impl Fn(&Node) -> u64,
    ) -> (Vec<NodeId>, Vec<RankedPath>) {
        const SNAPSHOT_RANK_LIMIT: usize = 10;
        let mut ids = ranked[..ranked.len().min(SNAPSHOT_RANK_LIMIT)].to_vec();
        if ids.len() < SNAPSHOT_RANK_LIMIT {
            // In this append-only store, a short cache contains every eligible node.
            // Preserve the general ranker's descending node IDs for ties in this case.
            ids.sort_unstable_by_key(|id| Reverse((score(&self.store.nodes[id.0]), id.0)));
        }
        let paths = ids
            .iter()
            .map(|id| {
                let node = &self.store.nodes[id.0];
                (Arc::clone(&node.path), score(node))
            })
            .collect();
        (ids, paths)
    }

    pub fn make_snapshot_data(&mut self, include_full_tree: bool) -> (SnapshotDelta, SnapshotView) {
        let (top_files_delta, top_files) =
            self.snapshot_ranked_paths(&self.store.top_file_ids, |node| node.size_self);
        let (top_dirs_delta, top_dirs) =
            self.snapshot_ranked_paths(&self.store.top_dir_ids, |node| node.size_subtree);

        let changed_nodes = std::mem::take(&mut self.changed_since_snapshot);
        let changed_node_count = changed_nodes.len();
        let delta = SnapshotDelta {
            changed_nodes,
            summary: self.summary.clone(),
            top_files_delta,
            top_dirs_delta,
        };
        let selection = SelectionState {
            focused: None,
            expanded: Vec::new(),
        };
        let view = if include_full_tree {
            SnapshotView::Full(FullSnapshotView {
                changed_node_count,
                nodes: self
                    .store
                    .nodes
                    .iter()
                    .map(|node| self.store.resolved_node(node))
                    .collect(),
                top_files,
                top_dirs,
                selection,
            })
        } else {
            SnapshotView::Live(LiveSnapshotView {
                changed_node_count,
                top_files,
                top_dirs,
                selection,
            })
        };
        (delta, view)
    }

    pub fn finalize(
        mut self,
    ) -> (
        ScanSummary,
        NodeStore,
        Vec<ScanErrorRecord>,
        SnapshotDelta,
        SnapshotView,
    ) {
        let (delta, view) = self.make_snapshot_data(false);
        (self.summary, self.store, self.errors, delta, view)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn buffers_children_until_parent_arrives() {
        let root = "/tmp/root".to_string();
        let mut aggr = Aggregator::new("root".to_string(), root.clone());

        let child = aggr.on_entry(EntryEvent {
            path: format!("{root}/a/b.txt").into(),
            parent_path: format!("{root}/a").into(),
            name: "b.txt".into(),
            is_dir: false,
            size: 7,
            metadata_backlog: 0,
        });
        assert!(child.is_empty());

        let parent_batch = aggr.on_entry(EntryEvent {
            path: format!("{root}/a").into(),
            parent_path: root.clone().into(),
            name: "a".into(),
            is_dir: true,
            size: 0,
            metadata_backlog: 0,
        });

        assert_eq!(parent_batch.len(), 2);
        assert_eq!(aggr.summary.scanned_dirs, 1);
        assert_eq!(aggr.summary.scanned_files, 1);
        assert_eq!(aggr.summary.bytes_observed, 7);
        assert!(aggr
            .store
            .path_index
            .contains_key(format!("{root}/a/b.txt").as_str()));
    }

    #[test]
    fn reuses_entry_path_for_the_store_and_batch() {
        let mut aggr = Aggregator::new("root".into(), "/tmp/root".into());
        let path: Arc<str> = "/tmp/root/a.bin".into();
        let entry = EntryEvent {
            path: Arc::clone(&path),
            parent_path: "/tmp/root".into(),
            name: "a.bin".into(),
            is_dir: false,
            size: 7,
            metadata_backlog: 0,
        };

        let batch = aggr.on_entry(entry.clone());
        let (indexed_path, id) = aggr.store.path_index.get_key_value(path.as_ref()).unwrap();
        assert!(Arc::ptr_eq(&batch[0].path, &path));
        assert!(Arc::ptr_eq(&aggr.store.nodes[id.0].path, &path));
        assert!(Arc::ptr_eq(indexed_path, &path));

        assert!(aggr.on_entry(entry).is_empty());
        assert_eq!(aggr.summary.scanned_files, 1);
        assert_eq!(aggr.summary.bytes_observed, 7);
    }

    #[test]
    fn live_and_final_rankings_keep_tie_order() {
        let root = "/tmp/root";
        let mut aggr = Aggregator::new("root".into(), root.into());
        for name in ["a", "b"] {
            aggr.on_entry(EntryEvent {
                path: format!("{root}/{name}").into(),
                parent_path: root.into(),
                name: name.into(),
                is_dir: true,
                size: 0,
                metadata_backlog: 0,
            });
        }

        for idx in 0..10 {
            let folder = if idx % 2 == 0 { "a" } else { "b" };
            let name = format!("file_{idx}.bin");
            aggr.on_entry(EntryEvent {
                path: format!("{root}/{folder}/{name}").into(),
                parent_path: format!("{root}/{folder}").into(),
                name: name.into(),
                is_dir: false,
                size: 5,
                metadata_backlog: 0,
            });
            if idx == 8 {
                let (delta, _) = aggr.make_snapshot_data(false);
                assert_eq!(
                    delta.top_files_delta,
                    (3..12).rev().map(NodeId).collect::<Vec<_>>()
                );
                assert_eq!(delta.top_dirs_delta, [NodeId(0), NodeId(1), NodeId(2)]);
            }
        }

        let (summary, store, errors, delta, view) = aggr.finalize();
        assert!(errors.is_empty());
        assert_eq!(summary.scanned_files, 10);
        assert_eq!(summary.scanned_dirs, 2);
        assert_eq!(summary.bytes_observed, 50);
        assert_eq!(store.nodes[0].size_subtree, 50);
        assert_eq!(store.nodes[0].file_count, 10);
        assert!(store.nodes.iter().all(|node| !node.dirty));
        assert_eq!(delta.changed_nodes, [NodeId(12)]);
        assert_eq!(
            delta.top_files_delta,
            (3..13).map(NodeId).collect::<Vec<_>>()
        );
        assert_eq!(delta.top_dirs_delta, [NodeId(0), NodeId(2), NodeId(1)]);
        let SnapshotView::Live(view) = view else {
            panic!("expected live final snapshot view");
        };
        assert_eq!(
            view.top_dirs,
            [
                (root.into(), 50),
                ("/tmp/root/b".into(), 25),
                ("/tmp/root/a".into(), 25)
            ]
        );
    }

    #[test]
    fn snapshot_uses_incremental_aggregates_without_extra_rollup() {
        let root = "/tmp/root".to_string();
        let mut aggr = Aggregator::new("root".to_string(), root.clone());

        aggr.on_entry(EntryEvent {
            path: format!("{root}/a").into(),
            parent_path: root.clone().into(),
            name: "a".into(),
            is_dir: true,
            size: 0,
            metadata_backlog: 0,
        });
        aggr.on_entry(EntryEvent {
            path: format!("{root}/a/huge.bin").into(),
            parent_path: format!("{root}/a").into(),
            name: "huge.bin".into(),
            is_dir: false,
            size: 42,
            metadata_backlog: 0,
        });

        let (_, view) = aggr.make_snapshot_data(false);

        assert_eq!(view.changed_node_count(), 2);
        assert_eq!(view.materialized_node_count(), 0);
        match view {
            SnapshotView::Live(view) => {
                assert_eq!(view.top_files.first().map(|entry| entry.1), Some(42));
                assert_eq!(view.top_dirs.first().map(|entry| entry.1), Some(42));
            }
            SnapshotView::Full(_) => panic!("expected live snapshot view"),
        }
        assert!(aggr.store.nodes.iter().all(|node| !node.dirty));
    }

    #[test]
    fn full_snapshot_view_materializes_nodes_explicitly() {
        let root = "/tmp/root".to_string();
        let mut aggr = Aggregator::new("root".to_string(), root.clone());

        aggr.on_entry(EntryEvent {
            path: format!("{root}/a").into(),
            parent_path: root.clone().into(),
            name: "a".into(),
            is_dir: true,
            size: 0,
            metadata_backlog: 0,
        });
        aggr.on_entry(EntryEvent {
            path: format!("{root}/a/file.bin").into(),
            parent_path: format!("{root}/a").into(),
            name: "file.bin".into(),
            is_dir: false,
            size: 7,
            metadata_backlog: 0,
        });

        let (_, view) = aggr.make_snapshot_data(true);

        match view {
            SnapshotView::Full(view) => {
                assert_eq!(view.changed_node_count, 2);
                assert_eq!(view.nodes.len(), aggr.store.nodes.len());
                assert_eq!(view.top_files.first().map(|entry| entry.1), Some(7));
            }
            SnapshotView::Live(_) => panic!("expected full snapshot view"),
        }
    }

    #[test]
    fn incremental_snapshot_generation_stays_under_threshold() {
        let root = "/tmp/root".to_string();
        let mut aggr = Aggregator::new("root".to_string(), root.clone());

        for dir_idx in 0..32 {
            let dir_path = format!("{root}/dir_{dir_idx}");
            aggr.on_entry(EntryEvent {
                path: dir_path.clone().into(),
                parent_path: root.clone().into(),
                name: format!("dir_{dir_idx}").into(),
                is_dir: true,
                size: 0,
                metadata_backlog: 0,
            });

            for file_idx in 0..32 {
                aggr.on_entry(EntryEvent {
                    path: format!("{dir_path}/file_{file_idx}.bin").into(),
                    parent_path: dir_path.clone().into(),
                    name: format!("file_{file_idx}.bin").into(),
                    is_dir: false,
                    size: ((dir_idx + file_idx + 1) * 1024) as u64,
                    metadata_backlog: 0,
                });
            }
        }

        let started = Instant::now();
        let (_, view) = aggr.make_snapshot_data(false);
        let elapsed_ms = started.elapsed().as_millis();
        let payload_bytes = serde_json::to_vec(&view)
            .expect("serialize snapshot view")
            .len();

        assert!(
            elapsed_ms <= 250,
            "incremental snapshot regression: {elapsed_ms}ms > 250ms"
        );
        assert!(
            payload_bytes <= 16 * 1024,
            "incremental snapshot payload regression: {payload_bytes} bytes > 16384 bytes"
        );
        assert_eq!(view.changed_node_count(), 32 * 33);
        assert_eq!(view.materialized_node_count(), 0);
    }
}
