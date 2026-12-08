//! The kitty graphics protocol: the only way a preview frame reaches the terminal. Two image ids
//! alternate, so the new frame is uploaded before the old one is deleted and the preview never
//! blanks between frames.

use crate::state::Frame;
use base64::Engine;
use crossterm::cursor::MoveTo;
use crossterm::queue;
use crossterm::terminal;
use std::io::{self, Write};

pub(crate) const IMAGE_ID: u32 = 1;

/// Most previews shown at once. Each uses two alternating image ids.
pub(crate) const MAX_TILES: usize = 16;

pub(crate) fn kitty_delete(out: &mut impl Write) -> io::Result<()> {
    for id in IMAGE_ID..IMAGE_ID + 2 * MAX_TILES as u32 {
        write!(out, "\x1b_Ga=d,d=I,i={id},q=2\x1b\\")?;
    }
    Ok(())
}

pub(crate) fn kitty_delete_id(out: &mut impl Write, id: u32) -> io::Result<()> {
    write!(out, "\x1b_Ga=d,d=I,i={id},q=2\x1b\\")
}

pub(crate) fn kitty_show(
    out: &mut impl Write,
    id: u32,
    f: &Frame,
    col: u16,
    row: u16,
    cols: u16,
    rows: u16,
) -> io::Result<()> {
    let b64 = base64::engine::general_purpose::STANDARD.encode(&f.data);
    queue!(out, MoveTo(col, row))?;
    let chunks: Vec<&[u8]> = b64.as_bytes().chunks(4096).collect();
    for (i, c) in chunks.iter().enumerate() {
        let more = u8::from(i + 1 < chunks.len());
        if i == 0 {
            write!(out, "\x1b_Ga=T,f=24,s={},v={},c={cols},r={rows},i={id},q=2,C=1,m={more};", f.w, f.h)?;
        } else {
            write!(out, "\x1b_Gm={more};")?;
        }
        out.write_all(c)?;
        write!(out, "\x1b\\")?;
    }
    Ok(())
}

/// Size of one character cell in pixels, or the usual 1:2 when the terminal does not say.
pub(crate) fn cell_size() -> (f64, f64) {
    match terminal::window_size() {
        Ok(ws) if ws.width > 0 && ws.height > 0 && ws.columns > 0 && ws.rows > 0 => {
            (ws.width as f64 / ws.columns as f64, ws.height as f64 / ws.rows as f64)
        }
        _ => (1.0, 2.0),
    }
}

/// Fits the frame into `cols`x`rows` cells keeping aspect ratio.
pub(crate) fn fit(f: &Frame, cols: u16, rows: u16) -> (u16, u16) {
    let (cw, ch) = cell_size();
    let scale = (cols as f64 * cw / f.w as f64).min(rows as f64 * ch / f.h as f64);
    let c = ((f.w as f64 * scale / cw).round() as u16).clamp(1, cols);
    let r = ((f.h as f64 * scale / ch).round() as u16).clamp(1, rows);
    (c, r)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::Frame;

    #[test]
    fn the_preview_fills_the_terminal_without_changing_shape() {
        // `fit` reads the real cell aspect, so only invariants that hold for any terminal are
        // checked here: it never overflows, never disappears, uses the space it is given, and
        // keeps the frame's shape.
        let landscape = Frame { w: 1920, h: 1080, seq: 0, data: vec![] };
        let portrait = Frame { w: 1080, h: 1920, seq: 0, data: vec![] };
        for (cols, rows) in [(1u16, 1u16), (8, 4), (80, 24), (120, 50)] {
            for f in [&landscape, &portrait] {
                let (c, r) = fit(f, cols, rows);
                assert!((1..=cols).contains(&c) && (1..=rows).contains(&r), "{cols}x{rows}: {c}x{r}");
                assert!(c == cols || r == rows, "{cols}x{rows}: {c}x{r} leaves the space unused");
            }
            if cols >= 8 && rows >= 4 {
                // A 1x1 terminal cannot show a shape, but any real one must keep the two apart.
                let (lc, lr) = fit(&landscape, cols, rows);
                let (pc, pr) = fit(&portrait, cols, rows);
                assert!(
                    lc as f64 / lr as f64 > pc as f64 / pr as f64,
                    "{cols}x{rows}: landscape {lc}x{lr}, portrait {pc}x{pr}"
                );
            }
        }
    }
}
