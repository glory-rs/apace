//! Count lines across the blocks participating in one formatting context.
use apace_stylo_takia::CopyStyleGetters;
#[cfg(feature = "writing-mode")]
use apace_stylo_takia::WritingModeExt;
use style::values::generics::box_::MaxLinesKeyword;
use takia::{
    CollapsibleMarginSet, CoreStyle, Display, LayoutInput, LayoutOutput, MaybeResolve,
    ResolveOrZero, RunMode, compute_block_layout,
};

use super::{LayoutPassState, resolve_calc_value};
use crate::{NodeId, dom_node_id};

// A fieldset establishes an independent formatting context. Its legend
// and anonymous content box do not expose their lines to either a clamp
// on the fieldset itself or a clamp further up the tree.
pub(super) fn is_fieldset(node: &crate::node::Node) -> bool {
    node.data
        .is_element_with_tag_name(&markup5ever::local_name!("fieldset"))
}

#[derive(Clone, Copy, PartialEq)]
pub(super) struct Target {
    pub owner: NodeId,
    pub id: NodeId,
    /// None denotes a break between boxes, with no inline marker.
    pub lines: Option<usize>,
}

pub(super) struct Budget {
    remaining: usize,
    height: f32,
    owner_height: Option<f32>,
    last: Option<Target>,
    #[cfg(feature = "floats")]
    has_float: bool,
}

