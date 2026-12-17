use wayagent_proto::Rect;

/// Merge a list of damage rectangles and expand by `pad` pixels, clamped to `(max_w, max_h)`.
pub fn merge_and_pad_rects(rects: &[Rect], pad: i32, max_w: i32, max_h: i32) -> Option<Rect> {
    let mut min_x = i32::MAX;
    let mut min_y = i32::MAX;
    let mut max_x = i32::MIN;
    let mut max_y = i32::MIN;
    let mut any = false;

    for r in rects {
        if r.is_empty() {
            continue;
        }
        any = true;
        min_x = min_x.min(r.x);
        min_y = min_y.min(r.y);
        max_x = max_x.max(r.x + r.width);
        max_y = max_y.max(r.y + r.height);
    }

    if !any || max_w <= 0 || max_h <= 0 {
        return None;
    }

    let x0 = (min_x - pad).clamp(0, max_w);
    let y0 = (min_y - pad).clamp(0, max_h);
    let x1 = (max_x + pad).clamp(0, max_w);
    let y1 = (max_y + pad).clamp(0, max_h);
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    Some(Rect {
        x: x0,
        y: y0,
        width: x1 - x0,
        height: y1 - y0,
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
    let x0 = rect.x.clamp(0, src_w as i32) as u32;
    let y0 = rect.y.clamp(0, src_h as i32) as u32;
    let x1 = (rect.x + rect.width).clamp(0, src_w as i32) as u32;
    let y1 = (rect.y + rect.height).clamp(0, src_h as i32) as u32;
    let w = x1.saturating_sub(x0);
    let h = y1.saturating_sub(y0);

    let mut out = Vec::with_capacity((w * h * 4) as usize);
    let stride = (src_w * 4) as usize;
    for y in y0..y1 {
        let row_start = (y as usize) * stride + (x0 as usize) * 4;
        let row_end = row_start + (w as usize) * 4;
        if row_end <= rgba.len() {
            out.extend_from_slice(&rgba[row_start..row_end]);
        }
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
}
