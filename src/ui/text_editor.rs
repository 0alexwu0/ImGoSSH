//! SFTP text editing with a private, automatically removed local cache.

use std::sync::Arc;

use anyhow::{bail, Context, Result};
use egui::{Context as EguiContext, Id};
use egui_commonmark::{CommonMarkCache, CommonMarkViewer};
use russh_sftp::client::SftpSession;
use tempfile::TempDir;
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc;

use crate::ssh::client::Connection;
use crate::ssh::sftp;
use crate::t;

const MAX_BYTES: u64 = 8 * 1024 * 1024;

fn is_markdown(path: &str) -> bool {
    path.rsplit('/').next().is_some_and(|name| {
        name.rsplit_once('.')
            .is_some_and(|(_, extension)| extension.eq_ignore_ascii_case("md"))
    })
}

/// Both panes have fixed bounds and independent scroll positions. Render the
/// source first so the preview sees changes from the current input frame.
fn document_ui(
    ui: &mut egui::Ui,
    id: Id,
    text: &mut String,
    focus: &mut bool,
    editable: bool,
    preview: Option<&mut CommonMarkCache>,
) -> bool {
    let Some(cache) = preview else {
        return source_ui(ui, id, text, focus, editable);
    };
    let rect = ui.available_rect_before_wrap();
    let middle = rect.center().x;
    let gap = ui.spacing().item_spacing.x;
    let left = egui::Rect::from_min_max(rect.min, egui::pos2(middle - gap, rect.max.y));
    let right = egui::Rect::from_min_max(egui::pos2(middle + gap, rect.min.y), rect.max);
    let layout = egui::Layout::top_down(egui::Align::Min);
    let save = crate::ui::fill_rect(ui, left, layout, |ui| {
        ui.set_clip_rect(ui.clip_rect().intersect(left));
        ui.strong(t!("Markdown source"));
        ui.separator();
        source_ui(ui, id, text, focus, editable)
    });
    ui.painter().vline(
        middle,
        rect.y_range(),
        egui::Stroke::new(1.0, crate::ui::theme::border(ui)),
    );
    crate::ui::fill_rect(ui, right, layout, |ui| {
        ui.set_clip_rect(ui.clip_rect().intersect(right));
        ui.strong(t!("Live preview"));
        ui.separator();
        let width = ui.available_width();
        egui::ScrollArea::both()
            .id_salt(id.with("preview-scroll"))
            .auto_shrink([false, false])
            .show(ui, |ui| {
                // Paragraphs wrap to the pane; wide code blocks and tables can
                // still extend into the horizontal scroll area.
                ui.set_max_width(width);
                CommonMarkViewer::new()
                    .explicit_image_uri_scheme(true)
                    .show(ui, cache, text);
            });
    });
    save
}

fn source_ui(
    ui: &mut egui::Ui,
    id: Id,
    text: &mut String,
    focus: &mut bool,
    editable: bool,
) -> bool {
    let editor_size = ui.available_size();
    let mut save = false;
    ui.add_enabled_ui(editable, |ui| {
        egui::ScrollArea::vertical()
            .id_salt(id.with("scroll"))
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let response = ui.add_sized(
                    editor_size,
                    egui::TextEdit::multiline(text)
                        .id(id.with("text"))
                        .font(egui::TextStyle::Monospace)
                        .code_editor()
                        .desired_width(f32::INFINITY),
                );
                if *focus && editable {
                    response.request_focus();
                    *focus = false;
                }
                save = response.has_focus()
                    && ui.input_mut(|input| {
                        input.consume_key(egui::Modifiers::COMMAND, egui::Key::S)
                    });
            });
    });
    save
}

struct Document {
    cache: Arc<TempDir>,
    text: String,
    synced: Option<String>,
    bom: bool,
    crlf: bool,
}

impl Document {
    fn from_bytes(bytes: &[u8]) -> Result<Self> {
        let (bom, bytes) = match bytes.strip_prefix(b"\xef\xbb\xbf") {
            Some(bytes) => (true, bytes),
            None => (false, bytes),
        };
        if bytes.contains(&0) {
            bail!(t!(
                "This file contains binary data and cannot be edited as text."
            ));
        }
        let text = std::str::from_utf8(bytes)
            .map_err(|_| anyhow::anyhow!(t!("Only UTF-8 text files are supported.")))?;
        // Preserve CRLF files; leave mixed line endings untouched.
        let crlf = text.contains("\r\n") && !text.replace("\r\n", "").contains('\n');
        let text = if crlf {
            text.replace("\r\n", "\n")
        } else {
            text.to_owned()
        };
        let cache = Arc::new(tempfile::Builder::new().prefix("imgossh-edit-").tempdir()?);
        let doc = Self {
            cache,
            synced: Some(text.clone()),
            text,
            bom,
            crlf,
        };
        std::fs::write(doc.cache.path().join("content"), doc.bytes())
            .context("writing text editor cache")?;
        Ok(doc)
    }