impl Budget {
    pub(super) fn new(node: &crate::node::Node) -> Option<Self> {
        let styles = node.primary_styles()?;
        let clamp = &styles.get_box().line_clamp;
        if clamp.max_lines.is_none()
            || clamp.webkit_legacy
            || styles.get_column().is_multicol()
            || is_fieldset(node)
        {
            return None;
        }
        Some(Budget {
            remaining: clamp
                .max_lines
                .lines_value()
                .map_or(usize::MAX, |n| n.0 as usize),
            height: if matches!(clamp.max_lines.kw, MaxLinesKeyword::Auto) {
                0.
            } else {
                f32::INFINITY
            },
            last: None,
            owner_height: None,
            #[cfg(feature = "floats")]
            has_float: false,
        })
    }
}
impl LayoutPassState<'_> {
    // The first pass supplies actual line positions, including clearance, collapsed
    // margins and variable line heights. Independent formatting contexts are atomic.
    fn scan_lines(
        &self,
        owner: NodeId,
        id: NodeId,
        top: f32,
        bottom: f32,
        margin: CollapsibleMarginSet,
        budget: &mut Budget,
    ) -> bool {
        let node = &self.nodes[id];
        if node.flags.is_inline_root() {
            // Child border-box positions already include their parent's
            // insets. Only Parley lines are relative to the content box.
            let layout = node.unrounded_layout();
            let top = top + layout.border.top + layout.padding.top;
            let Some(text) = node
                .element_data()
                .and_then(|el| el.inline_layout_data.as_deref())
            else {
                return false;
            };
            let scale = text.layout.scale();
            // Find the clamp point before balancing the visible prefix. A
            // taller span can occupy a different line after balancing.
            let mut natural;
            let layout = if budget.height.is_finite()
                && text.layout.inline_boxes().len() == 0
                // A sibling float may narrow a text-only paragraph. A
                // full-width clone would lose the original exclusion slots.
                && !text.has_float_exclusions
                && (2..=6).contains(&text.content_lines())
                && node.primary_styles().is_some_and(|s| {
                    matches!(
                        s.get_inherited_text().text_wrap_style,
                        style::values::specified::text::TextWrapStyle::Balance
                    )
                }) {
                natural = text.layout.clone();
                let width = text.layout.layout_max_advance();
                natural.break_all_lines(Some(width));
                let available = (budget.height - top - bottom - margin.resolve()) * scale;
                let visible = natural
                    .lines()
                    .take(budget.remaining)
                    .take_while(|l| l.metrics().block_max_coord <= available + 0.01)
                    .count();
                // Balancing the retained lines may itself increase their
                // height. Check the resulting lines against the limit below.
                super::inline::balance_lines(&mut natural, width, visible, 0., None);
                &natural
            } else {
                &text.layout
            };
            for (index, line) in layout.lines().take(text.content_lines()).enumerate() {
                if budget.remaining == 0
                    || top + line.metrics().block_max_coord / scale + bottom + margin.resolve()
                        > budget.height + 0.01
                {
                    return true;
                }
                budget.remaining -= 1;
                budget.last = Some(Target {
                    owner,
                    id,
                    lines: Some(index + 1),
                });
            }
            return false;
        }
        let children = node.layout_children.borrow();
        for &child in children.as_deref().unwrap_or_default() {
            let item = &self.nodes[child];
            if item.is_out_of_flow() || item.takia_display() == Display::None {
                continue;
            }
            let layout = item.unrounded_layout();
            if budget.remaining == 0 && layout.size.height > 0. {
                return true;
            }
            let style = item.layout_style();
            // Floats may extend below the available height. Clip the
            // protruding part instead of discarding the entire float.
            if style.style.clone_float().is_floating() {
                #[cfg(feature = "floats")]
                {
                    budget.has_float = true;
                }
                continue;
            }
            let independent = !style.is_block()
                || is_fieldset(item)
                || style.overflow().x.is_scroll_container()
                || style.overflow().y.is_scroll_container();
            let offset = top + layout.location.y;
            // For an empty self-collapsing block, the border edge already
            // includes the top margin. Only the excess of an adjoining
            // positive bottom margin can extend the candidate boundary.
            let mut after = layout.margin.bottom;
            if !independent
                && !style.is_replaced()
                && layout.size.height == 0.
                && layout.margin.top > 0.
                && after > 0.
                && item
                    .layout_children
                    .borrow()
                    .as_ref()
                    .is_none_or(|ids| ids.is_empty())
                && !item.flags.is_inline_root()
            {
                after = (after - layout.margin.top).max(0.);
            }
            let margin = margin.collapse_with_margin(after);
            let available = budget.height - offset - bottom - margin.resolve();
            let fits = layout.size.height <= available + 0.01;
            // Descendants overflowing a height-constrained box cannot
            // increase its contribution to the ancestor's auto height.
            let min_height = style
                .min_size()
                .height
                .resolve_or_zero(None, resolve_calc_value);
            // A max-height budget is not a percentage basis. Only the
            // owner can have a definite height here: a definite descendant
            // either fits atomically or stops the scan at its start edge.
            let basis = if id == owner {
                budget.owner_height
            } else {
                None
            };
            if !fits
                && (independent
                    || min_height > available + 0.01
                    || style
                        .size()
                        .height
                        .maybe_resolve(basis, resolve_calc_value)
                        .is_some())
            {
                return true;
            }
            if independent {
                if budget.height.is_finite() {
                    budget.last = Some(Target {
                        owner,
                        id: child,
                        lines: None,
                    });
                }
                continue;
            }

            // Adjoining bottom margins collapse until padding or a border
            // separates the child from its parent.
            let inset = layout.padding.bottom + layout.border.bottom;
            let (bottom, margin) = if inset > 0. {
                (
                    bottom + inset + margin.resolve(),
                    CollapsibleMarginSet::ZERO,
                )
            } else {
                (bottom, margin)
            };
            let previous = budget.last;
            let height = budget.height;
            // A fitting child can still supply the final line and its
            // ellipsis. Only its external size contributes to the limit.
            if fits {
                budget.height = f32::INFINITY;
            }
            let exceeded = self.scan_lines(owner, child, offset, bottom, margin, budget);
            budget.height = height;
            if exceeded {
                return true;
            }
            if budget.height.is_finite() && previous == budget.last && fits {
                budget.last = Some(Target {
                    owner,
                    id: child,
                    lines: None,
                });
            }
        }
        false
    }

    pub(super) fn layout_clamped_blocks(
        &mut self,
        node: takia::NodeId,
        inputs: LayoutInput,
        mut budget: Budget,
    ) -> LayoutOutput {
        let owner = dom_node_id(node);

        let measure = LayoutInput {
            run_mode: RunMode::PerformLayout,
            ..inputs
        };
        let full = compute_block_layout(self, node, measure, None);
        let style = self.nodes[owner].layout_style();
        budget.owner_height = inputs.known_dimensions.height.or_else(|| {
            style
                .size()
                .height
                .maybe_resolve(inputs.parent_size.height, resolve_calc_value)
        });
        let bottom = style
            .padding()
            .resolve_or_zero(inputs.parent_size.width, resolve_calc_value)
            .bottom
            + style
                .border()
                .resolve_or_zero(inputs.parent_size.width, resolve_calc_value)
                .bottom;
        drop(style);
        budget.height += full.size.height;
        if !self.scan_lines(
            owner,
            owner,
            0.,
            bottom,
            CollapsibleMarginSet::ZERO,
            &mut budget,
        ) {
            return full;
        }
        // A limit shorter than the first box leaves an empty container.
        let target = budget.last.unwrap_or(Target {
            id: owner,
            owner,
            lines: None,
        });

        // Lay out the retained prefix again. Only the path to the last line
        // changes. Keep these shortened results out of the normal child caches.
        let mut restore = Vec::new();
        let mut child = target.id;
        loop {
            let parent = if child == owner {
                owner
            } else {
                self.nodes[child].layout_parent.get().unwrap()
            };
            self.nodes[child].clear_layout_cache();
            let children = self.nodes[parent].layout_children.borrow();
            let ids = children.as_ref().unwrap();
            let end = if child == owner {
                0
            } else {
                ids.iter().position(|id| *id == child).unwrap() + 1
            };
            let mut kept = ids.clone();
            kept.truncate(end);
            for &sibling in &ids[end..] {
                if self.nodes[sibling].is_out_of_flow() {
                    kept.push(sibling);
                }
            }
            drop(children);
            let old = self.nodes[parent].layout_children.replace(Some(kept));
            restore.push((parent, child, old, end));
            if parent == owner {
                break;
            }
            child = parent;
        }
        let previous = self.clamp_target.replace(target);
        // The retained prefix is laid out in a fresh formatting context,
        // but its block end is determined by in-flow content. Treat it as
        // a child of that context to keep a protruding float from extending
        // the root's intrinsic height past the clamp boundary.
        #[cfg(feature = "floats")]
        let mut bfc = takia::BlockFormattingContext::new();
        #[cfg(feature = "floats")]
        let mut root = bfc.root_block_context();
        #[cfg(feature = "floats")]
        let mut prefix = {
            root.set_width(full.size.width);
            root.sub_context(0., [0., 0.])
        };
        #[cfg(feature = "floats")]
        let context = budget.has_float.then_some(&mut prefix);
        #[cfg(not(feature = "floats"))]
        let context = None;
        let mut output = compute_block_layout(self, node, measure, context);
        self.clamp_target = previous;
        for (parent, child, old, end) in restore {
            self.nodes[child].clear_layout_cache();
            for &sibling in &old.as_ref().unwrap()[end..] {
                if !self.nodes[sibling].is_out_of_flow() {
                    self.nodes[sibling].layout_data_mut().clamped_out = true;
                }
            }
            self.nodes[parent].layout_children.replace(old);
        }
        // The shortened layout omits entire sibling subtrees. An out-of-flow
        // descendant that bubbled past such a subtree still belongs to this
        // container or an ancestor. Keep its original static position. Boxes
        // claimed inside the subtree never reach this list.
        for candidate in full.oof_candidates.iter() {
            let mut parent = self.nodes[dom_node_id(candidate.node)].layout_parent.get();
            while let Some(id) = parent {
                if id == owner {
                    break;
                }
                if self.nodes[id].layout_data().clamped_out {
                    output.oof_candidates.push(*candidate);
                    break;
                }
                parent = self.nodes[id].layout_parent.get();
            }
        }
        output
    }
}

