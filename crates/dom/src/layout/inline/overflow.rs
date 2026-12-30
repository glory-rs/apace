//! Resolve the inline-end marker after line breaking and alignment.
use apace_stylo_takia::CopyStyleGetters;
use apace_traits::node_id::NodeId;
use style::values::computed::Overflow;
use style::values::specified::box_::DisplayInside;
use style::values::specified::text::TextOverflowSide;

use crate::node::{OverflowMarker, TextBrush};
use crate::{BaseDocument, stylo_to_parley};

impl BaseDocument {
    pub(super) fn overflow_marker(
        &mut self,
        id: NodeId,
        layout: &parley::Layout<TextBrush>,
        width: f32,
    ) -> Option<Box<OverflowMarker>> {
        let node = &self.nodes[id];
        let owner = if node.is_anonymous() {
            node.parent?
        } else {
            id
        };
        let styles = self.nodes[owner].primary_styles()?;
        // Text in an anonymous flex/grid item is not a line of its parent.
        if styles.get_box().overflow_x == Overflow::Visible
            || !matches!(
                styles.clone_display().inside(),
                DisplayInside::Flow | DisplayInside::FlowRoot | DisplayInside::TableCell
            )
        {
            return None;
        }

        let overflow = &styles.get_text().text_overflow;
        let side = if layout.is_rtl() && !overflow.sides_are_logical {
            &overflow.first
        } else {
            &overflow.second
        };
        let text = match side {
            TextOverflowSide::Clip => return None,
            TextOverflowSide::Ellipsis => "…",
            TextOverflowSide::String(value) => value.as_ref(),
        };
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

        // A custom marker occupies one line. Treat forced breaks like a
        // segment break under normal white-space, even in a preformatted block.
        let mut style = stylo_to_parley::style(owner, &styles);
        style.white_space_collapse = parley::WhiteSpaceCollapse::Collapse;
        let mut fonts = self.font_ctx.lock().unwrap();
        let mut builder =
            self.layout_ctx
                .tree_builder(&mut fonts, self.viewport.scale(), true, &style);
        builder.set_base_direction(if layout.is_rtl() {
            parley::BaseDirection::Rtl
        } else {
            parley::BaseDirection::Ltr
        });
        const BREAKS: [char; 5] = ['\u{000b}', '\u{0085}', '\u{2028}', '\u{2029}', '\u{000c}'];
        if text.contains(BREAKS) {
            builder.push_text(&text.replace(BREAKS, "\n"));
        } else {
            builder.push_text(text);
        }
        let (mut marker, _) = builder.build();
        marker.break_all_lines(None);
        Some(Box::new(OverflowMarker {
            owner,
            width,
            layout: marker,
        }))
    }
}
