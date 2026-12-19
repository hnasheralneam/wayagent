use anyhow::{anyhow, Result};
use smithay::backend::allocator::Fourcc;
use smithay::backend::renderer::element::surface::{
    render_elements_from_surface_tree, WaylandSurfaceRenderElement,
};
use smithay::backend::renderer::element::{AsRenderElements, Kind};
use smithay::backend::renderer::pixman::PixmanRenderer;
use smithay::backend::renderer::{Bind, ExportMem};
use smithay::desktop::PopupManager;
use smithay::utils::{Buffer as BufferCoords, Point, Rectangle, Scale};
use wayagent_proto::{ErrorCode, Rect, SnapshotRegion, WireError};

use crate::state::{RawFrameCapture, WayAgentState};

/// Render a single managed virtual window (and any active xdg_popups) into its offscreen pixman::Image.
pub fn render_window(state: &mut WayAgentState, window_id: &str) -> Result<()> {
    let managed = state
        .windows
        .get_mut(window_id)
        .ok_or_else(|| anyhow!("window {window_id} not found"))?;

    let mut fb = state.renderer.bind(&mut managed.offscreen)?;
    let scale = Scale::from(1.0f64);

    // Smithay's OutputDamageTracker draws elements front-to-back, so popups go first.
    let mut elements: Vec<WaylandSurfaceRenderElement<PixmanRenderer>> = Vec::new();
    if let Some(toplevel) = managed.window.toplevel() {
        let toplevel_surface = toplevel.wl_surface();
        let popups: Vec<_> = PopupManager::popups_for_surface(toplevel_surface).collect();
        for (popup, popup_offset) in popups.into_iter().rev() {
            let popup_geo = popup.geometry();
            let loc: Point<i32, _> = Point::from((
                popup_offset.x - popup_geo.loc.x,
                popup_offset.y - popup_geo.loc.y,
            ));
            let popup_elems: Vec<WaylandSurfaceRenderElement<PixmanRenderer>> =
                render_elements_from_surface_tree(
                    &mut state.renderer,
                    popup.wl_surface(),
                    loc.to_physical(1),
                    scale,
                    1.0,
                    Kind::Unspecified,
                );
            elements.extend(popup_elems);
        }
    }

    let window_elems: Vec<WaylandSurfaceRenderElement<PixmanRenderer>> = managed
        .window
        .render_elements(&mut state.renderer, Point::from((0, 0)), scale, 1.0);
    elements.extend(window_elems);
    tracing::debug!(window_id = %window_id, elem_count = elements.len(), "rendering virtual window");

    let _res = managed.damage_tracker.render_output(
        &mut state.renderer,
        &mut fb,
        0,
        &elements,
        [0.12, 0.12, 0.14, 1.0],
    )?;
    managed.needs_render = false;
    Ok(())
}

/// Render if dirty, read back raw pixels safely via Smithay ExportMem, convert ARGB8888 -> RGBA8888,
/// and crop according to `SnapshotRegion`.
pub fn capture_window_rgba(
    state: &mut WayAgentState,
    window_id: &str,
    region: SnapshotRegion,
) -> Result<RawFrameCapture, WireError> {
    if !state.windows.contains_key(window_id) {
        return Err(WireError::new(
            ErrorCode::ErrWindowNotFound,
            format!("window {window_id} not found"),
        ));
    }

    if let Err(e) = render_window(state, window_id) {
        return Err(WireError::new(
            ErrorCode::ErrInternal,
            format!("render failed: {e}"),
        ));
    }

    let managed = state.windows.get_mut(window_id).unwrap();
    let w = managed.width as u32;
    let h = managed.height as u32;
    let node_count = managed.a11y_node_count;

    let fb = state
        .renderer
        .bind(&mut managed.offscreen)
        .map_err(|e| WireError::new(ErrorCode::ErrInternal, format!("bind failed: {e}")))?;
    let full_rect: Rectangle<i32, BufferCoords> = Rectangle::from_size((managed.width, managed.height).into());
    let mapping = state
        .renderer
        .copy_framebuffer(&fb, full_rect, Fourcc::Argb8888)
        .map_err(|e| WireError::new(ErrorCode::ErrInternal, format!("copy_framebuffer failed: {e}")))?;
    let bgra = state
        .renderer
        .map_texture(&mapping)
        .map_err(|e| WireError::new(ErrorCode::ErrInternal, format!("map_texture failed: {e}")))?;

    let full_rgba = wayagent_vision::argb8888_to_rgba(bgra, true);
    let dirty_merged = wayagent_vision::merge_and_pad_rects(
        &managed.dirty_rects,
        16,
        managed.width,
        managed.height,
    );

    let (rgba, out_w, out_h, out_dirty) = match region {
        SnapshotRegion::Full => (full_rgba, w, h, dirty_merged),
        SnapshotRegion::DirtyOnly => {
            if let Some(rect) = dirty_merged {
                let (cropped, cw, ch) = wayagent_vision::crop_rgba(&full_rgba, w, h, rect);
                if cw > 0 && ch > 0 {
                    (cropped, cw, ch, Some(rect))
                } else {
                    (full_rgba, w, h, None)
                }
            } else {
                (full_rgba, w, h, None)
            }
        }
        SnapshotRegion::Rect { x, y, w: rw, h: rh } => {
            let rect = Rect {
                x,
                y,
                width: rw,
                height: rh,
            };
            let (cropped, cw, ch) = wayagent_vision::crop_rgba(&full_rgba, w, h, rect);
            (cropped, cw, ch, Some(rect))
        }
    };

    Ok(RawFrameCapture {
        state_rev: state.state_rev,
        window_id: window_id.to_string(),
        width: out_w,
        height: out_h,
        rgba,
        dirty_rect: out_dirty,
        a11y_node_count: node_count,
    })
}
