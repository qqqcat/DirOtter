use super::*;

pub(super) fn ui_dashboard(app: &mut DirOtterNativeApp, ui: &mut egui::Ui) {
    let ranked_dirs = app.current_ranked_dirs(10);
    let (items_title, items_subtitle, ranked_items) = app.contextual_ranked_files_panel(10);
    let folders_title = app.t("最大文件夹", "Largest Folders").to_string();
    let folders_subtitle = app
        .t(
            "优先看哪些目录占空间最多。",
            "Start with the folders consuming the most space.",
        )
        .to_string();
    let folders_empty_body = app
        .t(
            "开始扫描后会显示占用空间最多的目录。",
            "Start a scan to see which directories consume the most space.",
        )
        .to_string();
    let items_empty_body = app
        .t(
            "开始扫描后会优先显示最值得检查的大文件。",
            "Start a scan to surface the largest files worth reviewing first.",
        )
        .to_string();
    if app.scan_active() {
        render_live_overview_hero(app, ui);
    } else if app.summary.bytes_observed > 0 || app.cleanup.analysis.is_some() {
        render_overview_hero(app, ui);
    }
    ui.add_space(14.0);
    render_overview_metrics_strip(app, ui);
    ui.add_space(18.0);

    if app.scan_result_source.is_none()
        && !app.scan_active()
        && ranked_dirs.is_empty()
        && ranked_items.is_empty()
    {
        return;
    }
    app.scroll_to_rankings_if_requested(ui);
    let wide_layout = ui.available_width() >= 740.0;
    if wide_layout {
        let gap = 20.0;
        let total = ui.available_width();
        let left_width = (total - gap) / 2.0;
        let right_width = total - gap - left_width;
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = 0.;
            ui.allocate_ui_with_layout(
                egui::vec2(left_width, 0.0),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    render_ranked_size_list(
                        ui,
                        &folders_title,
                        &folders_subtitle,
                        &folders_empty_body,
                        &ranked_dirs,
                        app,
                        NodeKind::Dir,
                    );
                },
            );
            ui.add_space(gap);
            ui.allocate_ui_with_layout(
                egui::vec2(right_width, 0.0),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    render_ranked_size_list(
                        ui,
                        &items_title,
                        &items_subtitle,
                        &items_empty_body,
                        &ranked_items,
                        app,
                        NodeKind::File,
                    );
                },
            );
        });
    } else {
        render_ranked_size_list(
            ui,
            &folders_title,
            &folders_subtitle,
            &folders_empty_body,
            &ranked_dirs,
            app,
            NodeKind::Dir,
        );
        ui.add_space(18.0);
        render_ranked_size_list(
            ui,
            &items_title,
            &items_subtitle,
            &items_empty_body,
            &ranked_items,
            app,
            NodeKind::File,
        );
    }
}

pub(super) fn render_overview_hero(app: &mut DirOtterNativeApp, ui: &mut egui::Ui) {
    let Some(analysis) = app.cleanup.analysis.as_ref() else {
        return;
    };
    let quick = analysis.quick_clean_bytes;
    let review = analysis.reclaimable_bytes.saturating_sub(quick);
    let has_items = !analysis.items.is_empty();
    surface_frame(ui)
        .inner_margin(egui::Margin::symmetric(20., 16.))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.strong(app.t("扫描结果", "Scan results"));
                ui.label(truncate_middle(app.result_root(), 52))
                    .on_hover_text(app.result_root());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .link(app.t("查看最大占用", "Review Largest Items"))
                        .clicked()
                    {
                        app.focus_largest_items();
                    }
                });
            });
            ui.separator();
            ui.horizontal_wrapped(|ui| {
                compact_stat_chip(
                    ui,
                    app.t("可直接清理", "Ready to clean"),
                    &format_bytes(quick),
                );
                ui.add_space(18.);
                compact_stat_chip(
                    ui,
                    app.t("需人工检查", "Review manually"),
                    &format_bytes(review),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if has_items
                        && sized_button(ui, 160., app.t("清理中心", "Cleanup center")).clicked()
                    {
                        app.navigate_to(Page::Cleanup);
                    }
                    if quick > 0
                        && ui
                            .add_enabled_ui(!app.delete_active(), |ui| {
                                sized_primary_button(
                                    ui,
                                    174.,
                                    app.t("一键清理缓存", "Quick Cache Cleanup"),
                                )
                            })
                            .inner
                            .clicked()
                    {
                        app.execute_recommended_boost();
                    }
                });
            });
        });
}

