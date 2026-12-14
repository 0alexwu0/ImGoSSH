//! The terminal widget: paints a `vt100` screen and turns egui input into PTY
//! bytes. Transport agnostic - the same widget drives SSH shells and local
//! pseudo-consoles.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use egui::text::{LayoutJob, TextFormat};
use egui::{
    Align, Color32, Context, CursorIcon, EventFilter, FontId, Layout, Modifiers, Painter, Pos2,
    Rect, RichText, Sense, Stroke, StrokeKind, Ui, UiBuilder, Vec2,
};
use vt100::{Color, MouseProtocolMode};

use crate::config::Palette;
use crate::ssh::Backend;
use crate::terminal::{
    encode_mouse, Emulator, InputEncoder, KeyCode, Mods, MouseReport, TermState, MOUSE_LEFT,
    MOUSE_MIDDLE, MOUSE_RELEASE, MOUSE_RIGHT, MOUSE_WHEEL_DOWN, MOUSE_WHEEL_UP,
};

// ---------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------

/// A selection in stable text coordinates, inclusive on both ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Selection {
    pub start: (i64, u16),
    pub end: (i64, u16),
}

impl Selection {
    fn normalized(self) -> Self {
        if (self.start.0, self.start.1) <= (self.end.0, self.end.1) {
            self
        } else {
            Self {
                start: self.end,
                end: self.start,
            }
        }
    }

    /// True when the drag never covered a single cell.
    fn is_empty(self) -> bool {
        let s = self.normalized();
        s.start == s.end
    }

    fn contains(self, row: i64, col: u16) -> bool {
        let s = self.normalized();
        if row < s.start.0 || row > s.end.0 {
            return false;
        }
        if s.start.0 == s.end.0 {
            return col >= s.start.1 && col <= s.end.1;
        }
        if row == s.start.0 {
            col >= s.start.1
        } else if row == s.end.0 {
            col <= s.end.1
        } else {
            true
        }
    }
}

/// Per-tab widget state.
#[derive(Default)]
pub struct State {
    pub selection: Option<Selection>,
    pub dragging: bool,
    pub reported_button: Option<u16>,
    pub last_cell: Option<(u16, u16)>,
    /// Ask the grid for the keyboard as soon as it is drawn again, used to
    /// hand focus back after the right-click menu ate the click.
    pub want_focus: bool,
    /// Focus once the shell, rather than just authentication, is ready.
    connected_focus: bool,
    selection_generation: Option<u64>,
    ime: Composition,
    /// Expected glyph advances, kept so that every cell can be dropped back
    /// onto its own column.
    guesses: Guesses,
}

impl State {
    /// Remove stale selections after a resize/reset or history eviction.
    fn sync_selection(&mut self, term: &Emulator) {
        let generation = term.screen().selection_generation();
        if self
            .selection_generation
            .is_some_and(|old| old != generation)
        {
            self.selection = None;
            self.dragging = false;
        }
        self.selection_generation = Some(generation);
        if let Some(selection) = self.selection {
            let mut selected = selection.normalized();
            let retained = term.screen().retained_rows();
            if selected.end.0 < retained.start || selected.start.0 >= retained.end {
                self.selection = None;
                self.dragging = false;
            } else if selected.start.0 < retained.start {
                selected.start = (retained.start, 0);
                self.selection = Some(if selection.start <= selection.end {
                    selected
                } else {
                    Selection {
                        start: selected.end,
                        end: selected.start,
                    }
                });
            }
        }
    }

    pub fn selected_text(&mut self, term: &Emulator) -> String {
        self.sync_selection(term);
        self.selection
            .map_or_else(String::new, |sel| term.text_between(sel.start, sel.end))
    }

    pub fn select_all(&mut self, term: &Emulator) {
        self.sync_selection(term);
        let (rows, cols) = term.size();
        self.selection = Some(Selection {
            start: term.text_position((0, 0)),
            end: term.text_position((rows.saturating_sub(1), cols.saturating_sub(1))),
        });
    }
}

#[derive(Default)]
struct Composition {
    text: String,
    active_range: Option<std::ops::Range<usize>>,
}

/// Colours and metrics for one frame.
pub struct Style<'a> {
    pub font: FontId,
    /// What a cell costs, and where the glyphs of a row sit inside it.
    pub grid: Grid,
    pub palette: &'a Palette,
    /// Cursor phase, driven by the blink timer.
    pub cursor_on: bool,
    /// Air between the well wall and the first cell, in points.
    pub pad: f32,
    /// Corner radius of the well the grid sits in.
    pub radius: f32,
    /// Hairline around the well.
    pub border: Color32,
}

/// The grid a terminal paints into: what one cell costs, and where the glyphs of
/// a row sit inside the band it owns.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Grid {
    /// The box one character cell takes, in points.
    pub cell: Vec2,
    /// Points from the top of a row band to the top of the box its glyphs are
    /// laid out in.
    pub inset: f32,
    /// Points from the top of a row band to the baseline those glyphs are drawn
    /// on, which is where an underline is struck.
    pub baseline: f32,
    /// Points from that baseline to the bottom of the ink that hangs below it.
    pub descent: f32,
}

/// The ascenders, descenders and rules that say how tall a row of ink is.
const INK_PROBE: &str = "Hxlp|_";

impl Grid {
    /// The grid for one terminal face at one size.
    ///
    /// The width is the advance and nothing else: every column is placed from
    /// this number, so it has to be the width the shaper itself charges for a
    /// glyph. The height is the text box as `line_spacing` wants it. Latin asks
    /// for little; a page of Chinese fills its box from edge to edge, and the
    /// same row height reads as lines pressed against each other.
    ///
    /// What a row centres on the band is the ink of a face, not the box its
    /// glyphs are laid out in. egui keeps a face's whole line gap under the
    /// descent, so a row that centres its box parks the letters wherever that
    /// gap happens to leave them. A face that keeps the gap below, as Consolas
    /// does, then writes its text a couple of points above the block cursor -
    /// which fills the cell, the way a terminal cursor does - and the two read
    /// as two different lines.
    pub fn measure(ctx: &Context, font: &FontId, line_spacing: f32) -> Self {
        let (advance, glyph_box, ascent, ink) = ctx.fonts_mut(|fonts| {
            let advance = fonts.glyph_width(font, 'M');
            let laid = fonts.layout_no_wrap("M".to_string(), font.clone(), Color32::WHITE);
            let ascent = laid
                .rows
                .first()
                .and_then(|row| row.glyphs.first())
                .map(|glyph| glyph.pos.y)
                .unwrap_or(0.0);
            let ink = fonts
                .layout_no_wrap(INK_PROBE.to_string(), font.clone(), Color32::WHITE)
                .mesh_bounds;
            (advance, laid.size(), ascent, ink)
        });
        let box_height = glyph_box.y;
        let width = if advance > 0.0 { advance } else { glyph_box.x };
        if width <= 0.0 || box_height <= 0.0 {
            return Self {
                cell: Vec2::new(8.0, 16.0),
                inset: 1.0,
                baseline: 12.0,
                descent: 3.0,
            };
        }
        let ascent = if ascent > 0.0 {
            ascent
        } else {
            box_height * 0.75
        };
        let height = box_height * line_spacing.clamp(0.6, 3.0);
        let inked = ink.max.y > ink.min.y;
        // The middle of the ink sits `(min.y + max.y) / 2` below the top of the
        // box it is painted in, so a box this far below the top of the band puts
        // that middle in the middle of the band. A face whose probe inked
        // nothing has no ink to aim at and falls back on its box.
        let inset = if inked {
            (height - ink.min.y - ink.max.y) * 0.5
        } else {
            (height - box_height) * 0.5
        };
        Self {
            cell: Vec2::new(width, height),
            inset,
            baseline: inset + ascent,
            descent: if inked {
                (ink.max.y - ascent).max(1.0)
            } else {
                (height - inset - ascent).max(1.0)
            },
        }
    }
}

/// What the widget asks of its owner after a frame.
#[derive(Default)]
pub struct Output {
    /// The grid changed size; the backend must be told.
    pub resized: Option<(u16, u16)>,
    /// Text to put on the system clipboard.
    pub copy: Option<String>,
    /// The notice asked for the session to be started again.
    pub restart: bool,
}

// ---------------------------------------------------------------------------
// Input plumbing
// ---------------------------------------------------------------------------

fn send(backend: &Arc<Mutex<Option<Backend>>>, bytes: Vec<u8>) {
    if bytes.is_empty() {
        return;
    }
    if let Some(b) = backend.lock().unwrap().as_ref() {
        b.send(bytes);
    }
}

/// Scroll back to the live prompt, then write.
fn type_into(emu: &Arc<Mutex<Emulator>>, backend: &Arc<Mutex<Option<Backend>>>, bytes: Vec<u8>) {
    emu.lock().unwrap().scroll_to_bottom();
    send(backend, bytes);
}

fn mods_of(m: &Modifiers) -> Mods {
    Mods {
        ctrl: m.ctrl,
        alt: m.alt,
        shift: m.shift,
    }
}

// ---------------------------------------------------------------------------
// Colour mapping
// ---------------------------------------------------------------------------

fn ansi(palette: &Palette, index: u8, bold: bool) -> Color32 {
    let idx = if bold && index < 8 { index + 8 } else { index };
    match idx {
        0..=15 => {
            let [r, g, b] = palette.ansi[idx as usize];
            Color32::from_rgb(r, g, b)
        }
        16..=231 => {
            let n = idx - 16;
            let steps: [u8; 6] = [0, 95, 135, 175, 215, 255];
            let (r, g, b) = (n / 36, (n % 36) / 6, n % 6);
            Color32::from_rgb(steps[r as usize], steps[g as usize], steps[b as usize])
        }
        _ => {
            let v = (8 + (idx as u16 - 232) * 10).min(255) as u8;
            Color32::from_rgb(v, v, v)
        }
    }
}

fn resolve(color: Color, palette: &Palette, foreground: bool, bold: bool) -> Color32 {
    match color {
        Color::Default => {
            if foreground {
                rgb(palette.foreground)
            } else {
                rgb(palette.background)
            }
        }
        Color::Idx(index) => ansi(palette, index, bold),
        Color::Rgb(r, g, b) => Color32::from_rgb(r, g, b),
    }
}

fn rgb(c: [u8; 3]) -> Color32 {
    Color32::from_rgb(c[0], c[1], c[2])
}

// ---------------------------------------------------------------------------
// Painting
// ---------------------------------------------------------------------------

/// Everything that distinguishes one run of cells from the next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Run {
    fg: Color32,
    bg: Color32,
    bold: bool,
    italic: bool,
    dim: bool,
    underline: bool,
    selected: bool,
    /// True when the cell is drawn by a glyph meant to fill it, which is
    /// laid out with the other such glyphs of the row: see [`fills_cell`].
    fills: bool,
}

/// The two jobs the glyphs of one row are laid out in: the letters, and the
/// glyphs that are drawn as their whole cell.
const LETTERS: usize = 0;
const CELLS: usize = 1;

/// Which of the two a run of cells belongs to.
fn the_job(fills: bool) -> usize {
    if fills {
        CELLS
    } else {
        LETTERS
    }
}

