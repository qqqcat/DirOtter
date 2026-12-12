use super::*;

pub(super) fn ui_duplicates(app: &mut DirOtterNativeApp, ui: &mut egui::Ui) {
    ui.set_width(ui.available_width());
    ui.set_max_width(ui.available_width());
    ui.horizontal_wrapped(|ui| {
        ui.heading(app.t("重复文件", "Duplicate Files"));
        ui.add_space(14.0);
        let (groups, files, waste) = (
            app.duplicates.groups.len(),
            app.duplicates.total_duplicate_files,
            app.duplicates.total_reclaimable_bytes,
        );
        for (label, value) in [
            (
                app.t("重复组数", "Duplicate Groups"),
                format_count(groups as u64),
            ),
            (
                app.t("重复文件数", "Duplicate Files"),
                format_count(files as u64),
            ),
            (
                app.t("可释放空间", "Reclaimable Space"),
                format_bytes(waste),
            ),
        ] {
            ui.label(label);
            ui.strong(value);
            ui.add_space(10.0);
        }
    });
    ui.add_space(6.0);
    if app.scan_active() {
        ui.label(app.t(
            "先完成一次扫描后再进入重复文件审阅。",
            "Complete a scan first before opening duplicate review.",
        ));
        return;
    }

    if app.delete_active() && app.store.is_none() {
        tone_banner(
            ui,
            app.t("重复文件页面等待结果同步", "Duplicate Review Is Waiting For Result Sync"),
            app.t(
                "后台删除或结果同步仍在进行。同步完成后会自动恢复重复文件分组。",
                "Background deletion or result synchronization is still running. Duplicate groups will return automatically after the sync completes.",
            ),
        );
        return;
    }

    if app.can_reload_result_store_from_cache() {
        app.begin_result_store_load_if_needed();
    }

    if app.result_store_load_active() {
        tone_banner(
            ui,
            app.t("正在后台载入结果快照", "Loading Saved Result Snapshot"),
            app.t(
                "重复文件页面会在结果快照准备好之后再开始后台校验。",
                "The duplicate review will begin background verification after the saved result snapshot is ready.",
            ),
        );
        return;
    }

    if app.store.is_none() && !app.duplicates.review_completed {
        tone_banner(
            ui,
            app.t("还没有可用结果", "No Completed Result Yet"),
            app.t(
                "先完成一次扫描后再进入重复文件审阅。",
                "Complete a scan first before opening duplicate review.",
            ),
        );
        return;
    }

    let enabled = !app.delete_active() && app.duplicates.pending_delete.is_none();
    ui.add_enabled_ui(enabled, |ui| {
        ui.horizontal_wrapped(|ui| {
            for (mode, label) in [
                (DuplicateReviewMode::Full, app.t("完整去重", "Full Review")),
                (
                    DuplicateReviewMode::Quick,
                    app.t("快速去重", "Quick Dedupe"),
                ),
            ] {
                if ui
                    .selectable_label(app.duplicates.review_mode == mode, label)
                    .clicked()
                {
                    app.set_duplicate_review_mode(mode);
                }
            }
            ui.separator();
            ui.label(match app.duplicates.review_mode {
                DuplicateReviewMode::Full => app.t(
                    "比对所有非空文件，每组至少保留一份",
                    "Compare all non-empty files and keep at least one copy per group",
                ),
                DuplicateReviewMode::Quick => app.t(
                    "比对至少 256 KiB 的文件，跳过系统和程序依赖",
                    "Compare files of 256 KiB or more, skipping system files and app dependencies",
                ),
            });
        });
    });
    app.start_duplicate_scan_if_needed();
    if let Some(session) = app.duplicate_scan_session.as_ref() {
        let snapshot = session.snapshot();
        ui.separator();
        ui.horizontal_top(|ui| {
            ui.vertical(|ui| {
                if ui
                    .add_enabled(enabled, egui::Button::new(app.t("停止扫描", "Stop Scan")))
                    .clicked()
                {
                    app.finish_review(true);
                }
            });
            if snapshot.candidate_groups_total == 0 {
                ui.spinner();
                ui.label(app.t("正在整理候选分组…", "Preparing candidate groups..."));
                return;
            }
            ui.columns(3, |columns| {
                let count = |n: usize| format_count(n as u64);
                for (column, (label, done, total, fraction)) in columns.iter_mut().zip([
                    (
                        app.t("候选文件", "Candidate Files"),
                        count(snapshot.candidate_files_processed),
                        count(snapshot.candidate_files_total),
                        snapshot.candidate_files_processed as f32
                            / snapshot.candidate_files_total.max(1) as f32,
                    ),
                    (
                        app.t("候选体积", "Candidate size"),
                        format_bytes(snapshot.candidate_bytes_processed),
                        format_bytes(snapshot.candidate_bytes_total),
                        snapshot.candidate_bytes_processed as f32
                            / snapshot.candidate_bytes_total.max(1) as f32,
                    ),
                    (
                        app.t("候选组", "Candidate Groups"),
                        count(snapshot.candidate_groups_processed),
                        count(snapshot.candidate_groups_total),
                        snapshot.candidate_groups_processed as f32
                            / snapshot.candidate_groups_total as f32,
                    ),
                ]) {
                    column.spacing_mut().item_spacing.y = 4.0;
                    column.label(format!(
                        "{}  {} / {}   {:.1}%",
                        label,
                        done,
                        total,
                        fraction * 100.0
                    ));
                    column.add(
                        egui::ProgressBar::new(fraction)
                            .fill(river_teal())
                            .desired_width(column.available_width()),
                    );
                }
            });
        });
        if app.duplicates.groups.is_empty() {
            return;
        }
    } else if app.duplicates.stopped {
        ui.horizontal_wrapped(|ui| {
            ui.label(app.t(
                "已停止，仅显示已校验的结果",
                "Stopped. Showing verified results only.",
            ));
            if ui
                .add_enabled(
                    enabled,
                    egui::Button::new(app.t("重新校验", "Verify again")),
                )
                .clicked()
            {
                app.reset_duplicate_review();
                app.start_duplicate_scan_if_needed();
            }
        });
        if app.duplicates.groups.is_empty() {
            return;
        }
    }
    ui.add_enabled_ui(enabled, |ui| review_list(app, ui));
}