    fn bytes(&self) -> Vec<u8> {
        let text = if self.crlf {
            self.text.replace('\n', "\r\n")
        } else {
            self.text.clone()
        };
        let mut bytes = Vec::with_capacity(text.len() + 3);
        if self.bom {
            bytes.extend_from_slice(b"\xef\xbb\xbf");
        }
        bytes.extend_from_slice(text.as_bytes());
        bytes
    }

    fn dirty(&self) -> bool {
        self.synced.as_ref() != Some(&self.text)
    }
}

async fn download(sftp: &SftpSession, path: &str) -> Result<Document> {
    let meta = sftp.metadata(path).await?;
    if !meta.file_type().is_file() {
        bail!(t!("Only regular files can be edited as text."));
    }
    if meta.len() > MAX_BYTES {
        bail!(t!("Text editing is limited to files up to 8 MiB."));
    }
    let bytes = sftp::read_to_end(sftp, path, MAX_BYTES + 1).await?;
    if bytes.len() as u64 > MAX_BYTES {
        bail!(t!("Text editing is limited to files up to 8 MiB."));
    }
    Document::from_bytes(&bytes)
}

async fn upload(sftp: &SftpSession, path: &str, cache: Arc<TempDir>, bytes: Vec<u8>) -> Result<()> {
    let file = cache.path().join("content");
    std::fs::write(&file, bytes).context("saving text editor cache")?;
    let bytes = std::fs::read(&file).context("reading text editor cache")?;
    // Keep the cache alive until the server has acknowledged the entire save.
    let mut remote = sftp::open_write(sftp, path).await?;
    remote.write_all(&bytes).await?;
    remote.close().await?;
    Ok(())
}

enum Event {
    Downloaded(Result<Document, String>),
    Uploaded(Result<(), String>),
}

pub(super) struct TextEditor {
    pub path: String,
    conn: Connection,
    id: Id,
    document: Option<Document>,
    preview: Option<CommonMarkCache>,
    loading: bool,
    saving: bool,
    close_after_save: bool,
    confirm_close: bool,
    closed: bool,
    focus: bool,
    error: Option<String>,
    tx: mpsc::UnboundedSender<Event>,
    rx: mpsc::UnboundedReceiver<Event>,
    download_task: tokio::task::JoinHandle<()>,
}