/// Whether `ch` is drawn as the cell it stands in rather than as a mark on the
/// baseline.
///
/// The blocks and shades a progress bar is built from are cut to fill a cell
/// from floor to ceiling, which is more than a line of text asks for: Consolas
/// inks the shade behind a bar a sixth of a row past the top of it and still
/// stops short of the floor. Laid out beside the letters they bleed into the rows
/// either side, so a dashboard bar arrives with its background painted across
/// the words above it. They are grouped and drawn apart instead, standing on the
/// floor of their own row.
fn fills_cell(ch: char) -> bool {
    (0x2580..=0x259f).contains(&(ch as u32))
}

/// Whether a glyph that fills its cell hangs from the ceiling of it rather than
/// standing on the floor.
///
/// Four glyphs of the block range are drawn from the top of the cell down: the
/// upper half block, the upper eighth, and the two quadrants that have nothing
/// under the middle line. For those the edge that has to meet the cell is the
/// top one. Every other block, shade, eighth and quadrant is bounded below by
/// the floor of the cell, which is where the row has to put it.
fn hangs_from_the_ceiling(ch: char) -> bool {
    matches!(ch, '\u{2580}' | '\u{2594}' | '\u{2598}' | '\u{259d}')
}

/// How far a group of cells may be laid out before the pen is snapped back onto
/// the grid, in points.
const MAX_DRIFT: f32 = 0.25;

/// The advance each character is expected to cost, in points.
///
/// Only the tables inside the font know that, and a character the terminal face
/// does not own is not in them: it comes from a fallback face, or from the box
/// egui paints when no face has it at all. A guess is good enough to decide where
/// a group of cells ends, which is all it is used for - the width a group actually
/// takes is measured before the pen moves on.
#[derive(Default)]
struct Guesses {
    size: f32,
    advances: HashMap<char, f32>,
}

impl Guesses {
    /// The advance `ch` is expected to cost at `font.size`, looked up once.
    fn guess(&mut self, ctx: &Context, font: &FontId, ch: char) -> f32 {
        if self.size != font.size {
            self.size = font.size;
            self.advances.clear();
        }
        if let Some(advance) = self.advances.get(&ch) {
            return *advance;
        }
        let advance = ctx.fonts_mut(|fonts| fonts.glyph_width(font, ch));
        self.advances.insert(ch, advance);
        advance
    }
}

/// Append one run of cells to whichever of the two jobs it belongs to, closing a
/// group as soon as the glyphs drift off the grid so that a wide fallback glyph,
/// or a missing one, cannot take the rest of the row with it.
#[allow(clippy::too_many_arguments)]
fn append_cells(
    jobs: &mut [LayoutJob; 2],
    fills: bool,
    guesses: &mut Guesses,
    ctx: &Context,
    font: &FontId,
    cell_x: f32,
    cells: &[(char, u16)],
    format: TextFormat,
) {
    let mut text = String::new();
    let mut guessed = 0.0;
    let mut allotted = 0.0;
    for &(ch, count) in cells {
        let advance = guesses.guess(ctx, font, ch);
        let budget = cell_x * f32::from(count);
        // Nothing is known about a character the tables have no advance for.
        let unknown = advance <= 0.0;
        if !text.is_empty()
            && (unknown || (guessed + advance - allotted - budget).abs() > MAX_DRIFT)
        {
            close_group(jobs, fills, ctx, &text, allotted, &format);
            text.clear();
            guessed = 0.0;
            allotted = 0.0;
        }
        text.push(ch);
        guessed += advance.max(0.0);
        allotted += budget;
        if unknown {
            close_group(jobs, fills, ctx, &text, allotted, &format);
            text.clear();
            guessed = 0.0;
            allotted = 0.0;
        }
    }
    if !text.is_empty() {
        close_group(jobs, fills, ctx, &text, allotted, &format);
    }
}

/// Lay `text` out once to learn how wide it really is, then append it with just
/// enough space in front of its neighbour to leave the pen on a cell boundary.
///
/// Only one of the two jobs gets the glyphs; the other is walked past all the
/// same, because the two pens have to go on agreeing about where a column is.
fn close_group(
    jobs: &mut [LayoutJob; 2],
    fills: bool,
    ctx: &Context,
    text: &str,
    allotted: f32,
    format: &TextFormat,
) {
    let mut measured = LayoutJob::default();
    measured.append(text, 0.0, format.clone());
    let width = ctx.fonts_mut(|fonts| fonts.layout_job(measured)).size().x;
    jobs[the_job(fills)].append(text, allotted - width, format.clone());
    jobs[the_job(!fills)].append("", allotted, format.clone());
}

/// egui centres fallback faces within the primary face's line box. A terminal
/// instead needs one baseline, even when Chinese or emoji come from another
/// face. Move both the glyph positions and their already tessellated vertices;
/// changing only the positions would leave the painted text where it was.
/// Keep egui's cached galley untouched, and avoid a copy for aligned Latin rows.
fn align_baseline(galley: &mut Arc<egui::Galley>, baseline: f32) {
    if galley.rows.iter().all(|row| {
        row.glyphs
            .iter()
            .all(|glyph| (glyph.pos.y - baseline).abs() < 0.001)
    }) {
        return;
    }
    let galley = Arc::make_mut(galley);
    galley.mesh_bounds = Rect::NOTHING;
    for placed in &mut galley.rows {
        let row = Arc::make_mut(&mut placed.row);
        for index in 0..row.glyphs.len() {
            let glyph = row.glyphs[index];
            let shift = baseline - glyph.pos.y;
            let start = glyph.first_vertex as usize;
            // Whitespace has no vertices; its range ends at the next glyph's
            // start just like any other glyph. Decorations are painted apart.
            let end = row
                .glyphs
                .get(index + 1)
                .map_or(row.visuals.glyph_vertex_range.end, |next| {
                    next.first_vertex as usize
                });
            for vertex in &mut row.visuals.mesh.vertices[start..end] {
                vertex.pos.y += shift;
            }
            row.glyphs[index].pos.y = baseline;
        }
        row.visuals.mesh_bounds = row.visuals.mesh.calc_bounds();
        galley.mesh_bounds |= row.visuals.mesh_bounds.translate(placed.pos.to_vec2());
    }
}

#[allow(clippy::too_many_arguments)]
fn paint(
    painter: &Painter,
    ctx: &Context,
    rect: Rect,
    term: &Emulator,
    style: &Style<'_>,
    guesses: &mut Guesses,
    selection: Option<Selection>,
    rows: u16,
    cols: u16,
    scroll_offset: usize,
    focused: bool,
) {
    let default_bg = rgb(style.palette.background);
    let default_fg = rgb(style.palette.foreground);
    let selection_bg = rgb(style.palette.selection);
    let cell = style.grid.cell;
    // A row is usually taller than the text in it. The glyphs keep their own
    // height and take the middle of the band - the middle of their ink, not of
    // the box egui laid them out in - so the block cursor, which fills the
    // cell, has the text it stands for in the middle of it.
    let inset = style.grid.inset;
    let screen = term.screen();
    let mut cells: Vec<(char, u16)> = Vec::new();

    for row in 0..rows {
        let y = rect.min.y + row as f32 * cell.y;
        let mut jobs = [LayoutJob::default(), LayoutJob::default()];
        let mut col = 0u16;
        while col < cols {
            let Some(first) = screen.cell(row, col) else {
                col += 1;
                continue;
            };
            let text_row = term.text_position((row, 0)).0;
            let run = run_style(first, style.palette, selection, text_row, col);
            let start = col;
            cells.clear();
            while col < cols {
                let Some(c) = screen.cell(row, col) else {
                    break;
                };
                if c.is_wide_continuation() {
                    // The glyph was already emitted by the cell on its left.
                    col += 1;
                    continue;
                }
                if run_style(c, style.palette, selection, text_row, col) != run {
                    break;
                }
                // A wide glyph owns its own cell and the one that follows it.
                let wide = col.checked_add(1).is_some_and(|next| {
                    screen
                        .cell(row, next)
                        .is_some_and(|following| following.is_wide_continuation())
                });
                let count = if wide { 2 } else { 1 };
                match c.contents().chars().next() {
                    Some(ch) => cells.push((ch, count)),
                    None => cells.push((' ', count)),
                }
                col += count;
            }
            if cells.is_empty() {
                continue;
            }

            let x = rect.min.x + start as f32 * cell.x;
            let width = (col - start) as f32 * cell.x;
            let box_rect = Rect::from_min_size(Pos2::new(x, y), Vec2::new(width, cell.y));
            if run.selected {
                painter.rect_filled(box_rect, 0.0, selection_bg);
            } else if run.bg != default_bg {
                painter.rect_filled(box_rect, 0.0, run.bg);
            }
            if run.underline {
                // Struck just under the letters rather than at the foot of the
                // cell, so it stays with the text as the row grows taller.
                painter.hline(
                    x..=x + width,
                    y + style.grid.baseline + style.grid.descent * 0.5,
                    Stroke::new(1.0, run.fg),
                );
            }

            let font_id = style.font.clone();
            let color = if run.selected { default_bg } else { run.fg };
            let color = if run.dim {
                color.linear_multiply(0.65)
            } else {
                color
            };
            append_cells(
                &mut jobs,
                run.fills,
                guesses,
                ctx,
                &style.font,
                cell.x,
                &cells,
                TextFormat {
                    font_id,
                    color,
                    italics: run.italic,
                    ..TextFormat::default()
                },
            );
        }

        // The glyphs that fill a cell reach past the row they stand in, and a bar
        // whose ink is let out of its row paints its background across the words
        // above it and the words below. Every terminal cuts a cell to the grid it
        // is drawn on, and so does this one - of those glyphs alone, because a
        // row of letters is measured to sit in the middle of the band and asks to
        // be allowed past it when the band is squeezed shorter than the face.
        let band = Rect::from_min_size(Pos2::new(rect.min.x, y), Vec2::new(rect.width(), cell.y));
        for fills in [false, true] {
            let job = std::mem::take(&mut jobs[the_job(fills)]);
            if job.text.is_empty() {
                continue;
            }
            // Whatever stands on the floor of a cell among them decides which
            // edge of the row the run is measured from: a run of nothing but
            // upper halves has no bottom edge to aim at.
            let on_the_floor = job.text.chars().any(|ch| !hangs_from_the_ceiling(ch));
            let mut galley = painter.layout_job(job);
            if !fills {
                align_baseline(&mut galley, style.grid.baseline - inset);
            }
            // The glyphs that fill a cell are measured against the cell rather
            // than against the line they stand in: left on the baseline an eighth
            // block hangs into the row below, and a bar misses the floor.
            let ink = galley.mesh_bounds;
            let at = match (fills, on_the_floor, ink.is_finite()) {
                (true, true, true) => Pos2::new(rect.min.x, y + cell.y - ink.max.y),
                (true, false, true) => Pos2::new(rect.min.x, y - ink.min.y),
                _ => Pos2::new(rect.min.x, y + inset),
            };
            if fills {
                painter.with_clip_rect(band).galley(at, galley, default_fg);
            } else {
                painter.galley(at, galley, default_fg);
            }
        }
    }

    // The cursor belongs to the live screen, not to scrollback.
    let state = term.state();
    if scroll_offset == 0 && !state.hide_cursor && (style.cursor_on || !focused) {
        let (crow, ccol) = term.cursor();
        if crow < rows && ccol < cols {
            let at = Rect::from_min_size(
                Pos2::new(
                    rect.min.x + ccol as f32 * cell.x,
                    rect.min.y + crow as f32 * cell.y,
                ),
                cell,
            )
            .shrink(1.0);
            let color = rgb(style.palette.cursor);
            if focused {
                painter.rect_filled(at, 0.0, color);
            } else {
                painter.rect_stroke(at, 0.0, Stroke::new(1.0, color), StrokeKind::Middle);
            }
        }
    }
}

