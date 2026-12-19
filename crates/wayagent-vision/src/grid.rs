use anyhow::{anyhow, Result};
use tiny_skia::{Color, FillRule, Paint, PathBuilder, Pixmap, Rect as SkRect, Stroke, Transform};

pub const GRID_CELL_PX: u32 = 64;

/// Format a 0-based column index as bijective base-26 (`0 -> "A"`, `25 -> "Z"`, `26 -> "AA"`).
pub fn col_to_label(mut col: u32) -> String {
    let mut chars = Vec::new();
    loop {
        chars.push((b'A' + (col % 26) as u8) as char);
        if col < 26 {
            break;
        }
        col = col / 26 - 1;
    }
    chars.reverse();
    chars.into_iter().collect()
}

/// Compute the pixel center of a labeled grid cell such as `"A1"`, `"T11"`, or `"AA1"`.
pub fn grid_cell_center(label: &str) -> Option<(i32, i32)> {
    let label = label.trim().to_ascii_uppercase();
    let bytes = label.as_bytes();
    let split_idx = bytes.iter().position(|b| !b.is_ascii_uppercase())?;
    if split_idx == 0 || split_idx == bytes.len() {
        return None;
    }

    let mut col: i32 = 0;
    for &b in &bytes[..split_idx] {
        let digit = (b - b'A') as i32 + 1;
        col = col.checked_mul(26)?.checked_add(digit)?;
    }
    let col_idx = col.checked_sub(1)?;

    let row: i32 = label[split_idx..].parse().ok()?;
    if row <= 0 {
        return None;
    }
    let cell = GRID_CELL_PX as i32;
    let cx = col_idx.checked_mul(cell)?.checked_add(cell / 2)?;
    let cy = row.checked_sub(1)?.checked_mul(cell)?.checked_add(cell / 2)?;
    Some((cx, cy))
}

/// Composite a high-contrast 64px Set-of-Mark coordinate grid (`A1`..`T11` on 1280x720)
/// onto an RGBA8888 image using `tiny-skia`.
pub fn apply_som_grid(rgba: &[u8], width: u32, height: u32) -> Result<Vec<u8>> {
    if width == 0 || height == 0 {
        return Err(anyhow!("cannot overlay grid on empty image"));
    }
    let mut pixmap = Pixmap::new(width, height).ok_or_else(|| anyhow!("alloc pixmap failed"))?;
    // Copy RGBA into premultiplied pixmap buffer (all opaque pixels -> identical bytes)
    let dst = pixmap.data_mut();
    if dst.len() != rgba.len() {
        return Err(anyhow!("RGBA buffer size mismatch"));
    }
    for (d, s) in dst.chunks_exact_mut(4).zip(rgba.chunks_exact(4)) {
        let a = s[3] as u16;
        d[0] = ((s[0] as u16 * a) / 255) as u8;
        d[1] = ((s[1] as u16 * a) / 255) as u8;
        d[2] = ((s[2] as u16 * a) / 255) as u8;
        d[3] = s[3];
    }

    // Draw grid lines (dark halo + bright cyan/yellow line for contrast on both light and dark UIs)
    let mut pb = PathBuilder::new();
    let mut x = 0;
    while x <= width {
        pb.move_to(x as f32 + 0.5, 0.0);
        pb.line_to(x as f32 + 0.5, height as f32);
        x += GRID_CELL_PX;
    }
    let mut y = 0;
    while y <= height {
        pb.move_to(0.0, y as f32 + 0.5);
        pb.line_to(width as f32, y as f32 + 0.5);
        y += GRID_CELL_PX;
    }
    if let Some(path) = pb.finish() {
        let mut halo = Paint::default();
        halo.set_color(Color::from_rgba8(0, 0, 0, 150));
        let mut halo_stroke = Stroke::default();
        halo_stroke.width = 2.0;
        pixmap.stroke_path(&path, &halo, &halo_stroke, Transform::identity(), None);

        let mut line = Paint::default();
        line.set_color(Color::from_rgba8(0, 230, 255, 200));
        let mut line_stroke = Stroke::default();
        line_stroke.width = 1.0;
        pixmap.stroke_path(&path, &line, &line_stroke, Transform::identity(), None);
    }

    // Draw cell labels (A1..T11 on 1280x720) in top-left of each complete 64px cell
    let cols = width / GRID_CELL_PX;
    let rows = height / GRID_CELL_PX;

    let mut pill_paint = Paint::default();
    pill_paint.set_color(Color::from_rgba8(0, 0, 0, 185));

    for r in 0..rows {
        for c in 0..cols {
            let col_label = col_to_label(c);
            let label = format!("{col_label}{}", r + 1);
            let lx = (c * GRID_CELL_PX + 3) as f32;
            let ly = (r * GRID_CELL_PX + 3) as f32;
            let pill_w = (label.len() as f32) * 6.0 + 4.0;
            let pill_h = 11.0;

            if let Some(rect) = SkRect::from_xywh(lx, ly, pill_w, pill_h) {
                pixmap.fill_rect(rect, &pill_paint, Transform::identity(), None);
            }
            draw_bitmap_text(&mut pixmap, &label, lx as i32 + 2, ly as i32 + 2);
        }
    }

    // Un-premultiply back to straight RGBA
    let mut out = Vec::with_capacity(rgba.len());
    for px in pixmap.data().chunks_exact(4) {
        let a = px[3];
        if a == 0 || a == 255 {
            out.extend_from_slice(px);
        } else {
            let af = a as f32 / 255.0;
            out.push(((px[0] as f32 / af).min(255.0)) as u8);
            out.push(((px[1] as f32 / af).min(255.0)) as u8);
            out.push(((px[2] as f32 / af).min(255.0)) as u8);
            out.push(a);
        }
    }
    Ok(out)
}