pub(super) fn render_live_overview_hero(app: &mut DirOtterNativeApp, ui: &mut egui::Ui) {
    let current_path = app
        .scan_current_path
        .as_deref()
        .map(|path| truncate_middle(path, 84))
        .unwrap_or_else(|| {
            app.t("正在准备扫描路径…", "Preparing scan path...")
                .to_string()
        });
    let coverage_label = app
        .scanned_coverage_ratio()
        .map(|ratio| format!("{:.0}%", ratio * 100.0))
        .unwrap_or_else(|| app.t("估算中", "Estimating").to_string());
    dashboard_panel(ui, |ui| {
        ui.label(
            egui::RichText::new(app.t("实时总览", "Live Overview"))
                .text_style(egui::TextStyle::Small)
                .color(river_teal()),
        );
        ui.add_space(8.0);
        dashboard_split(
            ui,
            320.0,
            20.0,
            |ui| {
                ui.label(
                    egui::RichText::new(format_bytes(app.summary.bytes_observed))
                        .size(36.0)
                        .strong(),
                );
                ui.add_space(6.0);
                ui.label(
                        egui::RichText::new(app.t(
                            "扫描中首页只保留当前态势，不提前给最终结论。",
                            "While scanning, the overview stays focused on current state instead of premature conclusions.",
                        ))
                        .text_style(egui::TextStyle::Small)
                        .color(ui.visuals().weak_text_color()),
                    );
                ui.add_space(12.0);
                stat_row(
                    ui,
                    app.t("当前处理路径", "Current Path"),
                    &current_path,
                    app.scan_health_summary().as_str(),
                );
            },
            |ui| {
                ui.label(egui::RichText::new(app.t("扫描态势", "Scan Status")).strong());
                ui.add_space(6.0);
                stat_row(
                    ui,
                    app.t("扫描覆盖率", "Coverage"),
                    &coverage_label,
                    app.t("按卷容量估算", "Estimated against volume size"),
                );
                ui.add_space(8.0);
                stat_row(
                    ui,
                    app.t("错误", "Errors"),
                    &format_count(app.summary.error_count),
                    app.t("当前已累计的问题项", "Issues accumulated so far"),
                );
                ui.add_space(8.0);
                stat_row(
                    ui,
                    app.t("已观察体积", "Observed Bytes"),
                    &format_bytes(app.summary.bytes_observed),
                    app.t(
                        "这是实时增量状态，不是最终结论。",
                        "This is live incremental state, not the final conclusion.",
                    ),
                );
            },
        );
    });
}

