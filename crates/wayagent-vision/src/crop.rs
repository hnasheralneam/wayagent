use wayagent_proto::Rect;

/// Merge a list of damage rectangles and expand by `pad` pixels, clamped to `(max_w, max_h)`.
pub fn merge_and_pad_rects(rects: &[Rect], pad: i32, max_w: i32, max_h: i32) -> Option<Rect> {
    if max_w <= 0 || max_h <= 0 {
        return None;
    }

    let mut min_x = i64::MAX;
    let mut min_y = i64::MAX;
    let mut max_x = i64::MIN;
    let mut max_y = i64::MIN;
    let mut any = false;

    for r in rects {
        if r.is_empty() {
            continue;
        }
        any = true;
        let rx0 = r.x as i64;
        let ry0 = r.y as i64;
        let rx1 = rx0 + (r.width as i64);
        let ry1 = ry0 + (r.height as i64);
        min_x = min_x.min(rx0);
        min_y = min_y.min(ry0);
        max_x = max_x.max(rx1);
        max_y = max_y.max(ry1);
    }

    if !any {
        return None;
    }

    let pad = (pad.max(0)) as i64;
    let mw = max_w as i64;
    let mh = max_h as i64;
    let x0 = min_x.saturating_sub(pad).clamp(0, mw);
    let y0 = min_y.saturating_sub(pad).clamp(0, mh);
    let x1 = max_x.saturating_add(pad).clamp(0, mw);
    let y1 = max_y.saturating_add(pad).clamp(0, mh);
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    Some(Rect {
        x: x0 as i32,
        y: y0 as i32,
        width: (x1 - x0) as i32,
        height: (y1 - y0) as i32,
    })
}

/// Convert little-endian ARGB8888 / XRGB8888 (`[B, G, R, A]` in memory) to RGBA8888 (`[R, G, B, A]`).
/// If `force_opaque` is true, alpha is forced to 255.
pub fn argb8888_to_rgba(bgra: &[u8], force_opaque: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(bgra.len());
    for px in bgra.chunks_exact(4) {
        out.push(px[2]); // R
        out.push(px[1]); // G
        out.push(px[0]); // B
        out.push(if force_opaque { 255 } else { px[3] }); // A
    }
    out
}

/// Crop a rectangular sub-region from an RGBA8888 buffer (`stride = src_w * 4`).
pub fn crop_rgba(rgba: &[u8], src_w: u32, src_h: u32, rect: Rect) -> (Vec<u8>, u32, u32) {
    if rect.width <= 0 || rect.height <= 0 || src_w == 0 || src_h == 0 {
        return (Vec::new(), 0, 0);
    }
    let Some(stride) = (src_w as usize).checked_mul(4) else {
        return (Vec::new(), 0, 0);
    };
    if stride == 0 {
        return (Vec::new(), 0, 0);
    }

    let sw = src_w as i64;
    let sh = src_h as i64;
    let x0 = (rect.x as i64).clamp(0, sw) as u32;
    let y0 = (rect.y as i64).clamp(0, sh) as u32;
    let x1 = ((rect.x as i64) + (rect.width as i64)).clamp(0, sw) as u32;
    let mut y1 = ((rect.y as i64) + (rect.height as i64)).clamp(0, sh) as u32;

    // Never return dimensions larger than the complete rows actually present in `rgba`.
    let available_rows = (rgba.len() / stride).min(src_h as usize) as u32;
    y1 = y1.min(available_rows);

    let w = x1.saturating_sub(x0);
    let h = y1.saturating_sub(y0);
    if w == 0 || h == 0 {
        return (Vec::new(), 0, 0);
    }

    let Some(out_len) = (w as usize)
        .checked_mul(h as usize)
        .and_then(|n| n.checked_mul(4))
    else {
        return (Vec::new(), 0, 0);
    };
    let mut out = Vec::with_capacity(out_len);
    for y in y0..y1 {
        let row_start = (y as usize) * stride + (x0 as usize) * 4;
        let row_end = row_start + (w as usize) * 4;
        out.extend_from_slice(&rgba[row_start..row_end]);
    }
    (out, w, h)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_and_pad_clamps_to_bounds() {
        let rects = [
            Rect { x: 10, y: 10, width: 20, height: 20 },
            Rect { x: 40, y: 5, width: 30, height: 15 },
        ];
        let merged = merge_and_pad_rects(&rects, 16, 100, 100).unwrap();
        assert_eq!(merged, Rect { x: 0, y: 0, width: 86, height: 46 });
    }

    #[test]
    fn merge_and_pad_handles_extreme_overflow_inputs() {
        let rects = [
            Rect { x: i32::MAX - 5, y: i32::MAX - 5, width: 100, height: 100 },
            Rect { x: i32::MIN, y: i32::MIN, width: 10, height: 10 },
        ];
        let merged = merge_and_pad_rects(&rects, 16, 1280, 720).unwrap();
        assert_eq!(merged, Rect { x: 0, y: 0, width: 1280, height: 720 });

        let neg = [Rect { x: i32::MIN, y: 0, width: -1, height: 10 }];
        assert_eq!(merge_and_pad_rects(&neg, 16, 1280, 720), None);
    }

    #[test]
    fn crop_rgba_handles_overflow_negative_and_truncated_buffers() {
        let buf = vec![255u8; 4 * 4 * 4];
        // Negative width returns empty
        assert_eq!(
            crop_rgba(&buf, 4, 4, Rect { x: i32::MIN, y: 0, width: -1, height: 4 }),
            (Vec::new(), 0, 0)
        );
        // Extreme x + width does not panic
        assert_eq!(
            crop_rgba(&buf, 4, 4, Rect { x: i32::MAX, y: 0, width: 10, height: 4 }),
            (Vec::new(), 0, 0)
        );
        // Huge u32 src_w does not wrap to negative i32
        assert_eq!(
            crop_rgba(&buf, u32::MAX, 4, Rect { x: 0, y: 0, width: 2, height: 2 }),
            (Vec::new(), 0, 0)
        );
        // Truncated buffer clamps height to complete rows so len == w * h * 4
        let short_buf = vec![0xAAu8; 4 * 2 * 4 + 3]; // only 2 complete rows of width 4
        let (out, w, h) = crop_rgba(&short_buf, 4, 4, Rect { x: 0, y: 0, width: 4, height: 4 });
        assert_eq!((w, h), (4, 2));
        assert_eq!(out.len(), (w * h * 4) as usize);
    }
}
