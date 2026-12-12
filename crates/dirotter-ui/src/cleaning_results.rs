use super::*;

impl DirOtterNativeApp {
    pub(super) fn file_progress_text(&self, files: controller::FileStats) -> String {
        format!(
            "{} {}   ·   {} {}   ·   {} {}",
            self.t("已处理文件", "Files processed"),
            format_count(files.processed as u64),
            self.t("失败", "failed"),
            format_count(files.failed as u64),
            self.t("已删除文件大小", "Deleted file sizes"),
            format_bytes(files.bytes)
        )
    }

    pub(super) fn queue_failed_cache_files(&mut self) {
        let Some(report) = self.execution_report.as_ref() else {
            return;
        };
        if self.cleanup.receipt.is_none() || self.delete_active() || self.scan_active() {
            return;
        }
        let targets: Vec<_> = report
            .items
            .iter()
            .flat_map(|item| &item.failed_files)
            .map(|(path, bytes)| Self::file_target(path, *bytes))
            .collect();
        self.queue_cleanup_delete(CleanupDeleteRequest {
            label: self.t("重试失败文件", "Retry failed files").to_owned(),
            category: CleanupCategory::Cache,
            mode: report.mode,
            estimated_bytes: targets.iter().map(|t| t.size_bytes).sum(),
            targets,
        });
    }

    pub(super) fn ui_retry_cache_files(&mut self, ui: &mut egui::Ui) -> bool {
        if self.cleanup.receipt.is_none()
            || self.cleanup.pending_delete.is_some()
            || !self
                .execution_report
                .as_ref()
                .is_some_and(|r| r.items.iter().any(|i| !i.failed_files.is_empty()))
        {
            return false;
        }
        if ui
            .button(self.t("重试失败文件", "Retry failed files"))
            .clicked()
        {
            self.queue_failed_cache_files();
            return self.cleanup.pending_delete.is_some();
        }
        false
    }

    pub(super) fn ui_cleanup_receipt(&mut self, ui: &mut egui::Ui) {
        let (Some(receipt), Some(report)) = (&self.cleanup.receipt, &self.execution_report) else {
            return;
        };
        let title = if report.failed == 0 {
            self.t("已完成", "Done")
        } else if report.succeeded > 0 || receipt.files.bytes > 0 {
            self.t("部分项目已处理", "Cleanup Partially Completed")
        } else {
            self.t("删除失败", "Delete Failed")
        };
        surface_frame(ui)
            .inner_margin(egui::Margin::symmetric(20., 16.))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new(title).size(18.).strong());
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(format!(
                            "{}  {:.2} s",
                            self.t("已耗时", "Elapsed"),
                            receipt.elapsed.as_secs_f32()
                        ));
                    });
                });
                ui.separator();
                let mut metrics = vec![
                    (
                        self.t("预计释放", "Estimated Reclaim").to_owned(),
                        format_bytes(receipt.estimated),
                    ),
                    (
                        self.t("已删除文件大小", "Deleted file sizes").to_owned(),
                        format_bytes(receipt.files.bytes),
                    ),
                    (
                        self.t("已处理文件", "Files processed").to_owned(),
                        format_count(receipt.files.processed as u64),
                    ),
                ];
                if let Some((drive, before, after)) = &receipt.free_space {
                    let sign = if after > before {
                        "+"
                    } else if after < before {
                        "−"
                    } else {
                        ""
                    };
                    metrics.push((
                        format!("{}  {}", self.t("磁盘可用空间", "Free disk space"), drive),
                        format!("{}{}", sign, format_bytes(before.abs_diff(*after))),
                    ));
                }
                ui.columns(metrics.len(), |cols| {
                    for (col, (label, value)) in cols.iter_mut().zip(metrics) {
                        col.label(label);
                        col.label(egui::RichText::new(value).size(22.).strong());
                    }
                    if let Some((_, before, after)) = &receipt.free_space {
                        cols.last_mut().unwrap().small(format!(
                            "{} → {}",
                            format_bytes(*before),
                            format_bytes(*after)
                        ));
                    }
                    if receipt.files.failed > 0 {
                        cols[2].label(format!(
                            "{} {}",
                            receipt.files.failed,
                            self.t("失败", "failed")
                        ));
                    }
                });
                if report.failed > 0
                    && ui
                        .button(format!(
                            "{} {}",
                            report.failed,
                            self.t("失败，查看详情", "failed, view details")
                        ))
                        .clicked()
                {
                    self.set_execution_failure_details_open(true);
                }
            });
        self.ui_retry_cache_files(ui);
        ui.add_space(10.0);
    }
}