fn run_style(
    c: &vt100::Cell,
    palette: &Palette,
    selection: Option<Selection>,
    row: i64,
    col: u16,
) -> Run {
    // Resolve defaults and bold against their original roles before swapping:
    // inverse default ink must become the default ground, not light ink again.
    let fg = resolve(c.fgcolor(), palette, true, c.bold());
    let bg = resolve(c.bgcolor(), palette, false, false);
    let (fg, bg) = if c.inverse() { (bg, fg) } else { (fg, bg) };
    Run {
        fg,
        bg,
        bold: c.bold(),
        italic: c.italic(),
        dim: c.dim(),
        underline: c.underline(),
        selected: selection.is_some_and(|s| s.contains(row, col)),
        fills: c.contents().chars().next().is_some_and(fills_cell),
    }
}
// ---------------------------------------------------------------------------
// Widget
// ---------------------------------------------------------------------------

/// The strip a finished session is announced in, in points.
const STRIP: f32 = 30.0;

/// What a terminal says about a session that is no longer running.
///
/// A grid that only stops moving is easily mistaken for one that is still
/// thinking, so a dead session gets the bottom of the well to say so in, and
/// the button that starts the whole thing over.
pub struct Notice {
    /// Why the session is over: drawn in `tone`.
    pub text: String,
    /// Label of the button that opens the session again.
    pub action: Option<String>,
    /// The colour of the message: grey for a clean exit, red for a failure.
    pub tone: Color32,
}

/// Draw one terminal and read its input.
///
/// `notice` is what the owner of the session wants said about it no longer
/// running. It gets the bottom strip of the well, and its button comes back as
/// [`Output::restart`].
pub fn show(
    ui: &mut Ui,
    emu: &Arc<Mutex<Emulator>>,
    backend: &Arc<Mutex<Option<Backend>>>,
    st: &mut State,
    style: &Style<'_>,
    notice: Option<&Notice>,
) -> (Output, egui::Response) {
    let mut out = Output::default();

    // ---- geometry -------------------------------------------------------
    // A session that is over gets the bottom of the well to say so in. The strip
    // comes off the grid rather than being painted over it: a reason with a row
    // of glyphs through it is worth less than a row of scrollback. A window too
    // short to spare one is a window with the notice left out rather than one
    // whose grid is squeezed to nothing.
    let room = ui.available_size_before_wrap();
    let notice = notice.filter(|_| room.y > 5.0 * STRIP);
    let strip = if notice.is_some() { STRIP } else { 0.0 };
    let available = room - Vec2::new(2.0 * style.pad, 2.0 * style.pad + strip);
    let (want_cols, want_rows) = fit(available, style.grid.cell);
    let (rows, cols) = {
        let mut term = emu.lock().unwrap();
        if (want_cols, want_rows) != term.size() {
            out.resized = Some(term.resize(want_rows, want_cols));
        }
        term.size()
    };

    let span = Vec2::new(
        cols as f32 * style.grid.cell.x,
        rows as f32 * style.grid.cell.y,
    );
    let size = Vec2::new(
        span.x.min(available.x).max(style.grid.cell.x),
        span.y.min(available.y).max(style.grid.cell.y),
    ) + Vec2::new(2.0 * style.pad, 2.0 * style.pad + strip);
    let (rect, response) = ui.allocate_exact_size(size, Sense::click_and_drag());
    let menu_open = response.context_menu_opened() || response.secondary_clicked();
    let ready = backend.lock().unwrap().is_some();
    let can_focus =
        ui.is_enabled() && !menu_open && ui.memory(|mem| mem.is_above_modal_layer(ui.layer_id()));
    if can_focus
        && (st.want_focus
            || (ready && !st.connected_focus)
            || response.clicked_by(egui::PointerButton::Primary))
    {
        st.want_focus = false;
        st.connected_focus |= ready;
        response.request_focus();
    }
    let focused = can_focus && response.has_focus();
    if !focused || response.gained_focus() {
        st.ime = Composition::default();
    }
    // The cells live inside a rounded well: the padding keeps the first column
    // off the border and the radius keeps the corner from cutting glyphs.
    let well = Rect::from_min_size(
        rect.min + Vec2::splat(style.pad),
        rect.size() - Vec2::splat(2.0 * style.pad),
    );
    // The notice takes the last `strip` points of the well and the cells stop
    // above it, so a pointer reaching for the button cannot select a cell that
    // is no longer there. The wheel still scrolls from anywhere in the widget,
    // notice included.
    let cells = Rect::from_min_size(well.min, well.size() - Vec2::new(0.0, strip));
    ui.painter().rect(
        rect,
        style.radius,
        rgb(style.palette.background),
        (1.0, style.border),
        StrokeKind::Inside,
    );

    // A terminal owns its keys: Tab is shell completion, the arrows are history
    // and cursor movement, Escape cancels. Tell egui not to spend them on
    // keyboard focus navigation while this grid holds the focus.
    if focused {
        ui.memory_mut(|mem| {
            mem.set_focus_lock_filter(
                response.id,
                EventFilter {
                    tab: true,
                    horizontal_arrows: true,
                    vertical_arrows: true,
                    escape: true,
                },
            );
        });
    }

    if let Some(notice) = notice {
        out.restart = notice_strip(ui, notice, style, well, strip);
    }
    let term_state = {
        let mut term = emu.lock().unwrap();
        // Scroll before updating the drag endpoint or copying on release.
        let hovered = ui.input(|i| i.pointer.hover_pos().is_some_and(|p| rect.contains(p)));
        if hovered {
            let scroll = ui.input(|i| i.smooth_scroll_delta).y;
            let lines = (scroll / style.grid.cell.y).trunc() as isize;
            if lines != 0 {
                term.scroll(lines);
                ui.ctx().request_repaint();
            }
        }
        st.sync_selection(&term);
        term.state()
    };

    // ---- pointer --------------------------------------------------------
    let pointer = ui.input(|i| i.pointer.clone());
    let hover = response.hover_pos();
    if response.middle_clicked() {
        if let Some(text) = clipboard_text() {
            type_into(emu, backend, InputEncoder(term_state).paste(&text));
        }
    }

    let modifiers = ui.input(|i| i.modifiers);
    // A press belongs to us only when it started inside the grid; a release
    // belongs to us whenever we are still holding our own drag state.
    let started_inside = !menu_open && pointer.press_origin().is_some_and(|p| rect.contains(p));
    let active_cell = pointer
        .interact_pos()
        .or(hover)
        .and_then(|p| cell_at(cells, style.grid.cell, p));

    if started_inside {
        if let Some(cell) = active_cell {
            let mods = mods_of(&modifiers);
            if pointer.primary_pressed() {
                st.selection = None;
                st.reported_button = None;
                st.dragging = false;
                if term_state.mouse_mode != MouseProtocolMode::None {
                    st.reported_button = Some(MOUSE_LEFT);
                    st.last_cell = Some(cell);
                    type_report(
                        backend,
                        &term_state,
                        MouseReport::Press { button: MOUSE_LEFT },
                        cell,
                        mods,
                    );
                } else {
                    let cell = emu.lock().unwrap().text_position(cell);
                    st.selection = Some(Selection {
                        start: cell,
                        end: cell,
                    });
                    st.dragging = true;
                }
            } else {
                let button = if pointer.secondary_pressed() {
                    Some(MOUSE_RIGHT)
                } else if pointer.button_pressed(egui::PointerButton::Middle) {
                    Some(MOUSE_MIDDLE)
                } else {
                    None
                };
                if let Some(button) = button {
                    if term_state.mouse_mode != MouseProtocolMode::None {
                        st.reported_button = Some(button);
                        st.last_cell = Some(cell);
                        type_report(
                            backend,
                            &term_state,
                            MouseReport::Press { button },
                            cell,
                            mods,
                        );
                    }
                }
            }
        }
    }
    if st.dragging || st.reported_button.is_some() {
        // Keep tracking even if the pointer wanders off the last row.
        if let Some(cell) = active_cell {
            if let Some(button) = st.reported_button {
                if st.last_cell != Some(cell) {
                    st.last_cell = Some(cell);
                    type_report(
                        backend,
                        &term_state,
                        MouseReport::Drag { button },
                        cell,
                        mods_of(&modifiers),
                    );
                }
            } else if let Some(sel) = &mut st.selection {
                sel.end = emu.lock().unwrap().text_position(cell);
            }
        }
    }

    if pointer.any_released() && (st.dragging || st.reported_button.is_some()) {
        let mods = mods_of(&modifiers);
        if let Some(button) = st.reported_button.take() {
            if let Some(cell) = st.last_cell.take() {
                type_report(backend, &term_state, MouseReport::Release, cell, mods);
                let _ = button;
            }
        } else if let Some(sel) = st.selection.take() {
            if sel.is_empty() {
                // A plain click: clear the old selection.
            } else {
                st.selection = Some(sel);
                let text = st.selected_text(&emu.lock().unwrap());
                if !text.is_empty() {
                    out.copy = Some(text);
                }
            }
        }
        st.dragging = false;
    }
    // ---- keyboard -------------------------------------------------------
    if focused {
        keyboard(ui, emu, backend, st, term_state, &mut out);
    }

    // Paint after input so a drag's new endpoint is visible in this frame,
    // even when the pointer stops moving before the next repaint.
    {
        let term = emu.lock().unwrap();
        st.sync_selection(&term);
        paint(
            &ui.painter_at(rect),
            ui.ctx(),
            cells,
            &term,
            style,
            &mut st.guesses,
            st.selection,
            rows,
            cols,
            term.scroll_offset,
            focused,
        );
        if focused && ui.memory(|mem| mem.owns_ime_events(response.id)) {
            ime_output(ui, cells, term.cursor(), style, &st.ime);
        }
    }

    (out, response)
}

