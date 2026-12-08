//! Everything that writes to the terminal: colours, cell primitives, the panel renderer and the
//! layout that sizes the panels. Reads the model, never mutates it.

use super::model::*;
use super::kitty::{cell_size, MAX_TILES};
use crate::state::{phone_label, App};
use crossterm::cursor::MoveTo;
use crossterm::queue;
use crossterm::style::{Attribute, Color, Print, ResetColor, SetAttribute, SetBackgroundColor, SetForegroundColor};
use std::io::Write;

pub(crate) const LOG_LINES: u16 = 4;

pub(crate) const SIDEBAR_W: u16 = 38;

pub(crate) const BIG_DIGITS: [[&str; 5]; 4] = [
    ["", "", "", "", ""],
    ["  ██  ", " ███  ", "  ██  ", "  ██  ", "██████"],
    ["█████ ", "    ██", " ████ ", "██    ", "██████"],
    ["█████ ", "    ██", " ████ ", "    ██", "█████ "],
];

pub(crate) const BG: Color = Color::Rgb { r: 18, g: 20, b: 28 };

pub(crate) const BAR_BG: Color = Color::Rgb { r: 40, g: 60, b: 110 };

pub(crate) const DIM: Color = Color::Rgb { r: 110, g: 116, b: 134 };

pub(crate) const FG: Color = Color::Rgb { r: 210, g: 214, b: 226 };

pub(crate) const ACCENT: Color = Color::Rgb { r: 110, g: 190, b: 255 };

pub(crate) const GOOD: Color = Color::Rgb { r: 110, g: 220, b: 140 };

pub(crate) const WARN: Color = Color::Rgb { r: 240, g: 200, b: 90 };

pub(crate) const BAD: Color = Color::Rgb { r: 240, g: 100, b: 100 };

/// Writes `text` into exactly `w` cells at (x, y), padding or truncating.
// Low-level drawing primitive; the style arguments fold into a Style struct with the panel layout refactor.
#[allow(clippy::too_many_arguments)]
pub(crate) fn put(out: &mut impl Write, x: u16, y: u16, w: u16, text: &str, fg: Color, bg: Color, bold: bool) {
    let mut t: String = text.chars().take(w as usize).collect();
    let n = t.chars().count();
    t.extend(std::iter::repeat_n(' ', w as usize - n));
    let _ = queue!(out, MoveTo(x, y), SetForegroundColor(fg), SetBackgroundColor(bg));
    if bold {
        let _ = queue!(out, SetAttribute(Attribute::Bold));
    }
    let _ = queue!(out, Print(t), SetAttribute(Attribute::Reset), ResetColor);
}

/// A run of differently coloured segments on one row, padded to `w` cells.
pub(crate) fn put_spans(out: &mut impl Write, x: u16, y: u16, w: u16, spans: &[(String, Color, bool)], bg: Color) {
    let _ = queue!(out, MoveTo(x, y), SetBackgroundColor(bg));
    let mut left = w as usize;
    for (t, fg, bold) in spans {
        let t: String = t.chars().take(left).collect();
        left -= t.chars().count();
        let _ = queue!(out, SetForegroundColor(*fg));
        if *bold {
            let _ = queue!(out, SetAttribute(Attribute::Bold));
        }
        let _ = queue!(out, Print(t), SetAttribute(Attribute::Reset), SetBackgroundColor(bg));
    }
    let _ = queue!(out, Print(" ".repeat(left)), ResetColor);
}

pub(crate) fn boxed(out: &mut impl Write, x: u16, y: u16, w: u16, h: u16, title: &str, focused: bool) {
    if w < 4 || h < 2 {
        return;
    }
    let col = if focused { ACCENT } else { DIM };
    let inner = (w - 2) as usize;
    let t: String = title.chars().take(inner.saturating_sub(3)).collect();
    let rest = inner.saturating_sub(t.chars().count() + 3);
    put(out, x, y, w, &format!("┌─ {t} {}┐", "─".repeat(rest)), col, BG, focused);
    for r in 1..h - 1 {
        put(out, x, y + r, 1, "│", col, BG, false);
        put(out, x + w - 1, y + r, 1, "│", col, BG, false);
    }
    put(out, x, y + h - 1, w, &format!("└{}┘", "─".repeat(inner)), col, BG, false);
}

pub(crate) fn fill(out: &mut impl Write, x: u16, y: u16, w: u16, h: u16) {
    for r in 0..h {
        put(out, x, y + r, w, "", FG, BG, false);
    }
}

