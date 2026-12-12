use super::*;

#[derive(Clone)]
pub(super) struct FolderContents {
    id: NodeId,
    children: Vec<NodeId>,
    pub(super) offset: usize,
    page_size: usize,
}

impl FolderContents {
    fn new(store: &NodeStore, id: NodeId, page_size: usize) -> Self {
        // Rank only on entering a folder, not on every frame or page change.
        let mut children = store.children.get(&id).cloned().unwrap_or_default();
        children.sort_unstable_by(|a, b| {
            let a = &store.nodes[a.0];
            let b = &store.nodes[b.0];
            b.size_subtree
                .max(b.size_self)
                .cmp(&a.size_subtree.max(a.size_self))
                .then_with(|| a.path.cmp(&b.path))
        });
        Self {
            id,
            children,
            offset: 0,
            page_size,
        }
    }
}

impl DirOtterNativeApp {
    pub(super) fn focus_largest_items(&mut self) {
        self.page = Page::Dashboard;
        if let Some((path, size)) = self.current_ranked_dirs(1).first() {
            self.select_ranked_item(path, NodeKind::Dir, *size);
        } else if let Some((path, size)) = self.current_ranked_files(1).first() {
            self.select_ranked_item(path, NodeKind::File, *size);
        }
        self.selection.scroll_to_rankings = true;
    }

    pub(super) fn scroll_to_rankings_if_requested(&mut self, ui: &egui::Ui) {
        if std::mem::take(&mut self.selection.scroll_to_rankings) {
            ui.scroll_to_cursor(Some(egui::Align::Min));
        }
    }

    pub(super) fn select_ranked_item(&mut self, path: &str, kind: NodeKind, size: u64) {
        let folder = self.selection.folder.take();
        self.select_path(path, SelectionSource::Table);
        self.selection.ranked = Some((kind, size));
        if kind == NodeKind::File {
            self.selection.folder = folder;
        }
        self.selection.scroll_to_rankings = kind == NodeKind::Dir;
        self.missing_result_store_root = None;
        self.begin_result_store_load_if_needed();
        self.egui_ctx.request_repaint();
    }

    pub(super) fn folder_empty_message(&self) -> &'static str {
        if self.result_store_load_active() {
            self.t("正在后台载入结果快照", "Loading Saved Result Snapshot")
        } else if self.scan_active() {
            self.t("扫描中", "Scanning")
        } else if self.selection.folder.is_some() {
            self.t("此目录下没有项目。", "No items in this folder.")
        } else {
            self.t(
                "目录详情不可用，请重新扫描。",
                "Directory details unavailable. Scan again to refresh.",
            )
        }
    }

    pub(super) fn contextual_ranked_files_panel(
        &mut self,
        limit: usize,
    ) -> (String, String, Vec<dirotter_scan::RankedPath>) {
        let scope = self.store.as_ref().and_then(|store| {
            let node = store.nodes.get(self.selection.selected_node?.0)?;
            match node.kind {
                NodeKind::Dir => Some(node.id),
                NodeKind::File => node.parent,
            }
        });
        if let (Some(store), Some(id)) = (&self.store, scope) {
            if self
                .selection
                .folder
                .as_ref()
                .is_none_or(|folder| folder.id != id)
            {
                self.selection.folder = Some(FolderContents::new(store, id, limit));
            }
            let folder = self.selection.folder.as_mut().unwrap();
            folder.page_size = limit;
            let items = folder
                .children
                .iter()
                .skip(folder.offset)
                .take(limit)
                .map(|child| {
                    let node = &store.nodes[child.0];
                    (node.path.clone(), node.size_subtree.max(node.size_self))
                })
                .collect();
            return (
                self.t("目录内容", "Folder contents").to_string(),
                truncate_middle(&store.nodes[id.0].path, 60),
                items,
            );
        }
        self.selection.folder = None;
        if self.selection.ranked.is_some() {
            return (
                self.t("目录内容", "Folder contents").to_string(),
                truncate_middle(
                    self.selection.selected_path.as_deref().unwrap_or_default(),
                    60,
                ),
                Vec::new(),
            );
        }
        if !self.scan_active() {
            return (
                self.t("最大文件", "Largest Files").to_string(),
                self.result_root().to_owned(),
                self.current_ranked_files(limit),
            );
        }
        (
            self.t("当前最大的文件", "Largest Files Found So Far")
                .to_string(),
            self.t(
                "早期结果可能还不是最终顺序。",
                "Early findings are not yet the final ordering.",
            )
            .to_string(),
            self.current_ranked_files(limit),
        )
    }

    pub(super) fn leave_ranked_folder(&mut self) {
        self.selection = SelectionState::default();
        self.pending_delete_confirmation = None;
        if let Some(store) = self.take_idle_memory() {
            std::thread::spawn(move || drop(store));
        }
    }

    pub(super) fn open_parent_folder(&mut self) {
        let Some(folder) = &self.selection.folder else {
            return;
        };
        let Some(store) = &self.store else {
            return;
        };
        if let Some(parent) = store.nodes[folder.id.0].parent {
            let node = &store.nodes[parent.0];
            let path = node.path.clone();
            self.select_ranked_item(&path, NodeKind::Dir, node.size_subtree.max(node.size_self));
        }
    }

    pub(super) fn render_folder_navigation(&mut self, ui: &mut egui::Ui) -> u64 {
        let mut home = false;
        let mut up = false;
        let mut total = self.summary.bytes_observed;
        ui.horizontal_wrapped(|ui| {
            home = ui
                .button(format!("← {}", self.t("概览", "Overview")))
                .clicked();
            if let (Some(store), Some(folder)) = (&self.store, &mut self.selection.folder) {
                let node = &store.nodes[folder.id.0];
                total = node.size_subtree.max(node.size_self);
                if let Some(parent) = node.parent {
                    let entry = &store.nodes[parent.0];
                    if ui
                        .button(format!("↑ {}", truncate_middle(&entry.path, 25)))
                        .on_hover_text(entry.path.as_ref())
                        .clicked()
                    {
                        up = true;
                    }
                }
                let count = folder.children.len();
                if count > folder.page_size {
                    let end = (folder.offset + folder.page_size).min(count);
                    if ui
                        .add_enabled(folder.offset > 0, egui::Button::new("‹"))
                        .clicked()
                    {
                        folder.offset = folder.offset.saturating_sub(folder.page_size);
                    }
                    ui.label(format!("{}–{} / {}", folder.offset + 1, end, count));
                    if ui
                        .add_enabled(end < count, egui::Button::new("›"))
                        .clicked()
                    {
                        folder.offset = end;
                    }
                }
            }
        });
        if home {
            self.leave_ranked_folder();
        } else if up {
            self.open_parent_folder();
        }
        total
    }
}