impl TextEditor {
    pub fn open(conn: Connection, path: String, ctx: &EguiContext) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let worker_tx = tx.clone();
        let worker_conn = conn.clone();
        let worker_path = path.clone();
        let ctx = ctx.clone();
        let download_task = tokio::spawn(async move {
            let result = async {
                let sftp = worker_conn.sftp().await?;
                download(&sftp, &worker_path).await
            }
            .await
            .map_err(|err| format!("{err:#}"));
            let _ = worker_tx.send(Event::Downloaded(result));
            ctx.request_repaint();
        });
        let id = Id::new(("sftp-text-editor", download_task.id()));
        let preview = is_markdown(&path).then(CommonMarkCache::default);
        Self {
            path,
            conn,
            id,
            document: None,
            preview,
            loading: true,
            saving: false,
            close_after_save: false,
            confirm_close: false,
            closed: false,
            focus: true,
            error: None,
            tx,
            rx,
            download_task,
        }
    }

    pub fn focus(&mut self) {
        self.focus = true;
    }

    pub fn needs_attention(&self) -> bool {
        self.saving || self.document.as_ref().is_some_and(Document::dirty)
    }

    pub fn request_close(&mut self) {
        if self.saving {
            self.close_after_save = true;
        } else if self.document.as_ref().is_some_and(Document::dirty) {
            self.confirm_close = true;
            self.focus = true;
        } else {
            self.closed = true;
        }
    }

    fn save(&mut self, ctx: &EguiContext) {
        let Some(doc) = self.document.as_ref() else {
            return;
        };
        if self.saving {
            return;
        }
        self.saving = true;
        self.error = None;
        let (conn, path, cache, bytes, tx, ctx) = (
            self.conn.clone(),
            self.path.clone(),
            doc.cache.clone(),
            doc.bytes(),
            self.tx.clone(),
            ctx.clone(),
        );
        tokio::spawn(async move {
            let result = async {
                let sftp = conn.sftp().await?;
                upload(&sftp, &path, cache, bytes).await
            }
            .await
            .map_err(|err| format!("{err:#}"));
            let _ = tx.send(Event::Uploaded(result));
            ctx.request_repaint();
        });
    }

    fn poll(&mut self) -> bool {
        let mut uploaded = false;
        while let Ok(event) = self.rx.try_recv() {
            match event {
                Event::Downloaded(result) => {
                    self.loading = false;
                    match result {
                        Ok(doc) => {
                            self.document = Some(doc);
                            self.focus = true;
                        }
                        Err(err) => self.error = Some(t!("download failed: {0}", err)),
                    }
                }
                Event::Uploaded(result) => {
                    self.saving = false;
                    match result {
                        Ok(()) => {
                            if let Some(doc) = &mut self.document {
                                doc.synced = Some(doc.text.clone());
                            }
                            uploaded = true;
                            self.closed |= self.close_after_save;
                        }
                        Err(err) => {
                            if let Some(doc) = &mut self.document {
                                doc.synced = None;
                            }
                            self.error = Some(t!("upload failed: {0}", err));
                        }
                    }
                    self.close_after_save = false;
                }
            }
        }
        uploaded
    }

    /// Returns (closed, uploaded). Uploads refresh the originating browser.
    pub fn ui(&mut self, ctx: &EguiContext) -> (bool, bool) {
        let uploaded = self.poll();
        if self.closed {
            return (true, uploaded);
        }
        let dirty = self.document.as_ref().is_some_and(Document::dirty);
        let title = format!(
            "{}{} — {}",
            if dirty { "* " } else { "" },
            self.path,
            t!("Text editor")
        );
        let mut open = true;
        let mut save = false;
        let mut close = false;
        let raise = self.focus;
        let window = egui::Window::new(title)
            .id(self.id)
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_size(if self.preview.is_some() {
                [1100.0, 640.0]
            } else {
                [800.0, 560.0]
            })
            .min_size(if self.preview.is_some() {
                [600.0, 300.0]
            } else {
                [360.0, 240.0]
            })
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    save = ui
                        .add_enabled(
                            self.document.is_some() && !self.saving,
                            egui::Button::new(t!("Save")),
                        )
                        .on_hover_text(t!("Save and upload (Ctrl+S)"))
                        .clicked();
                    if ui.button(t!("Close")).clicked() {
                        close = true;
                    }
                    if self.loading || self.saving {
                        ui.spinner();
                        ui.label(if self.saving {
                            t!("Saving and uploading…")
                        } else {
                            t!("Downloading to local cache…")
                        });
                    } else if self.document.is_some() {
                        ui.label(if dirty {
                            t!("Unsaved changes")
                        } else {
                            t!("Synchronized with server")
                        });
                    }
                });
                if let Some(err) = &self.error {
                    ui.colored_label(crate::ui::theme::tones(ui).2, err);
                }
                if self.confirm_close {
                    ui.separator();
                    ui.label(t!("Save changes and upload before closing?"));
                    ui.horizontal(|ui| {
                        if ui.button(t!("Save and close")).clicked() {
                            self.close_after_save = true;
                            self.confirm_close = false;
                            save = true;
                        }
                        if ui.button(t!("Discard changes")).clicked() {
                            self.closed = true;
                        }
                        if ui.button(t!("Cancel")).clicked() {
                            self.confirm_close = false;
                        }
                    });
                }
                ui.separator();
                if let Some(doc) = &mut self.document {
                    save |= document_ui(
                        ui,
                        self.id,
                        &mut doc.text,
                        &mut self.focus,
                        !self.saving && !self.confirm_close,
                        self.preview.as_mut(),
                    );
                } else {
                    ui.monospace(&self.path);
                }
            });
        if raise {
            if let Some(window) = window {
                ctx.move_to_top(window.response.layer_id);
            }
            self.focus = false;
        }
        if save {
            self.save(ctx);
        }
        if close || !open {
            self.request_close();
        }
        (self.closed, uploaded)
    }
}

