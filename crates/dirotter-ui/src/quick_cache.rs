use super::*;
use std::sync::mpsc::{self, Receiver, TryRecvError};

#[derive(Default)]
pub(super) struct QuickCache {
    pub(super) open: bool,
    job: Option<(Receiver<Findings>, Arc<AtomicBool>)>,
    result: Option<Findings>,
}

impl Drop for QuickCache {
    fn drop(&mut self) {
        if let Some((_, stop)) = &self.job {
            stop.store(true, Ordering::Relaxed);
        }
    }
}

#[derive(Default)]
struct Findings {
    elapsed: Duration,
    rows: Vec<(SelectedTarget, bool)>,
    errors: usize,
}

impl Findings {
    fn request(&self, label: &str) -> CleanupDeleteRequest {
        let targets: Vec<_> = self
            .rows
            .iter()
            .filter(|(_, checked)| *checked)
            .map(|(t, _)| t.clone())
            .collect();
        CleanupDeleteRequest {
            category: CleanupCategory::Cache,
            mode: ExecutionMode::FastPurge,
            estimated_bytes: targets.iter().map(|t| t.size_bytes).sum(),
            targets,
            label: label.to_owned(),
        }
    }
}

#[cfg(test)]
pub(super) fn test_selection(cache: PathBuf, other: PathBuf) -> CleanupDeleteRequest {
    discover(
        vec![cache.clone(), other],
        &AtomicBool::new(false),
        |path| {
            Some(if std::path::Path::new(path) == cache {
                RiskLevel::Low
            } else {
                RiskLevel::Medium
            })
        },
    )
    .request("test")
}

fn discover(
    paths: Vec<PathBuf>,
    stop: &AtomicBool,
    classify: impl Fn(&str) -> Option<RiskLevel>,
) -> Findings {
    let mut result = Findings::default();
    let mut seen = HashSet::new();
    for root in paths {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let Some(path) = root.to_str() else {
            result.errors += 1;
            continue;
        };
        if !root.is_absolute() || !seen.insert(path.to_ascii_lowercase()) {
            continue;
        }
        let Some(risk) = classify(path) else {
            continue;
        };
        if matches!(root.try_exists(), Ok(false)) {
            continue;
        }
        if root
            .ancestors()
            .any(|p| dirotter_platform::is_reparse_point(p.to_str().unwrap()).unwrap_or(true))
        {
            result.errors += 1;
            continue;
        }
        let mut dirs = vec![root.clone()];
        let (mut bytes, mut files, mut folders) = (0u64, 0, 0);
        let errors = result.errors;
        while let Some(dir) = dirs.pop() {
            let Ok(entries) = fs::read_dir(dir) else {
                result.errors += 1;
                continue;
            };
            for entry in entries {
                if stop.load(Ordering::Relaxed) {
                    return Findings::default();
                }
                let Ok(entry) = entry else {
                    result.errors += 1;
                    continue;
                };
                if dirotter_actions::is_internal_cleanup_name(&entry.file_name()) {
                    continue;
                }
                let Ok(meta) = entry.metadata() else {
                    result.errors += 1;
                    continue;
                };
                #[cfg(windows)]
                let link = std::os::windows::fs::MetadataExt::file_attributes(&meta) & 0x400 != 0;
                #[cfg(not(windows))]
                let link = meta.file_type().is_symlink();
                if link || entry.path().to_str().is_none() {
                    result.errors += 1;
                    continue;
                }
                if meta.is_dir() {
                    folders += 1;
                    dirs.push(entry.path());
                } else if meta.is_file() {
                    files += 1;
                    bytes = bytes.saturating_add(meta.len());
                }
            }
        }
        // Never offer a partially inspected tree for recursive deletion.
        if bytes == 0 || result.errors != errors {
            continue;
        }

        if risk == RiskLevel::High {
            continue;
        }
        result.rows.push((
            SelectedTarget {
                path: path.into(),
                name: root.file_name().unwrap().to_string_lossy().as_ref().into(),
                kind: NodeKind::Dir,
                node_id: None,
                size_bytes: bytes,
                file_count: files,
                dir_count: folders,
            },
            risk == RiskLevel::Low,
        ));
    }
    result
        .rows
        .sort_by_key(|(target, _)| std::cmp::Reverse(target.size_bytes));
    result
}

