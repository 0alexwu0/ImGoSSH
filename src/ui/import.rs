use std::{
    path::PathBuf,
    sync::mpsc::{self, Receiver, TryRecvError},
};

use crate::{
    config::Store,
    import::{self, Location, Report, Source},
    t,
};
use egui::Context;

mod view;

enum Finished {
    Found(Vec<Location>),
    Loaded(Report),
}

struct FoundLocation {
    location: Location,
    selected: bool,
}

#[derive(Default)]
pub(super) struct ImportDialog {
    source: Source,
    searched: bool,
    found: Vec<FoundLocation>,
    paths: Vec<String>,
    worker: Option<Receiver<anyhow::Result<Finished>>>,
    searching: bool,
    report: Option<Report>,
    passwords: bool,
    notice: Option<String>,
    error: Option<String>,
    filter: String,
    details: Option<usize>,
}

pub(super) enum Action {
    Keep,
    Close,
    ChooseEncryption,
}

impl ImportDialog {
    pub fn show(&mut self, ctx: &Context, store: &mut Store) -> Action {
        if !self.searched {
            self.search(ctx, None);
        }
        self.poll(ctx, store);
        let rect = ctx.content_rect();
        let frame = egui::Frame::popup(&ctx.global_style())
            .inner_margin(18)
            .corner_radius(14);
        let response = egui::Modal::new(egui::Id::new("session-import"))
            .frame(frame)
            .show(ctx, |ui| {
                ui.set_width((rect.width() - 80.0).clamp(280.0, 1120.0));
                ui.set_height((rect.height() - 80.0).clamp(280.0, 900.0));
                self.header(ui);
                ui.add_space(12.0);
                let height = (ui.available_height() - 60.0).max(90.0);
                self.workspace(ui, ctx, store, height);
                ui.add_space(10.0);
                crate::ui::theme::hairline(ui);
                ui.add_space(6.0);
                self.footer(ui, ctx, store)
            });
        if response.should_close() {
            Action::Close
        } else {
            response.inner
        }
    }

    fn poll(&mut self, ctx: &Context, store: &Store) {
        let Some(worker) = &self.worker else {
            return;
        };
        match worker.try_recv() {
            Ok(result) => {
                self.worker = None;
                self.searching = false;
                match result {
                    Ok(Finished::Found(locations)) => {
                        self.found = locations
                            .into_iter()
                            .map(|location| FoundLocation {
                                location,
                                selected: true,
                            })
                            .collect();
                    }
                    Ok(Finished::Loaded(mut report)) => {
                        report.mark_duplicates(&store.sessions);
                        self.passwords = store.config.store_passwords;
                        self.report = Some(report);
                    }
                    Err(error) => self.error = Some(format!("{error:#}")),
                }
            }
            Err(TryRecvError::Disconnected) => {
                self.worker = None;
                self.searching = false;
                self.error = Some(t!("Import worker stopped unexpectedly.").into());
            }
            Err(TryRecvError::Empty) => {
                ctx.request_repaint_after(std::time::Duration::from_millis(100))
            }
        }
    }

    fn search(&mut self, ctx: &Context, root: Option<PathBuf>) {
        self.searched = true;
        self.found.clear();
        self.reset();
        self.searching = true;
        let source = self.source;
        self.run(ctx, move || {
            Ok(Finished::Found(import::discover(source, root.as_deref())))
        });
    }

    fn start(&mut self, ctx: &Context, locations: Vec<Location>) {
        self.reset();
        // Manual selections must also be available when returning from the
        // preview, alongside automatically discovered locations.
        for found in &mut self.found {
            found.selected = locations.contains(&found.location);
        }
        for location in &locations {
            if !self.found.iter().any(|found| &found.location == location) {
                self.found.push(FoundLocation {
                    location: location.clone(),
                    selected: true,
                });
            }
        }
        self.paths = locations.iter().map(Location::label).collect();
        self.searching = false;
        let source = self.source;
        self.run(ctx, move || {
            import::load_locations(source, &locations).map(Finished::Loaded)
        });
    }