impl Drop for TextEditor {
    fn drop(&mut self) {
        // A save owns its cache reference and is allowed to finish.
        self.download_task.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Session;
    use crate::ssh::client::{Challenge, ConnectOptions, Prompter, Reply, Trust};
    use crate::ssh::workspace::{start_sftp_service, SftpService};
    use std::path::Path;
    use std::time::Duration;

    async fn connect(root: &Path, writable: bool) -> (SftpService, Connection) {
        let service = start_sftp_service(root.to_owned(), writable).await.unwrap();
        let (prompter, mut requests) = Prompter::channel();
        tokio::spawn(async move {
            while let Some(request) = requests.recv().await {
                let reply = match request.challenge {
                    Challenge::HostKey(_) => Reply::TrustKey(Trust::Once),
                    _ => Reply::Cancel,
                };
                let _ = request.reply.send(reply);
            }
        });
        let session = Session {
            host: "127.0.0.1".into(),
            port: service.port,
            username: "editor-test".into(),
            ..Default::default()
        };
        let conn = Connection::connect(ConnectOptions::from_session(&session, prompter))
            .await
            .unwrap();
        (service, conn)
    }

    async fn settle(editor: &mut TextEditor) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while editor.loading || editor.saving {
                tokio::time::sleep(Duration::from_millis(10)).await;
                editor.poll();
            }
        })
        .await
        .expect("editor operation timed out");
    }

    fn paint_document(
        ctx: &EguiContext,
        text: &mut String,
        preview: Option<&mut CommonMarkCache>,
        size: egui::Vec2,
        events: Vec<egui::Event>,
    ) -> Vec<egui::epaint::ClippedShape> {
        let mut preview = preview;
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
                events,
                ..Default::default()
            },
            |root| {
                egui::CentralPanel::default().show(root, |ui| {
                    document_ui(
                        ui,
                        Id::new("preview-test"),
                        text,
                        &mut true,
                        true,
                        preview.as_deref_mut(),
                    );
                });
            },
        );
        output.textures_delta.clear();
        output.platform_output.commands.clear();
        output.shapes
    }

    fn text_bounds(shapes: &[egui::epaint::ClippedShape], text: &str) -> egui::Rect {
        shapes
            .iter()
            .filter_map(|shape| {
                let egui::Shape::Text(painted) = &shape.shape else {
                    return None;
                };
                (painted.galley.job.text.trim() == text).then(|| {
                    egui::Rect::from_min_size(
                        painted.pos + painted.galley.rect.min.to_vec2(),
                        painted.galley.rect.size(),
                    )
                    .intersect(shape.clip_rect)
                })
            })
            .fold(egui::Rect::NOTHING, egui::Rect::union)
    }

    #[test]
    fn markdown_preview_renders_next_to_source_and_updates_while_typing() {
        for dark in [true, false] {
            for width in [600.0, 1100.0] {
                let ctx = EguiContext::default();
                ctx.set_visuals(if dark {
                    egui::Visuals::dark()
                } else {
                    egui::Visuals::light()
                });
                let mut cache = CommonMarkCache::default();
                let mut text = "# Before".to_owned();
                let size = egui::vec2(width, 600.0);
                // Let the two scroll areas settle and give the source the caret.
                for _ in 0..3 {
                    paint_document(&ctx, &mut text, Some(&mut cache), size, vec![]);
                }
                let shapes = paint_document(
                    &ctx,
                    &mut text,
                    Some(&mut cache),
                    size,
                    vec![egui::Event::Text(" after".into())],
                );
                assert_eq!(text, "# Before after");
                let source = text_bounds(&shapes, "# Before after");
                let preview = text_bounds(&shapes, "Before after");
                assert!(source.is_positive(), "source is missing");
                assert!(
                    preview.is_positive(),
                    "preview did not update in the input frame"
                );
                assert!(
                    source.max.x < width / 2.0,
                    "source spilled into preview: {source:?}"
                );
                assert!(
                    preview.min.x > width / 2.0,
                    "preview is not on the right: {preview:?}"
                );
                assert!(
                    preview.max.x <= width,
                    "preview escaped its pane: {preview:?}"
                );
                assert!(
                    preview.height() > source.height(),
                    "heading should be rendered as a heading"
                );
            }
        }
    }

    #[test]
    fn markdown_preview_formats_lists_quotes_code_links_and_tables() {
        let ctx = EguiContext::default();
        let mut cache = CommonMarkCache::default();
        let mut text = "# Heading\n\n**bold words** and *emphasis*\n\n- list entry\n\n> quoted\n\n```rust\nlet value = 42;\n```\n\n| Key | Value |\n| --- | --- |\n| alpha | beta |\n\n[link label](https://example.com)".to_owned();
        let mut shapes = Vec::new();
        for _ in 0..3 {
            shapes = paint_document(
                &ctx,
                &mut text,
                Some(&mut cache),
                egui::vec2(1100.0, 800.0),
                vec![],
            );
        }
        for label in [
            "Heading",
            "list entry",
            "quoted",
            "let value = 42;",
            "Key",
            "Value",
            "alpha",
            "beta",
            "link label",
        ] {
            let bounds = text_bounds(&shapes, label);
            assert!(
                bounds.is_positive() && bounds.min.x > 550.0,
                "missing formatted {label}: {bounds:?}"
            );
        }
    }

    #[test]
    fn plain_text_remains_a_single_editor() {
        let ctx = EguiContext::default();
        let mut text = "# ordinary text".to_owned();
        let mut shapes = Vec::new();
        for _ in 0..3 {
            shapes = paint_document(&ctx, &mut text, None, egui::vec2(800.0, 600.0), vec![]);
        }
        assert!(text_bounds(&shapes, "# ordinary text").is_positive());
        assert!(!text_bounds(&shapes, "ordinary text").is_positive());
    }

    #[tokio::test]
    async fn markdown_split_editor_still_saves_uploads_and_cleans_up() {
        let root = tempfile::tempdir().unwrap();
        let remote = root.path().join("README.MD");
        std::fs::write(&remote, "# Before\n").unwrap();
        let (_service, conn) = connect(root.path(), true).await;
        let ctx = EguiContext::default();
        let mut editor = TextEditor::open(conn.clone(), "/README.MD".into(), &ctx);
        settle(&mut editor).await;
        assert!(editor.preview.is_some());
        editor.document.as_mut().unwrap().text = "# After\n\n**saved**\n".to_owned();
        let cache = editor.document.as_ref().unwrap().cache.path().to_owned();
        for _ in 0..3 {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1200.0, 800.0),
                    )),
                    ..Default::default()
                },
                |_| {
                    editor.ui(&ctx);
                },
            );
            output.textures_delta.clear();
            output.platform_output.commands.clear();
        }
        let mut output = ctx.run_ui(
            egui::RawInput {
                events: vec![egui::Event::Key {
                    key: egui::Key::S,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::COMMAND,
                }],
                ..Default::default()
            },
            |_| {
                editor.ui(&ctx);
            },
        );
        output.textures_delta.clear();
        output.platform_output.commands.clear();
        assert!(editor.saving, "Ctrl+S should also work in the split editor");
        editor.request_close();
        settle(&mut editor).await;
        assert!(editor.error.is_none(), "{:?}", editor.error);
        assert!(editor.closed);
        assert_eq!(
            std::fs::read_to_string(&remote).unwrap(),
            "# After\n\n**saved**\n"
        );
        drop(editor);
        assert!(!cache.exists());
        conn.close().await;
    }

    #[tokio::test]
    async fn edit_save_upload_and_close_removes_cache() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("sub")).unwrap();
        let remote = root.path().join("sub/note.txt");
        std::fs::write(&remote, "\u{feff}原始内容比较长\r\nsecond line\r\n").unwrap();
        let (_service, conn) = connect(root.path(), true).await;
        let ctx = EguiContext::default();
        let mut editor = TextEditor::open(conn.clone(), "/sub/note.txt".into(), &ctx);
        settle(&mut editor).await;
        assert!(editor.error.is_none(), "{:?}", editor.error);
        let doc = editor.document.as_mut().unwrap();
        assert_eq!(doc.text, "原始内容比较长\nsecond line\n");
        let cache = doc.cache.path().to_owned();
        assert!(cache.join("content").exists());
        doc.text = "已编辑\n".into();
        editor.save(&ctx);
        editor.request_close();
        assert!(!editor.closed, "must wait for the server before closing");
        settle(&mut editor).await;
        assert!(editor.error.is_none(), "{:?}", editor.error);
        assert!(editor.closed);
        assert!(!editor.needs_attention());
        assert_eq!(
            std::fs::read(&remote).unwrap(),
            "\u{feff}已编辑\r\n".as_bytes()
        );
        assert_eq!(
            std::fs::read(cache.join("content")).unwrap(),
            std::fs::read(&remote).unwrap()
        );
        drop(editor);
        assert!(
            !cache.exists(),
            "closing must delete the whole cache directory"
        );
        conn.close().await;
    }

    #[tokio::test]
    async fn failed_upload_keeps_edits_and_cache_for_retry() {
        let root = tempfile::tempdir().unwrap();
        let remote = root.path().join("note.txt");
        std::fs::write(&remote, "original").unwrap();
        let (_service, conn) = connect(root.path(), false).await;
        let ctx = EguiContext::default();
        let mut editor = TextEditor::open(conn.clone(), "/note.txt".into(), &ctx);
        settle(&mut editor).await;
        editor.document.as_mut().unwrap().text = "keep my changes".into();
        let cache = editor.document.as_ref().unwrap().cache.path().to_owned();
        editor.save(&ctx);
        editor.request_close();
        settle(&mut editor).await;
        assert!(editor.error.is_some());
        assert!(!editor.closed);
        assert!(editor.needs_attention());
        assert_eq!(editor.document.as_ref().unwrap().text, "keep my changes");
        assert_eq!(
            std::fs::read(cache.join("content")).unwrap(),
            b"keep my changes"
        );
        assert_eq!(std::fs::read(&remote).unwrap(), b"original");
        editor.request_close();
        assert!(editor.confirm_close);
        assert!(!editor.closed);
        drop(editor);
        assert!(!cache.exists());
        conn.close().await;
    }

    #[tokio::test]
    async fn rejects_binary_invalid_encoding_directories_and_oversized_files() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("binary"), b"abc\0def").unwrap();
        std::fs::write(root.path().join("encoding"), [0xff, 0xfe, 0xaa]).unwrap();
        let large = std::fs::File::create(root.path().join("large")).unwrap();
        large.set_len(MAX_BYTES + 1).unwrap();
        let (_service, conn) = connect(root.path(), true).await;
        let sftp = conn.sftp().await.unwrap();
        for path in ["/binary", "/encoding", "/large", "/", "/missing"] {
            assert!(download(&sftp, path).await.is_err(), "accepted {path}");
        }
        conn.close().await;
    }

    #[test]
    fn cache_is_isolated_and_preserves_text_bytes() {
        for bytes in [
            b"".as_slice(),
            b"hello\n",
            b"hello\r\n",
            b"\xef\xbb\xbfhello\r\n",
            b"mixed\r\nlines\n",
        ] {
            let first = Document::from_bytes(bytes).unwrap();
            let second = Document::from_bytes(bytes).unwrap();
            assert_eq!(first.bytes(), bytes);
            assert_eq!(
                std::fs::read(first.cache.path().join("content")).unwrap(),
                bytes
            );
            assert_ne!(first.cache.path(), second.cache.path());
            let path = first.cache.path().to_owned();
            drop(first);
            assert!(!path.exists());
            assert!(second.cache.path().exists());
        }
    }

    #[tokio::test]
    async fn closing_dirty_document_requires_a_decision_and_ctrl_s_uploads() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("note"), "before").unwrap();
        let (_service, conn) = connect(root.path(), true).await;
        let ctx = EguiContext::default();
        let mut editor = TextEditor::open(conn.clone(), "/note".into(), &ctx);
        settle(&mut editor).await;
        editor.document.as_mut().unwrap().text = "after".into();
        editor.request_close();
        assert!(editor.confirm_close && !editor.closed);
        editor.confirm_close = false; // Cancel the close prompt.
        let mut output = ctx.run_ui(Default::default(), |_| {
            editor.ui(&ctx);
        });
        output.textures_delta.clear();
        output.platform_output.commands.clear();
        let raw = egui::RawInput {
            events: vec![egui::Event::Key {
                key: egui::Key::S,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::COMMAND,
            }],
            ..Default::default()
        };
        let mut output = ctx.run_ui(raw, |_| {
            editor.ui(&ctx);
        });
        output.textures_delta.clear();
        output.platform_output.commands.clear();
        assert!(editor.saving, "Ctrl+S should start the upload");
        settle(&mut editor).await;
        assert_eq!(std::fs::read(root.path().join("note")).unwrap(), b"after");
        editor.request_close();
        assert!(editor.closed);
        conn.close().await;
    }
}