fn scan_known_caches(stop: &AtomicBool) -> Findings {
    discover(cleanup::quick_cache_paths(), stop, |path| {
        cleanup::cache_label(path)
            .map(|_| cleanup::cleanup_risk_for_path(path, CleanupCategory::Cache))
    })
}

#[cfg(test)]
pub(super) fn detected_bytes() -> u64 {
    scan_known_caches(&AtomicBool::new(false))
        .request("benchmark")
        .estimated_bytes
}

impl DirOtterNativeApp {
    fn begin_quick_cache(&mut self) {
        let quick = &mut self.cleanup.quick;
        quick.open = true;
        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        quick.job = Some((rx, stop.clone()));
        quick.result = None;
        let ctx = self.egui_ctx.clone();
        std::thread::spawn(move || {
            let start = Instant::now();
            let mut result = scan_known_caches(&stop);
            result.elapsed = start.elapsed();
            let _ = tx.send(result);
            ctx.request_repaint();
        });
    }

    pub(super) fn ui_dashboard_header(&mut self, ui: &mut egui::Ui) {
        let enabled =
            !self.scan_active() && !self.delete_active() && self.cleanup.pending_delete.is_none();
        let label = if self.cleanup.quick.result.is_some() {
            self.t("查看缓存结果", "View cache results")
        } else {
            self.t("快速检测当前用户缓存", "Scan current user caches")
        };
        ui.horizontal(|ui| {
            ui.heading(if self.page == Page::Cleanup {
                self.t("清理中心", "Cleanup center")
            } else {
                self.t("磁盘概览", "Drive Overview")
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .add_enabled_ui(enabled, |ui| sized_primary_button(ui, 210., label))
                    .inner
                    .clicked()
                {
                    if self.cleanup.quick.result.is_none() {
                        self.begin_quick_cache();
                    } else {
                        self.cleanup.quick.open = true;
                    }
                }
                self.ui_history_button(ui);
            });
        });
        ui.add_space(8.);
    }

