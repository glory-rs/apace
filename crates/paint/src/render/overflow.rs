//! Paint text-overflow at visual cluster boundaries in unscrolled device pixels.
use anyrender::PaintScene;
use apace_dom::node::{TextBrush, TextLayout};
use apace_dom::{BaseDocument, NodeId};
use kurbo::{Affine, Rect};
use parley::{Line, PositionedLayoutItem};
use peniko::Fill;
use smallvec::SmallVec;

use super::{ElementCx, TextPaintOptions, UNCLIPPED_REACH};
use crate::text::stroke_text;

const EPSILON: f32 = 0.01;

pub(super) struct Cut {
    line: usize,
    edge: f32,
    rtl: bool,
}

impl Cut {
    pub(super) fn clip(&self) -> Rect {
        let (left, right) = if self.rtl {
            (f64::from(self.edge), UNCLIPPED_REACH)
        } else {
            (-UNCLIPPED_REACH, f64::from(self.edge))
        };
        Rect::new(left, -UNCLIPPED_REACH, right, UNCLIPPED_REACH)
    }
}

/// Parley 0.12 exposes inline boxes separately from shaping runs. Visit a
/// shaping run only once even if it spans multiple styled glyph runs.
fn cut_edge(
    line: &Line<'_, TextBrush>,
    rtl: bool,
    start: f32,
    end: f32,
    marker: f32,
) -> Option<f32> {
    let mut first = None;
    let mut last_fit = None;
    let mut visit = |left: f32, right: f32| {
        if left >= end || right <= start || right <= left {
            return;
        }
        if rtl {
            first = Some(left);
            if left >= start + marker - EPSILON {
                last_fit.get_or_insert(left);
            }
        } else {
            first.get_or_insert(right);
            if right <= end - marker + EPSILON {
                last_fit = Some(right);
            }
        }
    };

    let mut previous = None;
    for item in line.items() {
        match item {
            PositionedLayoutItem::InlineBox(b) => visit(b.x, b.x + b.width),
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
                if x + run.advance() <= start {
                    continue;
                }
                let mut left = x;
                let mut clusters = run.visual_clusters().peekable();
                while let Some(cluster) = clusters.next() {
                    x += cluster.advance();
                    let continues = if run.is_rtl() {
                        cluster.is_ligature_continuation()
                    } else {
                        clusters
                            .peek()
                            .is_some_and(|next| next.is_ligature_continuation())
                    };
                    if !continues {
                        visit(left, x);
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
    lines: SmallVec<[Cut; 1]>,
    hidden: Vec<NodeId>,
}

pub(super) fn is_hidden(hidden: &[NodeId], id: NodeId) -> bool {
    hidden
        .binary_search_by_key(&id.as_u64(), |item| item.as_u64())
        .is_ok()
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
            let Some(edge) = cut_edge(&line, rtl, start, end, marker.layout.full_width()) else {
                continue;
            };
            if text.layout.inline_boxes().len() != 0 {
                for item in line.items() {
                    if let PositionedLayoutItem::InlineBox(b) = item
                        && b.width > 0.0
                        && (if rtl {
                            b.x < edge - EPSILON
                        } else {
                            b.x + b.width > edge + EPSILON
                        })
                    {
                        cuts.hidden.push(NodeId::from_u64(b.id));
                    }
                }
            }
            cuts.lines.push(Cut {
                line: index,
                edge,
                rtl,
            });
        }
        // A single unwrapped line can contain thousands of inline boxes.
        cuts.hidden.sort_unstable_by_key(|id| id.as_u64());
        (!cuts.lines.is_empty()).then_some(cuts)
    }

    pub(super) fn line(&self, index: usize) -> Option<&Cut> {
        self.lines
            .binary_search_by_key(&index, |cut| cut.line)
            .ok()
            .map(|i| &self.lines[i])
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
        let mut context = self.context.draw_text_context.borrow_mut();
        let doc = self.context.dom;
        let (Some(cuts), Some(marker)) = (&self.cuts, &text.overflow_marker) else {
            return stroke_text(
                scene,
                text.layout.lines(),
                doc,
                transform,
                options,
                self.node.id,
                &mut context,
            );
        };
        for (index, line) in text.layout.lines().enumerate() {
            let cut = cuts.line(index);
            if let Some(cut) = cut {
                scene.push_clip_layer(Fill::NonZero, transform, &cut.clip());
            }
            let baseline = line.metrics().baseline;
            stroke_text(
                scene,
                std::iter::once(line),
                doc,
                transform,
                options,
                self.node.id,
                &mut context,
            );
            if let Some(cut) = cut {
                scene.pop_layer();
                if let Some(first) = marker.layout.get(0) {
                    let x = if cut.rtl {
                        cut.edge - marker.layout.full_width()
                    } else {
                        cut.edge
                    };
                    let y = baseline - first.metrics().baseline;
                    let offset = Affine::translate((f64::from(x), f64::from(y)));
                    stroke_text(
                        scene,
                        marker.layout.lines(),
                        doc,
                        transform * offset,
                        options,
                        marker.owner,
                        &mut context,
                    );
                }
            }
        }
    }
}