/// Preedit stays local; the shell only receives the committed UTF-8 text.
/// Publish the live cursor position so the OS can place its candidate window.
fn ime_output(
    ui: &Ui,
    cells: Rect,
    (row, col): (u16, u16),
    style: &Style<'_>,
    composition: &Composition,
) {
    let cell = style.grid.cell;
    let origin = Pos2::new(
        (cells.left() + col as f32 * cell.x).min(cells.right() - cell.x),
        (cells.top() + row as f32 * cell.y).min(cells.bottom() - cell.y),
    );
    let mut cursor = Rect::from_min_size(origin, Vec2::new(1.0, cell.y));
    if !composition.text.is_empty() {
        let mut job = LayoutJob::default();
        for (index, ch) in composition.text.chars().enumerate() {
            let selected = composition
                .active_range
                .as_ref()
                .is_some_and(|range| range.contains(&index));
            job.append(
                &ch.to_string(),
                0.0,
                TextFormat {
                    font_id: style.font.clone(),
                    color: rgb(if selected {
                        style.palette.background
                    } else {
                        style.palette.foreground
                    }),
                    background: rgb(if selected {
                        style.palette.foreground
                    } else {
                        style.palette.background
                    }),
                    underline: Stroke::new(1.0, rgb(style.palette.cursor)),
                    ..Default::default()
                },
            );
        }
        let painter = ui.painter_at(cells);
        let mut galley = painter.layout_job(job);
        align_baseline(&mut galley, style.grid.baseline - style.grid.inset);
        let at = Pos2::new(
            origin
                .x
                .min((cells.right() - galley.size().x).max(cells.left())),
            origin.y + style.grid.inset,
        );
        let cursor_char = composition
            .active_range
            .as_ref()
            .map_or_else(|| composition.text.chars().count(), |range| range.end);
        cursor.min.x = (at.x
            + galley
                .pos_from_cursor(egui::text::CCursor::new(cursor_char))
                .left())
        .clamp(cells.left(), cells.right() - 1.0);
        cursor.max.x = cursor.min.x + 1.0;
        painter.rect_filled(
            Rect::from_min_size(
                Pos2::new(at.x, origin.y),
                Vec2::new(galley.size().x, cell.y),
            ),
            0.0,
            rgb(style.palette.background),
        );
        painter.galley(at, galley, rgb(style.palette.foreground));
    }
    let to_global = ui
        .ctx()
        .layer_transform_to_global(ui.layer_id())
        .unwrap_or_default();
    ui.output_mut(|out| {
        out.ime = Some(egui::output::IMEOutput {
            purpose: egui::IMEPurpose::Terminal,
            // egui-winit 0.36 forwards `rect`, not `cursor_rect`, to winit.
            // Sending the entire terminal made Windows exclude the whole
            // screen when positioning IME UI on every keyboard event.
            rect: to_global * cursor,
            cursor_rect: to_global * cursor,
            should_interrupt_composition: false,
        });
    });
}

/// Paint the strip a finished session is announced in, and report whether its
/// button was pressed.
///
/// The reason the grid stopped moving and the way to start it again belong
/// together, so the strip lives inside the well rather than in a bar nobody
/// looks at. The message is one line and truncates: the strip is only so tall,
/// and the beginning of a long reason is more use than all of a short one
/// pushed off the edge.
fn notice_strip(ui: &mut Ui, notice: &Notice, style: &Style<'_>, well: Rect, strip: f32) -> bool {
    let band = Rect::from_min_size(
        Pos2::new(well.min.x, well.max.y - strip),
        Vec2::new(well.width(), strip),
    );
    if band.width() <= 0.0 || band.height() <= 0.0 {
        return false;
    }
    let painter = ui.painter_at(band);
    painter.hline(band.x_range(), band.min.y, Stroke::new(1.0, style.border));

    // The button is measured before the message is laid out, so the two cannot
    // land on top of one another however long either of them turns out to be.
    // The button paints its text at the same size the probe does, plus the
    // horizontal padding of a themed button: 32 pt of room is that, generously.
    let action = notice
        .action
        .as_ref()
        .map(|label| (label, label_width(&painter, label) + 32.0));
    let inset = 12.0;
    let room = (band.width() - 2.0 * inset - action.as_ref().map_or(0.0, |(_, w)| *w)).max(0.0);
    let message = Rect::from_min_size(
        Pos2::new(band.min.x + inset, band.min.y),
        Vec2::new(room, strip),
    );
    let _ = ui
        .new_child(
            UiBuilder::new()
                .id_salt("notice message")
                .max_rect(message)
                .layout(Layout::left_to_right(Align::Center)),
        )
        .add(
            egui::Label::new(
                RichText::new(notice.text.as_str())
                    .size(12.5)
                    .color(notice.tone),
            )
            .truncate()
            .selectable(false),
        );

    let Some((label, _)) = action else {
        return false;
    };
    let box_ = Rect::from_min_max(
        Pos2::new(band.min.x + inset, band.min.y),
        Pos2::new(band.max.x - inset, band.max.y),
    );
    ui.new_child(
        UiBuilder::new()
            .id_salt("notice action")
            .max_rect(box_)
            .layout(Layout::right_to_left(Align::Center)),
    )
    .add(egui::Button::new(RichText::new(label.as_str()).size(12.5)).small())
    .on_hover_cursor(CursorIcon::PointingHand)
    .clicked()
}

/// How wide the label of the notice's button is, at the size the button draws it.
fn label_width(painter: &Painter, label: &str) -> f32 {
    painter
        .layout_no_wrap(
            label.to_string(),
            FontId::proportional(12.5),
            Color32::PLACEHOLDER,
        )
        .size()
        .x
}

/// How many cells fit in `available`.
pub fn fit(available: Vec2, cell: Vec2) -> (u16, u16) {
    if cell.x <= 0.0 || cell.y <= 0.0 {
        return (80, 24);
    }
    let cols = (available.x / cell.x).floor().clamp(2.0, 1000.0) as u16;
    let rows = (available.y / cell.y).floor().clamp(2.0, 1000.0) as u16;
    (cols, rows)
}

/// Grid coordinates of a pixel position.
fn cell_at(rect: Rect, cell: Vec2, pos: Pos2) -> Option<(u16, u16)> {
    if !rect.contains(pos) || cell.x <= 0.0 || cell.y <= 0.0 {
        return None;
    }
    let col = ((pos.x - rect.min.x) / cell.x).floor();
    let row = ((pos.y - rect.min.y) / cell.y).floor();
    if col < 0.0 || row < 0.0 {
        return None;
    }
    Some((row as u16, col as u16))
}

fn type_report(
    backend: &Arc<Mutex<Option<Backend>>>,
    state: &TermState,
    report: MouseReport,
    (row, col): (u16, u16),
    mods: Mods,
) {
    if let Some(bytes) = encode_mouse(*state, report, row, col, mods) {
        send(backend, bytes);
    }
}

/// Read the system clipboard (used by middle-click and Shift+Insert).
pub fn clipboard_text() -> Option<String> {
    arboard::Clipboard::new()
        .ok()
        .and_then(|mut clip| clip.get_text().ok())
}

// ---------------------------------------------------------------------------
// Keyboard
// ---------------------------------------------------------------------------

fn keyboard(
    ui: &mut Ui,
    emu: &Arc<Mutex<Emulator>>,
    backend: &Arc<Mutex<Option<Backend>>>,
    st: &mut State,
    state: TermState,
    out: &mut Output,
) {
    let mut events = ui.input(|i| i.events.clone());
    let bytes = keyboard_events(&mut events, emu, st, state, out);
    ui.input_mut(|i| i.events = events);
    if !bytes.is_empty() {
        type_into(emu, backend, bytes);
    }
}

fn keyboard_events(
    events: &mut Vec<egui::Event>,
    emu: &Arc<Mutex<Emulator>>,
    st: &mut State,
    state: TermState,
    out: &mut Output,
) -> Vec<u8> {
    st.sync_selection(&emu.lock().unwrap());
    let encoder = InputEncoder(state);
    // IME and key events can arrive in either order within a frame. Reserve
    // the whole batch for composition, including the key that accepts/cancels
    // a candidate, so Enter cannot accidentally execute the shell command.
    let composing = !st.ime.text.is_empty()
        || events.iter().any(|event| {
            matches!(event,
            egui::Event::Ime(egui::ImeEvent::Preedit { text, .. } | egui::ImeEvent::Commit(text))
                if !text.is_empty())
        });
    // `Event::Text` already carries the keyboard layout and the shift state, so
    // printable keys must not be encoded a second time from their key event.
    let text_seen = events.iter().any(
        |event| matches!(event, egui::Event::Text(text) if text.chars().any(|c| !c.is_control())),
    );
    let mut keep = Vec::new();
    let mut bytes = Vec::new();

    for event in std::mem::take(events) {
        match event {
            egui::Event::Ime(event) => match event {
                egui::ImeEvent::Preedit {
                    text,
                    active_range_chars,
                } => {
                    st.ime.text = text;
                    st.ime.active_range = active_range_chars;
                }
                egui::ImeEvent::Commit(text) => {
                    bytes.extend_from_slice(text.as_bytes());
                    st.ime = Composition::default();
                }
                _ => {}
            },
            egui::Event::Key { .. } | egui::Event::Text(_) if composing => {}
            egui::Event::Key {
                key,
                pressed: true,
                modifiers,
                ..
            } => {
                let mods = mods_of(&modifiers);
                let copy_shortcut = (mods.ctrl && key == egui::Key::Insert)
                    || (modifiers.command && modifiers.shift && key == egui::Key::C);
                let paste_shortcut = (mods.shift && key == egui::Key::Insert)
                    || (modifiers.command && modifiers.shift && key == egui::Key::V);
                if copy_shortcut {
                    if st.selection.is_some() {
                        let text = st.selected_text(&emu.lock().unwrap());
                        if !text.is_empty() {
                            out.copy = Some(text);
                        }
                    }
                } else if paste_shortcut {
                    if let Some(text) = clipboard_text() {
                        bytes.extend(encoder.paste(&text));
                    }
                } else if let Some(seq) = map_key(key, mods, text_seen, &encoder) {
                    bytes.extend(seq);
                } else {
                    keep.push(egui::Event::Key {
                        key,
                        pressed: true,
                        modifiers,
                        repeat: false,
                        physical_key: None,
                    });
                }
            }
            egui::Event::Text(ref text) => {
                let first = text.chars().next();
                if text.chars().count() == 1 && first.is_some_and(|c| !c.is_control()) {
                    bytes.extend(
                        encoder
                            .encode(KeyCode::Char(first.unwrap()), Mods::default())
                            .unwrap_or_default(),
                    );
                } else if text.chars().count() > 1 {
                    bytes.extend_from_slice(text.as_bytes());
                } else {
                    keep.push(event.clone());
                }
            }
            egui::Event::Paste(ref text) => {
                bytes.extend(encoder.paste(text));
            }
            egui::Event::Copy | egui::Event::Cut => match st.selection {
                Some(_) => {
                    let text = st.selected_text(&emu.lock().unwrap());
                    if text.is_empty() {
                        bytes.push(0x03);
                    } else {
                        out.copy = Some(text);
                    }
                }
                None => bytes.push(0x03),
            },
            _ => keep.push(event.clone()),
        }
    }

    *events = keep;
    bytes
}

/// Map one physical key to bytes, or `None` to let `Event::Text` handle it.
fn map_key(key: egui::Key, mods: Mods, text_seen: bool, encoder: &InputEncoder) -> Option<Vec<u8>> {
    use egui::Key as K;
    let code = match key {
        K::ArrowUp => KeyCode::Up,
        K::ArrowDown => KeyCode::Down,
        K::ArrowLeft => KeyCode::Left,
        K::ArrowRight => KeyCode::Right,
        K::Home => KeyCode::Home,
        K::End => KeyCode::End,
        K::PageUp => KeyCode::PageUp,
        K::PageDown => KeyCode::PageDown,
        K::Insert => KeyCode::Insert,
        K::Delete => KeyCode::Delete,
        K::Enter => KeyCode::Enter,
        // Shift+Tab is reverse completion in zsh/fish and undo in readline-ish
        // shells; plain Tab is the classic completion key.
        K::Tab if mods.shift => KeyCode::BackTab,
        K::Tab => KeyCode::Tab,
        K::Backspace => KeyCode::Backspace,
        K::Escape => KeyCode::Escape,
        K::F1 => KeyCode::F(1),
        K::F2 => KeyCode::F(2),
        K::F3 => KeyCode::F(3),
        K::F4 => KeyCode::F(4),
        K::F5 => KeyCode::F(5),
        K::F6 => KeyCode::F(6),
        K::F7 => KeyCode::F(7),
        K::F8 => KeyCode::F(8),
        K::F9 => KeyCode::F(9),
        K::F10 => KeyCode::F(10),
        K::F11 => KeyCode::F(11),
        K::F12 => KeyCode::F(12),
        other => {
            // Printable keys are the text events' job. Only a Ctrl/Alt chord
            // needs the key event (Ctrl+A, Alt+B, ...), and even then a text
            // event for the same press wins so nothing is sent twice.
            let ch = printable_of(other)?;
            if mods.ctrl || mods.alt {
                if text_seen {
                    return None;
                }
                return encoder.encode(KeyCode::Char(ch), mods);
            }
            return None;
        }
    };
    encoder.encode(code, mods)
}

