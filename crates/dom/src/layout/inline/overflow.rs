//! Resolve the inline-end marker after line breaking and alignment.
use apace_stylo_takia::{CopyStyleGetters, WritingModeExt};
use apace_traits::node_id::NodeId;
use style::values::computed::Overflow;
use style::values::generics::box_::{BlockEllipsis, MaxLinesKeyword};
use style::values::specified::box_::DisplayInside;
use style::values::specified::text::TextOverflowSide;

use crate::node::{OverflowMarker, TextBrush};
use crate::{BaseDocument, stylo_to_parley};

const BREAKS: [char; 5] = ['\u{000b}', '\u{0085}', '\u{2028}', '\u{2029}', '\u{000c}'];

// A segment break in a custom overflow marker collapses to a
// space, except between East Asian characters which need no separator.
// Korean syllables and pictographs are wide too but keep the separator.
fn collapse_marker_breaks(text: &str, block: bool) -> String {
    use icu_properties::props::{EastAsianWidth, ExtendedPictographic, Script};
    use icu_properties::{CodePointMapData, CodePointSetData};

    let width = CodePointMapData::<EastAsianWidth>::new();
    let script = CodePointMapData::<Script>::new();
    let pictographs = CodePointSetData::new::<ExtendedPictographic>();
    let joins = |ch| {
        matches!(
            width.get(ch),
            EastAsianWidth::Fullwidth | EastAsianWidth::Wide | EastAsianWidth::Halfwidth
        ) && script.get(ch) != Script::Hangul
            && !pictographs.contains(ch)
    };

    let mut result = String::with_capacity(text.len());
    let mut pending = false;
    for ch in text.chars() {
        if matches!(ch, '\r' | '\n') || BREAKS.contains(&ch) {
            pending = true;
            continue;
        }
        if pending {
            if ch == ' ' || ch == '\t' {
                continue;
            }
            let left = result.trim_end_matches([' ', '\t']).len();
            result.truncate(left);
            if let Some(prev) = result.chars().next_back() {
                let omit = prev == '\u{200b}' || ch == '\u{200b}' || (joins(prev) && joins(ch));
                if !omit {
                    result.push(' ');
                }
            } else if block {
                // A block marker continues the retained text. A leading
                // break separates that text from the marker's first word.
                result.push(' ');
            }
            pending = false;
        }
        result.push(ch);
    }
    if block && pending {
        result.truncate(result.trim_end_matches([' ', '\t']).len());
        result.push(' ');
    }
    result
}

pub(super) fn has_line_clamp(
    node: &crate::node::Node,
    style: &style::properties::ComputedValues,
) -> bool {
    let clamp = &style.get_box().line_clamp;
    !clamp.max_lines.is_none()
        && !clamp.webkit_legacy
        && !style.get_column().is_multicol()
        && !crate::layout::clamp::is_fieldset(node)
        // Use the same inner display as box construction. An input button
        // lays out a value label even when its specified display is flex.
        && matches!(
            node.display_style().map(|d| d.inside()),
            Some(DisplayInside::Flow | DisplayInside::FlowRoot | DisplayInside::TableCell)
        )
}