fn review_list(app: &mut DirOtterNativeApp, ui: &mut egui::Ui) {
    ui.horizontal_wrapped(|ui| {
        if app.duplicate_scan_session.is_none() {
            for (sort, label) in [
                (
                    DuplicateSort::Waste,
                    app.t("按可释放空间", "By Reclaimable Space"),
                ),
                (DuplicateSort::Size, app.t("按文件大小", "By File Size")),
            ] {
                if ui
                    .selectable_label(app.duplicates.sort == Some(sort), label)
                    .clicked()
                {
                    app.duplicates.sort = Some(sort);
                    app.sort_duplicate_groups();
                    app.duplicates.rebuild_rows();
                }
            }
            ui.separator();
        }
        let large = format!("{} ≥ 256 MB", app.t("只看大文件", "Large Files Only"));
        if ui
            .checkbox(&mut app.duplicates.show_large_only, large)
            .changed()
        {
            app.clear_duplicate_selection();
            app.duplicates.rebuild_rows();
        }
        if app.duplicates.show_large_only {
            ui.label(format!(
                "{} / {}",
                app.duplicates.visible_groups,
                app.duplicates.groups.len()
            ));
        }
        let collapse = !app.duplicates.expanded_group_ids.is_empty();
        let label = if collapse {
            app.t("全部收起", "Collapse All")
        } else {
            app.t("展开全部", "Expand All")
        };
        if ui.button(label).clicked() {
            app.duplicates.collapse_new_groups = collapse;
            if collapse {
                app.duplicates.expanded_group_ids.clear();
            } else {
                app.duplicates.expanded_group_ids =
                    app.duplicates.groups.iter().map(|g| g.id).collect();
            }
            app.duplicates.rebuild_rows();
        }
    });
    ui.horizontal_wrapped(|ui| {
        let (_, files, bytes) = app.duplicate_delete_totals();
        ui.add_enabled_ui(files > 0, |ui| {
            if sized_danger_button(ui, 150.0, app.t("删除选中", "Delete Selected")).clicked() {
                app.queue_duplicate_delete_review();
            }
        });
        if ui
            .button(app.t("自动选择建议", "Auto Select Suggested"))
            .clicked()
        {
            app.reset_duplicate_selection_to_recommended();
        }
        if ui.button(app.t("清空选择", "Clear Selection")).clicked() {
            app.clear_duplicate_selection();
        }
        ui.separator();
        ui.strong(format!(
            "{} {}   ·   {} {}",
            files,
            app.t("个文件待删除", "files to delete"),
            app.t("预计释放", "estimated reclaim"),
            format_bytes(bytes)
        ));
    });
    ui.separator();
    let height = ui.available_height().max(60.0);
    let mut single = None;
    let mut rebuild = false;
    let mut open = None;
    ui.scope(|ui| {
            ui.spacing_mut().item_spacing.y=2.0;
            egui::ScrollArea::vertical().id_source(("duplicates",app.duplicates.show_large_only))
                .max_height(height).auto_shrink([false;2])
                .show_rows(ui,40.0,app.duplicates.rows.len().max(1),|ui,range| {
                    if app.duplicates.rows.is_empty() {
                        ui.label(if app.duplicates.show_large_only {
                            app.t("没有符合筛选条件的重复组","No groups match this filter")
                        } else if app.duplicates.review_mode==DuplicateReviewMode::Quick {
                            app.t("当前快照里没有达到快速去重门槛的重复组。你可以切到“完整去重”查看更多中小型重复文件。",
                                "No duplicate groups in the current snapshot meet the quick dedupe thresholds. Switch to Full Review to inspect more medium and small duplicate files.")
                        } else {app.t("没有重复文件组","No Duplicate Groups")});
                        return;
                    }
                    for row in range {
                        render_row(app,ui,row,&mut open,&mut rebuild,&mut single);
                    }
                });
        });
    if rebuild {
        app.duplicates.rebuild_rows();
    }
    if let Some(path) = open {
        app.select_path(&path, SelectionSource::Duplicate);
        app.open_duplicate_file_location(&path);
    }
    if let Some((group, copy)) = single {
        app.queue_duplicate_copy_review(group, copy);
    }
}

