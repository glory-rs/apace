//! Paint text-overflow at visual cluster boundaries in unscrolled device pixels.
use std::collections::HashMap;

use anyrender::PaintScene;
use apace_dom::node::{TextCut, TextLayout};
use apace_dom::{BaseDocument, NodeId};
use kurbo::{Affine, Rect};
use parley::{Affinity, Cursor, InlineBoxKind, PositionedLayoutItem, Selection};
use peniko::Fill;
use smallvec::SmallVec;

use super::{ElementCx, TextPaintOptions};
use crate::SELECTION_COLOR;
use crate::text::stroke_text;

const EPSILON: f32 = 0.01;

#[derive(Default)]
pub(super) struct Cuts {
    lines: SmallVec<[(usize, TextCut); 1]>,
    hidden: Vec<NodeId>,
}

pub(super) fn is_hidden(hidden: &[NodeId], id: NodeId) -> bool {
    hidden
        .binary_search_by_key(&id.as_u64(), |item| item.as_u64())
        .is_ok()
}

/// Hoisting skips the normal child walk, including anonymous inline roots.
/// Check each skipped ancestor, sharing the result for siblings in either
/// z-order list. Nothing here survives the current stacking context.
#[derive(Default)]
pub(super) struct HoistedCuts(Option<HashMap<NodeId, Vec<NodeId>>>);

impl HoistedCuts {
    pub(super) fn hides(
        &mut self,
        doc: &BaseDocument,
        root: NodeId,
        hidden: &[NodeId],
        mut child: NodeId,
    ) -> bool {
        while let Some(parent) = doc.tree()[child].layout_parent.get() {
            if parent == root {
                return is_hidden(hidden, child);
            }
            if let Some(text) = doc.tree()[parent]
                .element_data()
                .and_then(|el| el.inline_layout_data.as_deref())
                && (text.overflow_marker.is_some() || text.clamped_lines.is_some())
            {
                let ids = self
                    .0
                    .get_or_insert_default()
                    .entry(parent)
                    .or_insert_with(|| {
                        Cuts::new(doc, text)
                            .map(|cuts| cuts.hidden)
                            .unwrap_or_default()
                    });
                if is_hidden(ids, child) {
                    return true;
                }
            }
            child = parent;
        }
        false
    }
}

impl Cuts {
    pub(super) fn new(doc: &BaseDocument, text: &TextLayout) -> Option<Self> {
        let overflow = text.overflow_view(doc.tree());
        if overflow.is_none() && text.clamped_lines.is_none() {
            return None;
        }
        let mut cuts = Self::default();
        for (index, line) in text.layout.lines().enumerate() {
            if index >= text.visible_lines() {
                if text.layout.inline_boxes().len() != 0 {
                    for item in line.items() {
                        if let PositionedLayoutItem::InlineBox(b) = item
                            && b.kind == InlineBoxKind::InFlow
                        {
                            cuts.hidden.push(NodeId::from_u64(b.id));
                        }
                    }
                }
                continue;
            }
            let Some(cut) = text
                .block_cut(index)
                .or_else(|| overflow.as_ref()?.cut(&line))
            else {
                continue;
            };
            let edge = cut.edge;
            if text.layout.inline_boxes().len() != 0 {
                for item in line.items() {
                    if let PositionedLayoutItem::InlineBox(b) = item
                        && b.kind == InlineBoxKind::InFlow
                        && (if cut.rtl {
                            b.x.min(b.x + b.width) < edge - EPSILON
                        } else {
                            b.x.max(b.x + b.width) > edge + EPSILON
                        })
                    {
                        cuts.hidden.push(NodeId::from_u64(b.id));
                    }
                }
            }
            cuts.lines.push((index, cut));
        }
        // A single unwrapped line can contain thousands of inline boxes.
        cuts.hidden.sort_unstable_by_key(|id| id.as_u64());
        (!cuts.lines.is_empty() || !cuts.hidden.is_empty()).then_some(cuts)
    }

    pub(super) fn line(&self, index: usize) -> Option<&TextCut> {
        self.lines
            .binary_search_by_key(&index, |(line, _)| *line)
            .ok()
            .map(|i| &self.lines[i].1)
    }

    pub(super) fn hidden(&self) -> &[NodeId] {
        &self.hidden
    }
}