/// The unshifted character a key produces, used for Ctrl/Alt chords only.
fn printable_of(key: egui::Key) -> Option<char> {
    use egui::Key as K;
    let letter = match key {
        K::A => 'a',
        K::B => 'b',
        K::C => 'c',
        K::D => 'd',
        K::E => 'e',
        K::F => 'f',
        K::G => 'g',
        K::H => 'h',
        K::I => 'i',
        K::J => 'j',
        K::K => 'k',
        K::L => 'l',
        K::M => 'm',
        K::N => 'n',
        K::O => 'o',
        K::P => 'p',
        K::Q => 'q',
        K::R => 'r',
        K::S => 's',
        K::T => 't',
        K::U => 'u',
        K::V => 'v',
        K::W => 'w',
        K::X => 'x',
        K::Y => 'y',
        K::Z => 'z',
        K::Num0 => '0',
        K::Num1 => '1',
        K::Num2 => '2',
        K::Num3 => '3',
        K::Num4 => '4',
        K::Num5 => '5',
        K::Num6 => '6',
        K::Num7 => '7',
        K::Num8 => '8',
        K::Num9 => '9',
        K::Space => ' ',
        K::Minus => '-',
        K::Period => '.',
        K::Comma => ',',
        K::Slash => '/',
        K::Backslash => '\\',
        K::Semicolon => ';',
        K::Quote => '\'',
        K::OpenBracket => '[',
        K::CloseBracket => ']',
        K::Backtick => '`',
        K::Equals => '=',
        _ => return None,
    };
    Some(letter)
}