    pub(super) fn ui_quick_cache_window(&mut self, ctx: &egui::Context) {
        if !self.cleanup.quick.open {
            return;
        }
        let quick = &mut self.cleanup.quick;
        if let Some((rx, _)) = &quick.job {
            match rx.try_recv() {
                Ok(found) => {
                    quick.job = None;
                    quick.result = Some(found);
                }
                Err(TryRecvError::Disconnected) => {
                    quick.job = None;
                    quick.result = Some(Findings {
                        errors: 1,
                        ..Default::default()
                    });
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        let ready = self.t("可直接清理", "Ready to clean");
        let review = self.t("需人工检查", "Review manually");
        let clean = self.t("快速清理选中缓存", "Fast Cleanup Selected");
        let safe = self.t("全选安全项", "Select Safe");
        let clear = self.t("清空所选", "Clear Selected");
        let chosen = self.t("已选项目", "Selected");
        let elapsed = self.t("已耗时", "Elapsed");
        let retry = self.t("重新检测", "Scan again");
        let empty = self.t("还没有建议项", "No Suggestions Yet");
        let error = self.t("失败", "failed");
        let files = self.t("文件", "Files");
        let cancel = self.t("取消", "Cancel");
        let close = self.t("关闭", "Close");
        let mut open = true;
        let mut restart = false;
        let mut request = None;
        let mut dismiss = false;
        let screen = ctx.screen_rect().size();
        let title = self.t("快速检测当前用户缓存", "Scan current user caches");
        let result = &mut self.cleanup.quick.result;
        egui::Window::new(title)
            .order(egui::Order::Foreground)
            .id(egui::Id::new("cache_review"))
            .open(&mut open)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .collapsible(false)
            .resizable(false)
            .show(ctx, |ui| {
                ui.set_width((screen.x - 100.).clamp(320., 960.));
                ui.spacing_mut().item_spacing = egui::vec2(10., 8.);
                let Some(found) = result else {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(title);
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            dismiss = ui.button(cancel).clicked()
                        });
                    });
                    return;
                };
                let auto = |t: &SelectedTarget| cleanup::known_cache_app(&t.path).is_some();
                let mut sums = [(0usize, 0u64); 2];
                for (t, _) in &found.rows {
                    let group = &mut sums[usize::from(!auto(t))];
                    group.0 += 1;
                    group.1 += t.size_bytes;
                }
                let accent = if ui.visuals().dark_mode {
                    egui::Color32::from_rgb(95, 211, 206)
                } else {
                    river_teal_hover()
                };
                let amber = if ui.visuals().dark_mode {
                    egui::Color32::from_rgb(243, 191, 104)
                } else {
                    egui::Color32::from_rgb(146, 83, 6)
                };
                ui.columns(2, |cols| {
                    for (i, (label, color)) in
                        [(ready, accent), (review, amber)].into_iter().enumerate()
                    {
                        surface_frame(&cols[i])
                            .inner_margin(egui::Margin::symmetric(18., 14.))
                            .show(&mut cols[i], |ui| {
                                ui.set_min_width(ui.available_width());
                                ui.horizontal(|ui| {
                                    ui.colored_label(
                                        color,
                                        egui::RichText::new(format!("{}  ·  {}", label, sums[i].0))
                                            .strong(),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            ui.label(
                                                egui::RichText::new(format_bytes(sums[i].1))
                                                    .size(23.)
                                                    .strong(),
                                            );
                                        },
                                    );
                                });
                            });
                    }
                });
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(sums[0].0 > 0, egui::Button::new(safe))
                        .clicked()
                    {
                        for (t, on) in &mut found.rows {
                            *on = auto(t);
                        }
                    }
                    if ui.button(clear).clicked() {
                        for (_, on) in &mut found.rows {
                            *on = false;
                        }
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        restart = ui.button(retry).clicked();
                        ui.label(format!("{}  {:.2} s", elapsed, found.elapsed.as_secs_f32()));
                        if found.errors > 0 {
                            ui.colored_label(amber, format!("{}  {}", error, found.errors));
                        }
                    });
                });
                ui.separator();
                let count = found.rows.len();
                let visible_rows = ((screen.y - 336.) / 68.).floor().clamp(2., 8.);
                let height = (visible_rows.min(count as f32) * 68. - 4.).max(110.);
                egui::ScrollArea::vertical()
                    .id_source("quick_cache_rows")
                    .max_height(height)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        if count == 0 {
                            ui.vertical_centered(|ui| {
                                ui.add_space(26.);
                                ui.label(empty);
                            });
                        }
                        ui.spacing_mut().item_spacing.y = 4.;
                        for (target, checked) in &mut found.rows {
                            let path = target.path.as_ref();
                            let (label, color) = if auto(target) {
                                (ready, accent)
                            } else {
                                (review, amber)
                            };
                            let bg = if *checked {
                                ui.visuals().widgets.inactive.bg_fill
                            } else {
                                ui.visuals().faint_bg_color
                            };
                            egui::Frame::none()
                                .fill(bg)
                                .inner_margin(egui::Margin::symmetric(14., 10.))
                                .show(ui, |ui| {
                                    ui.set_min_width(ui.available_width());
                                    ui.horizontal(|ui| {
                                        let name = cleanup::cache_label(path).unwrap_or_default();
                                        ui.allocate_ui_with_layout(
                                            egui::vec2(218., 22.),
                                            egui::Layout::left_to_right(egui::Align::Center),
                                            |ui| {
                                                ui.set_min_width(218.);
                                                ui.spacing_mut().icon_width = 18.;
                                                ui.spacing_mut().icon_spacing = 9.;
                                                let inactive =
                                                    &mut ui.visuals_mut().widgets.inactive;
                                                inactive.bg_stroke = egui::Stroke::new(
                                                    1.,
                                                    if *checked {
                                                        accent
                                                    } else {
                                                        egui::Color32::GRAY
                                                    },
                                                );
                                                if *checked {
                                                    inactive.bg_fill = river_teal();
                                                    inactive.fg_stroke.color = egui::Color32::WHITE;
                                                }
                                                ui.checkbox(
                                                    checked,
                                                    egui::RichText::new(name).size(16.).strong(),
                                                )
                                                .on_hover_text(path);
                                            },
                                        );
                                        ui.colored_label(color, label);
                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                ui.allocate_ui_with_layout(
                                                    egui::vec2(112., 22.),
                                                    egui::Layout::right_to_left(
                                                        egui::Align::Center,
                                                    ),
                                                    |ui| {
                                                        ui.set_min_width(112.);
                                                        ui.label(
                                                            egui::RichText::new(format_bytes(
                                                                target.size_bytes,
                                                            ))
                                                            .size(16.)
                                                            .strong(),
                                                        );
                                                    },
                                                );
                                                ui.label(format!(
                                                    "{}  {}    ",
                                                    format_count(target.file_count),
                                                    files
                                                ));
                                            },
                                        );
                                    });
                                    ui.horizontal(|ui| {
                                        ui.add_space(17.);
                                        let max = (ui.available_width() / 8.) as usize;
                                        if ui
                                            .add(
                                                egui::Label::new(
                                                    egui::RichText::new(truncate_middle(path, max))
                                                        .size(13.)
                                                        .color(
                                                            ui.visuals()
                                                                .text_color()
                                                                .gamma_multiply(0.8),
                                                        ),
                                                )
                                                .truncate()
                                                .sense(egui::Sense::click()),
                                            )
                                            .on_hover_text(path)
                                            .clicked()
                                        {
                                            *checked = !*checked;
                                        }
                                    });
                                });
                        }
                    });
                ui.separator();
                let (count, bytes) = found
                    .rows
                    .iter()
                    .filter(|(_, on)| *on)
                    .fold((0u64, 0u64), |(n, b), (t, _)| (n + 1, b + t.size_bytes));
                ui.horizontal(|ui| {
                    ui.label(chosen);
                    ui.strong(format_count(count));
                    ui.label(
                        egui::RichText::new(format_bytes(bytes))
                            .size(21.)
                            .color(accent)
                            .strong(),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .add_enabled_ui(count > 0, |ui| sized_primary_button(ui, 224., clean))
                            .inner
                            .clicked()
                        {
                            request = Some(found.request(clean));
                        }
                        dismiss = sized_button(ui, 96., close).clicked();
                    });
                });
            });
        if dismiss || !open || ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.cleanup.quick.open = false;
            if let Some((_, stop)) = self.cleanup.quick.job.take() {
                stop.store(true, Ordering::Relaxed);
            }
        } else if restart {
            self.begin_quick_cache();
        } else if let Some(request) = request {
            self.queue_cleanup_delete(request);
        }
    }
}

#[cfg(windows)]
#[test]
fn quick_discovery_excludes_unknown_roots_and_counts_nested_files() {
    let root = std::env::temp_dir().join(format!("quick-cache-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    let cache = root.join("Cache");
    fs::create_dir_all(cache.join("sub")).unwrap();
    fs::write(cache.join("sub/a"), b"123").unwrap();
    fs::write(root.join("personal"), b"keep").unwrap();
    let paths = vec![root.clone(), cache.clone(), cache];
    let classify = |path: &str| path.ends_with("Cache").then_some(RiskLevel::Low);
    let result = discover(paths.clone(), &AtomicBool::new(false), classify);
    assert_eq!(result.rows.len(), 1);
    assert_eq!(result.rows[0].0.size_bytes, 3);
    assert!(result.rows[0].1);
    assert!(discover(paths, &AtomicBool::new(true), classify)
        .rows
        .is_empty());
    fs::remove_dir_all(root).unwrap();
}