pub(crate) fn bar(frac: f32, w: usize) -> (String, String) {
    let filled = ((frac.clamp(0.0, 1.0) * w as f32).round() as usize).min(w);
    ("█".repeat(filled), "░".repeat(w - filled))
}

pub(crate) fn level_frac(l: f32) -> f32 {
    if l <= 0.0 {
        return 0.0;
    }
    ((20.0 * l.log10() + 48.0) / 48.0).clamp(0.0, 1.0)
}

/// Pass two of the layout: place the panels in order inside `avail` rows. A flexible panel
/// may grow only as far as the panels below it still get their minimum, except for the
/// expendable ones; a panel that does not fit at all is dropped, leaving its space to the
/// panels below. So a short terminal loses the status readouts first, then whole panels
/// from the bottom up, and the resolution list keeps as many rows as it can.
pub(crate) fn allocate(panels: &[PanelSpec], avail: usize) -> Vec<usize> {
    let mut left = avail;
    panels
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let reserve: usize = panels[i + 1..].iter().filter(|q| !q.expendable()).map(|q| q.minimum()).sum();
            let want = p.desired().min(left.saturating_sub(reserve).max(p.minimum()));
            if want <= left {
                left -= want;
                want
            } else {
                0
            }
        })
        .collect()
}

/// Draws one panel into `h` rows at (x, y) and registers its click targets.
pub(crate) fn render_panel(out: &mut impl Write, p: &PanelSpec, x: u16, y: u16, w: u16, h: u16, hits: &mut Vec<Hit>) {
    if p.collapsed {
        let name = p.title.split("  [").next().unwrap_or(&p.title);
        let (fg, bold) = if p.focused { (ACCENT, true) } else { (DIM, false) };
        put(out, x, y, w, &format!(" ▸ {name}"), fg, BG, bold);
        return;
    }
    if h < 3 || w < 4 {
        return;
    }
    let mark = if !collapsible(p.panel) { "" } else if p.collapsed { "▸ " } else { "▾ " };
    let title = format!("{mark}{}", p.title);
    boxed(out, x, y, w, h, &title, p.focused);
    let inner = (w - 4) as usize;
    match &p.body {
        Body::Rows(rows) => {
            for (i, row) in rows.iter().enumerate() {
                let ry = y + 1 + i as u16;
                let (hx, hw, hit) = match row {
                    Row::Text { text, fg, bg, bold, hit } => {
                        put(out, x + 1, ry, w - 2, &format!(" {text}"), *fg, *bg, *bold);
                        (x + 1, w - 2, *hit)
                    }
                    Row::Spans { spans, hit } => {
                        put_spans(out, x + 2, ry, inner as u16, spans, BG);
                        (x + 2, inner as u16, *hit)
                    }
                    Row::Bar { frac, col, hit } => {
                        let (f, e) = bar(*frac, inner);
                        put_spans(out, x + 2, ry, inner as u16, &[(f, *col, false), (e, DIM, false)], BG);
                        (x + 2, inner as u16, *hit)
                    }
                    Row::Meter { frac } => {
                        put_spans(out, x + 2, ry, inner as u16, &meter(*frac, inner), BG);
                        (x + 2, inner as u16, None)
                    }
                };
                if let Some((control, index)) = hit {
                    hits.push(Hit { x: hx, y: ry, w: hw, control, index });
                }
            }
        }
        Body::List { empty, items, cursor, .. } => {
            let rows = (h - 2) as usize;
            fill(out, x + 1, y + 1, w - 2, rows as u16);
            if items.is_empty() {
                put(out, x + 2, y + 1, inner as u16, empty, DIM, BG, false);
                return;
            }
            let start = cursor.saturating_sub(rows - 1).min(items.len().saturating_sub(rows.min(items.len())));
            for (r, item) in items.iter().skip(start).take(rows).enumerate() {
                let ry = y + 1 + r as u16;
                put(out, x + 1, ry, w - 2, &format!(" {}", item.text), item.fg, item.bg, item.bold);
                hits.push(Hit { x: x + 1, y: ry, w: w - 2, control: ControlId::Res, index: item.index });
            }
        }
    }
}