/// Mouse wheel buttons, re-exported for the caller's context menu.
pub const WHEEL: [u16; 2] = [MOUSE_WHEEL_UP, MOUSE_WHEEL_DOWN];
/// The release code, used by the mouse protocol.
pub const RELEASE: u16 = MOUSE_RELEASE;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inverse_colours_swap_resolved_defaults_and_preserve_background_intensity() {
        let palette = Palette::preset("Classic");
        let mut parser = vt100::Parser::new(1, 8, 0);
        parser.process(b"\x1b[36;7mA\x1b[0;1;32;7mB\x1b[0;1;46;7mC\x1b[0;7mD");
        let screen = parser.screen();
        let runs: Vec<_> = (0..4)
            .map(|col| run_style(screen.cell(0, col).unwrap(), &palette, None, 0, col))
            .collect();
        assert_eq!(runs[0].fg, rgb(palette.background));
        assert_eq!(runs[0].bg, rgb(palette.ansi[6]));
        assert_eq!(runs[1].fg, rgb(palette.background));
        assert_eq!(runs[1].bg, rgb(palette.ansi[10]));
        assert_eq!(runs[2].fg, rgb(palette.ansi[6]));
        assert_eq!(runs[2].bg, rgb(palette.foreground));
        assert_eq!(runs[3].fg, rgb(palette.background));
        assert_eq!(runs[3].bg, rgb(palette.foreground));
    }

    fn key(key: egui::Key) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::default(),
        }
    }

    fn preedit(text: &str) -> egui::Event {
        egui::Event::Ime(egui::ImeEvent::Preedit {
            text: text.into(),
            active_range_chars: Some(0..text.chars().count()),
        })
    }

    fn input_bytes(st: &mut State, events: Vec<egui::Event>) -> Vec<u8> {
        let emu = Arc::new(Mutex::new(Emulator::new(4, 40, 0)));
        let mut events = events;
        keyboard_events(
            &mut events,
            &emu,
            st,
            TermState {
                bracketed_paste: true,
                ..Default::default()
            },
            &mut Output::default(),
        )
    }

    #[test]
    fn ime_candidates_stay_local_and_commit_utf8_once() {
        let mut st = State::default();
        assert!(input_bytes(&mut st, vec![key(egui::Key::N), preedit("ni hao")]).is_empty());
        assert_eq!(st.ime.text, "ni hao");
        for key in [
            egui::Key::Enter,
            egui::Key::Backspace,
            egui::Key::ArrowDown,
            egui::Key::Space,
            egui::Key::Num1,
        ] {
            assert!(input_bytes(&mut st, vec![self::key(key)]).is_empty());
        }
        let commit = egui::Event::Ime(egui::ImeEvent::Commit("你好、日本語、한글🙂".into()));
        assert_eq!(
            input_bytes(&mut st, vec![preedit(""), key(egui::Key::Enter), commit]),
            "你好、日本語、한글🙂".as_bytes(),
        );
        assert!(st.ime.text.is_empty());
        assert_eq!(input_bytes(&mut st, vec![key(egui::Key::Enter)]), b"\r");
    }

    #[test]
    fn ime_commit_before_accept_key_does_not_execute_command() {
        let mut st = State::default();
        assert_eq!(
            input_bytes(
                &mut st,
                vec![
                    egui::Event::Ime(egui::ImeEvent::Commit("中文".into())),
                    key(egui::Key::Enter),
                ]
            ),
            "中文".as_bytes()
        );
        assert_eq!(
            input_bytes(&mut st, vec![key(egui::Key::Backspace)]),
            b"\x7f"
        );
    }

    #[test]
    fn cancelling_composition_restores_normal_terminal_keys() {
        let mut st = State::default();
        input_bytes(&mut st, vec![preedit("zhong")]);
        assert!(input_bytes(&mut st, vec![key(egui::Key::Escape), preedit("")]).is_empty());
        assert!(st.ime.text.is_empty());
        assert_eq!(
            input_bytes(&mut st, vec![key(egui::Key::ArrowUp)]),
            b"\x1b[A"
        );
    }

    #[test]
    fn unicode_typing_and_bracketed_paste_remain_distinct() {
        let mut st = State::default();
        assert_eq!(
            input_bytes(&mut st, vec![egui::Event::Text("é".into())]),
            "é".as_bytes()
        );
        assert_eq!(
            input_bytes(&mut st, vec![egui::Event::Text("中文🙂".into())]),
            "中文🙂".as_bytes()
        );
        assert_eq!(
            input_bytes(&mut st, vec![egui::Event::Paste("中文".into())]),
            "\x1b[200~中文\x1b[201~".as_bytes()
        );
    }

    fn terminal_frame(
        ctx: &Context,
        st: &mut State,
        emu: &Arc<Mutex<Emulator>>,
        backend: &Arc<Mutex<Option<Backend>>>,
        events: Vec<egui::Event>,
        other_focus: bool,
    ) -> egui::FullOutput {
        let palette = Palette::default();
        let font = FontId::monospace(16.0);
        let style = Style {
            grid: measured_grid(&font, 1.0),
            font,
            palette: &palette,
            cursor_on: true,
            pad: 0.0,
            radius: 0.0,
            border: Color32::TRANSPARENT,
        };
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 200.0))),
                events,
                ..Default::default()
            },
            |ui| {
                if other_focus {
                    ui.memory_mut(|mem| mem.request_focus(egui::Id::new("other-input")));
                }
                show(ui, emu, backend, st, &style, None);
            },
        );
        output.textures_delta.clear();
        output
    }

    #[test]
    fn shell_readiness_focuses_once_and_accepts_the_first_input() {
        let ctx = Context::default();
        let mut st = State::default();
        let emu = Arc::new(Mutex::new(Emulator::new(4, 40, 0)));
        let backend = Arc::new(Mutex::new(None));
        let output = terminal_frame(&ctx, &mut st, &emu, &backend, vec![], true);
        assert!(!st.connected_focus);
        assert!(output.platform_output.ime.is_none());

        let (handle, mut rx) = crate::ssh::client::TerminalHandle::test_channel();
        *backend.lock().unwrap() = Some(Backend::Ssh(handle));
        let output = terminal_frame(
            &ctx,
            &mut st,
            &emu,
            &backend,
            vec![egui::Event::Text("首字".into())],
            false,
        );
        assert!(st.connected_focus);
        assert!(output.platform_output.ime.is_some());
        assert!(
            matches!(rx.try_recv(), Ok(crate::ssh::client::TermInput::Data(bytes)) if bytes == "首字".as_bytes())
        );

        terminal_frame(
            &ctx,
            &mut st,
            &emu,
            &backend,
            vec![preedit("zhongwen")],
            false,
        );
        assert!(
            rx.try_recv().is_err(),
            "preedit must never reach the SSH channel"
        );
        terminal_frame(
            &ctx,
            &mut st,
            &emu,
            &backend,
            vec![
                key(egui::Key::Enter),
                egui::Event::Ime(egui::ImeEvent::Commit("中文".into())),
            ],
            false,
        );
        assert!(
            matches!(rx.try_recv(), Ok(crate::ssh::client::TermInput::Data(bytes)) if bytes == "中文".as_bytes())
        );
        assert!(
            rx.try_recv().is_err(),
            "the accept key must not send an extra command"
        );

        let output = terminal_frame(&ctx, &mut st, &emu, &backend, vec![], true);
        assert!(
            output.platform_output.ime.is_none(),
            "a ready shell must not repeatedly steal focus"
        );
        assert_eq!(
            ctx.memory(|mem| mem.focused()),
            Some(egui::Id::new("other-input"))
        );
    }

    #[test]
    fn ime_tracks_terminal_cursor_and_clears_on_focus_loss() {
        let ctx = Context::default();
        let mut st = State {
            want_focus: true,
            ..Default::default()
        };
        let emu = Arc::new(Mutex::new(Emulator::new(4, 40, 0)));
        emu.lock().unwrap().feed(b"\x1b[3;5H");
        let backend = Arc::new(Mutex::new(None));
        let output = terminal_frame(&ctx, &mut st, &emu, &backend, vec![], false);
        let ime = output.platform_output.ime.unwrap();
        let grid = measured_grid(&FontId::monospace(16.0), 1.0);
        assert!((ime.cursor_rect.left() - 4.0 * grid.cell.x).abs() < 0.1);
        assert!((ime.cursor_rect.top() - 2.0 * grid.cell.y).abs() < 0.1);
        // The integration sends `rect` to the native IME; it must be the
        // caret area rather than the entire terminal widget.
        assert_eq!(ime.rect, ime.cursor_rect);
        assert_eq!(ime.purpose, egui::IMEPurpose::Terminal);
        assert_eq!(ime.rect.width(), 1.0);
        assert_eq!(ime.rect.height(), grid.cell.y);
        let output = terminal_frame(&ctx, &mut st, &emu, &backend, vec![preedit("nihao")], false);
        assert_eq!(st.ime.text, "nihao");
        let composing_ime = output.platform_output.ime.as_ref().unwrap();
        assert_eq!(composing_ime.rect, composing_ime.cursor_rect);
        assert_eq!(composing_ime.rect.top(), ime.rect.top());
        assert!(composing_ime.rect.left() > ime.rect.left());
        assert!(output
            .shapes
            .iter()
            .any(|s| matches!(&s.shape, egui::Shape::Text(text) if text.galley.text() == "nihao")));
        assert!(!emu.lock().unwrap().screen().contents().contains("nihao"));
        let output = terminal_frame(&ctx, &mut st, &emu, &backend, vec![], true);
        assert!(output.platform_output.ime.is_none());
        assert!(st.ime.text.is_empty());
    }

    fn check_mixed_baselines(fonts: egui::FontDefinitions, text: &str) {
        for scale in [1.0, 1.25, 1.5, 2.0] {
            let ctx = Context::default();
            ctx.set_fonts(fonts.clone());
            ctx.set_pixels_per_point(scale);
            for size in [12.0, 14.0, 18.0] {
                for spacing in [0.8, 1.2] {
                    let font = FontId::monospace(size);
                    let palette = Palette::default();
                    let mut term = Emulator::new(3, 100, 0);
                    // Also exercise colour/italic sections and a Latin-only row.
                    term.feed(format!("{text}\x1b[31;3m tail\x1b[0m\r\nHxlp|_").as_bytes());
                    let mut grid = Grid::default();
                    let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                        grid = Grid::measure(&ctx, &font, spacing);
                        let style = Style {
                            font: font.clone(),
                            grid,
                            palette: &palette,
                            cursor_on: false,
                            pad: 0.0,
                            radius: 0.0,
                            border: Color32::TRANSPARENT,
                        };
                        paint(
                            ui.painter(),
                            &ctx,
                            Rect::from_min_size(Pos2::ZERO, Vec2::new(1000.0, 300.0)),
                            &term,
                            &style,
                            &mut Guesses::default(),
                            None,
                            3,
                            100,
                            0,
                            true,
                        );
                    });
                    output.textures_delta.clear();
                    let mut checked = 0;
                    for clipped in &output.shapes {
                        let egui::Shape::Text(painted) = &clipped.shape else {
                            continue;
                        };
                        let row_index = ((painted.pos.y - grid.inset) / grid.cell.y).round();
                        let expected = row_index * grid.cell.y + grid.baseline;
                        let original =
                            ctx.fonts_mut(|fonts| fonts.layout_job((*painted.galley.job).clone()));
                        for (row, before) in painted.galley.rows.iter().zip(&original.rows) {
                            let baseline = row.glyphs[0].pos.y;
                            assert!(
                                (painted.pos.y + baseline - expected).abs() < 0.01,
                                "mixed and Latin-only rows must use the grid baseline"
                            );
                            for (index, glyph) in row.glyphs.iter().enumerate() {
                                assert!((glyph.pos.y - baseline).abs() < 0.01,
                                    "{:?} baseline {} differs from {baseline} at {size} pt / {scale}x",
                                    glyph.chr, glyph.pos.y);
                                let old = &before.glyphs[index];
                                assert_eq!(glyph.pos.x, old.pos.x, "columns must stay fixed");
                                let start = glyph.first_vertex as usize;
                                let end = row
                                    .glyphs
                                    .get(index + 1)
                                    .map_or(row.visuals.glyph_vertex_range.end, |next| {
                                        next.first_vertex as usize
                                    });
                                for vertex in start..end {
                                    let a = row.visuals.mesh.vertices[vertex];
                                    let b = before.visuals.mesh.vertices[vertex];
                                    assert_eq!(a.pos.x, b.pos.x);
                                    assert_eq!(a.uv, b.uv);
                                    assert_eq!(a.color, b.color);
                                    assert!(
                                        (a.pos.y - b.pos.y - (baseline - old.pos.y)).abs() < 0.01,
                                        "glyph mesh must move with its baseline"
                                    );
                                }
                                checked += 1;
                            }
                            assert_eq!(row.visuals.mesh_bounds, row.visuals.mesh.calc_bounds());
                        }
                    }
                    assert!(
                        checked > text.chars().count(),
                        "no terminal text was painted"
                    );
                }
            }
        }
    }

    #[test]
    fn fallback_text_shares_the_terminal_baseline() {
        check_mixed_baselines(egui::FontDefinitions::default(), "Hxlp|_ \u{1f600} English");
    }

    #[cfg(windows)]
    #[test]
    fn chinese_and_english_share_the_terminal_baseline() {
        let mut fonts = egui::FontDefinitions::default();
        let Ok(data) = std::fs::read(r"C:\Windows\Fonts\msyh.ttc") else {
            eprintln!("skipping CJK font check: Microsoft YaHei is not installed");
            return;
        };
        fonts.font_data.insert(
            "CJK".to_string(),
            Arc::new(egui::FontData::from_owned(data)),
        );
        fonts
            .families
            .get_mut(&egui::FontFamily::Monospace)
            .unwrap()
            .push("CJK".to_string());
        check_mixed_baselines(fonts, "INFO 请求参数值: callChannel 返回值: 成功 200");
    }

    /// `Grid::measure` for `font`, taken in a context of its own: egui has no
    /// fonts until a context has begun a pass, and a test measures before it
    /// draws anything. Both contexts are the default ones at one point per
    /// point, so what one measures is what the other draws.
    fn measured_grid(font: &FontId, line_spacing: f32) -> Grid {
        let ctx = egui::Context::default();
        // The font atlas only exists once a pass has begun.
        ctx.begin_pass(egui::RawInput::default());
        Grid::measure(&ctx, font, line_spacing)
    }

    /// The grid of `font` pinned to `cell`, so a test can name a column in
    /// points without caring how tall a row the face behind it asks for.
    fn pinned_grid(font: &FontId, cell: Vec2) -> Grid {
        Grid {
            cell,
            ..measured_grid(font, 1.0)
        }
    }

    // Every cell has to land on its own column. A character the terminal face
    // cannot paint arrives from a fallback face with a different advance, and left
    // to itself that glyph drags the rest of the row sideways with it.
    #[test]
    fn a_fallback_glyph_leaves_the_grid_where_it_is() {
        let ctx = egui::Context::default();
        // The font atlas only exists once a pass has begun.
        ctx.begin_pass(egui::RawInput::default());
        let font = FontId::monospace(14.0);
        let cell = ctx.fonts_mut(|fonts| fonts.glyph_width(&font, 'M'));
        assert!(cell > 0.0, "the test needs a font to measure");

        // A grinning face is in none of the text faces, so an emoji fallback
        // paints it - at an advance nothing like the terminal's.
        let cells = [('a', 1), ('\u{1f600}', 1), ('b', 1)];
        let mut jobs = [LayoutJob::default(), LayoutJob::default()];
        let mut guesses = Guesses::default();
        append_cells(
            &mut jobs,
            false,
            &mut guesses,
            &ctx,
            &font,
            cell,
            &cells,
            TextFormat::default(),
        );
        let galley = ctx.fonts_mut(|fonts| fonts.layout_job(std::mem::take(&mut jobs[LETTERS])));
        let last = galley.rows[0]
            .glyphs
            .last()
            .expect("the run should have painted");
        assert!(
            (last.pos.x - 2.0 * cell).abs() < 0.5,
            "the third cell drifted to {} instead of {}",
            last.pos.x,
            2.0 * cell
        );
    }

    // A block cursor fills its cell, as a terminal cursor does, so the text it
    // belongs to has to hold the middle of that cell. A face keeps most of its
    // blank in the box below the baseline - egui keeps all of its line gap there
    // - so a row centred on the box it is laid out in writes its letters above
    // the block, and the pair reads as two lines rather than one.
    #[test]
    fn the_cursor_block_holds_the_text_it_sits_on() {
        let emu = Arc::new(Mutex::new(Emulator::new(4, 20, 0)));
        let backend = Arc::new(Mutex::new(None));
        let palette = Palette::default();
        // Ascenders, descenders and the underscore: the tallest and the lowest
        // ink a row of text can carry, so the row is measured over all of it.
        emu.lock().unwrap().feed(b"Hxlp|_");
        let font = FontId::monospace(16.0);
        let grid = measured_grid(&font, 1.0);
        let ctx = egui::Context::default();
        let style = Style {
            font,
            grid,
            palette: &palette,
            cursor_on: true,
            pad: 0.0,
            radius: 0.0,
            border: Color32::TRANSPARENT,
        };
        let mut st = State::default();
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 200.0))),
                ..Default::default()
            },
            |ui| {
                let _ = show(ui, &emu, &backend, &mut st, &style, None);
            },
        );
        // There is no renderer here to apply the font texture to.
        output.textures_delta.clear();

        let (row, col) = emu.lock().unwrap().cursor();
        let block = output
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Rect(boxed) => Some(boxed.rect),
                _ => None,
            })
            .find(|boxed| {
                (boxed.center().x - (col as f32 + 0.5) * grid.cell.x).abs() < 0.5
                    && (boxed.width() - (grid.cell.x - 2.0)).abs() < 0.5
            })
            .expect("the grid painted no cursor");
        let ink = output
            .shapes
            .iter()
            .find_map(|clipped| match &clipped.shape {
                egui::Shape::Text(painted) if painted.galley.text().contains("Hxlp") => {
                    Some(painted.pos.y + painted.galley.mesh_bounds.center().y)
                }
                _ => None,
            })
            .expect("the grid painted no text");
        assert_eq!((row, col), (0, 6), "the test draws one word and a cursor");
        assert!(
            (block.center().y - ink).abs() <= 0.75,
            "the block on row {row} is centred on {} while its text is centred on {}",
            block.center().y,
            ink,
        );
    }

    /// Text the face can paint on its own stays one run: snapping a grid that
    /// already lines up would only buy layout work.
    #[test]
    fn text_that_already_lines_up_stays_one_run() {
        let ctx = egui::Context::default();
        // The font atlas only exists once a pass has begun.
        ctx.begin_pass(egui::RawInput::default());
        let font = FontId::monospace(14.0);
        let cell = ctx.fonts_mut(|fonts| fonts.glyph_width(&font, 'M'));
        let cells: Vec<(char, u16)> = "docker compose up".chars().map(|ch| (ch, 1)).collect();
        let mut jobs = [LayoutJob::default(), LayoutJob::default()];
        let mut guesses = Guesses::default();
        append_cells(
            &mut jobs,
            false,
            &mut guesses,
            &ctx,
            &font,
            cell,
            &cells,
            TextFormat::default(),
        );
        assert_eq!(
            jobs[LETTERS].sections.len(),
            1,
            "an aligned run must not split"
        );
    }

    // One glyph from a fallback face used to drag every cell after it off its
    // column, which is how a box painted by a monitoring program ends up torn
    // apart. Whatever a font does with a glyph, it has to start on a boundary.
    #[test]
    fn every_glyph_lands_on_a_cell_column() {
        let emu = Arc::new(Mutex::new(Emulator::new(3, 60, 0)));
        let backend = Arc::new(Mutex::new(None));
        let palette = Palette::default();
        let cell = Vec2::new(8.0, 16.0);
        let font = FontId::monospace(14.0);
        // Box drawing, the shades and the eighth blocks a bar is drawn from,
        // braille, and one ideograph: egui's own faces hold none of these.
        let art = ("\u{250c}\u{2500}\u{2500} Speed \u{2500}\u{2510}\u{2591}\u{2592}\u{2593}\u{2588}\u{2581}\u{2800}\u{7528} tail\u{0d}\u{0a}").repeat(3);
        emu.lock().unwrap().feed(art.as_bytes());

        let ctx = egui::Context::default();
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 300.0),
            )),
            ..Default::default()
        };
        let style = Style {
            font: font.clone(),
            grid: pinned_grid(&font, cell),
            palette: &palette,
            cursor_on: false,
            pad: 0.0,
            radius: 0.0,
            border: Color32::TRANSPARENT,
        };
        let mut st = State::default();
        let mut output = ctx.run_ui(raw, |ui| {
            let _ = show(ui, &emu, &backend, &mut st, &style, None);
        });
        // There is no renderer here to apply the font texture to.
        output.textures_delta.clear();

        let mut columns: Vec<f32> = Vec::new();
        for clipped in &output.shapes {
            let egui::Shape::Text(painted) = &clipped.shape else {
                continue;
            };
            for row in &painted.galley.rows {
                for glyph in &row.glyphs {
                    columns.push(painted.pos.x + glyph.pos.x);
                }
            }
        }
        assert!(columns.len() > 60, "the grid painted nothing to check");
        let left = columns.iter().cloned().fold(f32::INFINITY, f32::min);
        for x in columns {
            let drift = (x - left).rem_euclid(cell.x);
            // egui lands a glyph on a whole pixel, so a column can sit a pixel off
            // its neighbour; anything wider than that has slid out of its cell.
            assert!(
                drift.min(cell.x - drift) < 1.5,
                "a glyph sits {} points off its column",
                drift.min(cell.x - drift)
            );
        }
    }
    // A click on the right-click menu lands inside the grid rect as far as raw
    // pointer input is concerned, and must not be read as a click on a cell -
    // that would collapse the selection the menu is about to copy.
    #[test]
    fn a_click_on_the_menu_leaves_the_selection_alone() {
        let emu = Arc::new(Mutex::new(Emulator::new(4, 20, 0)));
        let backend = Arc::new(Mutex::new(None));
        let palette = Palette::default();
        let font = FontId::monospace(12.0);
        let grid = pinned_grid(&font, Vec2::new(8.0, 16.0));
        let before = Some(Selection {
            start: (0, 0),
            end: (0, 3),
        });
        let at = egui::pos2(20.0, 10.0);

        for menu_open in [true, false] {
            let mut st = State {
                selection: before,
                ..State::default()
            };
            let ctx = egui::Context::default();
            let mut raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(400.0, 200.0),
                )),
                ..Default::default()
            };
            let events = vec![
                egui::Event::PointerMoved(at),
                egui::Event::PointerButton {
                    pos: at,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ];
            let style = Style {
                font: font.clone(),
                grid,
                palette: &palette,
                cursor_on: true,
                pad: 0.0,
                radius: 0.0,
                border: Color32::TRANSPARENT,
            };
            let mut popup_id = None;
            let mut output = ctx.run_ui(raw.clone(), |ui| {
                let (_, response) = show(ui, &emu, &backend, &mut st, &style, None);
                popup_id = Some(egui::Popup::default_response_id(&response));
            });
            output.textures_delta.clear();
            raw.events = events;
            let mut output = ctx.run_ui(raw, |ui| {
                if menu_open {
                    egui::Popup::open_id(ui.ctx(), popup_id.unwrap());
                }
                let _ = show(ui, &emu, &backend, &mut st, &style, None);
            });
            // There is no renderer here to apply the font texture to.
            output.textures_delta.clear();

            if menu_open {
                assert_eq!(st.selection, before, "the menu click moved the selection");
                assert!(!st.dragging, "the menu click started a drag");
            } else {
                assert_ne!(st.selection, before, "a click on the grid must start one");
                assert!(st.dragging);
            }
        }
    }

    /// What one laid-out frame of the widget reported.
    struct Drawn {
        /// The cost of one cell, as the widget was told to lay it out.
        cell: Vec2,
        /// The grid the screen ended up with, in cells.
        grid: Vec2,
        out: Output,
        /// A press inside the cells starts a selection drag.
        dragging: bool,
        selection: Option<Selection>,
        /// Every run of text the widget painted, with the height of its top.
        text: Vec<(String, f32)>,
        /// Every box the widget painted, filled or not.
        boxes: Vec<Rect>,
    }

    /// Draw the widget on its own, once per entry of `passes`, and report the
    /// last frame.
    ///
    /// A press only reaches a widget in the frame after the one that painted it:
    /// egui hit-tests against the rectangles the previous pass left behind, so a
    /// single frame can show a notice but never answer to its button.
    ///
    /// The widget is the only thing in the pass and the well has no padding, so
    /// the grid starts at the top-left of the window and the strip reserved
    /// beneath it sits at a height a test can name without measuring anything.
    fn frames(notice: Option<&Notice>, passes: Vec<Vec<egui::Event>>) -> Drawn {
        let emu = Arc::new(Mutex::new(Emulator::new(24, 80, 0)));
        terminal_frames(
            notice,
            emu,
            passes
                .into_iter()
                .map(|events| (Vec::new(), events))
                .collect(),
        )
    }

    fn terminal_frames(
        notice: Option<&Notice>,
        emu: Arc<Mutex<Emulator>>,
        passes: Vec<(Vec<u8>, Vec<egui::Event>)>,
    ) -> Drawn {
        let backend = Arc::new(Mutex::new(None));
        let palette = Palette::default();
        let cell = Vec2::new(8.0, 16.0);
        let font = FontId::monospace(14.0);
        let style = Style {
            font: font.clone(),
            grid: pinned_grid(&font, cell),
            palette: &palette,
            cursor_on: false,
            pad: 0.0,
            radius: 0.0,
            border: Color32::TRANSPARENT,
        };
        let mut st = State::default();
        let ctx = egui::Context::default();
        let mut drawn = Vec::new();
        for (bytes, events) in passes {
            emu.lock().unwrap().feed(&bytes);
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 400.0))),
                events,
                ..Default::default()
            };
            let mut out = Output::default();
            let mut output = ctx.run_ui(raw, |ui| {
                out = show(ui, &emu, &backend, &mut st, &style, notice).0;
            });
            // There is no renderer here to apply the font texture to.
            output.textures_delta.clear();
            let (rows, cols) = emu.lock().unwrap().size();
            let text: Vec<(String, f32)> = output
                .shapes
                .iter()
                .filter_map(|clipped| match &clipped.shape {
                    egui::Shape::Text(painted) => {
                        Some((painted.galley.text().to_string(), painted.pos.y))
                    }
                    _ => None,
                })
                .collect();
            let boxes: Vec<Rect> = output
                .shapes
                .iter()
                .filter_map(|clipped| match &clipped.shape {
                    egui::Shape::Rect(boxed) => Some(boxed.rect),
                    _ => None,
                })
                .collect();
            drawn.push(Drawn {
                cell,
                grid: Vec2::new(cols as f32, rows as f32),
                out,
                dragging: st.dragging,
                selection: st.selection,
                text,
                boxes,
            });
        }
        drawn
            .pop()
            .expect("a widget that is never drawn has nothing to report")
    }

    /// One frame of [`frames`].
    fn drawn(notice: Option<&Notice>, events: Vec<egui::Event>) -> Drawn {
        frames(notice, vec![events])
    }

    #[test]
    fn selection_is_updated_and_painted_while_the_mouse_is_held() {
        for (start, end) in [((0, 2), (0, 6)), ((0, 6), (0, 2)), ((0, 2), (1, 4))] {
            let position =
                |(row, col): (u16, u16)| Pos2::new(col as f32 * 8.0 + 4.0, row as f32 * 16.0 + 8.0);
            let press = egui::Event::PointerButton {
                pos: position(start),
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            };
            let passes = vec![
                vec![],
                vec![egui::Event::PointerMoved(position(start)), press],
                vec![egui::Event::PointerMoved(position(end))],
            ];
            let selected = Selection {
                start: (i64::from(start.0), start.1),
                end: (i64::from(end.0), end.1),
            };
            let normalized = selected.normalized();
            let last_col = if start.0 == end.0 {
                normalized.end.1
            } else {
                79
            };
            let expected = Rect::from_min_max(
                Pos2::new(normalized.start.1 as f32 * 8.0, 0.0),
                Pos2::new((last_col + 1) as f32 * 8.0, 16.0),
            );
            // Check both the movement frame and an idle frame with the button
            // still held: no release or later pointer event should be needed.
            for idle in [false, true] {
                let mut events = passes.clone();
                if idle {
                    events.push(vec![]);
                }
                let drawn = frames(None, events);
                assert!(drawn.dragging);
                assert_eq!(drawn.selection, Some(selected));
                assert!(drawn.out.copy.is_none(), "dragging must not copy yet");
                assert!(
                    drawn.boxes.contains(&expected),
                    "missing selection {expected:?}: {:?}",
                    drawn.boxes
                );
            }
            let mut events = passes;
            events.push(vec![egui::Event::PointerButton {
                pos: position(end),
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }]);
            let drawn = frames(None, events);
            assert!(!drawn.dragging);
            assert_eq!(drawn.selection, Some(selected));
        }
    }

    #[test]
    fn selected_text_and_highlight_follow_output_and_scrollback() {
        for reverse in [false, true] {
            let mut term = Emulator::new(4, 12, 20);
            term.feed(b"line0\r\nline1\r\nline2\r\nline3\r\nline4\r\nline5");
            let start = term.text_position((1, 1));
            let end = term.text_position((2, 3));
            let mut st = State::default();
            st.selection = Some(if reverse {
                Selection {
                    start: end,
                    end: start,
                }
            } else {
                Selection { start, end }
            });
            assert_eq!(st.selected_text(&term), "ine3\nline");
            let selected = st.selection.unwrap();

            term.feed(b"\r\nline6");
            assert_eq!(st.selected_text(&term), "ine3\nline");
            assert!(selected.contains(term.text_position((0, 1)).0, 1));
            assert!(!selected.contains(term.text_position((2, 0)).0, 0));

            term.scroll(3);
            assert_eq!(st.selected_text(&term), "ine3\nline");
            assert!(selected.contains(term.text_position((3, 1)).0, 1));
            // New output keeps a scrolled viewport anchored to the same text.
            let top = term.text_position((0, 0));
            term.feed(b"\r\nline7");
            assert_eq!(term.scroll_offset, term.screen().scrollback());
            assert_eq!(term.text_position((0, 0)), top);
            assert_eq!(st.selected_text(&term), "ine3\nline");

            term.scroll_to_bottom();
            let mut events = vec![egui::Event::Copy];
            let mut out = Output::default();
            assert!(keyboard_events(
                &mut events,
                &Arc::new(Mutex::new(term)),
                &mut st,
                TermState::default(),
                &mut out
            )
            .is_empty());
            assert_eq!(out.copy.as_deref(), Some("ine3\nline"));
        }
    }

    #[test]
    fn selections_survive_full_history_until_the_selected_rows_are_evicted() {
        for capacity in [0, 2] {
            let mut term = Emulator::new(3, 8, capacity);
            term.feed(b"same\r\nsame\r\nsame\r\nsame\r\nsame");
            let mut st = State::default();
            st.selection = Some(Selection {
                start: term.text_position((1, 1)),
                end: term.text_position((2, 2)),
            });
            assert_eq!(st.selected_text(&term), "ame\nsam");
            term.feed(b"\r\nsame");
            assert_eq!(st.selected_text(&term), "ame\nsam");
            assert!(st
                .selection
                .unwrap()
                .contains(term.text_position((0, 1)).0, 1));
            for _ in 0..capacity + 3 {
                term.feed(b"\r\nsame");
            }
            assert!(st.selected_text(&term).is_empty());
            assert!(st.selection.is_none());
        }
    }

    #[test]
    fn resize_reset_and_screen_switches_discard_stale_selections() {
        for change in [
            b"\x1bc".as_slice(),
            b"\x1b[?1049h",
            b"\x1b[?1049h\x1b[?1049l",
            b"",
        ] {
            let mut term = Emulator::new(4, 12, 10);
            term.feed(b"selected");
            let mut st = State::default();
            st.select_all(&term);
            assert_eq!(st.selected_text(&term), "selected\n\n\n");
            if change.is_empty() {
                term.resize(5, 12);
            } else {
                term.feed(change);
            }
            assert!(st.selected_text(&term).is_empty());
            assert!(st.selection.is_none());
        }
    }

    #[test]
    fn dragging_across_scrollback_copies_rows_outside_the_viewport() {
        let emu = Arc::new(Mutex::new(Emulator::new(25, 80, 100)));
        let pos = Pos2::new(20.0, 88.0); // row 5, column 2
        let button = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        };
        let text = (0..60)
            .map(|n| format!("row{n:03}"))
            .collect::<Vec<_>>()
            .join("\r\n");
        let drawn = terminal_frames(
            None,
            emu.clone(),
            vec![
                (Vec::new(), vec![]),
                (
                    text.into_bytes(),
                    vec![egui::Event::PointerMoved(pos), button(true)],
                ),
                (
                    Vec::new(),
                    vec![egui::Event::MouseWheel {
                        unit: egui::MouseWheelUnit::Point,
                        delta: Vec2::new(0.0, 240.0),
                        modifiers: Modifiers::NONE,
                        phase: egui::TouchPhase::Move,
                    }],
                ),
                (Vec::new(), vec![button(false)]),
            ],
        );
        let term = emu.lock().unwrap();
        assert!(
            term.scroll_offset > 0,
            "the wheel must scroll during selection"
        );
        let selection = drawn.selection.expect("scrolling collapsed the selection");
        assert_eq!(selection.start, (40, 2));
        assert_eq!(selection.end, term.text_position((5, 2)));
        assert!(selection.end.0 < selection.start.0);
        let first = 40 - term.scroll_offset;
        let mut lines = vec![format!("w{first:03}")];
        lines.extend((first + 1..40).map(|n| format!("row{n:03}")));
        lines.push("row".to_string());
        let expected = lines.join("\n");
        assert_eq!(drawn.out.copy.as_deref(), Some(expected.as_str()));
        assert!(expected.lines().count() > 1);
    }

    #[test]
    fn completed_selection_is_painted_on_the_text_after_output_scrolls() {
        let emu = Arc::new(Mutex::new(Emulator::new(25, 80, 100)));
        let start = Pos2::new(4.0, 88.0);
        let end = Pos2::new(44.0, 88.0);
        let button = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        };
        let text = (0..60)
            .map(|n| format!("row{n:03}"))
            .collect::<Vec<_>>()
            .join("\r\n");
        let drawn = terminal_frames(
            None,
            emu.clone(),
            vec![
                (Vec::new(), vec![]),
                (
                    text.into_bytes(),
                    vec![egui::Event::PointerMoved(start), button(start, true)],
                ),
                (
                    Vec::new(),
                    vec![egui::Event::PointerMoved(end), button(end, false)],
                ),
                (b"\r\nrow060\r\nrow061".to_vec(), vec![]),
            ],
        );
        assert!(!drawn.dragging);
        let selection = drawn.selection.unwrap();
        assert_eq!(
            emu.lock()
                .unwrap()
                .text_between(selection.start, selection.end),
            "row040"
        );
        assert!(
            drawn.boxes.contains(&Rect::from_min_max(
                Pos2::new(0.0, 48.0),
                Pos2::new(48.0, 64.0),
            )),
            "the highlight must move from row 5 to row 3"
        );
    }

    /// The notice a session that went away is announced with.
    fn hung_up() -> Notice {
        Notice {
            text: "the peer hung up".to_string(),
            action: Some("Reconnect".to_string()),
            tone: Color32::YELLOW,
        }
    }

    /// A grid that has merely stopped moving looks exactly like a grid that is
    /// still thinking, so the reason it stopped has to be on the screen: in the
    /// well, and below every row the grid still paints.
    #[test]
    fn a_dead_session_says_so_inside_the_well() {
        let alive = drawn(None, Vec::new());
        let dead = drawn(Some(&hung_up()), Vec::new());
        assert!(
            dead.grid.y < alive.grid.y,
            "the notice was laid over the grid instead of taking a strip off it: {} -> {}",
            alive.grid.y,
            dead.grid.y,
        );
        let strip = dead.grid.y * dead.cell.y;
        let said = dead
            .text
            .iter()
            .find(|(line, _)| line.contains("the peer hung up"))
            .expect("nothing said why the session ended");
        assert!(
            said.1 >= strip && said.1 < strip + STRIP,
            "the reason sits at {} rather than in the strip from {strip} to {}",
            said.1,
            strip + STRIP,
        );
        assert!(
            alive
                .text
                .iter()
                .all(|(line, _)| !line.contains("the peer hung up")),
            "a session that is still running has nothing to report",
        );
    }

    /// The notice is not there to be read and left: its button has to start the
    /// whole thing over again.
    #[test]
    fn the_notice_button_starts_the_session_again() {
        assert!(
            !drawn(None, Vec::new()).out.restart,
            "a session with nothing to say asked for nothing",
        );
        let dead = drawn(Some(&hung_up()), Vec::new());
        let at = dead
            .boxes
            .iter()
            .filter(|boxed| {
                let strip = dead.grid.y * dead.cell.y;
                boxed.center().y >= strip
                    && boxed.max.y <= strip + STRIP
                    && boxed.width() > 1.0
                    && boxed.height() > 1.0
            })
            .max_by(|a, b| a.max.x.total_cmp(&b.max.x))
            .expect("the notice painted no button")
            .center();
        let pressed = egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        };
        let released = egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        };
        // The frame that paints the button is the frame that cannot be
        // pressed: by the time the pointer answers, the button is there.
        let down = frames(
            Some(&hung_up()),
            vec![vec![], vec![egui::Event::PointerMoved(at), pressed.clone()]],
        );
        assert!(!down.out.restart, "a press on its own starts nothing");
        let click = frames(
            Some(&hung_up()),
            vec![
                vec![],
                vec![egui::Event::PointerMoved(at), pressed, released],
            ],
        );
        assert!(
            click.out.restart,
            "the button at {at:?} did not ask for the session again",
        );
    }

    /// The strip belongs to the notice rather than to the grid: reaching the button
    /// must not copy whatever text the pointer passed over.
    #[test]
    fn a_click_on_the_strip_does_not_select_cells() {
        let dead = drawn(Some(&hung_up()), Vec::new());
        let in_the_grid = egui::pos2(4.0, 2.0 * dead.cell.y);
        let on_the_strip = egui::pos2(4.0, dead.grid.y * dead.cell.y + STRIP - 8.0);
        for (at, want) in [(in_the_grid, true), (on_the_strip, false)] {
            let drawn = drawn(
                Some(&hung_up()),
                vec![
                    egui::Event::PointerMoved(at),
                    egui::Event::PointerButton {
                        pos: at,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            );
            assert_eq!(
                drawn.dragging, want,
                "a press at {at:?} dragged: {}",
                drawn.dragging
            );
        }
    }

    // A bar is painted from glyphs that fill their whole cell, and a cell is not
    // always as tall as the face that draws it: Consolas inks the shade behind a
    // progress bar a sixth of a row past the top of the line it stands in, and an
    // eighth block stands well below the baseline. Left on the baseline and
    // unclipped, a monitoring program paints the background of every bar across
    // the words above it, which is what a squeezed row does to a dashboard. So
    // the glyphs that fill a cell stay inside their own row, measured against the
    // cell rather than against the line they sit on.
    #[test]
    fn a_bar_is_painted_inside_the_row_it_is_on() {
        let emu = Arc::new(Mutex::new(Emulator::new(4, 20, 0)));
        let backend = Arc::new(Mutex::new(None));
        let palette = Palette::default();
        let shade = '\u{2591}';
        let eighth = '\u{2581}';
        emu.lock().unwrap().feed(
            format!(
                "Hxlp|_\r\n{}\r\n{}\r\ngjpq",
                shade.to_string().repeat(20),
                eighth.to_string().repeat(20)
            )
            .as_bytes(),
        );
        let font = FontId::monospace(14.0);
        // A row with a point more than the face needs to set a line of this
        // size: the bar has room to stand on the floor of its row and still be
        // under the ceiling, whatever face happens to be installed.
        let grid = pinned_grid(&font, Vec2::new(8.0, 17.0));
        let style = Style {
            font: font.clone(),
            grid,
            palette: &palette,
            cursor_on: false,
            pad: 0.0,
            radius: 0.0,
            border: Color32::TRANSPARENT,
        };
        let mut st = State::default();
        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 200.0))),
                ..Default::default()
            },
            |ui| {
                let _ = show(ui, &emu, &backend, &mut st, &style, None);
            },
        );
        // There is no renderer here to apply the font texture to.
        output.textures_delta.clear();

        let mut bars = 0;
        let mut words = 0;
        for clipped in &output.shapes {
            let egui::Shape::Text(painted) = &clipped.shape else {
                continue;
            };
            let text = painted.galley.text();
            if !text.chars().any(|ch| ch == shade || ch == eighth) {
                // A row of letters is measured to sit in the middle of its band
                // and is meant to be allowed past it: a terminal does not shave
                // the tops off capitals or the tails off descenders to make a
                // squeezed line fit, so only the glyphs that fill a cell are cut.
                if text.contains("gjpq") {
                    words += 1;
                    assert!(
                        clipped.clip_rect.height() > grid.cell.y,
                        "a row of letters was cut to its own band"
                    );
                }
                continue;
            }
            bars += 1;
            let ink = painted.galley.mesh_bounds;
            let row = clipped.clip_rect;
            let top = painted.pos.y + ink.min.y;
            let bottom = painted.pos.y + ink.max.y;
            assert!(
                top >= row.min.y - 0.01,
                "a bar inks {} points into the row above it",
                row.min.y - top
            );
            assert!(
                bottom <= row.max.y + 0.01,
                "a bar inks {} points into the row below it",
                bottom - row.max.y
            );
            // A bar that stops short of the floor leaves a slit of background
            // under it, which is as wrong as spilling over it.
            assert!(
                bottom >= row.max.y - 0.01,
                "a bar stands {} points above the floor of its row",
                row.max.y - bottom
            );
        }
        assert_eq!(bars, 2, "the two rows of blocks were not both painted");
        assert_eq!(words, 1, "the row of letters was not painted");
    }
}