fn render_row(
    app: &mut DirOtterNativeApp,
    ui: &mut egui::Ui,
    row: usize,
    open: &mut Option<String>,
    rebuild: &mut bool,
    single: &mut Option<(usize, usize)>,
) {
    let (index, copy) = app.duplicates.rows[row];
    let group = &app.duplicates.groups[index];
    let id = group.id;
    let allowed = app.duplicates.can_delete_from(group);
    let selection = &app.duplicates.selections[&id];
    let fill = if copy.is_none() {
        ui.visuals().widgets.inactive.bg_fill
    } else if copy.is_some_and(|i| selection.delete[i]) {
        danger_red().linear_multiply(0.12)
    } else {
        ui.visuals().faint_bg_color
    };
    egui::Frame::default().fill(fill).show(ui, |ui| {
        ui.horizontal(|ui| {
            let group = &app.duplicates.groups[index];
            ui.set_height(40.0);
            ui.set_width(ui.available_width());
            ui.add_space(6.0);
            if let Some(i) = copy {
                let file = &group.files[i];
                let keep = app.duplicates.selections[&id].keep == i;
                let mut checked = app.duplicates.selections[&id].delete[i];
                if ui
                    .add_enabled(allowed && !keep, egui::Checkbox::new(&mut checked, ""))
                    .on_hover_text(app.t("删除选中", "Delete Selected"))
                    .changed()
                {
                    app.duplicates.selections.get_mut(&id).unwrap().delete[i] = checked;
                    app.duplicates.selection_totals_dirty = true;
                }
                if ui.radio(keep, app.t("保留", "Keep")).clicked() {
                    app.duplicates.selections.get_mut(&id).unwrap().keep_copy(i);
                    app.duplicates.selection_totals_dirty = true;
                }
                let (location, color) = duplicate_location_badge(app, file.location);
                let info = format!(
                    "{}\n{}   {} {}   {} {}  {} {}",
                    file.path,
                    location,
                    app.t("修改时间", "Modified"),
                    duplicate_modified_label(app, file.modified_unix_secs),
                    app.t("保留评分", "Keep score"),
                    file.keep_score,
                    if file.hidden {
                        app.t("隐藏", "Hidden")
                    } else {
                        ""
                    },
                    if file.system {
                        app.t("系统", "System")
                    } else {
                        ""
                    }
                );
                let w = (ui.available_width()
                    - if file.location == dirotter_dup::DuplicateLocation::Other {
                        320.0
                    } else {
                        400.0
                    })
                .max(100.0);
                if ui
                    .allocate_ui_with_layout(
                        egui::vec2(w, 34.0),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            ui.add(
                                egui::Label::new(truncate_middle(&file.path, (w / 7.5) as usize))
                                    .truncate()
                                    .sense(egui::Sense::click()),
                            )
                        },
                    )
                    .inner
                    .on_hover_text(info)
                    .clicked()
                    && allowed
                    && !keep
                {
                    app.duplicates.selections.get_mut(&id).unwrap().delete[i] = !checked;
                    app.duplicates.selection_totals_dirty = true;
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add_enabled(
                            allowed && !keep,
                            egui::Button::new(app.t("删除此副本", "Delete this copy")),
                        )
                        .clicked()
                    {
                        *single = Some((index, i));
                    }
                    if ui.button(app.t("打开所在位置", "Open Location")).clicked() {
                        *open = Some(file.path.clone());
                    }
                    if file.location != dirotter_dup::DuplicateLocation::Other {
                        ui.colored_label(color, location);
                    }
                    if keep && group.recommended_keep_index == i {
                        ui.colored_label(
                            river_teal(),
                            app.t("推荐保留：", "Recommended keep:")
                                .trim_end_matches(['：', ':']),
                        );
                    }
                });
            } else {
                let count = app.duplicates.selections[&id]
                    .delete
                    .iter()
                    .filter(|&&v| v)
                    .count();
                let mut checked = count + 1 == group.files.len();
                if ui
                    .add_enabled(allowed, egui::Checkbox::new(&mut checked, ""))
                    .on_hover_text(app.t(
                        "删除本组的非保留副本",
                        "Delete non-keeper files in this group",
                    ))
                    .changed()
                {
                    app.duplicates
                        .selections
                        .get_mut(&id)
                        .unwrap()
                        .select_others(checked);
                    app.duplicates.selection_totals_dirty = true;
                }
                let expanded = app.duplicates.expanded_group_ids.contains(&id);
                let title = format!(
                    "{}  {} #{}    {} {}    ·    {}",
                    if expanded { "▼" } else { "▶" },
                    app.t("组", "Group"),
                    id,
                    group.files.len(),
                    app.t("个副本", "copies"),
                    format_bytes(group.size)
                );
                if ui.button(title).clicked() {
                    if expanded {
                        app.duplicates.expanded_group_ids.remove(&id);
                    } else {
                        app.duplicates.expanded_group_ids.insert(id);
                    }
                    *rebuild = true;
                }
                if count > 0 {
                    ui.strong(format!("{} / {}", count, group.files.len() - 1))
                        .on_hover_text(app.t("个文件待删除", "files to delete"));
                }
                ui.colored_label(
                    app.cleanup_risk_color(group.risk),
                    app.duplicate_safety_label(group.safety.class),
                )
                .on_hover_text(app.duplicate_safety_note(&group.safety));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.add_space(8.0);
                    ui.strong(format!(
                        "{}  {}",
                        app.t("可释放", "reclaimable"),
                        format_bytes(group.total_waste)
                    ));
                });
            }
        });
    });
}

