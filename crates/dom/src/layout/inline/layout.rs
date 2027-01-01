use apace_stylo_takia::{CopyStyleGetters, StyleFlags, WritingModeExt as _};
use apace_traits::node_id::NodeId;
#[cfg(feature = "floats")]
use parley::YieldData;
use parley::{AlignmentOptions, IndentOptions};
use style::values::computed::{BaselineSource, CSSPixelLength, Contain};
use style::values::generics::text::GenericTextIndent;
use style::values::specified::box_::{DisplayInside, DisplayOutside};
use takia::{
    AvailableSpace, AxisStaticPosition, BlockContainerStyle, BlockContext, BlockFormattingContext,
    BoxSizing, CollapsibleMarginSet, CompactLength, CoreStyle as _, Direction, LayoutInput,
    LayoutOutput, LayoutPartialTree as _, MaybeMath as _, MaybeResolve as _, OofCandidate,
    OofCandidates, OofItemStyle, OofPositioningArea, Overflow, Point, RequestedAxis,
    ResolveOrZero as _, RunMode, Size, SizingMode,
};
#[cfg(feature = "floats")]
use takia::{BlockItemStyle as _, Clear, Float, prelude::TakiaMaxContent};

use crate::layout::{LayoutPassState, resolve_calc_value};
use crate::stylo_to_parley;

pub(in crate::layout) fn first_line_style(
    doc: &crate::BaseDocument,
    id: NodeId,
) -> Option<style::servo_arc::Arc<style::properties::ComputedValues>> {
    let nodes = &doc.nodes;
    let root_node = &nodes[id];
    // A block's first line can be supplied by its first in-flow block
    // descendant. Nested styled runs need a separate first-line cascade.

    let mut origin = root_node;
    loop {
        if let Some(first) = origin
            .try_stylo_element_data()
            .and_then(|s| s.get())
            .and_then(|data| {
                data.styles
                    .pseudos
                    .get(&style::selector_parser::PseudoElement::FirstLine)
                    .cloned()
            })
        {
            if origin.id == root_node.id {
                return Some(first);
            }
            // Reuse the matched pseudo rules, not the ancestor's inherited
            // values. Unspecified properties must come from the block that
            // actually supplies the line (including its font and line height).
            let parent = root_node.primary_styles()?;
            let guard = doc.guard.read();
            return Some(doc.stylist.compute_pseudo_element_style_with_inputs(
                style::context::CascadeInputs::new_from_style(&first),
                &style::selector_parser::PseudoElement::FirstLine,
                &style::shared_lock::StylesheetGuards::same(&guard),
                Some(&parent),
                Some(origin),
            ));
        }
        let Some(id) = origin.layout_parent.get() else {
            break;
        };
        // Only in-flow block descendants can supply an ancestor's
        // first line. Embedded inline boxes own independent paragraphs.
        let parent = &nodes[id];
        if parent.flags.is_inline_root()
            || !origin.primary_styles().is_some_and(|s| {
                s.clone_display().outside() == DisplayOutside::Block
                    && !s.clone_float().is_floating()
                    && !s.clone_position().is_absolutely_positioned()
            })
            || !parent.primary_styles().is_some_and(|s| {
                matches!(
                    s.clone_display().inside(),
                    DisplayInside::Flow | DisplayInside::FlowRoot | DisplayInside::TableCell
                )
            })
        {
            break;
        }
        if parent.layout_children.borrow().as_ref().and_then(|ids| {
            ids.iter().copied().find(|&id| {
                let sibling = &nodes[id];
                !sibling.flags.is_top_layer()
                    && !sibling.primary_styles().is_some_and(|s| {
                        s.clone_position().is_absolutely_positioned()
                            || s.clone_float().is_floating()
                    })
            })
        }) != Some(origin.id)
        {
            break;
        }
        origin = parent;
    }

    None
}

// An embedded box or nested styled run must keep the full inline
// layout. Direct text can still receive the first line's fill at paint.
fn plain_first_line(nodes: &crate::NodeTree, id: NodeId) -> bool {
    use crate::local_name;
    let root_node = &nodes[id];
    root_node
        .element_data()
        .is_some_and(|el| el.list_item_data.is_none())
        && root_node.before().is_none()
        && root_node.after().is_none()
        && root_node.children.iter().all(|&id| {
            nodes[id].is_text_node()
                || nodes[id].data.kind() == crate::node::NodeKind::Comment
                || nodes[id]
                    .element_data()
                    .is_some_and(|el| el.name.local == local_name!("br"))
        })
}

/// Find the shortest measure that keeps the same text on the same
/// number of lines. The final pass keeps the original width for alignment.
/// Handle forced breaks separately and preserve float exclusions.
pub(in crate::layout) fn balance_lines(
    layout: &mut parley::Layout<crate::node::TextBrush>,
    width: f32,
    count: usize,
    marker_width: f32,
    mut suffix: Option<(&str, &mut parley::Layout<crate::node::TextBrush>)>,
) -> Option<f32> {
    if !(2..=6).contains(&count)
        || !width.is_finite()
        || width <= 0.
        || layout.inline_boxes().len() != 0
        || layout.lines().take(count).any(|line| {
            let m = line.metrics();
            m.inline_min_coord != 0.
                || (m.inline_max_coord - width).abs() > 0.01
                || line.break_reason() == parley::BreakReason::Explicit
        })
    {
        return None;
    }
    let end = layout.get(count - 1).unwrap().text_range().end;
    let mut high = width;
    let mut low = 0.;
    for _ in 0..12 {
        if high - low < 0.1 {
            break;
        }
        let mid = (low + high) * 0.5;
        // Only probe the visible prefix. A clamped paragraph can have
        // arbitrarily many more lines after it.
        // Words moved off ::first-line lose its spacing and font. Choose
        // the break in the styled run, then measure the remainder with
        // the paragraph style, without reshaping at every trial width.
        let (candidate, first) = if let Some((text, plain)) = suffix.as_mut() {
            let mut probe = layout.break_lines();
            probe.state_mut().set_layout_max_advance(mid);
            probe.state_mut().set_line_max_advance(mid);
            probe.break_next();
            probe.finish();
            let line = layout.get(0)?;
            if line.break_reason() == parley::BreakReason::Emergency {
                low = mid;
                continue;
            }
            let chars = text[..line.text_range().end].chars().count() as u32;
            (&mut **plain, Some(chars))
        } else {
            (&mut *layout, None)
        };
        let mut probe = candidate.break_lines();
        probe.state_mut().set_layout_max_advance(mid);
        if let Some(chars) = first {
            probe.state_mut().set_line_max_advance(mid);
            probe.break_next_with_length(chars);
        }
        for _ in usize::from(first.is_some())..count {
            probe.state_mut().set_line_max_advance(mid);
            if probe.break_next().is_none() {
                break;
            }
        }
        probe.finish();
        if !candidate
            .lines()
            .any(|l| l.break_reason() == parley::BreakReason::Emergency)
            && candidate.get(count - 1).is_some_and(|l| {
                // Balance only the retained text. The final line must
                // leave room for its marker in the same candidate width.
                let m = l.metrics();
                l.text_range().end >= end
                    && (marker_width == 0.
                        || m.advance - m.hanging_advance + marker_width <= mid + 0.01)
            })
        {
            high = mid;
        } else {
            low = mid;
        }
    }
    break_with_measure(layout, width, high, count, None);
    Some(high)
}

// Balance the fraction of each line left available by floats. Reuse the
// original exclusions only while their geometry and source order stay valid.
#[cfg(feature = "floats")]
fn balance_around_floats(
    layout: &mut parley::Layout<crate::node::TextBrush>,
    width: f32,
    float_top: impl Fn(u64) -> f32,
) {
    use parley::{BreakReason, YieldData};
    if !(2..=6).contains(&layout.len())
        || !width.is_finite()
        || layout
            .inline_boxes()
            .any(|b| b.kind != parley::InlineBoxKind::CustomOutOfFlow)
        || layout.lines().any(|l| {
            let m = l.metrics();
            let available = m.inline_max_coord - m.inline_min_coord;
            available <= 0. || available > width || l.break_reason() == BreakReason::Explicit
        })
    {
        return;
    }
    // Keep the original lines intact in case every narrower break would
    // change a line height or put a float above its anchor.
    let mut trial = layout.clone();
    let mut probe = trial.break_lines();
    probe.state_mut().set_layout_max_advance(width);
    let start = probe.state().clone();
    let mut fits = |reduction: f32| {
        probe.revert_to(start.clone());
        for (i, line) in layout.lines().enumerate() {
            let m = line.metrics();
            let available = m.inline_max_coord - m.inline_min_coord;
            let state = probe.state_mut();
            state.set_line_x(m.inline_min_coord);
            state.set_line_y(m.block_min_coord as f64);
            // Blend equal unused space and equal fill ratios so that
            // lines squeezed by multiple floats can still carry text.
            let measure = available - reduction * (width + available) * 0.5;
            if measure <= 0. {
                return false;
            }
            state.set_line_max_advance(measure);
            loop {
                match probe.break_next() {
                    Some(YieldData::InlineBoxBreak(b)) => {
                        if float_top(b.inline_box_id) + 0.01 < m.block_min_coord {
                            return false;
                        }
                        probe.state_mut().append_inline_box_to_line(
                            b.advance,
                            f32::NEG_INFINITY,
                            f32::NEG_INFINITY,
                        );
                    }
                    Some(YieldData::LineBreak(data)) => {
                        if data.reason == BreakReason::Emergency
                            || (data.reason == BreakReason::None) != (i + 1 == layout.len())
                            || data.metrics.advance - data.metrics.hanging_advance
                                > available + 0.01
                            || (data.metrics.block_max_coord - m.block_max_coord).abs() > 0.01
                        {
                            return false;
                        }
                        probe.set_prior_line_width(available);
                        break;
                    }
                    _ => return false,
                }
            }
        }
        true
    };
    let (mut low, mut high) = (0., 1.);
    for _ in 0..12 {
        let mid = (low + high) * 0.5;
        if fits(mid) {
            low = mid;
        } else {
            high = mid;
        }
    }
    if low > 0. && fits(low) {
        probe.finish();
        *layout = trial;
    }
}

// A forced break ends a balancing group. Probe from a saved breaker
// state so later paragraphs never need to reflow their predecessors.
fn balance_paragraphs(
    layout: &mut parley::Layout<crate::node::TextBrush>,
    width: f32,
) -> Option<Vec<f32>> {
    if !width.is_finite() || width <= 0. || layout.inline_boxes().len() != 0 {
        return None;
    }
    let mut ends = Vec::new();
    for (index, line) in layout.lines().enumerate() {
        let m = line.metrics();
        if m.inline_min_coord != 0. || (m.inline_max_coord - width).abs() > 0.01 {
            return None;
        }
        if line.break_reason() == parley::BreakReason::Explicit {
            ends.push(index + 1);
        }
    }
    if ends.is_empty() {
        return None;
    }
    let count = layout.len();
    let mut measures = Vec::with_capacity(count);
    let mut breaker = layout.break_lines();
    breaker.state_mut().set_layout_max_advance(width);
    for end in ends.into_iter().chain([count]) {
        let lines = end - measures.len();
        let mut high = width;
        if (2..=6).contains(&lines) {
            let start = breaker.state().clone();
            let mut low = 0.;
            for _ in 0..12 {
                if high - low < 0.1 {
                    break;
                }
                let mid = (low + high) * 0.5;
                let fits = (1..=lines).all(|i| {
                    breaker.state_mut().set_line_max_advance(mid);
                    let Some(parley::YieldData::LineBreak(data)) = breaker.break_next() else {
                        return false;
                    };
                    use parley::BreakReason;
                    match data.reason {
                        BreakReason::Emergency => false,
                        BreakReason::Regular => i < lines,
                        BreakReason::Explicit | BreakReason::None => i == lines,
                    }
                });
                breaker.revert_to(start.clone());
                if fits {
                    high = mid;
                } else {
                    low = mid;
                }
            }
        }
        for _ in 0..lines {
            breaker.state_mut().set_line_max_advance(high);
            breaker.break_next();
            breaker.set_prior_line_width(width);
            measures.push(high);
        }
    }
    breaker.finish();
    Some(measures)
}