/// Audio level as coloured segments: green, amber near the top, red at the end.
pub(crate) fn meter(frac: f32, w: usize) -> Vec<(String, Color, bool)> {
    let filled = (frac * w as f32).round() as usize;
    (0..w)
        .map(|i| {
            if i >= filled {
                return ("░".to_string(), DIM, false);
            }
            let p = i as f32 / w as f32;
            ("█".to_string(), if p > 0.85 { BAD } else if p > 0.65 { WARN } else { GOOD }, false)
        })
        .collect()
}

/// A `[●] label` pair in one colour.
pub(crate) fn spans(mark: &str, label: impl Into<String>, col: Color) -> Vec<(String, Color, bool)> {
    vec![(mark.to_string(), col, true), (label.into(), col, true)]
}

type Rect = (u16, u16, u16, u16);

/// Where a frame ended up on screen.
#[derive(Default)]
pub(crate) struct Layout {
    /// Area available for each phone's preview image, with the session it belongs to.
    pub(crate) previews: Vec<(u32, Rect)>,
    /// Record checkboxes as (x, y, width, session id).
    pub(crate) checks: Vec<(u16, u16, u16, u32)>,
    /// Sidebar tabs as (x, y, width, session id).
    pub(crate) tabs: Vec<(u16, u16, u16, u32)>,
    /// Header rows of collapsible panels as (x, y, width, panel).
    pub(crate) headers: Vec<(u16, u16, u16, Panel)>,
    /// Left edge of the sidebar; clicks right of it never select a tile.
    pub(crate) sidebar_x: u16,
    /// Rectangle of the open option list, if one is open.
    pub(crate) popup: Option<(u16, u16, u16, u16)>,
}

fn title_case(s: &str) -> String {
    let mut c = s.chars();
    c.next().map_or(String::new(), |f| f.to_uppercase().chain(c).collect())
}

/// Splits `area` into `n` tiles: side by side up to three phones and then a near-square grid, or
/// the same turned on its side (stacked) when the screen is taller than it is wide.
pub(crate) fn tile_rects((x, y, w, h): Rect, n: usize, stacked: bool) -> Vec<Rect> {
    let n = n.min(MAX_TILES);
    if n == 0 {
        return vec![];
    }
    let long = if n <= 3 { n } else { (n as f64).sqrt().ceil() as usize };
    let (cols, rows) = if stacked { (n.div_ceil(long), long) } else { (long, n.div_ceil(long)) };
    (0..n)
        .map(|i| {
            let (c, r) = if stacked { (i / rows, i % rows) } else { (i % cols, i / cols) };
            // Integer edges, so the tiles cover the area exactly even when it does not divide evenly.
            let edge = |k: usize, total: u16, parts: usize| (k * total as usize / parts) as u16;
            let (x0, x1) = (edge(c, w, cols), edge(c + 1, w, cols));
            let (y0, y1) = (edge(r, h, rows), edge(r + 1, h, rows));
            (x + x0, y + y0, x1 - x0, y1 - y0)
        })
        .collect()
}

/// Draws one preview tile's frame, banner and status message, and returns the area left for the
/// video image.
fn draw_tile(out: &mut impl Write, (x, y, w, h): Rect, title: &str, focused: bool, mode: &Mode, countdown: Option<u64>) -> Rect {
    boxed(out, x, y, w, h, title, focused);
    let mut area = (x + 1, y + 1, w.saturating_sub(2), h.saturating_sub(2));
    if let Some(n) = countdown {
        // Big digit banner above the video.
        let bh = (BIG_DIGITS[0].len() as u16 + 1).min(area.3.saturating_sub(3));
        fill(out, area.0, area.1, area.2, bh);
        if bh > BIG_DIGITS[0].len() as u16 {
            let glyph = BIG_DIGITS[(n as usize).clamp(1, 3)];
            for (r, row) in glyph.iter().enumerate() {
                let text = if r == 2 { format!("{row}   RECORDING STARTS SOON") } else { row.to_string() };
                put(out, area.0 + area.2.saturating_sub(34) / 2, area.1 + r as u16, area.2.min(34), &text, WARN, BG, true);
            }
        }
        area.1 += bh;
        area.3 -= bh;
    }
    if *mode != Mode::Preview {
        fill(out, area.0, area.1, area.2, area.3);
        let msg = match mode {
            Mode::Waiting => "No video yet - start streaming from the phone app".to_string(),
            Mode::InUse(u) => format!("Device in use by {u} - preview paused"),
            Mode::Preview => String::new(),
        };
        let msg: String = msg.chars().take(area.2 as usize).collect();
        let mw = msg.chars().count() as u16;
        put(out, area.0 + area.2.saturating_sub(mw) / 2, area.1 + area.3 / 2, mw, &msg, DIM, BG, false);
    }
    area
}

