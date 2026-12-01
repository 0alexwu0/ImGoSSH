//! The import workflow: persistent source rail, location selection, then a
//! compact connection table. Warnings are inspected on demand, never repeated
//! as paragraphs between every row.
use egui::{Align, Color32, Context, Layout, RichText, Sense, Ui, UiBuilder, Vec2};
use egui_extras::{Column, TableBuilder};

use super::{Action, ImportDialog};
use crate::{
    config::Store,
    import::{Location, Source},
    t,
    ui::theme,
};

impl ImportDialog {
    pub(super) fn header(&self, ui: &mut Ui) {
        let accent = theme::accent(ui);
        ui.horizontal(|ui| {
            ui.label(RichText::new(t!("Import SSH sessions")).size(23.0).strong());
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let step = if self.report.is_some() {
                    t!("02  Review connections")
                } else {
                    t!("01  Choose configuration")
                };
                theme::badge(ui, step, accent, ui.visuals().selection.bg_fill);
            });
        });
        ui.label(
            RichText::new(t!("Move your connections and groups into ImGoSSH."))
                .size(12.0)
                .color(theme::muted(ui)),
        );
    }

    pub(super) fn workspace(&mut self, ui: &mut Ui, ctx: &Context, store: &mut Store, height: f32) {
        let (rect, _) =
            ui.allocate_exact_size(Vec2::new(ui.available_width(), height), Sense::hover());
        let rail_width = if rect.width() < 820.0 { 146.0 } else { 172.0 };
        let rail =
            egui::Rect::from_min_max(rect.min, egui::pos2(rect.min.x + rail_width, rect.max.y));
        let work = egui::Rect::from_min_max(egui::pos2(rail.max.x + 22.0, rect.min.y), rect.max);
        let mut left = ui.new_child(
            UiBuilder::new()
                .id_salt("import-source-rail")
                .max_rect(rail)
                .layout(Layout::top_down(Align::Min)),
        );
        left.set_clip_rect(rail);
        self.sources(&mut left, ctx);
        let mut right = ui.new_child(
            UiBuilder::new()
                .id_salt("import-workspace")
                .max_rect(work)
                .layout(Layout::top_down(Align::Min)),
        );
        right.set_clip_rect(work);
        if let Some(report) = &mut self.report {
            report.refresh_duplicates(&store.sessions);
        }
        if self.report.is_some() {
            self.preview(&mut right, store);
        } else {
            self.locations(&mut right, ctx);
        }
    }

    fn sources(&mut self, ui: &mut Ui, ctx: &Context) {
        let fill = ui.visuals().panel_fill;
        egui::Frame::new()
            .fill(fill)
            .corner_radius(10)
            .inner_margin(10)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.set_height((ui.available_height() - 20.0).max(60.0));
                ui.label(
                    RichText::new(t!("Import from"))
                        .small()
                        .strong()
                        .color(theme::muted(ui)),
                );
                ui.add_space(8.0);
                egui::ScrollArea::vertical()
                    .id_salt("import-tools")
                    .auto_shrink([false, false])
                    .max_height(ui.available_height())
                    .show(ui, |ui| {
                        ui.add_enabled_ui(self.worker.is_none(), |ui| {
                            for source in Source::ALL {
                                let selected = source == self.source;
                                let button = egui::Button::selectable(
                                    selected,
                                    RichText::new(source.label()).size(13.0).strong(),
                                )
                                .min_size(Vec2::new(ui.available_width(), 36.0))
                                .corner_radius(7);
                                let response = ui.add(button).on_hover_text(format_label(source));
                                if selected {
                                    let x = response.rect.left() + 2.0;
                                    ui.painter().line_segment(
                                        [
                                            egui::pos2(x, response.rect.top() + 9.0),
                                            egui::pos2(x, response.rect.bottom() - 9.0),
                                        ],
                                        (2.0, theme::accent(ui)),
                                    );
                                }
                                if response.clicked() && !selected {
                                    self.source = source;
                                    self.search(ctx, None);
                                }
                                ui.add_space(3.0);
                            }
                        });
                    });
            });
    }

    fn locations(&mut self, ui: &mut Ui, ctx: &Context) {
        section_title(ui, self.source.label(), format_label(self.source));
        ui.label(
            RichText::new(t!(
                "Choose a detected location or browse your configuration files."
            ))
            .color(theme::muted(ui)),
        );
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            ui.add_enabled_ui(self.worker.is_none(), |ui| {
                if ui.button(t!("Auto-find sessions")).clicked() {
                    self.search(ctx, None);
                }
                ui.menu_button(t!("Browse..."), |ui| {
                    if ui.button(t!("Select files...")).clicked() {
                        ui.close();
                        if let Some(paths) = rfd::FileDialog::new()
                            .set_title(t!("Import SSH sessions"))
                            .pick_files()
                        {
                            self.start(ctx, paths.into_iter().map(Location::Path).collect());
                        }
                    }
                    if ui.button(t!("Select directory...")).clicked() {
                        ui.close();
                        if let Some(path) = rfd::FileDialog::new()
                            .set_title(t!("Import SSH sessions"))
                            .pick_folder()
                        {
                            self.start(ctx, vec![Location::Path(path)]);
                        }
                    }
                    ui.separator();
                    if ui.button(t!("Search in...")).clicked() {
                        ui.close();
                        if let Some(root) = rfd::FileDialog::new()
                            .set_title(t!("Search for session locations"))
                            .pick_folder()
                        {
                            self.search(ctx, Some(root));
                        }
                    }
                });
            });
        });
        ui.add_space(8.0);
        let height = ui.available_height();
        egui::ScrollArea::vertical()
            .id_salt("import-configuration-list")
            .auto_shrink([false, false])
            .max_height(height)
            .show(ui, |ui| {
                self.messages(ui);
                if self.worker.is_some() {
                    empty_state(
                        ui,
                        if self.searching {
                            t!("Searching for session locations...")
                        } else {
                            t!("Reading configurations...")
                        },
                        t!("Your configurations are read locally."),
                        true,
                    );
                } else if self.found.is_empty() {
                    empty_state(
                        ui,
                        t!("No configuration selected"),
                        t!("Use automatic discovery, or browse to a session file or folder."),
                        false,
                    );
                } else {
                    ui.label(
                        RichText::new(t!("Found {0} session locations", self.found.len()))
                            .small()
                            .color(theme::muted(ui)),
                    );
                    ui.add_space(6.0);
                    for (index, found) in self.found.iter_mut().enumerate() {
                        ui.push_id(index, |ui| {
                            let selected = found.selected;
                            let fill = if selected {
                                ui.visuals().selection.bg_fill.gamma_multiply(0.35)
                            } else {
                                ui.visuals().extreme_bg_color
                            };
                            let stroke = if selected {
                                theme::accent(ui).gamma_multiply(0.6)
                            } else {
                                theme::border(ui)
                            };
                            egui::Frame::new()
                                .fill(fill)
                                .stroke((1.0, stroke))
                                .corner_radius(8)
                                .inner_margin(12)
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.horizontal(|ui| {
                                        ui.checkbox(&mut found.selected, "");
                                        let available = ui.available_width();
                                        ui.allocate_ui_with_layout(
                                            Vec2::new(available, 42.0),
                                            Layout::top_down(Align::Min),
                                            |ui| {
                                                let label = found.location.label();
                                                let title = location_title(&found.location);
                                                ui.add(
                                                    egui::Label::new(RichText::new(title).strong())
                                                        .truncate(),
                                                );
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(&label)
                                                            .small()
                                                            .color(theme::muted(ui)),
                                                    )
                                                    .truncate(),
                                                )
                                                .on_hover_text(label);
                                            },
                                        );
                                    });
                                });
                            ui.add_space(6.0);
                        });
                    }
                }
                ui.add_space(12.0);
                egui::CollapsingHeader::new(t!("Supported files and common locations")).show(
                    ui,
                    |ui| {
                        ui.label(
                            RichText::new(self.source.hint())
                                .small()
                                .color(theme::muted(ui)),
                        );
                    },
                );
            });
    }

    fn preview(&mut self, ui: &mut Ui, store: &Store) {
        section_title(ui, t!("Connection preview"), self.source.label());
        self.messages(ui);
        let report = self.report.as_mut().unwrap();
        let duplicate_count = report.candidates.iter().filter(|c| c.duplicate).count();
        let warning_count = report
            .candidates
            .iter()
            .filter(|c| !c.warnings.is_empty() && !c.duplicate)
            .count();
        ui.horizontal_wrapped(|ui| {
            summary(
                ui,
                t!("{0} available", report.candidates.len() - duplicate_count),
                theme::tones(ui).0,
            );
            summary(ui, t!("{0} duplicates", duplicate_count), theme::muted(ui));
            summary(ui, t!("{0} need review", warning_count), theme::tones(ui).1);
        });
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            let search_width = (ui.available_width() - 156.0).max(100.0);
            ui.add_sized(
                [search_width, 28.0],
                theme::field(&mut self.filter).hint_text(t!("Filter connections...")),
            );
            if theme::ghost(ui, t!("Select all")).clicked() {
                report.mark_duplicates(&store.sessions);
            }
            if theme::ghost(ui, t!("Select none")).clicked() {
                for candidate in &mut report.candidates {
                    candidate.selected = false;
                }
            }
        });
        if self.source == Source::FinalShell {
            ui.add_enabled(
                store.config.store_passwords,
                egui::Checkbox::new(
                    &mut self.passwords,
                    t!("Import supported FinalShell passwords"),
                ),
            )
            .on_hover_text(if store.config.store_passwords {
                t!("Your configurations are read locally.")
            } else {
                t!("Password saving is disabled in settings; imported passwords will be omitted.")
            });
        }
        if !report.warnings.is_empty() || report.skipped > 0 {
            egui::CollapsingHeader::new(t!(
                "File notices ({0})",
                report.warnings.len() + report.skipped
            ))
            .show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .id_salt("import-file-notices")
                    .max_height(70.0)
                    .show(ui, |ui| {
                        ui.small(t!(
                            "{0} invalid or unsupported entries skipped.",
                            report.skipped
                        ));
                        for warning in &report.warnings {
                            ui.small(warning);
                        }
                    });
            });
        }
        ui.add_space(5.0);
        let query = self.filter.trim().to_lowercase();
        let rows: Vec<_> = report
            .candidates
            .iter()
            .enumerate()
            .filter(|(_, c)| {
                query.is_empty()
                    || [
                        &c.session.name,
                        &c.session.host,
                        &c.session.username,
                        &c.session.folder,
                    ]
                    .iter()
                    .any(|s| s.to_lowercase().contains(&query))
            })
            .map(|(i, _)| i)
            .collect();
        let detail_height = if self.details.is_some() { 100.0 } else { 0.0 };
        let show_folder = ui.available_width() > 620.0;
        let table_height = (ui.available_height() - detail_height - 28.0).max(40.0);
        let mut table = TableBuilder::new(ui)
            .id_salt("import-connections")
            .striped(true)
            .cell_layout(Layout::left_to_right(Align::Center))
            .auto_shrink([false, false])
            .max_scroll_height(table_height)
            .min_scrolled_height(table_height)
            .column(Column::exact(24.0))
            .column(Column::remainder().at_least(70.0).clip(true))
            .column(Column::remainder().at_least(90.0).clip(true));
        if show_folder {
            table = table.column(Column::remainder().at_least(70.0).clip(true));
        }
        table
            .column(Column::exact(76.0))
            .header(26.0, |mut row| {
                row.col(|_| {});
                row.col(|ui| {
                    table_heading(ui, t!("Name"));
                });
                row.col(|ui| {
                    table_heading(ui, t!("Connection"));
                });
                if show_folder {
                    row.col(|ui| {
                        table_heading(ui, t!("Session group"));
                    });
                }
                row.col(|ui| {
                    table_heading(ui, t!("Status"));
                });
            })
            .body(|body| {
                body.rows(44.0, rows.len(), |mut row| {
                    let index = rows[row.index()];
                    let c = &mut report.candidates[index];
                    row.col(|ui| {
                        ui.add_enabled(!c.duplicate, egui::Checkbox::new(&mut c.selected, ""));
                    });
                    row.col(|ui| {
                        let name = |ui: &mut Ui| {
                            ui.add(
                                egui::Label::new(RichText::new(&c.session.name).strong())
                                    .truncate(),
                            )
                            .on_hover_text(&c.session.name);
                        };
                        if !show_folder && !c.session.folder.is_empty() {
                            ui.vertical(|ui| {
                                name(ui);
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(&c.session.folder)
                                            .small()
                                            .color(theme::muted(ui)),
                                    )
                                    .truncate(),
                                );
                            });
                        } else {
                            name(ui);
                        }
                    });
                    row.col(|ui| {
                        let target = c.session.target();
                        ui.add(
                            egui::Label::new(RichText::new(&target).monospace().size(11.5))
                                .truncate(),
                        )
                        .on_hover_text(target);
                    });
                    if show_folder {
                        row.col(|ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&c.session.folder)
                                        .small()
                                        .color(theme::muted(ui)),
                                )
                                .truncate(),
                            )
                            .on_hover_text(&c.session.folder);
                        });
                    }
                    row.col(|ui| {
                        if c.duplicate {
                            ui.label(
                                RichText::new(t!("Duplicate connection"))
                                    .small()
                                    .color(theme::muted(ui)),
                            )
                            .on_hover_text(t!("Duplicate connection; skipped."));
                        } else if !c.warnings.is_empty() {
                            let response = theme::ghost(
                                ui,
                                RichText::new(t!("Review"))
                                    .small()
                                    .color(theme::tones(ui).1),
                            );
                            if response.on_hover_text(c.warnings.join("\n")).clicked() {
                                self.details = if self.details == Some(index) {
                                    None
                                } else {
                                    Some(index)
                                };
                            }
                        } else {
                            ui.label(
                                RichText::new(t!("Importable"))
                                    .small()
                                    .color(theme::tones(ui).0),
                            );
                        }
                    });
                });
            });
        if rows.is_empty() {
            ui.small(t!("No matching connections."));
        }
        if let Some(index) = self.details {
            if let Some(candidate) = report.candidates.get(index) {
                ui.add_space(6.0);
                egui::Frame::new()
                    .fill(ui.visuals().faint_bg_color)
                    .corner_radius(7)
                    .inner_margin(10)
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(t!("Review before connecting"))
                                    .small()
                                    .strong(),
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if theme::ghost(ui, "×").clicked() {
                                    self.details = None;
                                }
                            });
                        });
                        egui::ScrollArea::vertical()
                            .id_salt("import-connection-details")
                            .max_height(48.0)
                            .show(ui, |ui| {
                                for warning in &candidate.warnings {
                                    ui.label(
                                        RichText::new(warning).small().color(theme::tones(ui).1),
                                    );
                                }
                            });
                    });
            }
        }
    }

    fn messages(&self, ui: &mut Ui) {
        for (message, color) in [
            (&self.notice, theme::tones(ui).0),
            (&self.error, theme::tones(ui).2),
        ] {
            if let Some(message) = message {
                egui::Frame::new()
                    .fill(color.gamma_multiply(0.1))
                    .stroke((1.0, color.gamma_multiply(0.4)))
                    .corner_radius(7)
                    .inner_margin(9)
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.label(RichText::new(message).color(color));
                    });
                ui.add_space(6.0);
            }
        }
    }

    pub(super) fn footer(&mut self, ui: &mut Ui, ctx: &Context, store: &mut Store) -> Action {
        let selected = self
            .report
            .as_ref()
            .map_or(0, |r| r.candidates.iter().filter(|c| c.selected).count());
        let review = self.report.is_some();
        let locations: Vec<_> = self
            .found
            .iter()
            .filter(|f| f.selected)
            .map(|f| f.location.clone())
            .collect();
        let ready = self.worker.is_none()
            && if review {
                selected > 0 && store.sessions_writable()
            } else {
                !locations.is_empty()
            };
        let mut action = Action::Keep;
        ui.horizontal(|ui| {
            let left_width = (ui.available_width() - 280.0).max(60.0);
            ui.allocate_ui_with_layout(
                Vec2::new(left_width, 36.0),
                Layout::left_to_right(Align::Center),
                |ui| {
                    if review {
                        if theme::ghost(ui, t!("Back to locations")).clicked() {
                            self.report = None;
                            self.details = None;
                            self.error = None;
                        }
                    } else {
                        ui.label(
                            RichText::new(t!("Existing sessions are kept."))
                                .small()
                                .color(theme::muted(ui)),
                        );
                    }
                    if !store.sessions_writable() {
                        ui.label(
                            RichText::new(t!("Sessions are locked"))
                                .small()
                                .color(theme::tones(ui).1),
                        )
                        .on_hover_text(t!(
                            "Unlock saved sessions or resolve the storage error before importing."
                        ));
                    }
                },
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let label = if review {
                    t!("Import selected ({0})", selected)
                } else {
                    t!("Read and preview").into()
                };
                if ui
                    .add_enabled_ui(ready, |ui| theme::primary(ui, label))
                    .inner
                    .clicked()
                {
                    if review {
                        if store.session_encryption_undecided() {
                            action = Action::ChooseEncryption;
                        } else if let Some(report) = &self.report {
                            match report.apply(store, self.passwords) {
                                Ok(count) => {
                                    self.notice = Some(t!("Imported {0} connections.", count));
                                    self.error = None;
                                    self.report = None;
                                }
                                Err(error) => self.error = Some(format!("{error:#}")),
                            }
                        }
                    } else {
                        self.start(ctx, locations);
                    }
                }
                if ui.button(t!("Close")).clicked() {
                    action = Action::Close;
                }
            });
        });
        action
    }
}