fn break_with_measure(
    layout: &mut parley::Layout<crate::node::TextBrush>,
    width: f32,
    high: f32,
    count: usize,
    first_chars: Option<u32>,
) {
    let mut breaker = layout.break_lines();
    breaker.state_mut().set_layout_max_advance(width);
    breaker.state_mut().set_line_max_advance(high);
    let mut index = 0;
    if let Some(chars) = first_chars {
        breaker.break_next_with_length(chars);
        breaker.set_prior_line_width(width);
        index = 1;
    }
    while breaker.break_next().is_some() {
        breaker.set_prior_line_width(width);
        index += 1;
        breaker
            .state_mut()
            .set_line_max_advance(if index < count { high } else { width });
    }
    breaker.finish();
}

// A visual cut through a reordered run retains its logical suffix. Let
// Parley choose a soft break before reordering the shortened final line.
fn rebreak_opposite_line(
    inline: &mut crate::node::TextLayout,
    index: usize,
    width: f32,
    marker: f32,
    tree: &crate::NodeTree,
) -> Option<usize> {
    let layout = &inline.layout;
    let line = layout.get(index)?;
    let m = line.metrics();
    if !width.is_finite()
        || marker >= width
        || layout.inline_boxes().len() != 0
        || m.advance - m.hanging_advance + marker <= width
        || !line
            .runs()
            .any(|r| r.is_rtl() != layout.is_rtl() && r.advance() > 0.)
    {
        return None;
    }
    let original = line.text_range();
    let mut trial = layout.clone();
    let mut breaker = trial.break_lines();
    breaker.state_mut().set_layout_max_advance(width);
    breaker.state_mut().set_line_max_advance(width);
    for _ in 0..index {
        breaker.break_next()?;
    }
    breaker.state_mut().set_line_max_advance(width - marker);
    let parley::YieldData::LineBreak(data) = breaker.break_next()? else {
        return None;
    };
    if data.reason != parley::BreakReason::Regular
        || data.metrics.advance - data.metrics.hanging_advance + marker > width + 0.01
    {
        return None;
    }
    breaker.finish();
    let range = trial.get(index)?.text_range();
    if range.start != original.start || range.end >= original.end {
        return None;
    }
    // A collapsible space at an opposite-direction break can otherwise
    // appear at the visual start of the line. Move it to the hidden tail.
    let from = inline.text_offset(range.start);
    let to = inline.text_offset(range.end);
    let source = inline.text.get(from..to)?;
    if source.ends_with(' ') {
        use style::computed_values::white_space_collapse::T as WhiteSpace;
        let space = parley::Cluster::from_byte_index(layout, inline.shaping_offset(to - 1))?;
        let node = tree.get(space.style().brush.id)?;
        let style = node
            .primary_styles()
            .or_else(|| tree.get(node.parent?)?.primary_styles())?;
        if !matches!(
            style.clone_white_space_collapse(),
            WhiteSpace::Collapse | WhiteSpace::PreserveBreaks
        ) {
            return None;
        }
    }
    let kept = source.trim_end_matches(' ');
    if kept.is_empty() {
        return None;
    }
    let end = if kept.len() == source.len() {
        range.end
    } else {
        inline.shaping_offset(from + kept.len())
    };
    let controls = inline.bidi_controls.partition_point(|&(_, p)| p < end)
        - inline
            .bidi_controls
            .partition_point(|&(_, p)| p < range.start);
    let chars = (kept.chars().count() + controls).try_into().ok()?;
    let mut breaker = trial.break_lines();
    breaker.state_mut().set_layout_max_advance(width);
    breaker.state_mut().set_line_max_advance(width);
    for _ in 0..index {
        breaker.break_next()?;
    }
    breaker.break_next_with_length(chars)?;
    breaker.set_prior_line_width(width);
    while breaker.break_next().is_some() {}
    breaker.finish();
    trial.align(parley::Alignment::Start, AlignmentOptions::default());
    let new = trial.get(index)?;
    if new.text_range() != (original.start..end)
        || (new.metrics().block_max_coord - m.block_max_coord).abs() > 0.01
    {
        return None;
    }
    inline.layout = trial;
    Some(original.end)
}

/// Keep all source clusters and original breaks. Adjust only the retained
/// line's alignment width by the change in advance from inserting the marker
/// and removing any elided text. This keeps selection and hit testing aligned.
fn align_block_marker(
    layout: &mut parley::Layout<crate::node::TextBrush>,
    index: usize,
    width: f32,
    alignment: parley::layout::Alignment,
    delta: f32,
    first_chars: Option<u32>,
) -> Option<f32> {
    use parley::layout::Alignment;
    let line = layout.get(index)?;
    let m = line.metrics();
    let natural = m.advance - m.hanging_advance;
    let measure = width - delta;
    let mut breaker = layout.break_lines();
    breaker.state_mut().set_layout_max_advance(width);
    breaker.state_mut().set_line_max_advance(width);
    let mut i = 0;
    if let Some(chars) = first_chars {
        breaker.break_next_with_length(chars);
        breaker.set_prior_line_width(if index == 0 { measure } else { width });
        i = 1;
    }
    while breaker.break_next().is_some() {
        if i == index {
            breaker.set_prior_line_width(measure);
        }
        i += 1;
    }
    breaker.finish();
    layout.align(
        alignment,
        AlignmentOptions {
            align_when_overflowing: false,
            last_line_alignment: None,
        },
    );
    Some(if alignment == Alignment::Center {
        layout.get(index)?.metrics().offset + natural + delta
    } else {
        width
    })
}

/// Subtract a child's margins from the definite axes of the available space it is laid out in.
/// Takia's convention is that the parent subtracts a child's margins from the available space
/// before passing it to the child, and that the child does not subtract them again.
fn subtract_margins(mut child_inputs: LayoutInput, margin: takia::Rect<f32>) -> LayoutInput {
    child_inputs.available_space = child_inputs
        .available_space
        .maybe_sub(margin.sum_axes())
        .maybe_max(Size::ZERO);
    child_inputs
}

// A leading inline's start padding occupies space before the first glyph.
// Use Parley's first-line inset so intrinsic sizes, line breaks, hit testing
// and scrollable overflow all see the same advance without inserting text.
fn leading_inline_padding(
    nodes: &crate::NodeTree,
    root: NodeId,
    direction: Direction,
    width: f32,
) -> f32 {
    use crate::layout::replaced::is_inline_box_element;

    let mut node = &nodes[root];
    // An inside marker is inserted before the DOM children. A paragraph
    // inset would shift the marker itself, not the span that follows it.
    if node
        .element_data()
        .and_then(|el| el.list_item_data.as_deref())
        .is_some_and(|item| matches!(item.position, crate::node::ListItemLayoutPosition::Inside))
    {
        return 0.;
    }
    let mut start = 0.;
    while node.before().is_none() {
        let Some(&id) = node.children.first() else {
            break;
        };
        node = &nodes[id];
        let Some(el) = node.element_data() else { break };
        let Some(style) = node.primary_styles() else {
            break;
        };
        let display = style.clone_display();
        if display.outside() != DisplayOutside::Inline
            || display.inside() != DisplayInside::Flow
            || is_inline_box_element(&el.name.local)
            || node.children.is_empty()
        {
            break;
        }
        #[cfg(feature = "writing-mode")]
        let inline = node.layout_style_in(nodes[root].writing_mode());
        #[cfg(not(feature = "writing-mode"))]
        let inline = node.layout_style();
        let rtl = inline.direction().is_rtl();
        if rtl != direction.is_rtl() {
            break;
        }
        let padding = inline
            .padding()
            .resolve_or_zero(Some(width), resolve_calc_value);
        start += if rtl { padding.right } else { padding.left };
    }
    start
}

// A relative inline surrounding all the text can move the entire line
// without changing its measure. Mixed runs need per-fragment offsets.
fn relative_line_offset(nodes: &crate::NodeTree, id: NodeId, width: f32, rtl: bool) -> f32 {
    let root = &nodes[id];
    // Collapsed whitespace and absolutely positioned block siblings
    // contribute no runs to the line. Their static block origin is independent
    // of the relative offset of the one in-flow span.
    let mut children = root.children.iter().map(|&id| &nodes[id]).filter(|node| {
        !(node.is_collapsible_whitespace_node()
            || node.primary_styles().is_some_and(|s| {
                s.clone_position().is_absolutely_positioned()
                    && s.get_box().original_display.outside() == DisplayOutside::Block
            }))
    });
    let Some(span) = children.next() else {
        return 0.;
    };
    if !span.is_non_atomic_inline()
        || children.next().is_some()
        || root.before().is_some()
        || root.after().is_some()
        || root
            .element_data()
            .is_some_and(|e| e.list_item_data.is_some())
    {
        return 0.;
    }
    #[cfg(feature = "writing-mode")]
    let style = span.layout_style_in(root.writing_mode());
    #[cfg(not(feature = "writing-mode"))]
    let style = span.layout_style();
    if style.position() != takia::Position::Relative {
        return 0.;
    }
    let inset = style.inset();
    let left = inset.left.maybe_resolve(width, resolve_calc_value);
    let right = inset
        .right
        .maybe_resolve(width, resolve_calc_value)
        .map(|v| -v);
    if rtl { right.or(left) } else { left.or(right) }.unwrap_or(0.)
}

/// Layout inputs for an atomic inline box, with any sizing keyword on its `width` style
/// (`min-content`, `max-content`, `fit-content`, `fit-content(...)`, `stretch`) resolved
/// into the available space or known width the box is measured with.
fn inline_box_inputs(
    width_style: takia::Dimension,
    margin: takia::Rect<f32>,
    child_inputs: LayoutInput,
) -> LayoutInput {
    let mut inputs = subtract_margins(child_inputs, margin);
    let stretch_width = inputs.available_space.width.into_option();
    let percent_basis = child_inputs.parent_size.width;

    match width_style.tag() {
        CompactLength::MIN_CONTENT_TAG => inputs.available_space.width = AvailableSpace::MinContent,
        CompactLength::MAX_CONTENT_TAG => inputs.available_space.width = AvailableSpace::MaxContent,
        CompactLength::FIT_CONTENT_PX_TAG => {
            inputs.available_space.width = AvailableSpace::Definite(width_style.value())
        }
        CompactLength::FIT_CONTENT_PERCENT_TAG => {
            if let Some(basis) = percent_basis {
                inputs.available_space.width =
                    AvailableSpace::Definite(basis * width_style.value());
            }
        }
        CompactLength::FIT_CONTENT_KEYWORD_TAG => {
            if let Some(width) = stretch_width {
                inputs.available_space.width = AvailableSpace::Definite(width);
            }
        }
        _ if width_style.is_fit_content_calc() => {
            if let Some(basis) = percent_basis {
                inputs.available_space.width =
                    AvailableSpace::Definite(resolve_calc_value(width_style.calc_value(), basis));
            }
        }
        CompactLength::STRETCH_TAG => {
            if let Some(width) = stretch_width {
                inputs.known_dimensions.width = Some(width);
                inputs.available_space.width = AvailableSpace::Definite(width);
            }
        }
        _ => {}
    }
    inputs
}

