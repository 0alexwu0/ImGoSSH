use std::{
    path::PathBuf,
    sync::mpsc::{self, Receiver, TryRecvError},
};

use crate::{
    config::Store,
    import::{self, Report, Source},
    t,
};
use egui::Context;

#[derive(Default)]
pub(super) struct ImportDialog {
    source: Source,
    paths: Vec<PathBuf>,
    worker: Option<Receiver<anyhow::Result<Report>>>,
    report: Option<Report>,
    passwords: bool,
    notice: Option<String>,
    error: Option<String>,
}

pub(super) enum Action {
    Keep,
    Close,
    ChooseEncryption,
}

impl ImportDialog {
    pub fn show(&mut self, ctx: &Context, store: &mut Store) -> Action {
        if let Some(worker) = &self.worker {
            match worker.try_recv() {
                Ok(result) => {
                    self.worker = None;
                    match result {
                        Ok(mut report) => {
                            report.mark_duplicates(&store.sessions);
                            self.passwords = store.config.store_passwords;
                            self.report = Some(report);
                        }
                        Err(error) => self.error = Some(format!("{error:#}")),
                    }
                }
                Err(TryRecvError::Disconnected) => {
                    self.worker = None;
                    self.error = Some(t!("Import worker stopped unexpectedly.").into());
                }
                Err(TryRecvError::Empty) => {
                    ctx.request_repaint_after(std::time::Duration::from_millis(100));
                }
            }
        }
        let response = egui::Modal::new(egui::Id::new("session-import")).show(ctx, |ui| {
            ui.set_width((ctx.content_rect().width() - 64.0).clamp(300.0, 760.0));
            ui.heading(t!("Import SSH sessions"));
            egui::ScrollArea::vertical()
                .id_salt("import-body")
                .max_height((ctx.content_rect().height() - 120.0).max(120.0))
                .show(ui, |ui| {
            let busy = self.worker.is_some();
            let old_source = self.source;
            ui.add_enabled_ui(!busy, |ui| {
                egui::ComboBox::from_id_salt("import-source").selected_text(self.source.label()).show_ui(ui, |ui| {
                    for source in Source::ALL { ui.selectable_value(&mut self.source, source, source.label()); }
                });
                if old_source != self.source {
                    self.report = None; self.paths.clear(); self.notice = None; self.error = None;
                }
                ui.label(self.source.hint());
                ui.horizontal(|ui| {
                    if ui.button(t!("Select files...")).clicked() {
                        if let Some(paths) = rfd::FileDialog::new().set_title(t!("Import SSH sessions")).pick_files() {
                            self.start(ctx, paths);
                        }
                    }
                    if ui.button(t!("Select directory...")).clicked() {
                        if let Some(path) = rfd::FileDialog::new().set_title(t!("Import SSH sessions")).pick_folder() {
                            self.start(ctx, vec![path]);
                        }
                    }
                });
            });
            for path in &self.paths { ui.label(path.display().to_string()); }
            if busy { ui.horizontal(|ui| { ui.spinner(); ui.label(t!("Reading configurations...")); }); }
            if let Some(report) = &mut self.report {
                report.refresh_duplicates(&store.sessions);
                ui.separator();
                ui.label(t!("Found {0} connections; skipped {1} invalid or unsupported entries.", report.candidates.len(), report.skipped));
                if report.candidates.is_empty() { ui.label(t!("No SSH connections found. Check the source format and selected path.")); }
                ui.horizontal(|ui| {
                    if ui.button(t!("Select all")).clicked() { report.mark_duplicates(&store.sessions); }
                    if ui.button(t!("Select none")).clicked() { for c in &mut report.candidates { c.selected = false; } }
                });
                egui::ScrollArea::vertical().id_salt("import-preview")
                    .max_height((ctx.content_rect().height() * 0.35).max(80.0)).show(ui, |ui| {
                    for (i, c) in report.candidates.iter_mut().enumerate() {
                        ui.push_id(i, |ui| {
                            let duplicate = c.duplicate;
                            if duplicate { c.selected = false; }
                            ui.add_enabled(!duplicate, egui::Checkbox::new(&mut c.selected,
                                format!("{} — {}", c.session.name, c.session.target())));
                            if duplicate { ui.label(t!("Duplicate connection; skipped.")); }
                            if !c.session.folder.is_empty() { ui.small(t!("Folder: {0}", c.session.folder)); }
                            for warning in &c.warnings { ui.colored_label(ui.visuals().warn_fg_color, warning); }
                        });
                    }
                    for warning in &report.warnings { ui.colored_label(ui.visuals().warn_fg_color, warning); }
                });
                if self.source == Source::FinalShell {
                    ui.add_enabled(store.config.store_passwords, egui::Checkbox::new(&mut self.passwords, t!("Import supported FinalShell passwords")));
                    if !store.config.store_passwords { ui.label(t!("Password saving is disabled in settings; imported passwords will be omitted.")); }
                }
                ui.label(t!("Existing sessions are kept. Duplicate host, port and user combinations are skipped. Check key paths and advanced settings before connecting."));
                if !store.sessions_writable() { ui.colored_label(ui.visuals().warn_fg_color, t!("Unlock saved sessions or resolve the storage error before importing.")); }
                let count = report.candidates.iter().filter(|c| c.selected).count();
                if ui.add_enabled(count > 0 && store.sessions_writable(), egui::Button::new(t!("Import selected ({0})", count))).clicked() {
                    if store.session_encryption_undecided() { return Action::ChooseEncryption; }
                    match report.apply(store, self.passwords) {
                        Ok(count) => {
                            self.notice = Some(t!("Imported {0} connections.", count));
                            self.error = None;
                            self.report = None;
                        }
                        Err(error) => self.error = Some(format!("{error:#}")),
                    }
                }
            }
            if let Some(notice) = &self.notice { ui.label(notice); }
            if let Some(error) = &self.error { ui.colored_label(ui.visuals().error_fg_color, error); }
            if ui.button(t!("Close")).clicked() { return Action::Close; }
            Action::Keep
                }).inner
        });
        if response.should_close() {
            Action::Close
        } else {
            response.inner
        }
    }

    fn start(&mut self, ctx: &Context, paths: Vec<PathBuf>) {
        self.paths = paths.clone();
        self.report = None;
        self.notice = None;
        self.error = None;
        let source = self.source;
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(import::load(source, &paths));
            ctx.request_repaint();
        });
        self.worker = Some(rx);
    }
}
