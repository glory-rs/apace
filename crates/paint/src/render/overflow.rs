//! Paint text-overflow at visual cluster boundaries in unscrolled device pixels.
use std::collections::HashMap;

use anyrender::PaintScene;
use apace_dom::node::{TextBrush, TextLayout};
use apace_dom::{BaseDocument, NodeId};
use kurbo::Affine;
use parley::{InlineBoxKind, Line, PositionedLayoutItem};
use smallvec::SmallVec;

use super::{ElementCx, TextPaintOptions};
use crate::text::{TextCut, stroke_text};

const EPSILON: f32 = 0.01;

/// Parley 0.12 exposes inline boxes separately from shaping runs. Visit a
/// shaping run only once even if it spans multiple styled glyph runs.
fn cut_edge(
    line: &Line<'_, TextBrush>,
    rtl: bool,
    start: f32,
    end: f32,
    marker: f32,
) -> Option<TextCut> {
    let mut first = None;
    let mut last_fit = None;
    let mut visit = |left: f32, right: f32, before: usize, after: usize| {
        if left >= end || right <= start || right <= left {
            return;
        }
        if rtl {
            let cut = TextCut {
                edge: left,
                glyph_index: before,
                rtl,
            };
            first = Some(cut);
            if left >= start + marker - EPSILON {
                last_fit.get_or_insert(cut);
            }
        } else {
            let cut = TextCut {
                edge: right,
                glyph_index: after,
                rtl,
            };
            first.get_or_insert(cut);
            if right <= end - marker + EPSILON {
                last_fit = Some(cut);
            }
        }
    };

    let mut glyph_index = 0;
    let mut previous = None;
    for item in line.items() {
        match item {
            PositionedLayoutItem::InlineBox(b) => {
                if b.kind == InlineBoxKind::InFlow {
                    visit(b.x, b.x + b.width, glyph_index, glyph_index);
                }
            }
            PositionedLayoutItem::GlyphRun(glyphs) => {
                let run = glyphs.run();
                if previous == Some(run.index()) {
                    continue;
                }
                previous = Some(run.index());
                let mut x = glyphs.offset();
                if x >= end {
                    break;
                }
                let mut left = x;
                let mut before = glyph_index;
                let mut clusters = run.visual_clusters().peekable();
                while let Some(cluster) = clusters.next() {
                    x += cluster.advance();
                    glyph_index += cluster.glyphs().count();
                    let continues = if run.is_rtl() {
                        cluster.is_ligature_continuation()
                    } else {
                        clusters
                            .peek()
                            .is_some_and(|next| next.is_ligature_continuation())
                    };
                    if !continues {
                        visit(left, x, before, glyph_index);
                        before = glyph_index;
                        left = x;
                        if x >= end {
                            break;
                        }
                    }
                }
            }
        }
    }
    // If nothing fits, clip the first character or atomic inline instead
    // of replacing it with the marker (CSS Overflow 3, section 6.1).
    last_fit.or(first)
}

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
                && text.overflow_marker.is_some()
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
        let marker = text.overflow_marker.as_deref()?;
        let owner = doc.get_node(marker.owner)?;
        if owner.is_focussed()
            && owner
                .attr(apace_dom::local_name!("contenteditable"))
                .is_some_and(|v| {
                    v.is_empty()
                        || v.eq_ignore_ascii_case("true")
                        || v.eq_ignore_ascii_case("plaintext-only")
                })
        {
            return None;
        }
        let scroll = owner.scroll_offset().x as f32 * text.layout.scale();
        let rtl = text.layout.is_rtl();
        let mut cuts = Self::default();
        for (index, line) in text.layout.lines().enumerate() {
            let m = line.metrics();
            let left = m.inline_min_coord + m.offset;
            let mut start = scroll;
            let mut end = scroll + marker.width;
            // Floats can make the line narrower than the container.
            if m.inline_min_coord > EPSILON || m.inline_max_coord < marker.width - EPSILON {
                start = start.max(m.inline_min_coord);
                end = end.min(m.inline_max_coord);
            }
            let overflows = if rtl {
                left + m.hanging_advance < start - 0.5
            } else {
                left + m.advance - m.hanging_advance > end + 0.5
            };
            if start >= end || !overflows {
                continue;
            }
            let Some(cut) = cut_edge(&line, rtl, start, end, marker.layout.full_width()) else {
                continue;
            };
            let edge = cut.edge;
            if text.layout.inline_boxes().len() != 0 {
                for item in line.items() {
                    if let PositionedLayoutItem::InlineBox(b) = item
                        && b.kind == InlineBoxKind::InFlow
                        && (if rtl {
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
        (!cuts.lines.is_empty()).then_some(cuts)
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
    /// Use the same cuts for foreground text, decorations and background-clip:text.
    pub(super) fn paint_lines(
        &self,
        scene: &mut impl PaintScene,
        text: &TextLayout,
        transform: Affine,
        options: TextPaintOptions,
    ) {
        let marker = text.overflow_marker.as_deref();
        let lines = text.layout.lines().enumerate().map(|(index, line)| {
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