impl ElementCx<'_, '_> {
    pub(super) fn draw_text_selection(
        &self,
        scene: &mut impl PaintScene,
        text: &TextLayout,
        transform: Affine,
        start: usize,
        end: usize,
    ) {
        let layout = &text.layout;
        let start = text.shaping_offset(start);
        let end = text.shaping_offset(end);
        let anchor = Cursor::from_byte_index(layout, start, Affinity::Downstream);
        let focus = Cursor::from_byte_index(layout, end, Affinity::Downstream);
        let visible = |id| {
            self.context
                .dom
                .get_node(id)
                .and_then(|node| node.primary_styles())
                .is_none_or(|styles| {
                    styles.get_inherited_box().visibility == super::StyloVisibility::Visible
                })
        };
        let mut markers = SmallVec::<[(usize, Rect); 1]>::new();
        // Bidi selections may produce several rectangles on one line. Paint
        // the marker just once, and only for a complete selection of its text.
        if let Some(cuts) = &self.cuts {
            for &(index, cut) in &cuts.lines {
                let Some(line) = layout.get(index) else {
                    continue;
                };
                if end <= line.text_range().start || start >= line.text_range().end {
                    continue;
                }
                let marker = text
                    .block_ellipsis
                    .as_deref()
                    .filter(|_| text.clamped_lines == Some(index + 1))
                    .map(|(marker, _)| marker)
                    .or(text.overflow_marker.as_deref());
                if marker.is_some_and(|marker| !visible(marker.owner)) {
                    continue;
                }
                if let Some(hidden) = cut.elided_range(&line, text)
                    && start <= hidden.start
                    && end >= hidden.end
                {
                    // At a bidi cut the marker can replace an interior prefix
                    // of a run whose logical end is still visible. A selection
                    // continuing on both sides highlights the visible runs,
                    // while dragging to a marker boundary selects the marker.
                    if start < hidden.start
                        && hidden.end < end
                        && hidden.end < line.text_range().end
                        && parley::Cluster::from_byte_index(layout, hidden.start)
                            .is_some_and(|cluster| cluster.is_rtl() != cut.rtl)
                    {
                        continue;
                    }
                    let bounds = cut.marker_bounds();
                    let m = line.metrics();
                    let vertical = text.replacement_line_bounds(index).unwrap_or_else(|| {
                        m.block_min_coord.min(m.content_block_min_coord)
                            ..m.block_max_coord.max(m.content_block_max_coord)
                    });
                    markers.push((
                        index,
                        Rect::new(
                            bounds.start.into(),
                            vertical.start.into(),
                            bounds.end.into(),
                            vertical.end.into(),
                        ),
                    ));
                }
            }
        }

        // Fill adjacent selection and marker coverage once. Painting two
        // rectangles at a fractional cut leaves an antialiased seam. Do
        // not bridge gaps between disjoint bidi runs or hidden fragments.
        let mut highlight = |index: usize, rect: Rect| {
            if rect.x0 >= rect.x1 {
                return;
            }
            if let Ok(i) = markers.binary_search_by_key(&index, |(line, _)| *line) {
                let marker = &mut markers[i].1;
                if rect.y0 == marker.y0
                    && rect.y1 == marker.y1
                    && (rect.x1 == marker.x0 || rect.x0 == marker.x1)
                {
                    *marker = marker.union(rect);
                    return;
                }
            }
            scene.fill(Fill::NonZero, transform, SELECTION_COLOR, None, &rect);
        };
        let mixed_visibility = layout.styles().iter().any(|style| !visible(style.brush.id));
        Selection::new(anchor, focus).geometry_with(layout, |rect, index| {
            if index >= text.visible_lines() {
                return;
            }
            let mut rect = Rect::new(rect.x0, rect.y0, rect.x1, rect.y1);
            if let Some(cut) = self.cuts.as_ref().and_then(|cuts| cuts.line(index)) {
                let edge = f64::from(cut.edge);
                if let Some(bounds) = text.replacement_line_bounds(index) {
                    rect.y0 = f64::from(bounds.start);
                    rect.y1 = f64::from(bounds.end);
                }
                if cut.rtl {
                    rect.x0 = rect.x0.max(edge);
                } else {
                    rect.x1 = rect.x1.min(edge);
                }
            }
            // Parley can return one rectangle spanning multiple styled
            // runs. A visible descendant may interrupt a hidden ancestor.
            if !mixed_visibility {
                highlight(index, rect);
            } else if let Some(line) = layout.get(index) {
                for item in line.items() {
                    if let PositionedLayoutItem::GlyphRun(run) = item
                        && visible(run.style().brush.id)
                    {
                        let x0 = f64::from(run.offset());
                        let x1 = x0 + f64::from(run.advance());
                        highlight(
                            index,
                            Rect::new(rect.x0.max(x0), rect.y0, rect.x1.min(x1), rect.y1),
                        );
                    }
                }
            }
        });

        for (_, rect) in markers {
            if rect.x0 < rect.x1 {
                scene.fill(Fill::NonZero, transform, SELECTION_COLOR, None, &rect);
            }
        }
    }

    /// Use the same cuts for foreground text, decorations and background-clip:text.
    pub(super) fn paint_lines(
        &self,
        scene: &mut impl PaintScene,
        text: &TextLayout,
        transform: Affine,
        options: TextPaintOptions,
    ) {
        let marker = text.overflow_marker.as_deref();
        let lines = text
            .layout
            .lines()
            .take(text.visible_lines())
            .enumerate()
            .map(|(index, line)| {
                let marker = if text.clamped_lines == Some(index + 1) {
                    text.block_ellipsis.as_deref().map(|e| &e.0).or(marker)
                } else {
                    marker
                };
                let cut = self.cuts.as_ref().and_then(|cuts| cuts.line(index));
                (line, cut.zip(marker))
            });
        stroke_text(
            scene,
            lines,
            self.context.dom,
            transform,
            options,
            marker.map_or(self.node.id, |m| m.owner),
            &mut self.context.draw_text_context.borrow_mut(),
        );
    }
}