impl LayoutPassState<'_> {
    // Reuse the collapsed input: this path only handles plain paragraphs.
    fn shape_first_line(
        &mut self,
        node_id: NodeId,
        inline: &mut crate::node::TextLayout,
        end: usize,
    ) {
        let Some(root) = self.doc.nodes[node_id].primary_styles() else {
            return;
        };
        let mut root = stylo_to_parley::style(node_id, &root);
        // The text has been collapsed already. Break-spaces still
        // affects wrapping and the advance of trailing spaces.
        if root.white_space_collapse != parley::WhiteSpaceCollapse::BreakSpaces {
            root.white_space_collapse = parley::WhiteSpaceCollapse::Preserve;
        }
        let mut fonts = self.doc.font_ctx.lock().unwrap();
        let mut builder =
            self.doc
                .layout_ctx
                .tree_builder(&mut fonts, self.viewport.scale(), true, &root);
        builder.set_base_direction(if inline.layout.is_rtl() {
            parley::BaseDirection::Rtl
        } else {
            parley::BaseDirection::Ltr
        });
        if let Some(first) = &inline.first_line_style {
            let mut first = stylo_to_parley::style(node_id, first);
            first.white_space_collapse = root.white_space_collapse;
            builder.push_style_span(first);
            builder.push_text(&inline.text[..end]);
            builder.pop_style_span();
        }
        // A plain first-line reshape can only contain controls inserted
        // at plaintext paragraph boundaries. Replay them at their original
        // byte positions so subsequent run ranges still map to DOM text.
        let mut cursor = end;
        for &(offset, _) in &inline.bidi_controls {
            builder.push_text(&inline.text[cursor..offset]);
            builder.push_text("\u{2068}");
            cursor = offset;
        }
        builder.push_text(&inline.text[cursor..]);
        builder.build_into(&mut inline.layout);
    }

    pub(crate) fn compute_inline_layout(
        &mut self,
        node_id: NodeId,
        inputs: takia::tree::LayoutInput,
        block_ctx: Option<&mut BlockContext<'_>>,
    ) -> takia::LayoutOutput {
        let LayoutInput {
            known_dimensions,
            parent_size,
            run_mode,
            ..
        } = inputs;
        let mut style = self.nodes[node_id].layout_style();
        style.set_percent_basis(self.orthogonal_percent_basis_of(node_id));

        // Pull these out earlier to avoid borrowing issues
        let is_scroll_container =
            style.overflow().x.is_scroll_container() || style.overflow().y.is_scroll_container();
        let padding = style
            .padding()
            .resolve_or_zero(parent_size.width, resolve_calc_value);
        let border = style
            .border()
            .resolve_or_zero(parent_size.width, resolve_calc_value);
        let padding_border_size = (padding + border).sum_axes();
        let box_sizing_adjustment = if style.box_sizing() == BoxSizing::ContentBox {
            padding_border_size
        } else {
            Size::ZERO
        };

        // Resolve node's preferred/min/max sizes (width/heights) against the available space
        // (percentages resolve to pixel values) For ContentSize mode, we pretend that the node has
        // no size styles as these should be ignored.
        let (clamped_style_size, min_size, max_size, _aspect_ratio) = match inputs.sizing_mode {
            SizingMode::ContentSize => {
                let node_size = known_dimensions;
                let node_min_size = Size::NONE;
                let node_max_size = Size::NONE;
                (node_size, node_min_size, node_max_size, None)
            }
            SizingMode::InherentSize => {
                let aspect_ratio = style.aspect_ratio();
                let style_size = style
                    .size()
                    .maybe_resolve(parent_size, resolve_calc_value)
                    .maybe_apply_aspect_ratio(aspect_ratio)
                    .maybe_add(box_sizing_adjustment);
                let style_min_size = style
                    .min_size()
                    .maybe_resolve(parent_size, resolve_calc_value)
                    .maybe_apply_aspect_ratio(aspect_ratio)
                    .maybe_add(box_sizing_adjustment);
                let style_max_size = style
                    .max_size()
                    .maybe_resolve(parent_size, resolve_calc_value)
                    .maybe_add(box_sizing_adjustment);

                let node_size =
                    known_dimensions.or(style_size.maybe_clamp(style_min_size, style_max_size));
                (node_size, style_min_size, style_max_size, aspect_ratio)
            }
        };

        // If both min and max in a given axis are set and max <= min then this determines the size
        // in that axis
        let min_max_definite_size = min_size.zip_map(max_size, |min, max| match (min, max) {
            (Some(min), Some(max)) if max <= min => Some(min),
            _ => None,
        });

        let styled_based_known_dimensions = known_dimensions
            .or(min_max_definite_size)
            .or(clamped_style_size)
            .maybe_max(padding_border_size);

        // Short-circuit layout if the container's size is fully determined by the container's size
        // and the run mode is ComputeSize (and thus the container's size is all that we're
        // interested in)
        if run_mode == RunMode::ComputeSize {
            if let Size {
                width: Some(width),
                height: Some(height),
            } = styled_based_known_dimensions
            {
                return LayoutOutput::from_outer_size(Size { width, height });
            }
        }

        drop(style);

        // Unwrap the block formatting context if one was passed, or else create a new one
        match block_ctx {
            Some(inherited_bfc) if !is_scroll_container => self.compute_inline_layout_inner(
                node_id,
                LayoutInput {
                    known_dimensions: styled_based_known_dimensions,
                    ..inputs
                },
                inherited_bfc,
            ),
            _ => {
                let mut root_bfc = BlockFormattingContext::new();
                let mut root_ctx = root_bfc.root_block_context();
                self.compute_inline_layout_inner(
                    node_id,
                    LayoutInput {
                        known_dimensions: styled_based_known_dimensions,
                        ..inputs
                    },
                    &mut root_ctx,
                )
            }
        }
    }

    /// The out-of-flow positions for which an inline span between the inline box `box_id` and its
    /// inline root `root_id` is a containing block (as `SPAN_*_CB` flags)
    /// Also return the nearest span claiming this specific box, so clamping
    /// can distinguish a hidden containing block from a hidden static position.
    fn inline_span_cb(
        &self,
        root_id: NodeId,
        box_id: NodeId,
        position: takia::Position,
    ) -> (StyleFlags, Option<NodeId>) {
        let mut nearest = None;
        let root = &self.nodes[root_id];
        // The spans of an anonymous inline root are descendants of its parent
        let root_parent = root.is_anonymous().then_some(root.parent).flatten();

        let mut flags = StyleFlags::empty();
        let mut current = self.nodes[box_id].parent;
        while let Some(id) = current {
            if id == root_id || Some(id) == root_parent {
                return (flags, nearest);
            }
            let ancestor = &self.nodes[id];
            if let Some(style) = ancestor.primary_styles() {
                let display = style.clone_display();
                if display.outside() == DisplayOutside::Inline
                    && display.inside() == DisplayInside::Flow
                {
                    let claims = apace_stylo_takia::convert::inline_containing_block_claims(&style);
                    if nearest.is_none()
                        && match position {
                            takia::Position::Absolute => claims.absolute,
                            takia::Position::Fixed => claims.fixed,
                            _ => false,
                        }
                    {
                        nearest = Some(id);
                    }
                    if claims.absolute {
                        flags |= StyleFlags::SPAN_ABSOLUTE_CB;
                    }
                    if claims.fixed {
                        flags |= StyleFlags::SPAN_FIXED_CB;
                    }
                }
            }
            current = ancestor.parent;
        }
        (StyleFlags::empty(), None)
    }

    // Collect once, and only when an out-of-flow box has a potential
    // containing block beyond the clamp point. A span can start on the
    // last line and still have all its glyphs replaced by the ellipsis.
    fn retained_spans(
        &self,
        root: NodeId,
        text: &crate::node::TextLayout,
    ) -> std::collections::HashSet<NodeId> {
        use parley::PositionedLayoutItem;
        let mut spans = std::collections::HashSet::new();
        let root_parent = self.nodes[root].parent;
        for (index, line) in text.layout.lines().take(text.visible_lines()).enumerate() {
            let mut cursor = 0;
            let cut = text.block_cut(index);
            for item in line.items() {
                let id = match item {
                    PositionedLayoutItem::GlyphRun(run) => {
                        if cut.is_some_and(|cut| cut.visible_glyphs(&run, &mut cursor).is_empty()) {
                            continue;
                        }
                        run.style().brush.id
                    }
                    PositionedLayoutItem::InlineBox(ibox) => NodeId::from_u64(ibox.id),
                };
                let mut current = Some(id);
                while let Some(id) = current {
                    if id == root || Some(id) == root_parent || !spans.insert(id) {
                        break;
                    }
                    current = self.nodes[id].parent;
                }
            }
        }
        spans
    }

    fn compute_inline_layout_inner(
        &mut self,
        node_id: NodeId,
        inputs: takia::tree::LayoutInput,
        block_ctx: &mut BlockContext<'_>,
    ) -> takia::LayoutOutput {
        let scale = self.viewport.scale();
        let LayoutInput {
            known_dimensions,
            parent_size,
            available_space,
            sizing_mode,
            ..
        } = inputs;

        // Take inline layout to satisfy borrow checker
        let mut inline_layout = self.nodes[node_id]
            .data
            .downcast_element_mut()
            .unwrap()
            .take_inline_layout()
            .unwrap();

        let mut style = self.nodes[node_id].layout_style();
        style.set_percent_basis(self.orthogonal_percent_basis_of(node_id));

        // Note: both horizontal and vertical percentage padding/borders are resolved against the
        // container's inline size (i.e. width). This is not a bug, but is how CSS is specified (see: https://developer.mozilla.org/en-US/docs/Web/CSS/padding#values)
        let padding = style
            .padding()
            .resolve_or_zero(parent_size.width, resolve_calc_value);
        let border = style
            .border()
            .resolve_or_zero(parent_size.width, resolve_calc_value);
        let container_pb = padding + border;
        let pb_sum = container_pb.sum_axes();
        let box_sizing_adjustment = if style.box_sizing() == BoxSizing::ContentBox {
            pb_sum
        } else {
            Size::ZERO
        };

        // Scrollbar gutters are reserved when the `overflow` property is set to `Overflow::Scroll`.
        // However, the axis are switched (transposed) because a node that scrolls vertically needs
        // *horizontal* space to be reserved for a scrollbar
        let scrollbar_gutter = style.overflow().transpose().map(|overflow| match overflow {
            Overflow::Scroll => style.scrollbar_width(),
            _ => 0.0,
        });
        // TODO: make side configurable based on the `direction` property
        let mut content_box_inset = container_pb;
        content_box_inset.right += scrollbar_gutter.x;
        content_box_inset.bottom += scrollbar_gutter.y;

        let has_styles_preventing_being_collapsed_through = !style.is_block()
            || style.overflow().x.is_scroll_container()
            || style.overflow().y.is_scroll_container()
            || style.position().is_out_of_flow()
            || padding.top > 0.0
            || padding.bottom > 0.0
            || border.top > 0.0
            || border.bottom > 0.0;
        // || matches!(node_size.height, Some(h) if h > 0.0)
        // || matches!(node_min_size.height, Some(h) if h > 0.0)
        // || !inline_layout.text.is_empty();
        // || inline_layout.layout.inline_boxes().len() > 0;

        // Resolve node's preferred/min/max sizes (width/heights) against the available space
        // (percentages resolve to pixel values) For ContentSize mode, we pretend that the node has
        // no size styles as these should be ignored.
        let (node_size, node_min_size, node_max_size, aspect_ratio) = match sizing_mode {
            SizingMode::ContentSize => {
                let node_size = known_dimensions;
                let node_min_size = Size::NONE;
                let node_max_size = Size::NONE;
                (node_size, node_min_size, node_max_size, None)
            }
            SizingMode::InherentSize => {
                let aspect_ratio = style.aspect_ratio();
                let style_size = style
                    .size()
                    .maybe_resolve(parent_size, resolve_calc_value)
                    .maybe_apply_aspect_ratio(aspect_ratio)
                    .maybe_add(box_sizing_adjustment);
                let style_min_size = style
                    .min_size()
                    .maybe_resolve(parent_size, resolve_calc_value)
                    .maybe_apply_aspect_ratio(aspect_ratio)
                    .maybe_add(box_sizing_adjustment);
                let style_max_size = style
                    .max_size()
                    .maybe_resolve(parent_size, resolve_calc_value)
                    .maybe_add(box_sizing_adjustment);

                let node_size =
                    known_dimensions.or(style_size.maybe_clamp(style_min_size, style_max_size));
                (node_size, style_min_size, style_max_size, aspect_ratio)
            }
        };

        let container_direction = style.direction();
        let suppresses_baseline = style.contain().suppresses_baseline();
        let overflow = style.overflow();
        let is_scroll_container =
            overflow.x.is_scroll_container() || overflow.y.is_scroll_container();
        drop(style);

        // Short circuit if inline context contains no text or inline boxes
        if !has_styles_preventing_being_collapsed_through
            && inline_layout.text.is_empty()
            && inline_layout.layout.inline_boxes().len() == 0
        {
            inline_layout.overflow_marker = None;
            inline_layout.clamped_lines = None;
            inline_layout.block_ellipsis = None;
            // Put layout back
            self.nodes[node_id]
                .data
                .downcast_element_mut()
                .unwrap()
                .inline_layout_data = Some(inline_layout);
            return LayoutOutput::from_outer_size(
                Size::ZERO.maybe_max(container_pb.sum_axes().map(Some)),
            );
        }

        // Compute available space
        let available_space = Size {
            width: known_dimensions
                .width
                .map(AvailableSpace::from)
                .unwrap_or(available_space.width)
                .maybe_set(known_dimensions.width)
                .maybe_set(node_size.width)
                .map_definite_value(|size| {
                    (size.maybe_clamp(node_min_size.width, node_max_size.width)
                        - content_box_inset.horizontal_axis_sum())
                    .max(0.0)
                }),
            height: known_dimensions
                .height
                .map(AvailableSpace::from)
                .unwrap_or(available_space.height)
                .maybe_set(known_dimensions.height)
                .maybe_set(node_size.height)
                .map_definite_value(|size| {
                    (size.maybe_clamp(node_min_size.height, node_max_size.height)
                        - content_box_inset.vertical_axis_sum())
                    .max(0.0)
                }),
        };

        // Compute size of inline boxes
        let child_inputs = takia::tree::LayoutInput {
            known_dimensions: Size::NONE,
            available_space,
            sizing_mode: SizingMode::InherentSize,
            parent_size: Size {
                width: available_space.width.into_option(),
                // Anonymous blocks do not establish the containing block for percentages.
                height: if self.nodes[node_id].is_anonymous() {
                    parent_size.height
                } else {
                    available_space.height.into_option()
                },
            },
            // Atomic inlines (e.g. inline-block) establish independent formatting
            // contexts: their margins never collapse with their children's margins.
            vertical_margins_are_collapsible: takia::Line::FALSE,
            ..inputs
        };
        #[cfg(feature = "floats")]
        let float_child_inputs = takia::tree::LayoutInput {
            available_space: Size::MAX_CONTENT,
            ..child_inputs
        };

        let container_is_lr = self.nodes[node_id].primary_styles().is_some_and(|s| {
            s.writing_mode.is_vertical_lr() && !s.writing_mode.line_left_is_bottom()
        });
        let mut under_ruby = std::collections::HashMap::new();
        // Update inline boxes
        for ibox in inline_layout.layout.inline_boxes_mut() {
            let style = self.child_layout_style(&self.nodes[NodeId::from_u64(ibox.id)]);
            let margin = style
                .margin()
                .resolve_or_zero(inputs.parent_size, resolve_calc_value);

            #[cfg(feature = "floats")]
            let is_floated = style.float().is_floated();
            #[cfg(not(feature = "floats"))]
            let is_floated = false;

            let is_out_of_flow = style.position().is_out_of_flow();
            // `baseline-source: auto` selects the last baseline for inline-blocks and the first
            // for other atomic inlines. A block-axis scroll-container inline-block (except buttons)
            // instead uses its bottom margin edge, but only with `auto` (css-align-3 §9.1).
            // `overflow: clip` is not a scroll container. Exported scroll-container baselines
            // are clamped to the border box.
            // A layout-contained box is treated as having no baseline (css-contain-1 §3.3).
            let overflow = style.overflow();
            let box_style = style.style.get_box();
            let is_flow = matches!(
                style.effective_display().inside(),
                DisplayInside::Flow | DisplayInside::FlowRoot
            );
            let baseline_source = box_style.slow_clone_baseline_source();
            let uses_last_baseline = !self.nodes[NodeId::from_u64(ibox.id)]
                .flags
                .contains(crate::node::NodeFlags::SIMPLE_RUBY)
                && match baseline_source {
                    BaselineSource::Auto => is_flow,
                    BaselineSource::First => false,
                    BaselineSource::Last => true,
                };
            let is_scroll_container = !matches!(overflow.y, Overflow::Visible | Overflow::Clip);
            let is_block_axis_scroll_container = is_flow
                && is_scroll_container
                && !style
                    .flags
                    .intersects(StyleFlags::IS_BUTTON | StyleFlags::IS_BUTTON_INPUT);
            let contain_layout = box_style.slow_clone_contain().contains(Contain::LAYOUT);
            let exports_baseline = !(contain_layout
                || baseline_source == BaselineSource::Auto && is_block_axis_scroll_container);
            let child = &self.nodes[NodeId::from_u64(ibox.id)];
            let textarea = child
                .element_data()
                .is_some_and(|e| e.name.local == crate::local_name!("textarea"));
            let central = inline_layout.central_offset.filter(|_| {
                style.style.get_box().get_alignment_baseline()
                    == &style::values::computed::AlignmentBaseline::Baseline
                    && child.element_data().is_some_and(|e| {
                        textarea || !crate::layout::replaced::is_inline_box_element(&e.name.local)
                    })
            });
            let box_inputs = inline_box_inputs(style.size().width, margin, child_inputs);
            drop(style);

            if is_out_of_flow || is_floated {
                ibox.width = 0.0;
                ibox.height = 0.0;
                ibox.baseline = None;
            } else {
                let output = self.compute_child_layout(takia::NodeId::from(ibox.id), box_inputs);
                if padding.bottom > 0. {
                    use style::values::computed::font::LineHeight;
                    use style::values::specified::text::RubyPosition;
                    let node = &self.nodes[NodeId::from_u64(ibox.id)];
                    if node.flags.contains(crate::node::NodeFlags::SIMPLE_RUBY)
                        && let Some(style) = node.primary_styles()
                        && matches!(
                            style.get_inherited_text().ruby_position,
                            RubyPosition::Under | RubyPosition::AlternateUnder
                        )
                    {
                        let font = style.slow_clone_font_size().used_size().px();
                        let base = match style.clone_line_height() {
                            LineHeight::Normal => font * 1.2,
                            LineHeight::Number(n) => font * n.0,
                            LineHeight::Length(l) => l.0.px(),
                        };
                        under_ruby.insert(
                            ibox.id,
                            (output.size.height - base).max(0.).min(padding.bottom) * scale,
                        );
                    }
                }
                ibox.width = (margin.left + margin.right + output.size.width) * scale;
                ibox.baseline = if exports_baseline {
                    let baseline = if uses_last_baseline {
                        output.baselines.last.or(output.baselines.first)
                    } else {
                        output.baselines.first.or(output.baselines.last)
                    };
                    baseline.map(|baseline| {
                        let baseline = if is_scroll_container {
                            baseline.clamp(0.0, output.size.height)
                        } else {
                            baseline
                        };
                        (margin.top + baseline) * scale
                    })
                } else {
                    None
                };
                // Vertical margins adjust the space the box reserves in the line. A box with a
                // baseline splits that space into ascent (`margin.top + baseline`) and descent
                // (`margin.bottom + height - baseline`), either of which may be negative. A box
                // without a baseline sits on the baseline and cannot reserve negative space.
                // Kept finite: huge author lengths can sum to infinity, which is taller than
                // the line breaker's `f32::MAX` height limit, and it then yields
                // `MaxHeightExceeded` for this box forever without advancing.
                let margin_box_height = margin.top + margin.bottom + output.size.height;
                if container_is_lr
                    && central.is_none()
                    && let Some(b) = &mut ibox.baseline
                {
                    *b = margin_box_height * scale - *b;
                }
                if let Some(offset) = central {
                    // An atomic inline with no line boxes synthesizes its
                    // central baseline at the center of its margin box.
                    let baseline = ibox.baseline.unwrap_or(margin_box_height * scale / 2.);
                    let baseline = if container_is_lr {
                        margin_box_height * scale - baseline
                    } else {
                        baseline
                    };
                    ibox.baseline = Some(baseline + offset * scale);
                    if textarea {
                        ibox.vertical_align.alignment = parley::AlignmentBaseline::Baseline;
                        ibox.vertical_align.shift = parley::BaselineShift::Length(0.);
                    }
                }
                ibox.height = if ibox.baseline.is_some() {
                    (margin_box_height * scale).min(f32::MAX)
                } else {
                    (margin_box_height.max(0.0) * scale).min(f32::MAX)
                };
            }
        }

        // Max-content measurement has no soft wraps. Shape up to the
        // first forced break before the horizontal-only fast path, even
        // if a previous layout pass ended the styled range earlier.
        let had_first = inline_layout.first_line_style.is_some();
        inline_layout.first_line_style = first_line_style(self.doc, node_id);
        let can_reshape = (had_first || inline_layout.first_line_style.is_some())
            && inline_layout.layout.inline_boxes().len() == 0
            && plain_first_line(&self.doc.nodes, node_id);
        let first_end = if can_reshape && inline_layout.first_line_style.is_some() {
            inline_layout
                .text
                .find('\n')
                .unwrap_or(inline_layout.text.len())
        } else {
            0
        };
        if first_end > 0 || (had_first && can_reshape) {
            self.shape_first_line(node_id, &mut inline_layout, first_end);
        }

        let text_indent = self.nodes[node_id]
            .primary_styles()
            .map(|s| s.slow_clone_text_indent())
            .unwrap_or_else(GenericTextIndent::zero);
        let indent_options = IndentOptions {
            each_line: text_indent.each_line,
            hanging: text_indent.hanging,
        };
        // Hanging and each-line indents have a different repetition pattern.
        let leading_padding = |nodes: &crate::NodeTree, width| {
            if indent_options.hanging || indent_options.each_line {
                0.
            } else {
                leading_inline_padding(nodes, node_id, container_direction, width)
            }
        };
        let tabs = inline_layout.first_line_style.is_none()
            && inline_layout.layout.inline_boxes().len() == 0
            && !inline_layout.layout.is_rtl()
            && inline_layout.bidi_controls.is_empty()
            && inline_layout.text.contains('\t');
        if tabs && known_dimensions.width.is_none() {
            self.shape_tabs(node_id, &mut inline_layout, None);
        }
        // Percentage indents do not contribute to intrinsic widths.
        inline_layout.layout.set_text_indent(
            (text_indent.length.resolve(CSSPixelLength::new(0.0)).px()
                + leading_padding(&self.doc.nodes, 0.))
                * scale,
            indent_options,
        );

        let pbw = container_pb.horizontal_components().sum() * scale;
        // The wrapper shrink-wraps its captions. Preserve the fractional
        // advance in both measurement passes to avoid shifting centered text.
        let is_caption = self.nodes[node_id]
            .display_style()
            .is_some_and(|d| d.outside() == DisplayOutside::TableCaption);
        let width = known_dimensions
            .width
            .map(|w| (w * scale) - pbw)
            .unwrap_or_else(|| {
                // TODO: Cache content widths.
                //
                // This is a little tricky as the size of the inline boxes may depend on whether we
                // are sizing under and a min-content or max-content constraint. So if we want to
                // compute both widths in one pass then we need to store both a min-content and
                // max-content size on each box.
                let content_sizes = inline_layout.layout.calculate_content_widths();
                let min_content_width = content_sizes.min;
                let max_content_width = content_sizes.max;

                #[cfg(feature = "floats")]
                let float_width = match available_space.width {
                    AvailableSpace::Definite(_) => 0.0,
                    AvailableSpace::MinContent => {
                        let mut width: f32 = 0.0;
                        for ibox in inline_layout.layout.inline_boxes_mut() {
                            let (is_floated, margin) = {
                                let style =
                                    self.child_layout_style(&self.nodes[NodeId::from_u64(ibox.id)]);
                                (
                                    style.float().is_floated(),
                                    style
                                        .margin()
                                        .resolve_or_zero(inputs.parent_size, resolve_calc_value),
                                )
                            };

                            if is_floated {
                                let output = self.compute_child_layout(
                                    takia::NodeId::from(ibox.id),
                                    subtract_margins(child_inputs, margin),
                                );
                                width = width.max(output.size.width + margin.left + margin.right);
                            }
                        }

                        width * scale
                    }
                    AvailableSpace::MaxContent => {
                        // When computing a max-content size the available width is effectively
                        // infinite, so floats never wrap onto a new "band" due to a lack of
                        // horizontal space. They only move below preceding floats when the `clear`
                        // property forces them to.
                        //
                        // Floats that share a band sit side-by-side and so their widths sum,
                        // whereas floats pushed onto a new band (via `clear`) stack vertically and
                        // so we take the maximum extent across bands rather than summing.
                        let mut left_band: f32 = 0.0;
                        let mut right_band: f32 = 0.0;
                        let mut width: f32 = 0.0;
                        for ibox in inline_layout.layout.inline_boxes_mut() {
                            let (float, clear, margin) = {
                                let style =
                                    self.child_layout_style(&self.nodes[NodeId::from_u64(ibox.id)]);
                                (
                                    style.float(),
                                    style.clear(),
                                    style
                                        .margin()
                                        .resolve_or_zero(inputs.parent_size, resolve_calc_value),
                                )
                            };

                            if float.is_floated() {
                                if matches!(clear, Clear::Left | Clear::Both) {
                                    left_band = 0.0;
                                }
                                if matches!(clear, Clear::Right | Clear::Both) {
                                    right_band = 0.0;
                                }

                                let output = self.compute_child_layout(
                                    takia::NodeId::from(ibox.id),
                                    subtract_margins(child_inputs, margin),
                                );
                                let box_width = output.size.width + margin.left + margin.right;

                                match float {
                                    Float::Left => left_band += box_width,
                                    Float::Right => right_band += box_width,
                                    Float::None => {}
                                }
                                width = width.max(left_band + right_band);
                            }
                        }

                        width * scale
                    }
                };

                #[cfg(not(feature = "floats"))]
                let float_width = 0.0;

                let computed_width = match available_space.width {
                    AvailableSpace::MinContent => min_content_width.max(float_width),
                    AvailableSpace::MaxContent => max_content_width + float_width,
                    AvailableSpace::Definite(limit) => (limit * scale)
                        .min(max_content_width + float_width)
                        .max(min_content_width),
                };
                // An auto-sized atomic text box contributes its advance to
                // the next inline's origin. Rounding every max-content box
                // separately accumulates extra space across adjacent spans.
                let computed_width = if computed_width == max_content_width
                    && float_width == 0.
                    && inline_layout.layout.inline_boxes().len() == 0
                    && (is_caption
                        || self.nodes[node_id].display_style()
                            == Some(style::values::computed::Display::InlineBlock))
                {
                    computed_width
                } else {
                    computed_width.ceil()
                };

                let style_width = node_size.width.map(|w| w * scale);
                let min_width = node_min_size.width.map(|w| w * scale);
                let max_width = node_max_size.width.map(|w| w * scale);

                (style_width)
                    .unwrap_or(computed_width + pbw)
                    .max(computed_width)
                    .maybe_clamp(min_width, max_width)
                    - pbw
            });

        #[cfg(not(feature = "floats"))]
        let _ = block_ctx; // Suppress unused variable warning

        // Set block context width if this is a block context root
        #[cfg(feature = "floats")]
        let is_bfc_root = block_ctx.is_bfc_root();
        #[cfg(feature = "floats")]
        if is_bfc_root {
            block_ctx.set_width((width + pbw) / scale);
        }

        // Create sub-context to account for the inline layout's padding/border
        #[cfg(feature = "floats")]
        let outer_block_ctx = block_ctx;
        #[cfg(feature = "floats")]
        let mut block_ctx =
            outer_block_ctx.sub_context(container_pb.top, [container_pb.left, container_pb.right]);
        // block_ctx.apply_content_box_inset([container_pb.left, container_pb.right]);

        if inputs.run_mode == takia::RunMode::ComputeSize
            && inputs.axis == RequestedAxis::Horizontal
        {
            // Put layout back
            self.nodes[node_id]
                .data
                .downcast_element_mut()
                .unwrap()
                .inline_layout_data = Some(inline_layout);

            let measured_size = inputs.known_dimensions.unwrap_or(takia::Size {
                width: if is_caption { width } else { width.ceil() } / scale,
                // Height is ignored if RequestedAxis if Horizontal
                height: 0.0,
            });

            let clamped_size = inputs
                .known_dimensions
                .or(node_size)
                .unwrap_or(measured_size + content_box_inset.sum_axes())
                .maybe_clamp(node_min_size, node_max_size)
                .maybe_max(container_pb.sum_axes().map(Some));

            return LayoutOutput::from_outer_size(clamped_size);
        }

        if tabs {
            self.shape_tabs(node_id, &mut inline_layout, Some(width));
        }
        let resolved_text_indent = text_indent
            .length
            .resolve(CSSPixelLength::new((width / scale).max(0.0)))
            .px();
        let resolved_text_indent =
            resolved_text_indent + leading_padding(&self.doc.nodes, (width / scale).max(0.0));
        inline_layout
            .layout
            .set_text_indent(resolved_text_indent * scale, indent_options);

        #[cfg(feature = "floats")]
        // An over-wide float leaves no room even for the first
        // character. Move to the next available band before asking
        // Parley to break the line, so its block offset includes the
        // clearance when a height-based clamp counts visible lines.
        let line_slot = |ctx: &BlockContext<'_>, y| {
            let mut slot = ctx.find_content_slot(y, Clear::None, None);
            while slot.width <= 0.
                && let Some(segment) = slot.segment_id
            {
                slot = ctx.find_content_slot(y, Clear::None, Some(segment));
                if slot.segment_id.is_none() {
                    slot = ctx.find_content_slot(y, Clear::Both, None);
                    break;
                }
            }
            slot
        };
        #[cfg(feature = "floats")]
        let initial_slot = line_slot(&block_ctx, 0.0);

        let mut first_chars = None;
        if first_end > 0 {
            // Find the soft break with the same indent and float exclusion
            // as the final breaker. Only the first line is needed here.
            #[cfg(feature = "floats")]
            let available = initial_slot.width * scale;
            #[cfg(not(feature = "floats"))]
            let available = width;
            {
                let mut probe = inline_layout.layout.break_lines();
                probe.state_mut().set_layout_max_advance(width);
                probe.state_mut().set_line_max_advance(available);
                probe.break_next();
                probe.finish();
            }
            if let Some(boundary) = inline_layout
                .layout
                .get(0)
                .map(|line| line.text_range().end)
                && boundary < first_end
            {
                // Preserve the chosen soft break. A narrower suffix
                // must not move back onto the first line unstyled.
                first_chars = Some(inline_layout.text[..boundary].chars().count() as u32);
                self.shape_first_line(node_id, &mut inline_layout, boundary);
                inline_layout
                    .layout
                    .set_text_indent(resolved_text_indent * scale, indent_options);
            }
        }

        #[cfg(not(feature = "floats"))]
        {
            let _span = self.profile_span(crate::profile::Phase::TextBreak);
            if first_chars.is_some() {
                break_with_measure(&mut inline_layout.layout, width, width, 1, first_chars);
            } else {
                inline_layout.layout.break_all_lines(Some(width));
            }
        }

        // Out-of-flow candidates bubbled up from this container and its in-flow subtree.
        // These are laid out by the out-of-flow positioning pass (`compute_oof_layout`).
        let mut oof_candidates = OofCandidates::new();
        #[cfg(feature = "floats")]
        let mut float_candidates: Vec<(NodeId, OofCandidates)> = Vec::new();

        // Perform inline layout
        #[cfg(feature = "floats")]
        {
            let _span = self.profile_span(crate::profile::Phase::TextBreak);
            let mut breaker = inline_layout.layout.break_lines();
            let mut has_active_floats = initial_slot.segment_id.is_some();
            inline_layout.has_float_exclusions = has_active_floats;
            let state = breaker.state_mut();
            state.set_layout_max_advance(width);
            state.set_line_max_advance(initial_slot.width * scale);
            state.set_line_x(initial_slot.x * scale);
            state.set_line_y((initial_slot.y * scale) as f64);

            if let Some(chars) = first_chars {
                breaker.break_next_with_length(chars);
                breaker.set_prior_line_width(initial_slot.width * scale);
                let state = breaker.state_mut();
                let next_slot = line_slot(&block_ctx, (state.line_y() / scale as f64) as f32);
                has_active_floats = next_slot.segment_id.is_some();
                state.set_line_max_advance(if has_active_floats {
                    next_slot.width * scale
                } else {
                    width
                });
                state.set_line_x(next_slot.x * scale);
                state.set_line_y((next_slot.y * scale) as f64);
            }

            let place_float =
                |ctx: &mut BlockContext<'_>, id, layout: &mut takia::Layout, y, side, clear| {
                    let pos = ctx.place_floated_box(
                        crate::takia_node_id(id).into(),
                        layout.size + layout.margin.sum_axes(),
                        y,
                        side,
                        clear,
                        false,
                    );
                    layout.location = takia::Point {
                        x: pos.x + layout.margin.left + container_pb.left,
                        y: pos.y + layout.margin.top + container_pb.top,
                    };
                };
            let mut deferred = Vec::<(NodeId, takia::FloatDirection, Clear)>::new();
            while let Some(yield_data) = breaker.break_next() {
                match yield_data {
                    YieldData::LineBreak(line) => {
                        let state = breaker.state_mut();
                        for (id, side, clear) in deferred.drain(..) {
                            let layout = self.nodes[id].unrounded_layout_mut();
                            place_float(
                                &mut block_ctx,
                                id,
                                layout,
                                line.line_y_end as f32 / scale,
                                side,
                                clear,
                            );
                            has_active_floats = true;
                        }

                        if has_active_floats {
                            let min_y = state.line_y() / scale as f64;
                            let next_slot = line_slot(&block_ctx, min_y as f32);
                            has_active_floats = next_slot.segment_id.is_some();

                            state.set_line_max_advance(next_slot.width * scale);
                            state.set_line_x(next_slot.x * scale);
                            state.set_line_y((next_slot.y * scale) as f64);
                        } else {
                            state.set_line_x(0.0);
                            state.set_line_max_advance(width);
                        }

                        continue;
                    }
                    YieldData::MaxHeightExceeded(_data) => {
                        // TODO
                        continue;
                    }
                    YieldData::InlineBoxBreak(box_break_data) => {
                        let state = breaker.state_mut();
                        let node_id = NodeId::from_u64(box_break_data.inline_box_id);

                        let (direction, clear, margin) = {
                            let style = self.child_layout_style(&self.nodes[node_id]);
                            // We can assume that the box is a float because we only set
                            // `break_on_box: true` for floats
                            let direction = match style.float() {
                                Float::Left => takia::FloatDirection::Left,
                                Float::Right => takia::FloatDirection::Right,
                                Float::None => unreachable!(),
                            };
                            (
                                direction,
                                style.clear(),
                                style
                                    .margin()
                                    .resolve_or_zero(inputs.parent_size, resolve_calc_value),
                            )
                        };

                        let margin_sum = margin.sum_axes();

                        let output = self.compute_child_layout(
                            crate::takia_node_id(node_id),
                            float_child_inputs,
                        );
                        let layout = self.nodes[node_id].unrounded_layout_mut();
                        layout.size = output.size;
                        layout.margin = margin;
                        if !output.oof_candidates.is_empty() {
                            float_candidates.push((node_id, output.oof_candidates));
                        }
                        // Floats are out of flow and must not contribute to line height.
                        state.append_inline_box_to_line(
                            box_break_data.advance,
                            f32::NEG_INFINITY,
                            f32::NEG_INFINITY,
                        );
                        // If the float doesn't fit beside preceding text, place it
                        // below the completed line. Later floats cannot pass it.
                        let outer = output.size + margin_sum;
                        if !deferred.is_empty()
                            || (box_break_data.advance > 0.
                                && box_break_data.advance + outer.width * scale
                                    > state.line_max_advance())
                        {
                            deferred.push((node_id, direction, clear));
                            continue;
                        }
                        let min_y = state.line_y() as f32 / scale;
                        place_float(&mut block_ctx, node_id, layout, min_y, direction, clear);
                        let next_slot = line_slot(&block_ctx, min_y);
                        has_active_floats = next_slot.segment_id.is_some();
                        state.set_line_max_advance(next_slot.width * scale);
                        state.set_line_x(next_slot.x * scale);
                        state.set_line_y((next_slot.y * scale) as f64);
                    }
                }
            }
            breaker.finish();
        }

        // Propagate the height consumed by floats placed within this container to the
        // enclosing block context (so that the BFC root can contain them)
        #[cfg(feature = "floats")]
        let float_height_contribution = block_ctx.floated_content_height_contribution();
        #[cfg(feature = "floats")]
        outer_block_ctx.add_child_floated_content_height_contribution(
            container_pb.top + float_height_contribution,
        );

        let balance = self.nodes[node_id].primary_styles().is_some_and(|s| {
            matches!(
                s.get_inherited_text().text_wrap_style,
                style::values::specified::text::TextWrapStyle::Balance
            )
        });
        // Only the final retained line may share its annotation space
        // with the block-end padding. Keep earlier line positions unchanged.
        let end_trim = |line: &parley::Line<'_, crate::node::TextBrush>| {
            if under_ruby.is_empty() {
                return 0.;
            }
            let mut trim = 0f32;
            let mut other = line.metrics().block_min_coord;
            for item in line.items() {
                match item {
                    parley::PositionedLayoutItem::InlineBox(b) => {
                        let extra = under_ruby.get(&b.id).copied().unwrap_or_default();
                        trim = trim.max(extra);
                        other = other.max(b.y + b.height - extra);
                    }
                    parley::PositionedLayoutItem::GlyphRun(g) => {
                        other = other.max(g.baseline() + g.run().font_metrics().descent);
                    }
                }
            }
            trim.min((line.metrics().block_max_coord - other).max(0.))
        };
        let mut balanced_marker = None;
        let mut paragraph_widths = None;
        let mut balanced_measure = None;
        if balance {
            let count = inline_layout.content_lines();
            let height = node_size
                .height
                .or(node_max_size.height)
                .map(|h| (h - content_box_inset.vertical_axis_sum()).max(0.) * scale);
            let target = self
                .clamp_target
                .filter(|t| t.id == node_id && t.lines.is_some());
            let visible = target
                .and_then(|t| t.lines)
                .or_else(|| {
                    self.doc
                        .clamped_lines(node_id, &inline_layout.layout, count, height, &end_trim)
                })
                .unwrap_or(count);
            let previous = inline_layout
                .layout
                .get(0)
                .map(|line| line.text_range().end);
            #[cfg(feature = "floats")]
            if visible == count
                && target.is_none()
                && first_end == 0
                && resolved_text_indent == 0.
                && (inline_layout.has_float_exclusions
                    || inline_layout.layout.inline_boxes().len() != 0)
            {
                balance_around_floats(&mut inline_layout.layout, width, |id| {
                    let placed = self.nodes[NodeId::from_u64(id)].unrounded_layout();
                    (placed.location.y - placed.margin.top - container_pb.top) * scale
                });
            }
            if visible == count && first_end == 0 && !inline_layout.has_float_exclusions {
                paragraph_widths = balance_paragraphs(&mut inline_layout.layout, width);
            }
            if paragraph_widths.is_none() {
                // An ancestor may clamp at the end of this paragraph,
                // even when none of this paragraph's own lines are hidden.
                if (visible < count || target.is_some())
                    && (2..=6).contains(&visible)
                    && let Some(last) = inline_layout.layout.get(visible - 1)
                {
                    let rtl = inline_layout.paragraph_rtl(last.text_range().start);
                    let owner = target.map_or(node_id, |t| t.owner);
                    balanced_marker = self.doc.block_ellipsis(owner, node_id, rtl, width, false);
                }
                let marker_width = balanced_marker
                    .as_ref()
                    .map_or(0., |m| m.layout.full_width());
                let mut plain = if first_chars.is_some()
                    && (2..=6).contains(&visible)
                    && !inline_layout.has_float_exclusions
                    && inline_layout.bidi_controls.is_empty()
                {
                    let mut styled = inline_layout.layout.clone();
                    self.shape_first_line(node_id, &mut inline_layout, 0);
                    std::mem::swap(&mut styled, &mut inline_layout.layout);
                    Some(styled)
                } else {
                    None
                };
                balanced_measure = balance_lines(
                    &mut inline_layout.layout,
                    width,
                    visible,
                    marker_width,
                    plain
                        .as_mut()
                        .map(|layout| (inline_layout.text.as_str(), layout)),
                );
            }
            if let Some(measure) = balanced_measure
                && first_end > 0
                && let Some(line) = inline_layout.layout.get(0)
                && Some(line.text_range().end) != previous
            {
                // Balancing can move a word off the first line. Pin the
                // chosen break while reshaping the suffix in its own style,
                // so narrower glyphs cannot pull that word back.
                let end = line.text_range().end;
                let chars = inline_layout.text[..end].chars().count() as u32;
                self.shape_first_line(node_id, &mut inline_layout, end);
                inline_layout
                    .layout
                    .set_text_indent(resolved_text_indent * scale, indent_options);
                break_with_measure(
                    &mut inline_layout.layout,
                    width,
                    measure,
                    visible,
                    Some(chars),
                );
            }
        }
        // Move the shaped lines before computing ellipses. Keep the line
        // measure fixed so wrapping is unchanged. Parley then supplies the
        // translated positions to painting, caret and selection geometry.
        let relative_x = if !balance
            && !inline_layout.has_float_exclusions
            && inline_layout
                .layout
                .inline_boxes()
                .all(|b| b.kind == parley::InlineBoxKind::OutOfFlow)
            && self.nodes[node_id]
                .primary_styles()
                .is_some_and(|s| s.get_box().line_clamp.max_lines.is_none())
            && self.clamp_target.is_none()
        {
            relative_line_offset(
                &self.doc.nodes,
                node_id,
                width / scale,
                container_direction.is_rtl(),
            ) * scale
        } else {
            0.
        };
        if relative_x != 0. {
            let mut breaker = inline_layout.layout.break_lines();
            breaker.state_mut().set_layout_max_advance(width);
            loop {
                breaker.state_mut().set_line_max_advance(width);
                breaker.state_mut().set_line_x(relative_x);
                if breaker.break_next().is_none() {
                    break;
                }
            }
            breaker.finish();
        }
        let (alignment, last_line_alignment) = self.nodes[node_id]
            .primary_styles()
            .map(|s| {
                (
                    stylo_to_parley::text_align(s.clone_text_align()),
                    stylo_to_parley::text_align_last(s.clone_text_align_last()),
                )
            })
            .unwrap_or((parley::layout::Alignment::Start, None));

        let mut alignment = alignment;
        // Resolve start/end independently for each plaintext paragraph. Use
        // physical right alignment with a tight alignment box for left lines.
        // Requesting balance does not imply a reflow. In particular,
        // forced breaks can separate paragraphs with different directions.
        let plaintext = !inline_layout.paragraphs.is_empty()
            && balanced_measure.is_none()
            && !inline_layout.has_float_exclusions
            // Keep origins supplied by a positioned inline or a custom slot.
            && inline_layout.layout.get(0).is_some_and(|line| line.metrics().inline_min_coord == 0.)
            && resolved_text_indent == 0.
            && width.is_finite()
            && last_line_alignment.is_none()
            && matches!(alignment, parley::Alignment::Start | parley::Alignment::End)
            && inline_layout.layout.inline_boxes().len() == 0;
        if plaintext {
            let measures = inline_layout
                .layout
                .lines()
                .map(|line| {
                    if inline_layout.paragraph_rtl(line.text_range().start)
                        == (alignment == parley::Alignment::Start)
                    {
                        width
                    } else {
                        line.metrics().advance - line.metrics().hanging_advance
                    }
                })
                .collect::<Vec<_>>();
            let mut breaker = inline_layout.layout.break_lines();
            breaker.state_mut().set_layout_max_advance(width);
            breaker.state_mut().set_line_max_advance(width);
            for (index, measure) in measures.into_iter().enumerate() {
                if let Some(widths) = &paragraph_widths {
                    breaker
                        .state_mut()
                        .set_line_max_advance(widths.get(index).copied().unwrap_or(width));
                }
                if index == 0
                    && let Some(chars) = first_chars
                {
                    breaker.break_next_with_length(chars);
                } else {
                    breaker.break_next();
                }
                breaker.set_prior_line_width(measure);
            }
            breaker.finish();
            alignment = parley::Alignment::Right;
        }
        let align_span = self.profile_span(crate::profile::Phase::TextAlign);
        inline_layout.layout.align(
            alignment,
            AlignmentOptions {
                align_when_overflowing: plaintext,
                last_line_alignment,
            },
        );
        drop(align_span);

        // Parley lays out empty text as a single strut-height line (text-editor semantics),
        // but a line box containing no text, inline boxes or other in-flow content is a
        // zero-height line box in CSS (CSS2 §9.4.2).
        let has_inline_content =
            !inline_layout.text.is_empty() || inline_layout.layout.inline_boxes().len() > 0;

        let mut height = if has_inline_content {
            inline_layout.layout.height()
        } else {
            0.0
        };

        // A forced line break (e.g. `<br>` or a preserved newline) at the end of the inline
        // content ends the final line box without starting a new one. Parley still emits an
        // empty line after it (so that editors have a line to place the cursor on), so that
        // line is excluded from the measured height (and from the last baseline).
        let line_count = inline_layout.layout.len();
        let count = inline_layout.content_lines();
        if count < line_count {
            height -= inline_layout
                .layout
                .get(count)
                .unwrap()
                .metrics()
                .line_height;
        }

        // Parley's aggregate height sums line heights and misses gaps
        // introduced by set_line_y when a float leaves no space.
        #[cfg(feature = "floats")]
        if has_inline_content
            && let Some(last) = count
                .checked_sub(1)
                .and_then(|i| inline_layout.layout.get(i))
        {
            height = height.max(last.metrics().block_max_coord);
        }

        let height_limit = node_size
            .height
            .or(node_max_size.height)
            .map(|h| (h - content_box_inset.vertical_axis_sum()).max(0.) * scale);
        let target = self
            .clamp_target
            .filter(|t| t.id == node_id && t.lines.is_some() && count > 0);
        let clamp = target
            .and_then(|t| t.lines)
            .map(|lines| lines.min(count))
            .or_else(|| {
                self.doc.clamped_lines(
                    node_id,
                    &inline_layout.layout,
                    count,
                    height_limit,
                    &end_trim,
                )
            });
        let visible = clamp.unwrap_or(count);
        if let Some(n) = clamp {
            height = n
                .checked_sub(1)
                .and_then(|i| inline_layout.layout.get(i))
                .map_or(0., |line| line.metrics().block_max_coord);
        }

        if let Some(last) = visible
            .checked_sub(1)
            .and_then(|n| inline_layout.layout.get(n))
        {
            let trim = end_trim(&last);
            if trim > 0. {
                // Parley snaps the line edges but sums fractional line
                // heights. Use the same edge for a clamped and a natural
                // final line before removing the shared padding.
                height = last.metrics().block_max_coord - trim;
            }
        }
        let block_ellipsis = clamp.and_then(|n| {
            let index = n.checked_sub(1)?;
            let rtl =
                inline_layout.paragraph_rtl(inline_layout.layout.get(index)?.text_range().start);
            let mut shape = |hyphenated| {
                self.doc.block_ellipsis(
                    target.map_or(node_id, |t| t.owner),
                    node_id,
                    rtl,
                    width,
                    hyphenated,
                )
            };
            let mut marker = balanced_marker
                .filter(|marker| marker.layout.is_rtl() == rtl)
                .or_else(|| shape(false))?;
            // A discretionary hyphen is visible only at the chosen break.
            // Keep it in the replacement so hit testing and selection use
            // the exact width painted at that boundary.
            let range = inline_layout.layout.get(index)?.text_range();
            let source =
                inline_layout.text_offset(range.start)..inline_layout.text_offset(range.end);
            let hyphenated = if inline_layout
                .text
                .get(source)
                .is_some_and(|s| s.contains('\u{ad}'))
            {
                shape(true)
            } else {
                None
            };
            let moved_end = if hyphenated.is_none()
                && !plaintext
                && !balance
                && first_end == 0
                && resolved_text_indent == 0.
                && !inline_layout.has_float_exclusions
                && last_line_alignment.is_none()
                && alignment == parley::Alignment::Start
            {
                rebreak_opposite_line(
                    &mut inline_layout,
                    index,
                    width,
                    marker.layout.full_width(),
                    &self.doc.nodes,
                )
            } else {
                None
            };
            use parley::Alignment;
            let line = inline_layout.layout.get(index)?;
            let m = line.metrics();
            let natural = m.advance - m.hanging_advance;
            let marker_width = marker.layout.full_width();
            let fits = natural + marker_width <= width;
            let can_align = !plaintext
                && !balance
                && !rtl
                && !inline_layout.layout.is_rtl()
                && !inline_layout.has_float_exclusions
                && resolved_text_indent == 0.
                && inline_layout.layout.inline_boxes().len() == 0
                && last_line_alignment.is_none()
                && width.is_finite()
                && m.inline_min_coord == 0.
                && (m.inline_max_coord - width).abs() <= 0.01
                && (matches!(
                    alignment,
                    Alignment::Center | Alignment::Right | Alignment::End
                ) || (alignment == Alignment::Justify
                    && fits
                    && !matches!(
                        line.break_reason(),
                        parley::BreakReason::Explicit | parley::BreakReason::None
                    )));
            let realign = can_align && !fits;
            let aligned_end = if realign {
                // Choose the cut without the old alignment offset. The new
                // offset depends on which word or cluster actually fits.
                inline_layout
                    .layout
                    .align(Alignment::Left, AlignmentOptions::default());
                None
            } else if can_align {
                align_block_marker(
                    &mut inline_layout.layout,
                    index,
                    width,
                    alignment,
                    marker_width,
                    first_chars,
                )
            } else {
                None
            };
            let mut cut = inline_layout.fit_block_marker(
                &self.doc.nodes,
                index,
                &mut marker,
                hyphenated,
                aligned_end,
                plaintext,
            )?;
            cut.moved_end = moved_end;
            if realign {
                // Preserve every source cluster, but align using the net
                // change in advance after replacing the hidden suffix.
                let delta = (cut.edge + cut.marker_width).min(width) - natural;
                align_block_marker(
                    &mut inline_layout.layout,
                    index,
                    width,
                    alignment,
                    delta,
                    first_chars,
                )?;
                cut.edge += inline_layout.layout.get(index)?.metrics().offset;
            }
            if inputs.run_mode == RunMode::PerformLayout {
                marker.inline_end = self.doc.block_marker_overflow(&marker, cut);
            }
            Some(Box::new((*marker, cut)))
        });

        // A block ellipsis is a child of the root inline. When only root
        // text remains, discarded spans no longer contribute to the line.
        // Preserve the original layout for source offsets and intrinsic widths.
        let marker_baseline = block_ellipsis.as_deref().and_then(|(marker, cut)| {
            if !cut.uses_root_metrics {
                return None;
            }
            let top = inline_layout
                .layout
                .get(visible.checked_sub(1)?)?
                .metrics()
                .block_min_coord;
            let line = marker.layout.get(0)?;
            let metrics = line.metrics();
            height = top + metrics.line_height;
            Some(top + metrics.baseline)
        });

        #[cfg(feature = "floats")]
        {
            // A line-clamp container clips protruding floats at its block
            // end even when every line fits and no ellipsis is inserted.
            if is_bfc_root
                && clamp.is_none()
                && !self.nodes[node_id].primary_styles().is_some_and(|style| {
                    super::overflow::has_line_clamp(&self.nodes[node_id], &style)
                })
            {
                height = height.max(float_height_contribution * scale)
            };
        }

        // Note: `width` and `height` are content-box measurements of the inline content.
        // `known_dimensions` must not be substituted in here: those are border-box sizes, and
        // using them for the scrollable overflow rect (which adds padding below) would
        // double-count padding, incorrectly making the container's content overflow it.
        let measured_size = takia::Size {
            width: width / scale,
            height: height / scale,
        };

        // Unbreakable content (e.g. `white-space: pre` text) may overflow the max advance the
        // lines were broken at. `width` is the advance the lines were broken at, so the actual
        // extent of the line boxes must be taken from the laid-out lines for `content_size`.
        let content_width = if relative_x != 0. {
            let extra = if container_direction.is_rtl() {
                -relative_x
            } else {
                relative_x
            };
            inline_layout.layout.lines().fold(width, |w, line| {
                let m = line.metrics();
                w.max(m.advance - m.hanging_advance + m.indent.max(0.) + extra.max(0.))
            }) / scale
        } else if clamp.is_some() {
            inline_layout
                .layout
                .lines()
                .take(visible)
                .fold(width, |w, line| w.max(line.metrics().advance))
                / scale
        } else {
            f32_max(width, inline_layout.layout.width()) / scale
        };

        let clamped_size = inputs
            .known_dimensions
            .or(node_size)
            .unwrap_or(measured_size + content_box_inset.sum_axes())
            .maybe_clamp(node_min_size, node_max_size);
        let final_size = Size {
            width: clamped_size.width,
            height: f32_max(
                clamped_size.height,
                aspect_ratio
                    .map(|ratio| clamped_size.width / ratio)
                    .unwrap_or(0.0),
            ),
        }
        .maybe_max(container_pb.sum_axes().map(Some));

        // `align-content` aligns the line boxes (as a single unit) within the content box in
        // the block axis. Floats are positioned relative to the formatting context and are not
        // moved. The offset is stored on the text layout for painting and hit-testing.
        let align_content = BlockContainerStyle::align_content(&self.nodes[node_id].layout_style());
        let block_offset = if align_content.keyword() == takia::AlignContentKeyword::Normal {
            0.0
        } else {
            let free_space =
                final_size.height - content_box_inset.vertical_axis_sum() - measured_size.height;
            takia::compute_block_align_content_offset(align_content, free_space)
        };
        inline_layout.block_offset = block_offset;
        if inputs.run_mode == RunMode::PerformLayout {
            inline_layout.clamped_lines = clamp;
            inline_layout.block_ellipsis = block_ellipsis;
            inline_layout.overflow_marker =
                self.doc
                    .overflow_marker(node_id, &inline_layout.layout, width);
        }
        let line_box_top = container_pb.top + block_offset;

        // Store sizes and positions of inline boxes. Walking a line's items builds every
        // glyph run on it, so lines are only walked when there are boxes to find.
        let mut ibox_order: u32 = 0;
        let mut span_cb_flags = StyleFlags::empty();
        let mut retained_spans = None;
        let has_inline_boxes = inline_layout.layout.inline_boxes().len() > 0;
        let lines = has_inline_boxes.then(|| inline_layout.layout.lines());
        let mut leading_blocks = None;
        for (index, line) in lines.into_iter().flatten().enumerate() {
            for item in line.items() {
                if let parley::layout::PositionedLayoutItem::InlineBox(ibox) = item {
                    let order = ibox_order;
                    ibox_order += 1;
                    let node = &self.nodes[NodeId::from_u64(ibox.id)];
                    let style = self.child_layout_style(node);
                    let padding = style
                        .padding()
                        .resolve_or_zero(child_inputs.parent_size, resolve_calc_value);
                    let border = style
                        .border()
                        .resolve_or_zero(child_inputs.parent_size, resolve_calc_value);
                    let margin = style
                        .margin()
                        .resolve_or_zero(child_inputs.parent_size, resolve_calc_value);

                    #[cfg(feature = "floats")]
                    let is_floated = style.float() != Float::None;
                    #[cfg(not(feature = "floats"))]
                    let is_floated = false;

                    let position = style.position();
                    let is_absolute = position.is_out_of_flow();
                    let item_direction = style.direction();
                    // Inline formatting contexts have no `justify-items`/`align-items` for an
                    // `auto` self-alignment to defer to, so it behaves as `normal`.
                    let justify_self =
                        OofItemStyle::justify_self(&style).unwrap_or(takia::AlignItems::NORMAL);
                    let align_self =
                        OofItemStyle::align_self(&style).unwrap_or(takia::AlignItems::NORMAL);

                    // The static position of an absolutely positioned box depends on the
                    // display its hypothetical box would have had (the display specified
                    // before position:absolute blockified it): inline-level boxes sit at
                    // their position within the line, while block-level boxes start at the
                    // content-box left edge of their containing block.
                    let is_inline_level =
                        style.style.get_box().original_display.outside() == DisplayOutside::Inline;

                    // Resolve relative inset offsets against the containing block
                    // (the content box of the inline container).
                    let container_content_size = final_size - content_box_inset.sum_axes();
                    let inset_style = style.inset();
                    let inset = takia::Rect {
                        left: inset_style
                            .left
                            .maybe_resolve(container_content_size.width, resolve_calc_value),
                        right: inset_style
                            .right
                            .maybe_resolve(container_content_size.width, resolve_calc_value),
                        top: inset_style
                            .top
                            .maybe_resolve(container_content_size.height, resolve_calc_value),
                        bottom: inset_style
                            .bottom
                            .maybe_resolve(container_content_size.height, resolve_calc_value),
                    };
                    let box_inputs = inline_box_inputs(style.size().width, margin, child_inputs);
                    drop(style);

                    let is_relative = position == takia::Position::Relative;
                    let inset_offset = if is_relative {
                        takia::Point {
                            x: if container_direction == Direction::Rtl {
                                inset.right.map(|x| -x).or(inset.left).unwrap_or(0.0)
                            } else {
                                inset.left.or(inset.right.map(|x| -x)).unwrap_or(0.0)
                            },
                            y: inset.top.or(inset.bottom.map(|x| -x)).unwrap_or(0.0),
                        }
                    } else {
                        takia::Point::ZERO
                    };

                    if inputs.run_mode == RunMode::PerformLayout {
                        let id = NodeId::from_u64(ibox.id);
                        let (flags, span) = self.inline_span_cb(node_id, id, position);
                        if index >= visible
                            && let Some(span) = span
                            && !retained_spans
                                .get_or_insert_with(|| self.retained_spans(node_id, &inline_layout))
                                .contains(&span)
                        {
                            self.nodes[id].layout_data_mut().clamped_out = true;
                            continue;
                        }
                        span_cb_flags |= flags;
                    }

                    if is_absolute {
                        // The static-position rectangle
                        // (https://www.w3.org/TR/css-position-3/#staticpos-rect):
                        // - An inline-level box's rectangle is zero-width at its position within
                        //   the line (`ibox.y` is the baseline as out-of-flow boxes are zero-sized)
                        //   and spans the line box in the block axis.
                        // - A block-level box's rectangle spans the containing block's content box
                        //   in the inline axis. Before any in-flow content after a forced break it
                        //   starts at the top of the new line, otherwise it follows the preceding
                        //   line content.
                        let line_metrics = line.metrics();
                        let line_top = (line_metrics.block_min_coord / scale) + line_box_top;
                        let line_bottom = (line_metrics.block_max_coord / scale) + line_box_top;
                        let (inline_area, block_area) = if is_inline_level {
                            let x = (ibox.x / scale) + container_pb.left;
                            (
                                takia::Line { start: x, end: x },
                                takia::Line {
                                    start: line_top,
                                    end: line_bottom,
                                },
                            )
                        } else {
                            // Positioned items are visited in visual order. Check the
                            // logical insertion point, including zero-width in-flow
                            // boxes, once per context with block-level abspos items.
                            let leading = leading_blocks.get_or_insert_with(|| {
                                let mut result = std::collections::HashSet::new();
                                let mut prior = None;
                                for b in inline_layout.layout.inline_boxes() {
                                    let offset = inline_layout.text_offset(b.index);
                                    if b.kind == parley::InlineBoxKind::InFlow {
                                        prior = Some(offset);
                                    } else if prior != Some(offset)
                                        && (offset == 0
                                            || inline_layout.text.as_bytes().get(offset - 1)
                                                == Some(&b'\n'))
                                    {
                                        result.insert(b.id);
                                    }
                                }
                                result
                            });
                            let block_start = if leading.contains(&ibox.id) {
                                line_top
                            } else {
                                line_bottom
                            };
                            (
                                takia::Line {
                                    start: container_pb.left,
                                    end: final_size.width - container_pb.right,
                                },
                                takia::Line {
                                    start: block_start,
                                    end: block_start,
                                },
                            )
                        };

                        oof_candidates.push(OofCandidate {
                            node: takia::NodeId::from(ibox.id),
                            order,
                            position,
                            static_position: takia::Point {
                                x: AxisStaticPosition::from_alignment(
                                    justify_self.resolve_self_relative(
                                        item_direction,
                                        container_direction,
                                        true,
                                    ),
                                    inline_area,
                                    container_direction.is_rtl(),
                                ),
                                y: AxisStaticPosition::from_alignment(
                                    align_self.resolve_self_relative(
                                        item_direction,
                                        container_direction,
                                        false,
                                    ),
                                    block_area,
                                    false,
                                ),
                            },
                        });
                    } else if is_floated {
                        let data = self.nodes[NodeId::from_u64(ibox.id)].layout_data_mut();
                        if inputs.run_mode == RunMode::PerformLayout {
                            data.clamped_out = clamp.is_some_and(|n| index >= n);
                        }
                        let layout = &mut data.unrounded_layout;
                        // Relative positioning moves the painted box without changing
                        // the exclusion area used to break the surrounding lines.
                        layout.location.x += inset_offset.x;
                        layout.location.y += inset_offset.y;
                        layout.padding = padding; //.map(|p| p / scale);
                        layout.border = border; //.map(|p| p / scale);
                        layout.margin = margin;
                    } else {
                        // Re-measure the box to get its border-box size (this hits the layout
                        // cache). The size cannot be recovered from `ibox` dimensions as the
                        // space reserved in the line is clamped to be non-negative.
                        let mut output =
                            self.compute_child_layout(takia::NodeId::from(ibox.id), box_inputs);
                        let size = output.size;
                        let node = &mut self.nodes[NodeId::from_u64(ibox.id)];

                        if inputs.run_mode == RunMode::PerformLayout {
                            node.layout_data_mut().clamped_out = clamp.is_some_and(|n| index >= n);
                        }
                        let layout = node.unrounded_layout_mut();
                        layout.size = size;
                        layout.scrollable_overflow_rect = output.scrollable_overflow_rect;
                        layout.location.x =
                            (ibox.x / scale) + margin.left + container_pb.left + inset_offset.x;
                        // Parley positions the margin box; offset to the border box even
                        // when a negative top margin makes it extend above the margin box.
                        let y = if container_is_lr {
                            let metrics = line.metrics();
                            metrics.block_min_coord + metrics.block_max_coord - ibox.y - ibox.height
                        } else {
                            ibox.y
                        };
                        layout.location.y =
                            (y / scale) + margin.top + line_box_top + inset_offset.y;
                        layout.padding = padding; //.map(|p| p / scale);
                        layout.border = border; //.map(|p| p / scale);
                        layout.margin = margin;

                        // Translate anchors from item-relative to container-relative
                        // coordinates and collect candidates bubbled from the box's subtree
                        if !output.oof_candidates.is_empty() {
                            let location = layout.location;
                            output.oof_candidates.translate(location);
                            oof_candidates.append(&mut output.oof_candidates);
                        }
                    }
                }
            }
        }

        // println!("INLINE LAYOUT FOR {:?}. max_advance: {:?}", node_id, max_advance);
        // dbg!(&inline_layout.text);
        // println!("Computed: w: {} h: {}", inline_layout.layout.width(),
        // inline_layout.layout.height()); println!("known_dimensions: w: {:?} h: {:?}",
        // inputs.known_dimensions.width, inputs.known_dimensions.height); println!("\n");

        let line_baseline = |index: usize| {
            let line = inline_layout.layout.get(index)?;
            let baseline = marker_baseline
                .filter(|_| index + 1 == visible)
                .unwrap_or(line.metrics().baseline);
            let mut y = baseline - inline_layout.central_offset.unwrap_or_default() * scale;
            if container_is_lr {
                y = line.metrics().block_min_coord + line.metrics().block_max_coord - y;
            }
            Some(y / scale + line_box_top)
        };
        let exports_baseline = has_inline_content && !suppresses_baseline && visible > 0;
        let first_baseline = exports_baseline.then(|| line_baseline(0)).flatten();
        let last_baseline = exports_baseline
            .then(|| line_baseline(visible - 1))
            .flatten();

        if inputs.run_mode == RunMode::PerformLayout {
            inline_layout.span_cb_flags = span_cb_flags;
        }

        // Put layout back
        self.nodes[node_id]
            .data
            .downcast_element_mut()
            .unwrap()
            .inline_layout_data = Some(inline_layout);

        #[cfg(feature = "floats")]
        for (id, mut candidates) in float_candidates {
            candidates.translate(self.nodes[id].unrounded_layout().location);
            oof_candidates.append(&mut candidates);
        }

        let oof_position_inset = takia::Rect {
            left: border.left,
            right: border.right + scrollbar_gutter.x,
            top: border.top,
            bottom: border.bottom + scrollbar_gutter.y,
        };

        LayoutOutput {
            size: final_size,
            scrollable_overflow_rect: {
                let content_extent = takia::Size {
                    width: content_width,
                    height: measured_size.height,
                } + padding.sum_axes();
                let mut rect = takia::Rect {
                    left: 0.0,
                    right: content_extent.width,
                    top: 0.0,
                    bottom: content_extent.height + block_offset.max(0.0),
                };
                let client_width =
                    final_size.width - border.left - border.right - scrollbar_gutter.x;
                let is_rtl = container_direction.is_rtl();
                if is_rtl {
                    rect.left = (client_width - rect.right).min(0.0);
                    rect.right = client_width.max(0.0);
                }
                if is_scroll_container {
                    rect.left = if is_rtl { rect.left } else { 0.0 };
                    rect.top = 0.0;
                }
                takia::ScrollableOverflow::new(
                    rect,
                    takia::Point {
                        x: is_scroll_container && is_rtl,
                        y: false,
                    },
                )
            },
            baselines: takia::Baselines {
                first: first_baseline,
                last: last_baseline,
            },
            top_margin: CollapsibleMarginSet::ZERO,
            bottom_margin: CollapsibleMarginSet::ZERO,
            margins_can_collapse_through: !has_styles_preventing_being_collapsed_through
                && final_size.height == 0.0
                && measured_size.height == 0.0,
            oof_candidates,
            oof_positioning_area: Some(OofPositioningArea {
                size: final_size - oof_position_inset.sum_axes(),
                offset: Point {
                    x: oof_position_inset.left,
                    y: oof_position_inset.top,
                },
            }),
        }
    }
}

#[inline(always)]
fn f32_max(a: f32, b: f32) -> f32 {
    a.max(b)
}
