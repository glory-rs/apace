//! Count lines across the blocks participating in one formatting context.
use apace_stylo_takia::CopyStyleGetters;
use style::values::generics::box_::MaxLinesKeyword;
use takia::{
    CollapsibleMarginSet, CoreStyle, Display, LayoutInput, LayoutOutput, ResolveOrZero, RunMode,
    compute_block_layout,
};

use super::{LayoutPassState, resolve_calc_value};
use crate::{NodeId, dom_node_id};

#[derive(Clone, Copy)]
pub(super) struct Target {
    pub owner: NodeId,
    pub id: NodeId,
    pub lines: usize,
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
            for (index, line) in text.layout.lines().take(text.content_lines()).enumerate() {
                if budget.remaining == 0
                    || (budget.last.is_some()
                        && top + line.metrics().block_max_coord / scale + bottom + margin.resolve()
                            > budget.height + 0.01)
                {
                    return true;
                }
                budget.remaining -= 1;
                budget.last = Some(Target {
                    owner,
                    id,
                    lines: index + 1,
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
            if budget.last.is_some()
                && (independent || !style.size().height.is_auto())
                && offset + layout.size.height + bottom + margin.resolve() > budget.height + 0.01
            {
                return true;
            }
            if independent {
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
            if self.scan_lines(owner, child, offset, bottom, margin, budget) {
                return true;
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
        let Some(target) = budget.last else {
            return full;
        };

        // Lay out the retained prefix again. Only the path to the last line
        // changes. Keep these shortened results out of the normal child caches.
        let mut restore = Vec::new();
        let mut child = target.id;
        while child != owner {
            let parent = self.nodes[child].layout_parent.get().unwrap();
            self.nodes[child].clear_layout_cache();
            let children = self.nodes[parent].layout_children.borrow();
            let ids = children.as_ref().unwrap();
            let end = ids.iter().position(|id| *id == child).unwrap() + 1;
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
