//! Deterministic, collision-free margin note marker placement.
//!
//! Inspired by `darkline`'s `crates/core/src/notes.rs:markers()`, this pure
//! geometric layout engine places annotation note markers without occluding
//! text lines using a strict fallback cascade:
//!
//! 1. Just past the closer end of the source text line (`RightOfLine` / `LeftOfLine`)
//! 2. Just past the opposite end of the source text line
//! 3. Horizontal stack outward past colliding markers (`StackedHorizontal`)
//! 4. Outer page gutter spill when margin room permits (`room >= compact_size + gutter_margin`)
//! 5. Compact corner badge fallback (`12pt` default) when boxed in (`CompactCornerBadge`)
//!
//! All coordinates use `[x0, y0, x1, y1]` page-space units with zero per-candidate
//! heap allocations.

use serde::{Deserialize, Serialize};

const EPS: f64 = 1e-6;
const MAX_STACK_STEPS: usize = 32;
const MAX_GUTTER_NUDGES: usize = 32;
const MAX_BADGE_NUDGES: usize = 16;

/// Configuration governing note marker geometry and gutter clearance.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MarkerLayoutConfig {
    /// Preferred full marker width in page units (e.g. points). Default: `18.0`.
    pub marker_width: f64,
    /// Preferred full marker height in page units. Default: `18.0`.
    pub marker_height: f64,
    /// Fallback compact corner badge side length in page units. Default: `12.0`.
    pub compact_size: f64,
    /// Minimum horizontal/vertical spacing between line text and markers. Default: `4.0`.
    pub gap: f64,
    /// Minimum extra margin room beyond `compact_size` required to spill into an outer gutter. Default: `12.0`.
    pub gutter_margin: f64,
    /// Inset padding kept from `page_bounds` edges. Default: `2.0`.
    pub page_padding: f64,
    /// Optional explicit left edge of the text body (inferred from `text_lines` if `None`).
    pub content_left_edge: Option<f64>,
    /// Optional explicit right edge of the text body (inferred from `text_lines` if `None`).
    pub content_right_edge: Option<f64>,
}

impl Default for MarkerLayoutConfig {
    fn default() -> Self {
        Self {
            marker_width: 18.0,
            marker_height: 18.0,
            compact_size: 12.0,
            gap: 4.0,
            gutter_margin: 12.0,
            page_padding: 2.0,
            content_left_edge: None,
            content_right_edge: None,
        }
    }
}

/// Source anchor rect on a page for which a note marker should be placed.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct MarkerAnchor {
    /// Source line or highlight bounding box `[x0, y0, x1, y1]`.
    pub source_rect: [f64; 4],
}

impl MarkerAnchor {
    #[inline]
    pub const fn new(source_rect: [f64; 4]) -> Self {
        Self { source_rect }
    }
}

/// Which geometric tier successfully placed a marker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MarkerPlacement {
    /// Placed immediately past the right end of the source line.
    RightOfLine,
    /// Placed immediately past the left end of the source line.
    LeftOfLine,
    /// Shifted horizontally past an already-placed colliding marker.
    StackedHorizontal,
    /// Spilled into the right outer page gutter.
    OuterGutterRight,
    /// Spilled into the left outer page gutter.
    OuterGutterLeft,
    /// Compact corner badge fallback when no clear margin slot exists.
    CompactCornerBadge,
}

/// Final placed marker geometry mapped back to the caller's anchor index.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PlacedMarker {
    /// Index into the input `anchors` slice.
    pub anchor_index: usize,
    /// Placed marker bounding box `[x0, y0, x1, y1]`.
    pub rect: [f64; 4],
    /// Placement strategy used.
    pub placement: MarkerPlacement,
}

impl PlacedMarker {
    #[inline]
    pub fn is_compact(self) -> bool {
        self.placement == MarkerPlacement::CompactCornerBadge
    }
}

#[inline]
fn normalize_box(r: [f64; 4]) -> [f64; 4] {
    let (x0, x1) = if r[0] <= r[2] {
        (r[0], r[2])
    } else {
        (r[2], r[0])
    };
    let (y0, y1) = if r[1] <= r[3] {
        (r[1], r[3])
    } else {
        (r[3], r[1])
    };
    [x0, y0, x1, y1]
}

#[inline]
fn rects_overlap(a: [f64; 4], b: [f64; 4]) -> bool {
    a[0] + EPS < b[2] && a[2] > b[0] + EPS && a[1] + EPS < b[3] && a[3] > b[1] + EPS
}