impl crate::node::Node {
    /// Unshaped block-end content edge, in the float parent's coordinates.
    /// A float belongs to its nearest formatting context and must not be
    /// clipped by a clamp outside that context.
    pub fn float_clamp_clip(&self) -> Option<kurbo::Rect> {
        if !self.primary_styles()?.clone_float().is_floating() {
            return None;
        }
        let mut offset = takia::Point::<f32>::ZERO;
        let mut parent = self.layout_parent.get();
        while let Some(id) = parent {
            let node = self.tree().get(id)?;
            let style = node.primary_styles()?;
            let layout = node.final_layout();
            let clamp = &style.get_box().line_clamp;
            if !clamp.max_lines.is_none()
                && !clamp.webkit_legacy
                && !style.get_column().is_multicol()
                && matches!(node.takia_display(), Display::Block | Display::FlowRoot)
            {
                // Final layout coordinates are physical. Clip only the
                // block-end side, which may be the left edge in vertical-rl.
                let inf = f64::INFINITY;
                #[cfg(feature = "writing-mode")]
                {
                    let wm = node.layout_data().writing_mode;
                    if wm.swaps_axes() {
                        return Some(if wm.block_left_is_end() {
                            let left = layout.padding.left + layout.border.left - offset.x;
                            kurbo::Rect::new(f64::from(left), -inf, inf, inf)
                        } else {
                            let right = layout.size.width
                                - layout.padding.right
                                - layout.border.right
                                - offset.x;
                            kurbo::Rect::new(-inf, -inf, f64::from(right), inf)
                        });
                    }
                }
                let bottom =
                    layout.size.height - layout.padding.bottom - layout.border.bottom - offset.y;
                return Some(kurbo::Rect::new(-inf, -inf, inf, f64::from(bottom)));
            }
            if node.takia_display() != Display::Block
                || style.clone_float().is_floating()
                || node.is_out_of_flow()
                || style.get_box().overflow_x.is_scrollable()
                || node
                    .layout_style()
                    .contain()
                    .establishes_independent_formatting_context()
            {
                return None;
            }
            offset.x += layout.location.x;
            offset.y += layout.location.y;
            parent = node.layout_parent.get();
        }
        None
    }
}
