//! Shared inline-end overflow geometry for paint and text selection.
//! Positions are unscrolled device pixels in the Parley layout.
use std::ops::Range;

use parley::{InlineBoxKind, Line, PositionedLayoutItem};

use super::{OverflowMarker, TextBrush, TextLayout};
use crate::NodeTree;

const EPSILON: f32 = 0.01;

/// The boundary between visible and suppressed clusters, in visual order.
/// Keep the glyph index as well as the advance so ink can overhang the edge.
#[derive(Clone, Copy)]
pub struct TextCut {
    pub edge: f32,
    glyph_index: usize,
    cluster_index: usize,
    /// Width of the painted marker after clipping to this line's viewport.
    pub marker_width: f32,
    /// Inline and its cloned end padding between the text and block marker.
    pub cloned_end: Option<(crate::NodeId, f32)>,
    pub rtl: bool,
    /// Only the root inline contributes to the retained line height.
    pub uses_root_metrics: bool,
}

fn cloned_end_padding(
    tree: &NodeTree,
    line: &Line<'_, TextBrush>,
    marker: &OverflowMarker,
    rtl: bool,
) -> Option<(crate::NodeId, f32)> {
    use apace_stylo_takia::CopyStyleGetters;
    use takia::{CoreStyle as _, ResolveOrZero as _};
    let mut ids = line.items().filter_map(|item| match item {
        PositionedLayoutItem::GlyphRun(run) if run.advance() > 0. => Some(run.style().brush.id),
        _ => None,
    });
    let mut id = ids.next()?;
    while id != marker.owner {
        let node = tree.get(id)?;
        let style = node.primary_styles()?;
        if !style.clone_display().is_inline_flow() {
            return None;
        }
        if *style.get_box_decoration_break()
            == style::computed_values::box_decoration_break::T::Clone
        {
            let scale = marker.layout.scale();
            let padding = node.layout_style().padding().resolve_or_zero(
                Some(marker.width / scale),
                crate::layout::resolve_calc_value,
            );
            let pad = if rtl { padding.left } else { padding.right } * scale;
            if pad > 0. && pad + marker.layout.full_width() <= marker.width {
                return ids
                    .all(|child| {
                        std::iter::successors(Some(child), |i| tree.get(*i)?.parent)
                            .any(|i| i == id)
                    })
                    .then_some((id, pad));
            }
        }
        id = node.parent?;
    }
    None
}

impl TextCut {
    /// The painted interval, excluding the gap between the marker and the clip.
    pub fn marker_bounds(&self) -> Range<f32> {
        if self.rtl {
            self.edge - self.marker_width..self.edge
        } else {
            self.edge..self.edge + self.marker_width
        }
    }

    /// Smallest shaping range containing all elided source clusters. Bidi runs
    /// can place logically disjoint text on the same side of the visual cut.
    /// Only scan the hidden text for selection, never on a normal paint.
    pub fn elided_range(
        &self,
        line: &Line<'_, TextBrush>,
        text: &TextLayout,
    ) -> Option<Range<usize>> {
        let mut range = Range {
            start: usize::MAX,
            end: 0,
        };
        for (index, cluster) in line
            .runs()
            .flat_map(|run| run.visual_clusters())
            .enumerate()
        {
            if self.rtl && index >= self.cluster_index {
                break;
            }
            if (!self.rtl && index < self.cluster_index) || cluster.is_hard_line_break() {
                continue;
            }
            let bytes = cluster.text_range();
            // Generated controls have no source text. In particular they must
            // not determine the direction of a hit on the marker.
            if cluster.advance() == 0.0
                && text.text_offset(bytes.start) == text.text_offset(bytes.end)
            {
                continue;
            }
            range.start = range.start.min(bytes.start);
            range.end = range.end.max(bytes.end);
        }
        (!range.is_empty()).then_some(range)
    }

