use super::*;
use dirotter_cache::CleanupRecord;

#[derive(Default)]
pub(super) struct History {
    pub(super) open: bool,
    records: Option<Vec<CleanupRecord>>,
    error: Option<String>,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

impl History {
    fn load(&mut self, cache: &CacheStore) {
        if self.records.is_some() || self.error.is_some() {
            return;
        }
        match cache.cleanup_history() {
            Ok(rows) => self.records = Some(rows),
            Err(e) => self.error = Some(e.to_string()),
        }
    }

    fn save(&mut self, cache: &CacheStore) {
        if let Some(rows) = &self.records {
            self.error = cache
                .save_cleanup_history(rows)
                .err()
                .map(|e| e.to_string());
        }
    }

    pub(super) fn record(
        &mut self,
        cache: &CacheStore,
        payload: &controller::DeleteFinishedPayload,
        elapsed: Duration,
    ) {
        self.load(cache);
        let Some(rows) = &mut self.records else {
            return;
        };
        let receipt = payload.receipt.as_ref();
        rows.truncate(49);
        rows.insert(
            0,
            CleanupRecord {
                timestamp: now(),
                recycle: payload.report.mode == ExecutionMode::RecycleBin,
                fast: payload.report.mode == ExecutionMode::FastPurge,
                succeeded: payload.report.succeeded,
                failed: payload.report.failed,
                estimated: payload
                    .request
                    .targets
                    .iter()
                    .fold(0u64, |sum, t| sum.saturating_add(t.size_bytes)),
                deleted_bytes: receipt.map(|r| r.files.bytes),
                free_delta: receipt
                    .and_then(|r| r.free_space.as_ref())
                    .and_then(|(_, a, b)| i64::try_from(i128::from(*b) - i128::from(*a)).ok()),
                elapsed_ms: elapsed.as_millis() as u64,
            },
        );
        self.save(cache);
    }
}

impl DirOtterNativeApp {
    pub(super) fn ui_history_button(&mut self, ui: &mut egui::Ui) {
        self.history.load(&self.cache);
        let n = self.history.records.as_ref().map_or(0, Vec::len);
        let title = self.t("清理历史", "Cleanup history");
        if ui
            .add_enabled_ui(n > 0 || self.history.error.is_some(), |ui| {
                sized_button(ui, 172., &format!("{title}  ·  {n}"))
            })
            .inner
            .clicked()
        {
            self.history.open = true;
        }
    }