fn draw_bitmap_text(pixmap: &mut Pixmap, text: &str, x0: i32, y0: i32) {
    let mut white = Paint::default();
    white.set_color(Color::from_rgba8(255, 255, 0, 255));
    let mut pb = PathBuilder::new();
    for (idx, ch) in text.chars().enumerate() {
        let glyph = glyph_5x7(ch);
        let gx = x0 + (idx as i32) * 6;
        for (row_idx, &row_bits) in glyph.iter().enumerate() {
            for col_idx in 0..5 {
                if (row_bits & (1 << (4 - col_idx))) != 0 {
                    if let Some(r) = SkRect::from_xywh(
                        (gx + col_idx) as f32,
                        (y0 + row_idx as i32) as f32,
                        1.0,
                        1.0,
                    ) {
                        pb.push_rect(r);
                    }
                }
            }
        }
    }
    if let Some(path) = pb.finish() {
        pixmap.fill_path(&path, &white, FillRule::Winding, Transform::identity(), None);
    }
}

fn glyph_5x7(ch: char) -> [u8; 7] {
    match ch {
        '0' => [0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110],
        '1' => [0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        '2' => [0b01110, 0b10001, 0b00001, 0b00110, 0b01000, 0b10000, 0b11111],
        '3' => [0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110],
        '4' => [0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010],
        '5' => [0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110],
        '6' => [0b01110, 0b10000, 0b11110, 0b10001, 0b10001, 0b10001, 0b01110],
        '7' => [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000],
        '8' => [0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110],
        '9' => [0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00001, 0b01110],
        'A' => [0b01110, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
        'B' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10001, 0b10001, 0b11110],
        'C' => [0b01110, 0b10001, 0b10000, 0b10000, 0b10000, 0b10001, 0b01110],
        'D' => [0b11100, 0b10010, 0b10001, 0b10001, 0b10001, 0b10010, 0b11100],
        'E' => [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b11111],
        'F' => [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b10000],
        'G' => [0b01110, 0b10001, 0b10000, 0b10111, 0b10001, 0b10001, 0b01110],
        'H' => [0b10001, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
        'I' => [0b01110, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        'J' => [0b00111, 0b00010, 0b00010, 0b00010, 0b10010, 0b10010, 0b01100],
        'K' => [0b10001, 0b10010, 0b10100, 0b11000, 0b10100, 0b10010, 0b10001],
        'L' => [0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b11111],
        'M' => [0b10001, 0b11011, 0b10101, 0b10101, 0b10001, 0b10001, 0b10001],
        'N' => [0b10001, 0b11001, 0b10101, 0b10011, 0b10001, 0b10001, 0b10001],
        'O' => [0b01110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
        'P' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10000, 0b10000, 0b10000],
        'Q' => [0b01110, 0b10001, 0b10001, 0b10001, 0b10101, 0b10010, 0b01101],
        'R' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10100, 0b10010, 0b10001],
        'S' => [0b01111, 0b10000, 0b10000, 0b01110, 0b00001, 0b00001, 0b11110],
        'T' => [0b11111, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100],
        'U' => [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
        'V' => [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01010, 0b00100],
        'W' => [0b10001, 0b10001, 0b10001, 0b10101, 0b10101, 0b11011, 0b10001],
        'X' => [0b10001, 0b10001, 0b01010, 0b00100, 0b01010, 0b10001, 0b10001],
        'Y' => [0b10001, 0b10001, 0b01010, 0b00100, 0b00100, 0b00100, 0b00100],
        'Z' => [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b10000, 0b11111],
        _ => [0; 7],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cell_center_mapping() {
        assert_eq!(grid_cell_center("A1"), Some((32, 32)));
        assert_eq!(grid_cell_center("B2"), Some((96, 96)));
        assert_eq!(grid_cell_center("Z1"), Some((25 * 64 + 32, 32)));
        assert_eq!(grid_cell_center("AA1"), Some((26 * 64 + 32, 32)));
        assert_eq!(col_to_label(0), "A");
        assert_eq!(col_to_label(25), "Z");
        assert_eq!(col_to_label(26), "AA");
        assert_eq!(col_to_label(27), "AB");
        assert_eq!(grid_cell_center("A999999999"), None);
        assert_eq!(grid_cell_center("A0"), None);
    }

    #[test]
    fn grid_overlay_mutates_blank_canvas() {
        let blank = vec![240u8; 128 * 128 * 4];
        let out = apply_som_grid(&blank, 128, 128).unwrap();
        assert_eq!(out.len(), blank.len());
        assert_ne!(out, blank);
    }

    #[test]
    fn grid_overlay_1280x720_omits_partial_row_12_pills() {
        let blank = vec![255u8; 1280 * 720 * 4];
        let out = apply_som_grid(&blank, 1280, 720).unwrap();
        // Row 12 starts at y = 11 * 64 = 704; pill would be at x = 3..25, y = 707..718.
        // Without a row-12 pill, pixel (10, 710) remains untouched white (255,255,255,255).
        let idx = (710 * 1280 + 10) * 4;
        assert_eq!(&out[idx..idx + 4], &[255, 255, 255, 255]);
    }
}