fn section_title(ui: &mut Ui, title: &str, tag: &str) {
    ui.horizontal(|ui| {
        ui.label(RichText::new(title).size(18.0).strong());
        theme::badge(ui, tag, theme::muted(ui), ui.visuals().faint_bg_color);
    });
}

fn summary(ui: &mut Ui, label: String, color: Color32) {
    theme::dot(ui, color);
    ui.label(RichText::new(label).small().color(theme::muted(ui)));
    ui.add_space(6.0);
}

fn table_heading(ui: &mut Ui, label: &str) {
    ui.label(
        RichText::new(label)
            .small()
            .strong()
            .color(theme::muted(ui)),
    );
}

fn empty_state(ui: &mut Ui, title: &str, description: &str, busy: bool) {
    ui.add_space(22.0);
    ui.vertical_centered(|ui| {
        if busy {
            ui.spinner();
        } else {
            let (rect, _) = ui.allocate_exact_size(Vec2::new(44.0, 38.0), Sense::hover());
            let color = theme::muted(ui).gamma_multiply(0.6);
            let p = ui.painter();
            let box_rect = rect.shrink2(Vec2::new(4.0, 8.0));
            p.rect_stroke(box_rect, 4, (1.5, color), egui::StrokeKind::Inside);
            p.line_segment(
                [
                    box_rect.left_top() + Vec2::new(0.0, 5.0),
                    box_rect.right_top() + Vec2::new(0.0, 5.0),
                ],
                (1.5, color),
            );
        }
        ui.add_space(8.0);
        ui.label(RichText::new(title).strong());
        ui.label(RichText::new(description).small().color(theme::muted(ui)));
    });
    ui.add_space(14.0);
}

fn location_title(location: &Location) -> String {
    match location {
        Location::Path(path) => path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned(),
        #[cfg(windows)]
        Location::PuttyRegistry => t!("PuTTY saved sessions").into(),
    }
}

fn format_label(source: Source) -> &'static str {
    match source {
        Source::FinalShell => "JSON / ZIP",
        Source::OpenSsh => "SSH config",
        Source::Xshell => ".xsh",
        Source::Putty => t!("Registry / .reg"),
        Source::MobaXterm => ".ini / .mxtsessions",
        Source::WindTerm => "user.sessions",
        Source::SecureCrt => ".ini",
    }
}
