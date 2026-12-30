//! Count lines across the blocks participating in one formatting context.
use apace_stylo_takia::CopyStyleGetters;
use style::values::generics::box_::MaxLinesKeyword;
use takia::{
    CollapsibleMarginSet, CoreStyle, Display, LayoutInput, LayoutOutput, ResolveOrZero, RunMode,
    compute_block_layout,
};

use super::{LayoutPassState, resolve_calc_value};
use crate::{NodeId, dom_node_id};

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
    last: Option<Target>,
}

impl Budget {
    pub(super) fn new(node: &crate::node::Node) -> Option<Self> {
        let styles = node.primary_styles()?;
        let clamp = &styles.get_box().line_clamp;
        if clamp.max_lines.is_none() || clamp.webkit_legacy || styles.is_multicol() {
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
                super::inline::balance_lines(&mut natural, width, visible);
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
            let independent = !style.is_block()
                || style.overflow().x.is_scroll_container()
                || style.overflow().y.is_scroll_container()
                || style.style.clone_float().is_floating();
            let offset = top + layout.location.y;
            let margin = margin.collapse_with_margin(layout.margin.bottom);
            let available = budget.height - offset - bottom - margin.resolve();
            let fits = layout.size.height <= available + 0.01;
            // Descendants overflowing a height-constrained box cannot
            // increase its contribution to the ancestor's auto height.
            let min_height = style
                .min_size()
                .height
                .resolve_or_zero(None, resolve_calc_value);
            if !fits
                && (independent || !style.size().height.is_auto() || min_height > available + 0.01)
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
        let output = compute_block_layout(self, node, measure, None);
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
        output
    }
}