    pub fn visible_glyphs(
        &self,
        run: &parley::GlyphRun<'_, TextBrush>,
        cursor: &mut usize,
    ) -> Range<usize> {
        let remaining = self.glyph_index.saturating_sub(*cursor);
        if remaining == 0 {
            return if self.rtl { 0..usize::MAX } else { 0..0 };
        }
        // Do not traverse the hidden tail of a long unwrapped run.
        let count = run.glyphs().take(remaining + 1).count();
        *cursor += count;
        if self.rtl {
            if count > remaining {
                remaining..usize::MAX
            } else {
                0..0
            }
        } else {
            0..remaining.min(count)
        }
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
) -> Option<TextCut> {
    cut_edge_where(line, rtl, start, end, marker, |_| true)
}

fn cut_edge_where(
    line: &Line<'_, TextBrush>,
    rtl: bool,
    start: f32,
    end: f32,
    marker: f32,
    can_end: impl Fn(&parley::Cluster<'_, TextBrush>) -> bool,
) -> Option<TextCut> {
    let mut first = None;
    let mut last_fit = None;
    let mut visit = |left: f32, right: f32, before: (usize, usize), after: (usize, usize)| {
        if left >= end || right <= start || right <= left {
            return;
        }
        if rtl {
            let cut = TextCut {
                edge: left,
                glyph_index: before.0,
                cluster_index: before.1,
                cloned_end: None,
                marker_width: marker.min((left - start).max(0.0)),
                rtl,
                uses_root_metrics: false,
            };
            first = Some(cut);
            if left >= start + marker - EPSILON {
                last_fit.get_or_insert(cut);
            }
        } else {
            let cut = TextCut {
                edge: right,
                glyph_index: after.0,
                cluster_index: after.1,
                cloned_end: None,
                marker_width: marker.min((end - right).max(0.0)),
                rtl,
                uses_root_metrics: false,
            };
            first.get_or_insert(cut);
            if right <= end - marker + EPSILON {
                last_fit = Some(cut);
            }
        }
    };

    let mut boundary = (0, 0); // glyphs and grapheme clusters in visual order
    let mut previous = None;
    for item in line.items() {
        match item {
            PositionedLayoutItem::InlineBox(b) => {
                if b.kind == InlineBoxKind::InFlow {
                    visit(b.x, b.x + b.width, boundary, boundary);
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
                let mut before = boundary;
                let mut clusters = run.visual_clusters().peekable();
                while let Some(cluster) = clusters.next() {
                    x += cluster.advance();
                    boundary.0 += cluster.glyphs().count();
                    boundary.1 += 1;
                    let continues = if run.is_rtl() {
                        cluster.is_ligature_continuation()
                    } else {
                        clusters
                            .peek()
                            .is_some_and(|next| next.is_ligature_continuation())
                    };
                    if !continues {
                        if can_end(&cluster) {
                            visit(left, x, before, boundary);
                        }
                        before = boundary;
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

/// Resolve scroll and editing state once per layout, never across frames.
pub struct OverflowView<'a> {
    marker: &'a OverflowMarker,
    scroll: f32,
    rtl: bool,
}

impl TextLayout {
    /// Unlike inline overflow, a block marker is shown on the last retained
    /// line even when the line itself fits.
    pub fn block_cut(&self, index: usize) -> Option<TextCut> {
        if self.clamped_lines != Some(index + 1) {
            return None;
        }
        self.block_ellipsis.as_ref().map(|ellipsis| ellipsis.1)
    }

    /// Replacement line bounds in the original layout's coordinate system.
    /// Parley still has the height of the discarded spans.
    pub fn replacement_line_bounds(&self, index: usize) -> Option<Range<f32>> {
        let cut = self.block_cut(index)?;
        if !cut.uses_root_metrics {
            return None;
        }
        let top = self.layout.get(index)?.metrics().block_min_coord;
        Some(top..top + self.block_ellipsis.as_ref()?.0.layout.height())
    }

    /// Compute once at layout time. Painting, selection and hit testing all
    /// consume the same cluster boundary, including after a style change.
    pub(crate) fn fit_block_marker(
        &self,
        tree: &NodeTree,
        index: usize,
        marker: &mut OverflowMarker,
        hyphenated: Option<Box<OverflowMarker>>,
        aligned_end: Option<f32>,
        plaintext: bool,
    ) -> Option<TextCut> {
        let line = self.layout.get(index)?;
        let m = line.metrics();
        // Reserve the end padding of an inline enclosing this entire line.
        // Only a clone repeats at the break. A slice ends on the later line.
        let rtl = self.paragraph_rtl(line.text_range().start);
        let start = m.inline_min_coord.max(0.);
        if let Some(end) = aligned_end {
            return cut_edge(&line, false, start, end, marker.layout.full_width());
        }
        let end = if plaintext {
            marker.width
        } else {
            m.inline_max_coord.min(marker.width)
        };
        let cloned = if !plaintext && m.offset == 0. && self.layout.inline_boxes().len() == 0 {
            cloned_end_padding(tree, &line, marker, rtl)
        } else {
            None
        };
        let padding = cloned.map_or(0., |(_, pad)| pad);
        let content = if rtl {
            start + padding..end
        } else {
            start..end - padding
        };
        let mut cut = self.fit_marker_in_content(tree, line, marker, hyphenated, rtl, content)?;
        if cloned.is_some() && !cut.uses_root_metrics {
            cut.cloned_end = cloned;
            cut.edge += if rtl { -padding } else { padding };
        }
        Some(cut)
    }

    fn fit_marker_in_content(
        &self,
        tree: &NodeTree,
        line: Line<'_, TextBrush>,
        marker: &mut OverflowMarker,
        hyphenated: Option<Box<OverflowMarker>>,
        rtl: bool,
        content: Range<f32>,
    ) -> Option<TextCut> {
        let m = line.metrics();
        let (start, end) = (content.start, content.end);
        let width = marker.layout.full_width();
        // Parley only hangs spaces at the layout base level. In an
        // opposite-direction plaintext paragraph the trailing collapsible
        // space belongs to the inner level, on the other visual edge.
        let mut hanging = m.hanging_advance;
        if rtl != self.layout.is_rtl()
            && hanging == 0.
            && line.break_reason() == parley::BreakReason::Regular
        {
            let range = line.text_range();
            let from = self.text_offset(range.start);
            let text = self.text.get(from..self.text_offset(range.end))?;
            let trimmed = text.trim_end_matches(' ');
            if trimmed.len() != text.len() {
                let boundary = self.shaping_offset(from + trimmed.len());
                hanging = line
                    .runs()
                    .flat_map(|r| r.clusters())
                    .filter(|c| c.text_range().start >= boundary)
                    .map(|c| c.advance())
                    .sum();
            }
        }
        if m.advance - hanging + width > end - start + EPSILON
            && let Some((mut cut, hyphen)) = self.wrap_cut(
                tree,
                &line,
                start,
                end,
                width,
                hyphenated.as_ref().map(|m| m.layout.full_width()),
            )
        {
            if hyphen && let Some(replacement) = hyphenated {
                *marker = *replacement;
            }
            // A tall discarded span may have set the baseline even when some
            // root text remains. Only reuse the marker's strut if the surviving
            // runs are direct root text with the same face and size.
            if !cut.uses_root_metrics
                && let Some(root) = marker.layout.get(0)?.runs().next()
            {
                let mut cursor = 0;
                cut.uses_root_metrics = line.items().all(|item| {
                    let PositionedLayoutItem::GlyphRun(run) = item else {
                        return false;
                    };
                    if cut.visible_glyphs(&run, &mut cursor).is_empty() {
                        return true;
                    }
                    let id = run.style().brush.id;
                    let direct = id == marker.owner
                        || tree.get(id).is_some_and(|node| {
                            node.is_text_node() && node.parent == Some(marker.owner)
                        });
                    direct
                        && run.run().font() == root.font()
                        && run.run().font_size() == root.font_size()
                });
            }
            return Some(cut);
        }
        // The line breaker leaves hanging space in the shaping runs.
        // Place the marker against the last non-hanging cluster even if
        // the balanced line has spare room in its alignment box.
        let left = m.inline_min_coord + m.offset;
        let (start, end) = if rtl {
            (start.max(left + hanging - width), end)
        } else {
            (start, end.min(left + m.advance - hanging + width))
        };
        if let Some(cut) = cut_edge(&line, rtl, start, end, width) {
            return Some(cut);
        }
        // A forced break alone leaves no inline strut beside the marker.
        let range = line.text_range();
        let source = self.text_offset(range.start)..self.text_offset(range.end);
        Some(TextCut {
            edge: m.inline_min_coord + m.offset,
            glyph_index: 0,
            cluster_index: 0,
            cloned_end: None,
            marker_width: width,
            rtl,
            uses_root_metrics: line.break_reason() == parley::BreakReason::Explicit
                && self.text.get(source) == Some("\n"),
        })
    }

    // The block marker replaces whole words at soft wrap opportunities.
    // Inline text-overflow, by contrast, can remove individual clusters.
    fn wrap_cut(
        &self,
        tree: &NodeTree,
        line: &Line<'_, TextBrush>,
        start: f32,
        end: f32,
        width: f32,
        hyphenated_width: Option<f32>,
    ) -> Option<(TextCut, bool)> {
        use apace_stylo_takia::CopyStyleGetters;
        use icu_segmenter::LineSegmenter;
        use icu_segmenter::options::{LineBreakOptions, LineBreakStrictness, LineBreakWordOption};
        use style::values::computed::{LineBreak, WordBreak};

        let rtl = self.paragraph_rtl(line.text_range().start);
        let mut runs = line.runs().collect::<Vec<_>>();
        let mut cut = TextCut {
            edge: line.metrics().inline_min_coord
                + line.metrics().offset
                + if rtl { line.metrics().advance } else { 0. },
            glyph_index: 0,
            cluster_index: 0,
            cloned_end: None,
            marker_width: width.min((end - start).max(0.)),
            uses_root_metrics: false,
            rtl,
        };
        if rtl {
            runs.reverse();
            for cluster in runs.iter().flat_map(|r| r.clusters()) {
                cut.glyph_index += cluster.glyphs().count();
                cut.cluster_index += 1;
            }
        }
        // A line made entirely of boxes has no valid text range.
        // An atomic inline cannot be split. If even the first item
        // would clip the block ellipsis, displace the entire line. Only
        // inline text-overflow gives the first item priority.
        if self.layout.inline_boxes().len() != 0
            && line.items().any(|i| matches!(i, PositionedLayoutItem::InlineBox(b) if b.kind == InlineBoxKind::InFlow))
        {
            if let Some(fit) = cut_edge(line, rtl, start, end, width)
                && fit.marker_width + EPSILON >= width
            {
                return Some((fit, false));
            }
            cut.edge = if rtl { end } else { start };
            cut.uses_root_metrics = true;
            return Some((cut, false));
        }
        let bytes = line.text_range();
        let from = self.text_offset(bytes.start);
        let text = self.text.get(from..self.text_offset(bytes.end))?;
        // Each distinct policy needs the full line as context. Reuse its
        // iterator across spans instead of treating style boundaries as breaks.
        let mut policies = Vec::new();
        // A whole opposite-direction run can stay on the line. Only
        // break where the retained visual runs form a logical prefix.
        // A reordered group still needs the visual fallback below.
        let mixed = runs.iter().any(|r| r.is_rtl() != rtl && r.advance() > 0.);
        if mixed
            && runs
                .windows(2)
                .any(|w| w[0].text_range().end > w[1].text_range().start)
        {
            return None;
        }
        let mut best = TextCut {
            uses_root_metrics: true,
            ..cut
        };
        let mut best_hyphen = false;
        let mut trimmed = cut;
        for (run, cluster) in runs.iter().flat_map(|r| r.clusters().map(move |c| (r, c))) {
            let range = cluster.text_range();
            let a = self.text_offset(range.start).checked_sub(from)?;
            let b = self.text_offset(range.end).checked_sub(from)?;
            let part = text.get(a..b)?;
            let space = !part.is_empty() && part.chars().all(char::is_whitespace);
            let count = cluster.glyphs().count();
            if rtl {
                cut.edge -= cluster.advance();
                cut.glyph_index -= count;
                cut.cluster_index -= 1;
            } else {
                cut.edge += cluster.advance();
                cut.glyph_index += count;
                cut.cluster_index += 1;
            }
            if !space {
                trimmed = cut;
            }
            if (rtl && trimmed.edge < start + width - EPSILON)
                || (!rtl && trimmed.edge > end - width + EPSILON)
            {
                break;
            }
            if b == text.len()
                || b == a
                || (run.is_rtl() != rtl && range.end != run.text_range().end)
            {
                continue;
            }
            let node = tree.get(cluster.style().brush.id)?;
            let style = node
                .primary_styles()
                .or_else(|| tree.get(node.parent?)?.primary_styles())?;
            if !matches!(
                crate::stylo_to_parley::text_wrap_mode(style.clone_text_wrap_mode()),
                parley::style::TextWrapMode::Wrap
            ) {
                continue;
            }
            let inherited = style.get_inherited_text();
            let mut options = LineBreakOptions::default();
            options.strictness = Some(match inherited.line_break {
                LineBreak::Anywhere => LineBreakStrictness::Anywhere,
                LineBreak::Loose => LineBreakStrictness::Loose,
                LineBreak::Normal => LineBreakStrictness::Normal,
                _ => LineBreakStrictness::Strict,
            });
            options.word_option = Some(match inherited.word_break {
                WordBreak::BreakAll => LineBreakWordOption::BreakAll,
                WordBreak::KeepAll => LineBreakWordOption::KeepAll,
                _ => LineBreakWordOption::Normal,
            });
            let index = policies
                .iter()
                .position(|(key, _)| *key == options)
                .unwrap_or_else(|| {
                    // Keep dictionary-based breaks in sync with Parley.
                    #[cfg(feature = "complex-scripts")]
                    let segmenter = LineSegmenter::new_dictionary(options);
                    #[cfg(not(feature = "complex-scripts"))]
                    let segmenter = LineSegmenter::new_for_non_complex_scripts(options);
                    policies.push((options, segmenter.segment_str(text).peekable()));
                    policies.len() - 1
                });
            let breaks = &mut policies[index].1;
            while breaks.peek().is_some_and(|offset| *offset < b) {
                breaks.next();
            }
            if breaks.peek() == Some(&b) {
                let hyphen = part.ends_with('\u{ad}');
                let mut candidate = trimmed;
                if hyphen {
                    if matches!(inherited.hyphens, style::values::computed::Hyphens::None) {
                        continue;
                    }
                    let Some(combined) = hyphenated_width else {
                        continue;
                    };
                    let room = if rtl {
                        trimmed.edge - start
                    } else {
                        end - trimmed.edge
                    };
                    if combined > room + EPSILON {
                        continue;
                    }
                    candidate.marker_width = combined;
                }
                best = candidate;
                best_hyphen = hyphen;
            }
        }
        // If even the first word would displace the marker, use whole
        // typographic units, including preserved spaces, even under nowrap.
        // Unlike text-overflow the block marker takes precedence over the
        // first character when they cannot both fit.
        if best.uses_root_metrics
            && let Some(fit) = cut_edge_where(line, rtl, start, end, width, |cluster| {
                // A newly exposed space under nowrap still collapses at
                // line end. Preserve preformatted spaces and NBSP.
                if !cluster.is_space_or_nbsp()
                    || self
                        .text
                        .as_bytes()
                        .get(self.text_offset(cluster.text_range().start))
                        != Some(&b' ')
                {
                    return true;
                }
                use style::computed_values::white_space_collapse::T as WhiteSpace;
                tree.get(cluster.style().brush.id)
                    .and_then(|node| {
                        node.primary_styles()
                            .or_else(|| tree.get(node.parent?)?.primary_styles())
                    })
                    .is_none_or(|style| {
                        !matches!(
                            style.clone_white_space_collapse(),
                            WhiteSpace::Collapse | WhiteSpace::PreserveBreaks
                        )
                    })
            })
            && fit.marker_width + EPSILON >= width
        {
            best = fit;
        }
        Some((best, best_hyphen))
    }

    /// Return a byte offset in the source text, excluding generated bidi controls.
    /// Selection treats the marker as one selectable unit. Use its *visible*
    /// midpoint even when the marker is wider than the remaining space.
    pub(crate) fn marker_offset(&self, tree: &NodeTree, x: f32, y: f32) -> Option<usize> {
        let overflow = self.overflow_view(tree);
        if overflow.is_none() && self.block_ellipsis.is_none() {
            return None;
        }
        let x = x * self.layout.scale();
        let y = y * self.layout.scale();
        let (index, line) = self
            .layout
            .lines()
            .take(self.visible_lines())
            .enumerate()
            .find(|(index, line)| {
                let m = line.metrics();
                let bottom = self
                    .replacement_line_bounds(*index)
                    .map_or(m.block_max_coord, |b| b.end);
                y >= m.block_min_coord && y < bottom
            })?;
        let cut = self.block_cut(index).or_else(|| overflow?.cut(&line))?;
        if cut.marker_width <= 0.0 || (cut.rtl && x > cut.edge) || (!cut.rtl && x < cut.edge) {
            return None;
        }
        let hidden = cut.elided_range(&line, self)?;
        let bounds = cut.marker_bounds();
        // With an opposite-direction run at the visual end, the lower
        // byte offset may be on the far side of the marker.
        let rtl = parley::Cluster::from_byte_index(&self.layout, hidden.start)?.is_rtl();
        let left_half = x < (bounds.start + bounds.end) * 0.5;
        let offset = if left_half == rtl {
            hidden.end
        } else {
            hidden.start
        };
        Some(self.text_offset(offset))
    }

    pub fn overflow_view(&self, tree: &NodeTree) -> Option<OverflowView<'_>> {
        let marker = self.overflow_marker.as_deref()?;
        let owner = tree.get(marker.owner)?;
        if owner.is_focussed()
            && owner
                .attr(crate::local_name!("contenteditable"))
                .is_some_and(|v| {
                    v.is_empty()
                        || v.eq_ignore_ascii_case("true")
                        || v.eq_ignore_ascii_case("plaintext-only")
                })
        {
            return None;
        }
        let offset = owner.scroll_offset();
        let scroll = if owner.vertical_inline_text(self) {
            offset.y
        } else {
            offset.x
        } as f32
            * self.layout.scale();
        let rtl = self.layout.is_rtl();
        Some(marker.view(rtl, scroll))
    }
}

impl OverflowMarker {
    pub fn view(&self, rtl: bool, scroll: f32) -> OverflowView<'_> {
        OverflowView {
            marker: self,
            scroll,
            rtl,
        }
    }
}

impl OverflowView<'_> {
    pub fn cut(&self, line: &Line<'_, TextBrush>) -> Option<TextCut> {
        let m = line.metrics();
        let left = m.inline_min_coord + m.offset;
        let mut start = self.scroll;
        let mut end = self.scroll + self.marker.width;
        // Floats can make the line narrower than the container.
        // Relative positioning translates a full-width line without
        // moving its scrollport. Only exclusions narrow the clip.
        if m.inline_max_coord - m.inline_min_coord < self.marker.width - EPSILON {
            start = start.max(m.inline_min_coord);
            end = end.min(m.inline_max_coord);
        }
        let overflows = if self.rtl {
            left + m.hanging_advance < start - 0.5
        } else {
            left + m.advance - m.hanging_advance > end + 0.5
        };
        if start >= end || !overflows {
            return None;
        }
        cut_edge(line, self.rtl, start, end, self.marker.layout.full_width())
    }
}