impl BaseDocument {
    /// Intersect a line count with the lines fitting the definite content
    /// height for auto clamping. A short container can suppress all lines.
    pub(super) fn clamped_lines(
        &self,
        id: NodeId,
        layout: &parley::Layout<TextBrush>,
        count: usize,
        height: Option<f32>,
        end_trim: &impl Fn(&parley::Line<'_, TextBrush>) -> f32,
    ) -> Option<usize> {
        let style = self.nodes[id].primary_styles()?;
        let clamp = &style.get_box().line_clamp;
        if !has_line_clamp(&self.nodes[id], &style) {
            return None;
        }
        let mut limit = clamp
            .max_lines
            .lines_value()
            .map_or(count, |n| n.0 as usize);
        if matches!(clamp.max_lines.kw, MaxLinesKeyword::Auto)
            && let Some(height) = height
        {
            let fit = layout
                .lines()
                .take(limit)
                .take_while(|line| line.metrics().block_max_coord - end_trim(line) <= height + 0.01)
                .count();
            limit = limit.min(fit);
        }
        (limit < count).then_some(limit)
    }

    // A generated pseudo-element has its own box style even though it uses
    // anonymous node storage. Only a layout wrapper borrows its parent's
    // overflow policy.
    fn overflow_owner(&self, id: NodeId) -> Option<NodeId> {
        let node = &self.nodes[id];
        if !node.is_anonymous() {
            return Some(id);
        }
        let parent = node.parent?;
        let origin = &self.nodes[parent];
        if origin.before() == Some(id) || origin.after() == Some(id) {
            Some(id)
        } else {
            Some(parent)
        }
    }

    pub(super) fn overflow_marker(
        &mut self,
        id: NodeId,
        layout: &parley::Layout<TextBrush>,
        width: f32,
    ) -> Option<Box<OverflowMarker>> {
        let owner = self.overflow_owner(id)?;
        let styles = self.nodes[owner].primary_styles()?.clone();
        // Text in an anonymous flex/grid item is not a line of its parent.
        let overflow = if styles.writing_mode.swaps_axes() {
            styles.get_box().overflow_y
        } else {
            styles.get_box().overflow_x
        };
        if overflow == Overflow::Visible
            || !matches!(
                styles.clone_display().inside(),
                DisplayInside::Flow
                    | DisplayInside::FlowRoot
                    | DisplayInside::TableCell
                    | DisplayInside::WebkitBox
            )
        {
            return None;
        }

        let text = Self::marker_text(&styles, layout.is_rtl())?;
        if !layout.lines().any(|line| {
            let m = line.metrics();
            let left = m.inline_min_coord + m.offset;
            if layout.is_rtl() {
                left + m.hanging_advance < m.inline_min_coord.max(0.0) - 0.5
            } else {
                left + m.advance - m.hanging_advance > m.inline_max_coord.min(width) + 0.5
            }
        }) {
            return None;
        }

        self.shape_marker(owner, layout.is_rtl(), width, text, &styles, false)
    }

    fn marker_text(styles: &style::properties::ComputedValues, rtl: bool) -> Option<&str> {
        let overflow = &styles.get_text().text_overflow;
        let side = if rtl && !overflow.sides_are_logical {
            &overflow.first
        } else {
            &overflow.second
        };
        match side {
            TextOverflowSide::Clip => None,
            TextOverflowSide::Ellipsis => Some("…"),
            TextOverflowSide::String(value) => Some(value.as_ref()),
        }
    }

    pub(in crate::layout) fn editor_marker(
        &mut self,
        id: NodeId,
        width: f32,
    ) -> Option<Box<OverflowMarker>> {
        let styles = self.nodes[id].primary_styles()?.clone();
        let rtl = self.nodes[id]
            .element_data()?
            .text_input_data()?
            .display_editor()
            .try_layout()?
            .is_rtl();
        // Value edits do not necessarily reflow the control. Resolve the
        // marker here and test each current line for overflow at paint time.
        let text = Self::marker_text(&styles, rtl)?;
        self.shape_marker(id, rtl, width, text, &styles, false)
    }

    pub(super) fn block_ellipsis(
        &mut self,
        owner: NodeId,
        id: NodeId,
        rtl: bool,
        width: f32,
        hyphenated: bool,
    ) -> Option<Box<OverflowMarker>> {
        let styles = self.nodes[id].primary_styles()?.clone();
        let clamp_style = self.nodes[owner].primary_styles()?.clone();
        let text = match &clamp_style.get_box().line_clamp.block_ellipsis {
            BlockEllipsis::NoEllipsis => return None,
            BlockEllipsis::Ellipsis => "…",
            BlockEllipsis::String(value) if value.as_ref().is_empty() => return None,
            BlockEllipsis::String(value) => value.as_ref(),
        };
        let combined;
        let text = if hyphenated {
            use style::values::computed::HyphenateCharacter;
            let hyphen = match &styles.get_inherited_text().hyphenate_character {
                HyphenateCharacter::Auto => "\u{2010}",
                HyphenateCharacter::String(s) => s.as_ref(),
            };
            combined = format!("{hyphen}{text}");
            combined.as_str()
        } else {
            text
        };
        self.shape_marker(id, rtl, width, text, &styles, true)
    }

    // Fit the block marker at its original width before applying text-overflow.
    // The inline cut must not bring back a word displaced by the block marker.
    pub(super) fn block_marker_overflow(
        &mut self,
        marker: &OverflowMarker,
        cut: crate::node::TextCut,
    ) -> Option<Box<(crate::node::TextCut, OverflowMarker)>> {
        let width = cut.marker_width;
        let excess = marker.layout.full_width() - width;
        if width <= 0. || excess <= 0.5 {
            return None;
        }
        let id = self.overflow_owner(marker.owner)?;
        let styles = self.nodes[id].primary_styles()?.clone();
        if styles.get_box().overflow_x == Overflow::Visible {
            return None;
        }
        let text = Self::marker_text(&styles, cut.rtl)?;
        let inline = self.shape_marker(id, cut.rtl, width, text, &styles, false)?;
        let scroll = if cut.rtl { excess } else { 0. };
        let inner = inline.view(cut.rtl, scroll).cut(&marker.layout.get(0)?)?;
        Some(Box::new((inner, *inline)))
    }

    fn shape_marker(
        &mut self,
        owner: NodeId,
        rtl: bool,
        width: f32,
        text: &str,
        styles: &style::properties::ComputedValues,
        block: bool,
    ) -> Option<Box<OverflowMarker>> {
        // A custom marker occupies one line. Treat forced breaks like a
        // segment break under normal white-space, even in a preformatted block.
        let mut style = stylo_to_parley::style(owner, styles);
        style.white_space_collapse = if block {
            parley::WhiteSpaceCollapse::Preserve
        } else {
            parley::WhiteSpaceCollapse::Collapse
        };
        let mut fonts = self.font_ctx.lock().unwrap();
        let mut builder =
            self.layout_ctx
                .tree_builder(&mut fonts, self.viewport.scale(), true, &style);
        builder.set_base_direction(if rtl {
            parley::BaseDirection::Rtl
        } else {
            parley::BaseDirection::Ltr
        });
        if text.contains(BREAKS) || text.contains(['\r', '\n']) {
            builder.push_text(&collapse_marker_breaks(text, block));
        } else {
            builder.push_text(text);
        }
        let (mut marker, _) = builder.build();
        marker.break_all_lines(None);
        Some(Box::new(OverflowMarker {
            owner,
            width,
            layout: marker,
            inline_end: None,
        }))
    }
}