    fn reset(&mut self) {
        self.paths.clear();
        self.report = None;
        self.notice = None;
        self.error = None;
        self.filter.clear();
        self.details = None;
    }

    fn run(
        &mut self,
        ctx: &Context,
        job: impl FnOnce() -> anyhow::Result<Finished> + Send + 'static,
    ) {
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(job());
            ctx.request_repaint();
        });
        self.worker = Some(rx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::{Protocol, Session},
        import::Candidate,
    };

    #[test]
    fn tall_import_dialog_keeps_actions_visible_with_long_previews() {
        for size in [
            egui::vec2(760.0, 420.0),
            egui::vec2(1100.0, 700.0),
            egui::vec2(1440.0, 1000.0),
        ] {
            for candidate_count in [0, 40] {
                let dir = tempfile::tempdir().unwrap();
                let mut store = Store::load_from(dir.path(), false);
                let ctx = Context::default();
                let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, size);
                let candidates = (0..candidate_count)
                    .map(|i| Candidate {
                        session: Session {
                            name: format!("Server {i}"),
                            host: format!("server-{i}.example.com"),
                            ..Session::new(Protocol::Ssh)
                        },
                        selected: true,
                        duplicate: false,
                        warnings: vec![
                        "Check the private key and advanced settings before connecting."
                            .into();
                        4
                    ],
                    })
                    .collect();
                let mut dialog = ImportDialog {
                    searched: true,
                    found: if candidate_count == 0 {
                        Vec::new()
                    } else {
                        vec![FoundLocation {
                            location: Location::Path(PathBuf::from(format!(
                                "C:/Users/测试/Documents/{}/conn",
                                "long-directory-name/".repeat(15)
                            ))),
                            selected: true,
                        }]
                    },
                    report: (candidate_count > 0).then_some(Report {
                        candidates,
                        ..Default::default()
                    }),
                    ..Default::default()
                };
                for frame in 0..4 {
                    let mut output = ctx.run_ui(
                        egui::RawInput {
                            screen_rect: Some(screen),
                            ..Default::default()
                        },
                        |ui| {
                            assert!(matches!(dialog.show(ui.ctx(), &mut store), Action::Keep));
                        },
                    );
                    output.textures_delta.clear();
                    if frame == 3 {
                        let modal = ctx
                            .memory(|m| m.area_rect(egui::Id::new("session-import")))
                            .unwrap();
                        assert!(
                            modal.height() > size.y * 0.72,
                            "dialog is too short: {modal:?}"
                        );
                        assert!(
                            screen.contains_rect(modal),
                            "dialog outside the viewport: {modal:?}"
                        );
                        let actions: Vec<_> = output
                            .shapes
                            .iter()
                            .filter_map(|shape| match &shape.shape {
                                egui::Shape::Text(text)
                                    if text.galley.text() == t!("Close")
                                        || text.galley.text().starts_with("Import selected (")
                                        || text.galley.text().starts_with("导入选中项")
                                        || text.galley.text() == "Read and preview"
                                        || text.galley.text() == "读取并预览" =>
                                {
                                    Some((shape.clip_rect, text))
                                }
                                _ => None,
                            })
                            .collect();
                        assert_eq!(actions.len(), 2, "footer actions must always be painted");
                        for (clip, text) in actions {
                            let bounds = text.galley.rect.translate(text.pos.to_vec2());
                            assert!(
                                screen.contains_rect(bounds) && clip.contains_rect(bounds),
                                "footer clipped: {bounds:?}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn search_results_stay_separate_from_the_import_preview() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::load_from(dir.path(), false);
        let ctx = Context::default();
        let mut dialog = ImportDialog {
            searched: true,
            searching: true,
            ..Default::default()
        };
        let (tx, rx) = mpsc::channel();
        dialog.worker = Some(rx);
        tx.send(Ok(Finished::Found(vec![Location::Path(dir.path().into())])))
            .unwrap();
        dialog.poll(&ctx, &store);
        assert_eq!(dialog.found.len(), 1);
        assert!(dialog.found[0].selected);
        assert!(dialog.report.is_none());
        assert!(dialog.worker.is_none());
        assert!(!dialog.searching);
    }
}