    pub(super) fn ui_history_window(&mut self, ctx: &egui::Context) {
        if !self.history.open {
            return;
        }
        let mut open = true;
        let screen = ctx.screen_rect().size();
        egui::Window::new(self.t("清理历史", "Cleanup history"))
            .open(&mut open)
            .order(egui::Order::Foreground)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .show(ctx, |ui| {
                ui.set_width((screen.x - 100.).clamp(320., 880.));
                self.ui_history(ui);
            });
        self.history.open = open
            && !ctx.input(|i| i.key_pressed(egui::Key::Escape))
            && (self.history.error.is_some()
                || self.history.records.as_ref().is_some_and(|r| !r.is_empty()));
    }
    fn ui_history(&mut self, ui: &mut egui::Ui) {
        if let Some(err) = &self.history.error {
            ui.label(format!(
                "{} · {}",
                self.t("清理历史", "Cleanup history"),
                err
            ));
        }
        let Some(rows) = self.history.records.as_ref().filter(|r| !r.is_empty()) else {
            return;
        };
        let total = rows
            .iter()
            .filter_map(|r| r.deleted_bytes)
            .fold(0u64, u64::saturating_add);
        let mut clear = false;
        ui.horizontal(|ui| {
            ui.strong(self.t("已删除缓存文件大小", "Deleted cache file sizes"));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(egui::RichText::new(format_bytes(total)).strong().size(23.));
            });
        });
        ui.separator();
        ui.vertical(|ui| {
            egui::ScrollArea::vertical()
                .id_source("history")
                .max_height((ui.ctx().screen_rect().height() - 275.).clamp(120., 540.))
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    for row in rows {
                        let mode = if row.recycle {
                            self.t("移到回收站", "Move to Recycle Bin")
                        } else if row.fast {
                            self.t("一键清理缓存", "Quick Cache Cleanup")
                        } else {
                            self.t("永久删除", "Permanent delete")
                        };
                        let age = now().saturating_sub(row.timestamp);
                        let mut detail = format!(
                            "{} {}   ·   {} {}   ·   {} {}",
                            self.t("已完成", "Done"),
                            row.succeeded,
                            self.t("失败", "failed"),
                            row.failed,
                            self.t("预计释放", "Estimated Reclaim"),
                            format_bytes(row.estimated)
                        );
                        if let Some(bytes) = row.deleted_bytes {
                            detail.push_str(&format!(
                                "   ·   {} {}",
                                self.t("已删除文件大小", "Deleted file sizes"),
                                format_bytes(bytes)
                            ));
                        }
                        if let Some(delta) = row.free_delta {
                            detail.push_str(&format!(
                                "   ·   {} {}{}",
                                self.t("磁盘可用空间", "Free disk space"),
                                if delta < 0 { "−" } else { "+" },
                                format_bytes(delta.unsigned_abs())
                            ));
                        }
                        ui.horizontal(|ui| {
                            ui.strong(mode);
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.label(format!(
                                        "{}  {:.2} s",
                                        self.t("已耗时", "Elapsed"),
                                        row.elapsed_ms as f64 / 1000.
                                    ));
                                    ui.separator();
                                    ui.label(format!(
                                        "{}  {:02}:{:02}:{:02}",
                                        self.t("距今", "Elapsed since cleanup"),
                                        age / 3600,
                                        age / 60 % 60,
                                        age % 60
                                    ));
                                },
                            );
                        });
                        ui.label(detail);
                        ui.separator();
                    }
                });
            clear = ui
                .button(self.t("清空清理历史", "Clear cleanup history"))
                .clicked();
        });
        if clear {
            self.history.records = Some(Vec::new());
            self.history.save(&self.cache);
        }
    }
}

#[test]
fn history_is_bounded_and_excludes_paths_and_unverified_bytes() {
    let cache = CacheStore::for_tests().unwrap();
    let mut history = History::default();
    let mut payload = controller::DeleteFinishedPayload {
        report: ExecutionReport {
            mode: ExecutionMode::Permanent,
            attempted: 1,
            succeeded: 0,
            failed: 1,
            items: Vec::new(),
        },
        request: DeleteRequestScope {
            label: "private-name".into(),
            targets: vec![DirOtterNativeApp::file_target("personal-secret", 400)],
            selection_origin: SelectionOrigin::Manual,
        },
        receipt: None,
    };
    for _ in 0..50 {
        history.record(&cache, &payload, Duration::ZERO);
    }
    payload.receipt = Some(controller::CleanupReceipt {
        estimated: 400,
        elapsed: Duration::ZERO,
        files: controller::FileStats {
            processed: 2,
            failed: 1,
            bytes: 100,
        },
        free_space: Some(("C".into(), 300, 279)),
    });
    history.record(&cache, &payload, Duration::ZERO);
    let rows = cache.cleanup_history().unwrap();
    assert_eq!(rows.len(), 50);
    assert_eq!(rows[0].free_delta, Some(-21));
    assert_eq!(rows[0].deleted_bytes, Some(100));
    assert_eq!(rows[1].deleted_bytes, None);
    assert!(!cache
        .get_setting("cleanup_history_v1")
        .unwrap()
        .unwrap()
        .contains("personal-secret"));
    cache.save_cleanup_history(&[]).unwrap();
    assert!(cache.cleanup_history().unwrap().is_empty());
}
