//! Export block-axis baselines after wrappers have positioned their children.
use apace_stylo_takia::CopyStyleGetters;
use markup5ever::local_name;
use takia::{CoreStyle as _, Display, NodeId, ResolveOrZero};

use super::{LayoutPassState, resolve_calc_value};

impl LayoutPassState<'_> {
    // Balance a sequence of unfragmented block children at block boundaries.
    // Taller or breakable contents still require fragmentainer layout.
    pub(super) fn balance_block_columns(
        &mut self,
        id: NodeId,
        inputs: takia::LayoutInput,
        output: &mut takia::LayoutOutput,
    ) {
        use style::values::computed::ColumnCount;
        let node = self.node_from_id(id);
        if node.flags.is_inline_root()
            || !matches!(node.takia_display(), Display::Block | Display::FlowRoot)
        {
            return;
        }
        let Some(style) = node.primary_styles() else {
            return;
        };
        let ColumnCount::Integer(cols) = style.get_column().column_count else {
            return;
        };
        if style.get_column().column_fill == style::values::computed::ColumnFill::Auto {
            return;
        }
        let count = cols.0 as usize;
        if count < 2 || inputs.known_dimensions.height.is_some() {
            return;
        }
        let gap = match &style.get_position().column_gap {
            style::values::generics::length::GenericLengthPercentageOrNormal::Normal => {
                style.get_font().font_size.used_size().px()
            }
            v => apace_stylo_takia::convert::gap(v)
                .resolve_or_zero(Some(output.size.width), resolve_calc_value),
        };
        drop(style);
        let style = self.child_layout_style(node);
        if !style.size().height.is_auto() {
            return;
        }
        let pb = style
            .padding()
            .resolve_or_zero(inputs.parent_size.width, resolve_calc_value)
            + style
                .border()
                .resolve_or_zero(inputs.parent_size.width, resolve_calc_value);
        drop(style);
        let children = node.layout_children.borrow().clone().unwrap_or_default();
        if children.len() < count {
            return;
        }
        let mut heights = Vec::with_capacity(children.len());
        for &child in &children {
            let n = &self.nodes[child];
            if n.is_out_of_flow()
                || n.primary_styles()
                    .is_some_and(|s| s.clone_float().is_floating())
            {
                return;
            }
            let data = n.layout_data();
            let l = &data.unrounded_layout;
            if data.baselines.first.is_none()
                || l.margin.vertical_axis_sum() != 0.
                || l.size.height <= 0.
            {
                return;
            }
            heights.push(l.size.height);
        }
        let total = heights.iter().sum::<f32>();
        if (total + pb.vertical_axis_sum() - output.size.height).abs() > 0.01 {
            return;
        }
        let mut low = heights.iter().copied().fold(total / count as f32, f32::max);
        let mut high = total;
        for _ in 0..24 {
            let limit = (low + high) / 2.;
            let mut used = 1;
            let mut pos = 0.;
            for &height in &heights {
                if pos + height > limit {
                    used += 1;
                    pos = 0.;
                }
                pos += height;
            }
            if used > count {
                low = limit;
            } else {
                high = limit;
            }
        }
        let inner = output.size.width - pb.horizontal_axis_sum();
        if inputs.known_dimensions.width.is_none() {
            let width = inner * count as f32 + gap * (count - 1) as f32;
            output.size.width = pb.horizontal_axis_sum()
                + width.min(inputs.available_space.width.into_option().unwrap_or(width));
        }
        let width = (output.size.width - pb.horizontal_axis_sum() - gap * (count - 1) as f32)
            / count as f32;
        if width <= 0. {
            return;
        }
        let mut y = 0.;
        let mut col = 0;
        let mut extent = 0f32;
        for (&child, height) in children.iter().zip(heights) {
            if y + height > high {
                col += 1;
                y = 0.;
            }
            let data = self.nodes[child].layout_data_mut();
            let l = &mut data.unrounded_layout;
            l.location.x = pb.left + (width + gap) * col as f32;
            l.location.y = pb.top + y;
            output.baselines.last = data
                .baselines
                .last
                .or(data.baselines.first)
                .map(|b| l.location.y + b);
            y += height;
            extent = extent.max(y);
        }
        output.size.height = pb.vertical_axis_sum() + extent;
    }

    // The first in-flow legend straddles the block-start border. The
    // fieldset exports the baselines of the remaining content.
    pub(super) fn place_legend(
        &mut self,
        id: NodeId,
        inputs: takia::LayoutInput,
        output: &mut takia::LayoutOutput,
    ) {
        let node = self.node_from_id(id);
        let children = node.layout_children.borrow().clone().unwrap_or_default();
        let Some(&legend) = children.iter().find(|&&child| {
            self.nodes[child]
                .data
                .is_element_with_tag_name(&local_name!("legend"))
                && !self.nodes[child].is_out_of_flow()
                && !self.nodes[child]
                    .primary_styles()
                    .is_some_and(|s| s.clone_float().is_floating())
        }) else {
            return;
        };
        if children.len() == 1 {
            return;
        }
        let style = self.child_layout_style(node);
        let auto_height = style.size().height.is_auto() && inputs.known_dimensions.height.is_none();
        let border = style
            .border()
            .resolve_or_zero(inputs.parent_size.width, resolve_calc_value)
            .top;
        let vertical = style.style.writing_mode.is_text_vertical();
        drop(style);
        let layout = self.nodes[legend].unrounded_layout_mut();
        let height = layout.size.height;
        let old_end = layout.location.y + height;
        layout.location.y = (border - height).max(0.) / 2.;
        let overlap = border.min(height);
        if auto_height {
            output.size.height -= overlap;
            if let Some(area) = &mut output.oof_positioning_area {
                area.size.height = (area.size.height - overlap).max(0.);
            }
        }
        let mut first = None;
        let mut last = None;
        for child in children {
            if child == legend || self.nodes[child].is_out_of_flow() {
                continue;
            }
            let data = self.nodes[child].layout_data_mut();
            let l = &mut data.unrounded_layout;
            l.location.y += if l.location.y < old_end {
                height - overlap
            } else {
                -overlap
            };
            let fallback = if vertical {
                l.size.height * 0.5
            } else {
                l.size.height
            };
            first.get_or_insert(l.location.y + data.baselines.first.unwrap_or(fallback));
            last = Some(
                l.location.y
                    + data
                        .baselines
                        .last
                        .or(data.baselines.first)
                        .unwrap_or(fallback),
            );
        }
        output.baselines = takia::Baselines { first, last };
    }

    // Takia exposes a first baseline for block, flex and grid containers.
    // Keep the endmost in-flow child's last baseline as well. Final positions
    // include padding and alignment and survive cached child layouts.
    pub(super) fn export_baselines(&mut self, id: NodeId, output: &mut takia::LayoutOutput) {
        let node = self.node_from_id(id);
        if !node.flags.is_inline_root()
            && output.baselines.last.is_none()
            && output.baselines.first.is_some()
        {
            let children = node.layout_children.borrow();
            let mut last = None;
            for &child in children.as_deref().into_iter().flatten() {
                let child = &self.nodes[child];
                if child.is_out_of_flow()
                    || child
                        .primary_styles()
                        .is_some_and(|s| s.clone_float().is_floating())
                {
                    continue;
                }
                let Some(data) = child.try_layout_data() else {
                    continue;
                };
                if data.clamped_out {
                    continue;
                }
                if let Some(b) = data.baselines.last.or(data.baselines.first) {
                    let y = data.unrounded_layout.location.y + b;
                    last = Some(last.map_or(y, |v: f32| v.max(y)));
                }
            }
            output.baselines.last = last;
        }
        // Takia synthesizes a missing item baseline at the bottom. In a
        // vertical flex/grid this is the center of the item's border box.
        if output.baselines.first.is_none()
            && node.layout_parent.get().is_some_and(|parent| {
                matches!(
                    self.nodes[parent].takia_display(),
                    Display::Flex | Display::Grid
                )
            })
            && node.primary_styles().is_some_and(|s| {
                s.writing_mode.is_text_vertical()
                    && !s
                        .get_box()
                        .slow_clone_contain()
                        .contains(style::values::computed::Contain::LAYOUT)
            })
        {
            output.baselines.first = Some(output.size.height / 2.);
        }
        if let Some(data) = self.node_from_id_mut(id).try_layout_data_mut() {
            data.baselines = output.baselines;
        }
    }
}