#[inline]
fn inside_bounds(rect: [f64; 4], bounds: [f64; 4]) -> bool {
    rect[0] + EPS >= bounds[0]
        && rect[1] + EPS >= bounds[1]
        && rect[2] <= bounds[2] + EPS
        && rect[3] <= bounds[3] + EPS
}

#[inline]
fn overlaps_any(rect: [f64; 4], others: &[[f64; 4]]) -> bool {
    others.iter().any(|&o| rects_overlap(rect, o))
}

#[inline]
fn is_clear(
    rect: [f64; 4],
    usable_bounds: [f64; 4],
    text_lines: &[[f64; 4]],
    placed: &[[f64; 4]],
) -> bool {
    inside_bounds(rect, usable_bounds)
        && !overlaps_any(rect, text_lines)
        && !overlaps_any(rect, placed)
}

#[inline]
fn centered_y(anchor: [f64; 4], h: f64, usable_bounds: [f64; 4]) -> f64 {
    let mid = 0.5 * (anchor[1] + anchor[3]);
    let max_y = (usable_bounds[3] - h).max(usable_bounds[1]);
    (mid - 0.5 * h).clamp(usable_bounds[1], max_y)
}

/// Place note markers deterministically on a page without occluding text lines.
///
/// Anchors are laid out in reading order `(y0, x0, original_index)` for determinism,
/// and the returned `Vec<PlacedMarker>` preserves input order (`result[i].anchor_index == i`).
pub fn place_note_markers(
    page_bounds: [f64; 4],
    text_lines: &[[f64; 4]],
    anchors: &[MarkerAnchor],
    config: &MarkerLayoutConfig,
) -> Vec<PlacedMarker> {
    if anchors.is_empty() {
        return Vec::new();
    }

    let page = normalize_box(page_bounds);
    let pad = config.page_padding.max(0.0);
    let page_w = (page[2] - page[0]).max(0.0);
    let page_h = (page[3] - page[1]).max(0.0);
    let usable = if page_w > 2.0 * pad && page_h > 2.0 * pad {
        [page[0] + pad, page[1] + pad, page[2] - pad, page[3] - pad]
    } else {
        page
    };

    let w = config.marker_width.max(1.0);
    let h = config.marker_height.max(1.0);
    let gap = config.gap.max(0.0);
    let small = config.compact_size.max(1.0).min(page_w).min(page_h);
    let gutter_req = small + config.gutter_margin.max(0.0);

    // Pre-normalize line rects once only if any line is inverted; usually already normalized.
    let normalized_lines: Vec<[f64; 4]> = text_lines.iter().copied().map(normalize_box).collect();

    // Infer outer text body margins from text lines (fallback to anchors if no lines provided).
    let (inferred_left, inferred_right) = if !normalized_lines.is_empty() {
        let mut l = f64::INFINITY;
        let mut r = f64::NEG_INFINITY;
        for line in &normalized_lines {
            if line[0] < l {
                l = line[0];
            }
            if line[2] > r {
                r = line[2];
            }
        }
        (l, r)
    } else {
        let mut l = f64::INFINITY;
        let mut r = f64::NEG_INFINITY;
        for a in anchors {
            let na = normalize_box(a.source_rect);
            if na[0] < l {
                l = na[0];
            }
            if na[2] > r {
                r = na[2];
            }
        }
        (l, r)
    };

    let content_left = config.content_left_edge.unwrap_or(inferred_left);
    let content_right = config.content_right_edge.unwrap_or(inferred_right);
    let left_room = (content_left - page[0]).max(0.0);
    let right_room = (page[2] - content_right).max(0.0);

    // Sort indices in deterministic reading order.
    let mut order: Vec<usize> = (0..anchors.len()).collect();
    order.sort_by(|&ia, &ib| {
        let a = normalize_box(anchors[ia].source_rect);
        let b = normalize_box(anchors[ib].source_rect);
        a[1].total_cmp(&b[1])
            .then_with(|| a[0].total_cmp(&b[0]))
            .then_with(|| ia.cmp(&ib))
    });

    let mut placed_rects: Vec<[f64; 4]> = Vec::with_capacity(anchors.len());
    let mut results: Vec<Option<PlacedMarker>> = vec![None; anchors.len()];

    for idx in order {
        let anchor = normalize_box(anchors[idx].source_rect);
        let my = centered_y(anchor, h, usable);
        let right_closer = (page[2] - anchor[2]) <= (anchor[0] - page[0]);

        let right_slot = [anchor[2] + gap, my, anchor[2] + gap + w, my + h];
        let left_slot = [anchor[0] - gap - w, my, anchor[0] - gap, my + h];

        let primary = if right_closer {
            (right_slot, MarkerPlacement::RightOfLine, true)
        } else {
            (left_slot, MarkerPlacement::LeftOfLine, false)
        };
        let secondary = if right_closer {
            (left_slot, MarkerPlacement::LeftOfLine, false)
        } else {
            (right_slot, MarkerPlacement::RightOfLine, true)
        };

        // 1. Try closer line end.
        let mut chosen: Option<([f64; 4], MarkerPlacement)> = None;
        if is_clear(primary.0, usable, &normalized_lines, &placed_rects) {
            chosen = Some((primary.0, primary.1));
        }
        // 2. Try opposite line end.
        if chosen.is_none() && is_clear(secondary.0, usable, &normalized_lines, &placed_rects) {
            chosen = Some((secondary.0, secondary.1));
        }
        // 3. Horizontal stack outward from closer end, then opposite end.
        if chosen.is_none() {
            'stack: for &(_, _, go_right) in &[primary, secondary] {
                let mut cand = if go_right { right_slot } else { left_slot };
                for _ in 0..MAX_STACK_STEPS {
                    if !inside_bounds(cand, usable) || overlaps_any(cand, &normalized_lines) {
                        break;
                    }
                    if let Some(blocker) = placed_rects
                        .iter()
                        .copied()
                        .find(|&p| rects_overlap(cand, p))
                    {
                        if go_right {
                            let nx0 = blocker[2] + gap;
                            cand = [nx0, my, nx0 + w, my + h];
                        } else {
                            let nx1 = blocker[0] - gap;
                            cand = [nx1 - w, my, nx1, my + h];
                        }
                        continue;
                    }
                    chosen = Some((cand, MarkerPlacement::StackedHorizontal));
                    break 'stack;
                }
            }
        }
        // 4. Outer page gutter spill when margin room >= compact_size + gutter_margin.
        if chosen.is_none() {
            let gutter_order = if right_closer {
                [true, false]
            } else {
                [false, true]
            };
            'gutter: for go_right in gutter_order {
                let room = if go_right { right_room } else { left_room };
                if room + EPS < gutter_req {
                    continue;
                }
                let avail_w = if go_right {
                    (usable[2] - (content_right + gap)).max(0.0)
                } else {
                    ((content_left - gap) - usable[0]).max(0.0)
                };
                if avail_w + EPS < small {
                    continue;
                }
                let gw = w.min(avail_w).max(small);
                let gh = if gw < w { small.min(h) } else { h };
                let base_y = centered_y(anchor, gh, usable);
                let gx0 = if go_right {
                    content_right + gap
                } else {
                    content_left - gap - gw
                };
                let gx1 = gx0 + gw;
                let placement = if go_right {
                    MarkerPlacement::OuterGutterRight
                } else {
                    MarkerPlacement::OuterGutterLeft
                };
                let step = gh + gap;
                for n in 0..MAX_GUTTER_NUDGES {
                    let offset = if n == 0 {
                        0.0
                    } else if n % 2 == 1 {
                        n.div_ceil(2) as f64 * step
                    } else {
                        -((n / 2) as f64) * step
                    };
                    let ny = base_y + offset;
                    let cand = [gx0, ny, gx1, ny + gh];
                    if is_clear(cand, usable, &normalized_lines, &placed_rects) {
                        chosen = Some((cand, placement));
                        break 'gutter;
                    }
                }
            }
        }
        // 5. Compact 12pt corner badge fallback when boxed in.
        let (final_rect, final_placement) = chosen.unwrap_or_else(|| {
            let max_x = (page[2] - small).max(page[0]);
            let max_y = (page[3] - small).max(page[1]);
            let bx0 = (anchor[2] - small).clamp(page[0], max_x);
            let by0 = anchor[1].clamp(page[1], max_y);
            let mut best = [bx0, by0, bx0 + small, by0 + small];
            let step = small + 2.0;
            for n in 0..MAX_BADGE_NUDGES {
                let cx0 = (bx0 - (n as f64) * step).clamp(page[0], max_x);
                let cand = [cx0, by0, cx0 + small, by0 + small];
                if !overlaps_any(cand, &placed_rects) {
                    best = cand;
                    break;
                }
            }
            (best, MarkerPlacement::CompactCornerBadge)
        });

        placed_rects.push(final_rect);
        results[idx] = Some(PlacedMarker {
            anchor_index: idx,
            rect: final_rect,
            placement: final_placement,
        });
    }

    results.into_iter().flatten().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn places_marker_past_closer_line_end_without_occlusion() {
        let page = [0.0, 0.0, 612.0, 792.0];
        let lines = [[72.0, 100.0, 540.0, 114.0]];
        let anchors = [MarkerAnchor::new([72.0, 100.0, 540.0, 114.0])];
        let cfg = MarkerLayoutConfig::default();

        let placed = place_note_markers(page, &lines, &anchors, &cfg);
        assert_eq!(placed.len(), 1);
        assert_eq!(placed[0].placement, MarkerPlacement::RightOfLine);
        assert!(!rects_overlap(placed[0].rect, lines[0]));
        assert!(inside_bounds(placed[0].rect, page));
        assert_eq!(placed[0].anchor_index, 0);
    }

    #[test]
    fn uses_opposite_end_then_horizontal_stack_for_crowded_line() {
        let page = [0.0, 0.0, 612.0, 792.0];
        let line = [72.0, 100.0, 540.0, 114.0];
        let lines = [line];
        let anchors = [
            MarkerAnchor::new(line),
            MarkerAnchor::new(line),
            MarkerAnchor::new(line),
            MarkerAnchor::new(line),
        ];
        let cfg = MarkerLayoutConfig::default();

        let placed = place_note_markers(page, &lines, &anchors, &cfg);
        assert_eq!(placed.len(), 4);
        assert_eq!(placed[0].placement, MarkerPlacement::RightOfLine);
        assert_eq!(placed[1].placement, MarkerPlacement::LeftOfLine);
        assert_eq!(placed[2].placement, MarkerPlacement::StackedHorizontal);
        assert_eq!(placed[3].placement, MarkerPlacement::StackedHorizontal);

        // No marker occludes text or another marker.
        for i in 0..placed.len() {
            assert!(!rects_overlap(placed[i].rect, line));
            for j in (i + 1)..placed.len() {
                assert!(!rects_overlap(placed[i].rect, placed[j].rect));
            }
        }
    }

    #[test]
    fn spills_into_outer_gutter_when_room_permits() {
        let page = [0.0, 0.0, 612.0, 792.0];
        // Right margin has 30pt room (>= 12 + 12 = 24); full 28pt marker won't fit with gap+pad.
        let line = [8.0, 120.0, 582.0, 134.0];
        let lines = [line];
        let anchors = [MarkerAnchor::new(line)];
        let cfg = MarkerLayoutConfig {
            marker_width: 28.0,
            marker_height: 20.0,
            compact_size: 12.0,
            gap: 4.0,
            gutter_margin: 12.0,
            page_padding: 2.0,
            content_left_edge: None,
            content_right_edge: None,
        };

        let placed = place_note_markers(page, &lines, &anchors, &cfg);
        assert_eq!(placed.len(), 1);
        assert_eq!(placed[0].placement, MarkerPlacement::OuterGutterRight);
        assert!(!rects_overlap(placed[0].rect, line));
        assert!(inside_bounds(placed[0].rect, page));
        assert!(placed[0].rect[0] >= line[2]);
    }

    #[test]
    fn falls_back_to_compact_12pt_corner_badge_when_boxed_in() {
        let page = [0.0, 0.0, 612.0, 792.0];
        // Narrow 10pt margins on both sides -> less than compact_size(12) + gutter_margin(12).
        let line = [10.0, 200.0, 602.0, 214.0];
        let lines = [line];
        let anchors = [MarkerAnchor::new(line), MarkerAnchor::new(line)];
        let cfg = MarkerLayoutConfig::default();

        let placed = place_note_markers(page, &lines, &anchors, &cfg);
        assert_eq!(placed.len(), 2);
        for pm in &placed {
            assert_eq!(pm.placement, MarkerPlacement::CompactCornerBadge);
            assert!(pm.is_compact());
            let w = pm.rect[2] - pm.rect[0];
            let h = pm.rect[3] - pm.rect[1];
            assert!((w - 12.0).abs() < 1e-6);
            assert!((h - 12.0).abs() < 1e-6);
            assert!(inside_bounds(pm.rect, page));
        }
        assert!(!rects_overlap(placed[0].rect, placed[1].rect));
    }
}