/// Draws all chrome, and the click targets that go with it.
pub(crate) fn draw(out: &mut impl Write, app: &App, v: &View, ui: &Ui, (width, height): (u16, u16), hits: &mut Vec<Hit>) -> Layout {
    hits.clear();
    let live = v.session.is_some();

    // Title bar.
    let (adb_col, adb_txt) = if v.adb.contains("attached") { (GOOD, format!("● {}", v.adb)) } else { (BAD, "○ no phone".to_string()) };
    let mut title = vec![
        (" ◉ Junk Cam ".to_string(), Color::White, true),
        ("  ".to_string(), FG, false),
        (adb_txt, adb_col, false),
    ];
    if live {
        title.push((
            format!("   ▶ {}x{}@{} {}", v.st.width, v.st.height, v.st.fps, v.st.codec),
            GOOD,
            true,
        ));
    } else {
        title.push(("   waiting for stream".to_string(), WARN, false));
    }
    if app.record_mode() {
        title.push((format!("   A/V offset {:+}ms", v.av_offset), Color::White, true));
        title.push((format!("   mode: {}", if v.store_mode { "store+send" } else { "stream" }), Color::White, v.store_mode));
        title.push((format!("   blank on rec: {}", if v.blank_on_record { "on" } else { "off" }), Color::White, v.blank_on_record));
        if let Some((name, secs)) = &v.rec {
            let base = std::path::Path::new(name).file_name().map_or(name.clone(), |n| n.to_string_lossy().to_string());
            let more = if v.rec_active > 1 { format!(" +{}", v.rec_active - 1) } else { String::new() };
            title.push((format!("   ● REC {:02}:{:02} {base}{more}", secs / 60, secs % 60), BAD, true));
        } else if v.rec_active > 0 {
            title.push((format!("   ● REC {} stream(s)", v.rec_active), BAD, true));
        } else if let Some(n) = v.countdown {
            title.push((format!("   ● RECORDING IN {n} ..."), WARN, true));
        } else {
            title.push((format!("   ■ stopped - space to record {} phone(s)", v.rec_ticked), WARN, false));
        }
        if let Some(p) = v.receiving {
            title.push((format!("   ⇣ receiving from phone {p}%"), GOOD, true));
        }
    }
    put_spans(out, 0, 0, width, &title, BAR_BG);

    // Footer.
    put(
        out,
        0,
        height - 1,
        width,
        if app.record_mode() {
            " Space: stop/start  r tick phone  [ ] audio offset  b blank on rec  o stream/store  Tab focus  ↑↓ select  ←→ adjust  Enter open/apply  m mic  p phone  q quit"
        } else {
            " Tab focus  Backspace folds panel  ↑↓ select  ←→ adjust (Shift: coarse)  Enter apply  m mic  f focus  mouse: click/scroll  p phone  q quit"
        },
        DIM,
        BG,
        false,
    );

    // Keep room for every sidebar panel (16 rows with a single-row resolution list) before sizing the log.
    let log_h = height.saturating_sub(2 + 23).clamp(3, LOG_LINES + 2);
    let log_lines = (log_h - 2) as usize;
    let y0 = 1u16;
    let y1 = height.saturating_sub(1 + log_h).max(y0 + 3);
    let mh = y1 - y0;
    let sw = if width >= 80 { SIDEBAR_W } else { 0 };
    let lw = width - sw;

    // Log.
    boxed(out, 0, y1, width, log_h, "Log", false);
    let skip = v.log.len().saturating_sub(log_lines);
    for j in 0..log_lines {
        let line = v.log.get(skip + j).map(String::as_str).unwrap_or("");
        put(out, 1, y1 + 1 + j as u16, width - 2, &format!(" {line}"), FG, BG, false);
    }

    // One preview tile per phone.
    let mut previews = vec![];
    let mut checks = vec![];
    // Record mode's switches sit above the previews when there is room for both.
    let (mut ty, mut th) = (y0, mh);
    if app.record_mode() && mh >= 10 {
        render_panel(out, &panel_record_mode(v, ui), 0, y0, lw, 4, hits);
        ty += 4;
        th -= 4;
    }
    if v.tiles.is_empty() {
        let area = draw_tile(out, (0, ty, lw, th), "Preview", false, &Mode::Waiting, None);
        previews.push((0, area));
    }
    let n = v.tiles.len();
    // Compared in pixels, since a character cell is about twice as tall as it is wide.
    let (cw, ch) = cell_size();
    let stacked = height as f64 * ch > width as f64 * cw;
    for (t, r) in v.tiles.iter().zip(tile_rects((0, ty, lw, th), n, stacked)) {
        // Most important first: a narrow tile cuts the title off at the end.
        let stats = format!("{:.1} fps  {:.1} Mbps", t.fps.0, t.mbps.0);
        let title = if n == 1 {
            format!("Preview  {stats}")
        } else {
            let rec = if t.recording { "  ● REC" } else { "" };
            format!("{}  {stats}{rec}  {}", title_case(&phone_label(t.slot)), t.desc.split(" audio").next().unwrap_or(""))
        };
        // The record checkbox leads the title; its box is the clickable part.
        let title = if app.record_mode() {
            checks.push((r.0 + 2, r.1, 5, t.id));
            format!("[{}] {title}", if t.record_box { "x" } else { " " })
        } else {
            title
        };
        let area = draw_tile(out, r, &title, t.selected && n > 1, &t.mode, t.countdown);
        previews.push((t.id, area));
    }

    // Tabs, one per phone, above the controls of the selected one.
    let mut tabs = vec![];
    let mut top = y0;
    if sw > 0 && n > 1 {
        let mut x = lw;
        for t in &v.tiles {
            let label = if n <= 3 { format!(" Phone {} ", t.slot + 1) } else { format!(" P{} ", t.slot + 1) };
            let w = (label.chars().count() as u16).min((lw + sw).saturating_sub(x));
            let (fg, bg) = if t.selected { (Color::Black, ACCENT) } else { (FG, BAR_BG) };
            put(out, x, y0, w, &label, fg, bg, t.selected);
            tabs.push((x, y0, w, t.id));
            x += w;
        }
        fill(out, x, y0, (lw + sw).saturating_sub(x), 1);
        top = y0 + 1;
    }
    let mh = mh - (top - y0);
    let y0 = top;

    if sw == 0 {
        return Layout { previews, tabs, checks, headers: vec![], sidebar_x: lw, popup: None };
    }
    let sx = lw;

    // Pass one: each panel builds its own content. Pass two: place them in the sidebar.
    let panels = build_panels(app, v, ui);
    let mut headers = vec![];
    let mut y = y0;
    for (p, h) in panels.iter().zip(allocate(&panels, mh as usize)) {
        if h == 0 {
            continue;
        }
        render_panel(out, p, sx, y, sw, h as u16, hits);
        if collapsible(p.panel) {
            headers.push((sx, y, sw, p.panel));
        }
        y += h as u16;
    }

    // Blank the rest of the sidebar.
    if y < y1 {
        fill(out, sx, y, sw, y1 - y);
    }

    // Option list drawn over the panels below the row it belongs to.
    if let Some(p) = &ui.popup {
        let h = p.items.len() as u16 + 2;
        let anchor = hits.iter().find(|h| h.control == p.focus).map_or(y0, |hit| hit.y + 1);
        let py = anchor.min(height.saturating_sub(1 + h));
        boxed(out, sx, py, sw, h, "Select  [Enter] Esc cancels", true);
        for (i, (k, l)) in p.items.iter().enumerate() {
            let sel = i == p.cursor;
            let (fg, bg) = if sel { (Color::Black, ACCENT) } else { (FG, BG) };
            let mark = if *k == p.current { "\u{25cf}" } else { " " };
            put(out, sx + 1, py + 1 + i as u16, sw - 2, &format!(" {mark} {l}"), fg, bg, sel);
        }
        return Layout { previews, tabs, checks, headers, sidebar_x: lw, popup: Some((sx, py, sw, h)) };
    }
    Layout { previews, tabs, checks, headers, sidebar_x: lw, popup: None }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tiles_cover_the_area_without_overlap() {
        assert_eq!(tile_rects((0, 1, 60, 20), 1, false), vec![(0, 1, 60, 20)]);
        assert_eq!(tile_rects((0, 1, 61, 20), 2, false), vec![(0, 1, 30, 20), (30, 1, 31, 20)]);
        // A tall screen stacks them instead.
        assert_eq!(tile_rects((0, 1, 60, 21), 2, true), vec![(0, 1, 60, 10), (0, 11, 60, 11)]);
        for (n, stacked) in [1, 2, 3, 4, 6, 9].into_iter().flat_map(|n| [(n, false), (n, true)]) {
            let area: u32 = tile_rects((3, 2, 97, 31), n, stacked).iter().map(|r| r.2 as u32 * r.3 as u32).sum();
            assert_eq!(area, 97 * 31, "{n} tiles");
        }
        // Past three phones the tiles form a grid instead of thin columns.
        let four = tile_rects((0, 0, 80, 40), 4, false);
        assert_eq!((four[3].0, four[3].1), (40, 20));
    }

    #[test]
    fn every_phone_gets_a_tab_and_a_preview() {
        let tile = |id: u32, selected: bool| Tile {
            id,
            slot: id as usize - 1,
            mode: Mode::Preview,
            selected,
            recording: false,
            record_box: true,
            countdown: None,
            desc: "1280x720@30 h264 audio=false".into(),
            fps: Tenth(29.9),
            mbps: Tenth(11.8),
        };
        let view = View { tiles: vec![tile(1, false), tile(2, true)], ..super::super::test::sample_view() };
        let mut hits = vec![];
        let layout = draw(&mut Vec::new(), &super::super::test::app(), &view, &super::super::test::sample_ui(), (120, 40), &mut hits);
        assert_eq!(layout.previews.len(), 2);
        assert_eq!(layout.tabs.iter().map(|t| t.3).collect::<Vec<_>>(), [1, 2]);
        assert!(layout.previews.iter().all(|(_, r)| r.0 + r.2 <= layout.sidebar_x), "previews stay out of the sidebar");

        // One phone needs no tabs.
        let one = View { tiles: vec![tile(1, true)], ..view };
        let layout = draw(&mut Vec::new(), &super::super::test::app(), &one, &super::super::test::sample_ui(), (120, 40), &mut hits);
        assert!(layout.tabs.is_empty());
    }

    #[test]
    fn audio_levels_are_shown_on_a_dbs_scale() {
        assert_eq!(level_frac(0.0), 0.0, "silence");
        assert_eq!(level_frac(1.0), 1.0, "full scale");
        // -48 dBFS is the bottom of the meter, anything below it stays empty.
        assert!((level_frac(0.1) - 28.0 / 48.0).abs() < 1e-6, "-20 dB is 20/48 of the way up");
        assert_eq!(level_frac(0.0001), 0.0, "below the floor");
        assert_eq!(level_frac(4.0), 1.0, "clipped input cannot overflow the bar");
    }

    #[test]
    fn meters_are_always_the_requested_width() {
        for frac in [-1.0f32, 0.0, 0.25, 0.5, 1.0, 2.0] {
            let (on, off) = bar(frac, 10);
            assert_eq!(on.chars().count() + off.chars().count(), 10, "{frac}");
            assert_eq!(on.chars().count(), (frac.clamp(0.0, 1.0) * 10.0).round() as usize, "{frac}");
        }
    }

    #[test]
    fn the_layout_squeezes_the_list_before_dropping_panels() {
        let fixed = |panel: Panel, rows: usize| PanelSpec {
            panel,
            title: String::new(),
            focused: false,
            collapsed: false,
            body: Body::Rows((0..rows).map(|_| Row::Meter { frac: 0.0 }).collect()),
        };
        let list = |min: usize, max: usize| PanelSpec {
            panel: Panel::Resolution,
            title: String::new(),
            focused: false,
            collapsed: false,
            body: Body::List { empty: "", items: vec![], cursor: 0, min_rows: min, max_rows: max },
        };
        let panels = vec![fixed(Panel::Source, 7), list(1, 6), fixed(Panel::Mic, 3), fixed(Panel::Status, 4)];
        // Room to spare: every panel gets everything it asks for.
        assert_eq!(allocate(&panels, 40), vec![9, 8, 5, 6]);
        // Tight: the expendable status panel goes before the list loses a row.
        assert_eq!(allocate(&panels, 24), vec![9, 8, 5, 0]);
        // The list still keeps more than its minimum while the panels below it fit.
        assert_eq!(allocate(&panels, 20), vec![9, 6, 5, 0]);
        // Too short for a whole panel: it is dropped and its space is left to the panels below.
        assert_eq!(allocate(&panels, 12), vec![9, 3, 0, 0]);
    }
}