pub(super) fn render_overview_metrics_strip(app: &DirOtterNativeApp, ui: &mut egui::Ui) {
    let cards = if let Some((used, free, total)) = app.volume_numbers() {
        [
            (
                app.t("磁盘已用", "Used"),
                format_bytes(used),
                format!(
                    "{} {}",
                    format_bytes(total),
                    app.t("总容量", "total capacity")
                ),
                river_teal(),
            ),
            (
                app.t("磁盘可用", "Free"),
                format_bytes(free),
                app.t("当前卷剩余可用空间", "Remaining free space on this volume")
                    .to_string(),
                info_blue(),
            ),
            (
                app.t("已扫描体积", "Observed"),
                format_bytes(app.summary.bytes_observed),
                app.t(
                    "本次扫描已经确认的文件体积",
                    "File bytes already confirmed in this scan",
                )
                .to_string(),
                success_green(),
            ),
            (
                app.t("错误", "Errors"),
                format_count(app.summary.error_count),
                app.t("无法读取或被跳过的路径", "Unreadable or skipped paths")
                    .to_string(),
                if app.summary.error_count > 0 {
                    danger_red()
                } else {
                    egui::Color32::from_rgb(0x5F, 0x8D, 0x96)
                },
            ),
        ]
    } else {
        [
            (
                app.t("文件", "Files"),
                format_count(app.summary.scanned_files),
                app.t("已发现文件数", "Files discovered").to_string(),
                river_teal(),
            ),
            (
                app.t("目录", "Folders"),
                format_count(app.summary.scanned_dirs),
                app.t("已遍历目录数", "Folders traversed").to_string(),
                info_blue(),
            ),
            (
                app.t("已扫描体积", "Observed"),
                format_bytes(app.summary.bytes_observed),
                app.t(
                    "本次扫描已经确认的文件体积",
                    "File bytes already confirmed in this scan",
                )
                .to_string(),
                success_green(),
            ),
            (
                app.t("错误", "Errors"),
                format_count(app.summary.error_count),
                app.t("无法读取或被跳过的路径", "Unreadable or skipped paths")
                    .to_string(),
                if app.summary.error_count > 0 {
                    danger_red()
                } else {
                    egui::Color32::from_rgb(0x5F, 0x8D, 0x96)
                },
            ),
        ]
    };
    if ui.available_width() >= 760.0 {
        dashboard_metric_row(ui, &cards);
    } else if ui.available_width() >= 620.0 {
        dashboard_metric_row(ui, &cards[..2]);
        ui.add_space(12.0);
        dashboard_metric_row(ui, &cards[2..]);
    } else {
        for card in cards {
            dashboard_metric_tile(ui, card.0, &card.1, &card.2, card.3);
            ui.add_space(12.0);
        }
    }
}

pub(super) fn render_scan_target_card(app: &mut DirOtterNativeApp, ui: &mut egui::Ui) {
    surface_frame(ui)
        .inner_margin(egui::Margin::symmetric(20., 18.))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.add_enabled_ui(!app.delete_active(), |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        egui::RichText::new(app.t("扫描设置", "Scan Setup"))
                            .size(18.)
                            .strong(),
                    );
                    ui.add_space(8.);
                    for volume in &app.available_volumes {
                        let selected = app.root_input.eq_ignore_ascii_case(&volume.mount_point);
                        let name = short_volume_label(volume);
                        let label = format!("{}   {}", name, format_bytes(volume.total_bytes));
                        if sized_selectable(ui, 132., selected, &label)
                            .on_hover_text(format!(
                                "{}   {} {}",
                                volume.name,
                                app.t("磁盘可用", "Free"),
                                format_bytes(volume.available_bytes)
                            ))
                            .clicked()
                        {
                            app.root_input.clone_from(&volume.mount_point);
                        }
                    }
                });
                ui.add_space(4.);
                let hint = app.t("例如 D:\\Projects", "For example D:\\Projects");
                ui.horizontal(|ui| {
                    ui.strong(app.t("根目录", "Root path"));
                    let width = ui.available_width();
                    ui.add_sized(
                        [width, CONTROL_HEIGHT],
                        egui::TextEdit::singleline(&mut app.root_input)
                            .hint_text(hint)
                            .desired_width(width),
                    );
                });
                ui.separator();
                ui.horizontal(|ui| {
                    let w = ((ui.available_width() - 220.) / 3.).min(180.);
                    for mode in [ScanMode::Quick, ScanMode::Deep, ScanMode::LargeDisk] {
                        if sized_selectable(ui, w, app.scan_mode == mode, app.scan_mode_title(mode))
                            .on_hover_text(app.scan_mode_note())
                            .clicked()
                        {
                            app.set_scan_mode(mode);
                        }
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .add_enabled_ui(!app.root_input.trim().is_empty(), |ui| {
                                sized_primary_button(ui, 166., app.t("开始扫描", "Start Scan"))
                            })
                            .inner
                            .clicked()
                        {
                            app.start_scan_for_root(app.root_input.trim().to_owned());
                        }
                    });
                });
                ui.small(app.scan_mode_description(app.scan_mode));
            });
        });
    ui.add_space(6.);
}