fn duplicate_location_badge(
    app: &DirOtterNativeApp,
    location: dirotter_dup::DuplicateLocation,
) -> (&'static str, egui::Color32) {
    match location {
        dirotter_dup::DuplicateLocation::Documents => (app.t("文档", "Documents"), success_green()),
        dirotter_dup::DuplicateLocation::Downloads => (
            app.t("下载", "Downloads"),
            egui::Color32::from_rgb(0xD9, 0xA4, 0x41),
        ),
        dirotter_dup::DuplicateLocation::Desktop => (
            app.t("桌面", "Desktop"),
            egui::Color32::from_rgb(0x4D, 0x9C, 0xD3),
        ),
        dirotter_dup::DuplicateLocation::Pictures => (
            app.t("图片", "Pictures"),
            egui::Color32::from_rgb(0x52, 0xA7, 0x7A),
        ),
        dirotter_dup::DuplicateLocation::Videos => (
            app.t("视频", "Videos"),
            egui::Color32::from_rgb(0x4D, 0x9C, 0xD3),
        ),
        dirotter_dup::DuplicateLocation::Music => (
            app.t("音乐", "Music"),
            egui::Color32::from_rgb(0x8E, 0x87, 0xB8),
        ),
        dirotter_dup::DuplicateLocation::ProgramFiles => {
            (app.t("程序文件", "Program Files"), danger_red())
        }
        dirotter_dup::DuplicateLocation::Windows => (app.t("Windows", "Windows"), danger_red()),
        dirotter_dup::DuplicateLocation::Temp => (
            app.t("临时目录", "Temp"),
            egui::Color32::from_rgb(0xAA, 0x7A, 0x39),
        ),
        dirotter_dup::DuplicateLocation::Cache => (app.t("缓存", "Cache"), river_teal()),
        dirotter_dup::DuplicateLocation::AppData => (
            app.t("AppData", "AppData"),
            egui::Color32::from_rgb(0x8E, 0x87, 0xB8),
        ),
        dirotter_dup::DuplicateLocation::UserData => (
            app.t("用户目录", "User Folder"),
            egui::Color32::from_rgb(0x66, 0x9E, 0x7A),
        ),
        dirotter_dup::DuplicateLocation::Other => (
            app.t("其他", "Other"),
            egui::Color32::from_rgb(0x7C, 0x86, 0x8D),
        ),
    }
}

fn duplicate_modified_label(app: &DirOtterNativeApp, modified_unix_secs: Option<u64>) -> String {
    let Some(modified) = modified_unix_secs else {
        return app.t("未知", "Unknown").to_string();
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let age_days = now.saturating_sub(modified) / 86_400;
    if age_days == 0 {
        app.t("今天", "Today").to_string()
    } else {
        format!("{} {}", age_days, app.t("天前", "days ago"))
    }
}
