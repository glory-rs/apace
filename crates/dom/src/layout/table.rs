use std::ops::Range;
use std::sync::Arc;

use apace_stylo_takia::CopyStyleGetters;
use apace_traits::node_id::NodeId;
use atomic_refcell::AtomicRefCell;
use markup5ever::local_name;
use style::Atom;
use style::computed_values::border_collapse::T as BorderCollapse;
use style::computed_values::table_layout::T as TableLayout;
use style::logical_geometry::WritingMode;
use style::properties::ComputedValues;
use style::properties::style_structs::Border;
use style::servo_arc::Arc as ServoArc;
use style::typed_om::NumericBaseType;
use style::values::computed::calc::CalcPercentageLeaf;
use style::values::computed::length_percentage::{
    CalcLengthPercentage, CalcNode, ComputedLeaf, Unpacked as UnpackedLengthPercentage,
};
use style::values::computed::{Length, LengthPercentage};
use style::values::generics::Optional;
use style::values::specified::box_::{DisplayInside, DisplayOutside};
use style_traits::values::specified::AllowedNumericType;
use takia::{
    DetailedGridInfo, LayoutPartialTree as _, ResolveOrZero, TrackSizingFunction, style_helpers,
};

use super::damage::{CONSTRUCT_BOX, CONSTRUCT_DESCENDENT, CONSTRUCT_FC};
use super::resolve_calc_value;
use crate::BaseDocument;
use crate::layout::LayoutPassState;

pub struct TableTreeWrapper<'a, 'doc> {
    pub(crate) doc: &'a mut LayoutPassState<'doc>,
    pub(crate) ctx: Arc<TableContext>,
}

#[derive(Debug)]
pub struct CollapsedEdges {
    pub visible: takia::Rect<bool>,
    /// Group boundaries continue through unoccupied cells of a short row.
    pub group: takia::Rect<bool>,
}

// Deliberately not `Clone`: `style` may hold raw pointers into `calc_values`.
#[derive(Debug)]
pub struct TableContext {
    pub style: takia::Style<Atom>,
    pub cells: Vec<TableCell>,
    pub(super) captions_only: bool,
    pub(super) captions: Vec<NodeId>,
    /// Absolutely positioned descendants of the table's row groups and rows (and of the
    /// table itself). They take no part in the table grid.
    pub oof_children: Vec<(NodeId, takia::Position)>,
    pub rows: Vec<TableRow>,
    pub columns: Vec<TableColumn>,
    pub computed_grid_info: AtomicRefCell<Option<DetailedGridInfo<Atom>>>,
    pub border_style: Option<ServoArc<Border>>,
    /// Physical border segments for non-uniform collapsed grids, in cell order.
    pub collapsed_edges: Vec<CollapsedEdges>,
    pub physical_gap: takia::Size<f32>,
    pub border_collapse: BorderCollapse,
    /// Backing storage for `calc()` track sizes synthesised by the table layout code.
    /// Takia stores calc values as raw pointers, so these must outlive the `style`.
    #[allow(dead_code)]
    calc_values: Vec<LengthPercentage>,
}

// #[derive(Debug, Clone, Eq, PartialEq)]
// pub enum TableItemKind {
//     Row,
//     Cell,
// }

#[derive(Debug, Clone)]
pub struct TableCell {
    // kind: TableItemKind,
    pub node_id: NodeId,
    /// Index (into `TableContext::rows`) of the row the cell originates in
    pub row: u16,
    /// Index of the column the cell originates in
    pub column: u16,
    measure_contents: bool,
    style: takia::Style<Atom>,
}

impl TableCell {
    fn spans(&self) -> (usize, usize) {
        let takia::GridPlacement::Span(rows) = self.style.grid_row.end else {
            unreachable!()
        };
        let takia::GridPlacement::Span(cols) = self.style.grid_column.end else {
            unreachable!()
        };
        (usize::from(rows), usize::from(cols))
    }

    // A definite cell height contributes a minimum to its row. Measure
    // contents without clipping them to that minimum, then stretch the cell
    // to the full grid area so the trailing rule cannot cut through it.
    fn stretch_to_rows(&mut self) {
        let style = &mut self.style;
        if style.size.height.tag() == takia::CompactLength::LENGTH_TAG {
            self.measure_contents = true;
            let height = style.size.height.value();
            if style.min_size.height.is_auto()
                || style.min_size.height.into_raw().tag() == takia::CompactLength::LENGTH_TAG
                    && style.min_size.height.into_raw().value() < height
            {
                style.min_size.height = style_helpers::length(height);
            }
            style.size.height = style_helpers::auto();
            style.max_size.height = style_helpers::auto();
        }
    }
}

// Takia limits the positive half of its grid to 10,000 tracks per axis.
// Bound both the explicit templates and the placements before converting to
// its signed line numbers. Cells outside this range have no distinct track.
const MAX_TRACKS: usize = 10_000;
const MAX_COLSPAN: usize = 1_000;

fn table_span(value: Option<&str>, max: usize) -> usize {
    let Some(value) = value else { return 1 };
    let digits = value
        .trim_ascii_start()
        .strip_prefix('+')
        .unwrap_or(value.trim_ascii_start());
    digits
        .bytes()
        .take_while(u8::is_ascii_digit)
        .fold(0, |n, digit| (n * 10 + usize::from(digit - b'0')).min(max))
        .max(1)
}

/// The first row that may reuse each column. Starting a row is constant time.
#[derive(Debug, Default)]
struct ColumnCursor {
    col: usize,
    free_at: Vec<usize>,
}

impl ColumnCursor {
    /// Find a contiguous run in source order and reserve it for the complete
    /// row span. A later narrow cell must not backfill a gap we skipped.
    fn place(&mut self, row: usize, colspan: usize, rowspan: usize) -> Option<u16> {
        loop {
            let end = self.col.checked_add(colspan)?;
            if end > MAX_TRACKS {
                self.col = MAX_TRACKS;
                return None;
            }
            if self.free_at.len() < end {
                self.free_at.resize(end, 0);
            }
            let run = &mut self.free_at[self.col..end];
            if let Some(offset) = run.iter().rposition(|&free| free > row) {
                self.col += offset + 1;
                continue;
            }
            run.fill(row + rowspan);
            let column = self.col;
            self.col = end;
            return Some(column as u16);
        }
    }
}

#[derive(Debug, Clone)]
pub struct TableColumn {
    pub node_id: NodeId,
    /// The column group (if any) that contains the column
    pub group: Option<NodeId>,
}

#[derive(Debug, Clone)]
pub struct TableRow {
    // kind: TableItemKind,
    pub node_id: NodeId,
    /// The row group (if any) that contains the row
    pub group: Option<NodeId>,
    /// The row's specified `height`, if it is a length
    pub height: Option<f32>,
    /// Whether the row or any cell originating in it (and spanning only this row) has a
    /// specified length `height`. Such rows do not receive excess table height when there
    /// are unconstrained rows to receive it instead.
    pub is_constrained: bool,
}

/// The writing mode the table's grid runs in (the table's own)
#[cfg_attr(not(feature = "writing-mode"), allow(unused_variables))]
fn table_wm(doc: &BaseDocument, table_root_node_id: NodeId) -> WritingMode {
    #[cfg(feature = "writing-mode")]
    {
        if doc.try_root_element().map(|root| root.id) == Some(table_root_node_id) {
            doc.root_layout_wm(table_root_node_id)
        } else {
            doc.nodes[table_root_node_id].writing_mode()
        }
    }
    #[cfg(not(feature = "writing-mode"))]
    {
        WritingMode::empty()
    }
}

/// Convert a table part's style into the table's writing mode
fn table_takia_style(
    style: &ComputedValues,
    table_wm: WritingMode,
    scale: f32,
) -> takia::Style<Atom> {
    let mut style = apace_stylo_takia::TakiaStyloStyle::new_in(style, Default::default(), table_wm);
    style.device_scale = Some(scale);
    style.into()
}

/// Build a `calc(<percent> + <length>)` track sizing function. The calc value is
/// boxed and stored in `calc_values` so that the raw pointer Takia holds stays valid.
fn percent_plus_length(
    calc_values: &mut Vec<LengthPercentage>,
    percent: f32,
    length: f32,
) -> TrackSizingFunction {
    let node = CalcNode::Sum(
        vec![
            CalcNode::Leaf(ComputedLeaf::Percentage(CalcPercentageLeaf::new(
                percent,
                Optional::Some(NumericBaseType::Length),
            ))),
            CalcNode::Leaf(ComputedLeaf::Length(Length::new(length))),
        ]
        .into(),
    );
    let value = LengthPercentage::new_calc(node, AllowedNumericType::NonNegative);
    let dim = match value.unpack() {
        UnpackedLengthPercentage::Calc(calc) => {
            let ptr = calc as *const CalcLengthPercentage as *const ();
            // SAFETY: the pointer targets the heap allocation owned by `value`, which
            // is kept alive by `calc_values` for as long as the TableContext exists.
            unsafe { takia::Dimension::from_raw(takia::CompactLength::calc(ptr)) }
        }
        UnpackedLengthPercentage::Length(len) => style_helpers::length(len.px()),
        UnpackedLengthPercentage::Percentage(p) => style_helpers::percent(p.0),
    };
    calc_values.push(value);
    dim.into()
}

pub(crate) fn build_table_context(
    doc: &mut BaseDocument,
    table_root_node_id: NodeId,
) -> (TableContext, Vec<NodeId>) {
    let mut cells: Vec<TableCell> = Vec::new();
    let mut oof_children: Vec<(NodeId, takia::Position)> = Vec::new();
    let mut rows: Vec<TableRow> = Vec::new();
    let mut cursor = ColumnCursor::default();

    let wm = table_wm(doc, table_root_node_id);
    let root_node = &mut doc.nodes[table_root_node_id];

    let children = std::mem::take(&mut root_node.children);

    let Some(stylo_styles) = root_node.primary_styles() else {
        panic!("Ignoring table because it has no styles");
    };

    let mut style = table_takia_style(&stylo_styles, wm, doc.viewport.scale());
    style.item_is_table = true;
    style.grid_auto_columns = Vec::new();
    style.grid_auto_rows = Vec::new();

    // The fixed table layout algorithm only applies when the table has a non-auto width
    let is_fixed = match stylo_styles.clone_table_layout() {
        TableLayout::Fixed => !style.size.width.is_auto(),
        TableLayout::Auto => false,
    };

    let border_collapse = stylo_styles.clone_border_collapse();
    let border_spacing = stylo_styles.clone_border_spacing().0;
    let frame = stylo_styles.get_border();
    let framed = [
        frame.border_left_style,
        frame.border_right_style,
        frame.border_top_style,
        frame.border_bottom_style,
    ]
    .into_iter()
    .all(|side| side != style::values::computed::BorderStyle::None);
    let frame_widths = apace_stylo_takia::convert::border_widths(frame, Some(doc.viewport.scale()));

    drop(stylo_styles);

    let mut columns: Vec<TableColumn> = Vec::new();
    let mut column_sizes: Vec<takia::TrackSizingFunction> = Vec::new();
    for child_id in children.iter().copied() {
        collect_columns(doc, child_id, wm, &mut columns, &mut column_sizes);
    }
    // Percentage column widths only take effect in the fixed table layout algorithm
    if !is_fixed {
        for column in column_sizes.iter_mut() {
            if column.max.into_raw().tag() == takia::CompactLength::PERCENT_TAG {
                *column = style_helpers::auto();
            }
        }
    }
    // Captions are independent block boxes of the table wrapper. When
    // there is no grid, keep them out of the cell collector so they retain
    // their layout damage and contribute their own intrinsic size.
    let mut captions = Vec::new();
    let mut first_cell_border: Option<ServoArc<Border>> = None;
    // Percentage widths set on first-row cells: (column index, percentage, padding + border)
    let mut percent_columns: Vec<(u16, f32, f32)> = Vec::new();
    let mut calc_values: Vec<LengthPercentage> = Vec::new();
    // Header row groups are laid out before other rows, and footer row groups after
    let row_group_order = |doc: &BaseDocument, child_id: NodeId| -> u8 {
        let display = doc.nodes[child_id]
            .primary_styles()
            .map(|s| s.clone_display());
        match display.map(|d| d.inside()) {
            Some(DisplayInside::TableHeaderGroup) => 0,
            Some(DisplayInside::TableFooterGroup) => 2,
            _ => 1,
        }
    };
    for order in 0..3 {
        for child_id in children.iter().copied() {
            if row_group_order(doc, child_id) != order {
                continue;
            }
            if doc.nodes[child_id]
                .display_style()
                .is_some_and(|d| d.outside() == DisplayOutside::TableCaption)
                && !doc.nodes[child_id].is_out_of_flow()
            {
                captions.push(child_id);
                continue;
            }
            collect_table_cells(
                doc,
                child_id,
                wm,
                is_fixed,
                border_collapse,
                &mut cursor,
                &mut cells,
                &mut oof_children,
                &mut rows,
                &mut column_sizes,
                &mut percent_columns,
            );
        }
    }
    let remaining_column = if is_fixed {
        style_helpers::minmax(style_helpers::length(0.0), style_helpers::fr(1.0))
    } else {
        style_helpers::auto()
    };
    // Trailing `<col>` columns which contain no cells and have no definite width
    // (i.e. would be zero-width) are dropped, so they don't add border-spacing.
    while column_sizes.len() > cursor.free_at.len()
        && column_sizes
            .last()
            .is_some_and(|c| c.min.into_raw().tag() == takia::CompactLength::AUTO_TAG)
    {
        column_sizes.pop();
        columns.pop();
    }
    let num_columns = cursor.free_at.len().max(column_sizes.len());
    column_sizes.resize(num_columns, remaining_column);
    if is_fixed {
        // In the fixed table layout algorithm, percentage column widths resolve against
        // the table's content width minus the horizontal border-spacing between columns,
        // whereas Takia resolves percentage tracks against the container's inner width
        // (from which only the outer border-spacing has been removed via padding). Fold
        // the inner border-spacing into the percentage using `calc(N% - N * spacing)`.
        let spacing_x = match border_collapse {
            BorderCollapse::Separate => border_spacing.width.px(),
            BorderCollapse::Collapse => 0.0,
        };
        let inner_spacing = spacing_x * num_columns.saturating_sub(1) as f32;
        let mut percent_track = |percent: f32, extra: f32| -> TrackSizingFunction {
            let extra = extra - percent * inner_spacing;
            if extra == 0.0 {
                style_helpers::percent(percent)
            } else {
                percent_plus_length(&mut calc_values, percent, extra)
            }
        };

        for column in column_sizes.iter_mut() {
            if column.max.is_auto() {
                *column = remaining_column;
            } else if column.max.into_raw().tag() == takia::CompactLength::PERCENT_TAG {
                *column = percent_track(column.max.into_raw().value(), 0.0);
            }
        }

        // Percentage widths on cells apply to the cell's content box, so the
        // cell's horizontal padding and border must be added to the column width.
        for (col_idx, percent, extra) in percent_columns {
            if let Some(column) = column_sizes.get_mut(col_idx as usize) {
                *column = percent_track(percent, extra);
            }
        }
    }

    style.grid_template_columns = column_sizes.into_iter().map(|dim| dim.into()).collect();
    // A row's `height` is a minimum: the row grows to fit the content of its cells.
    // Excess table height is distributed to unconstrained rows (via the stretching of
    // `auto` tracks) if there are any, and to all rows otherwise. So constrained rows
    // use a `max-content` (rather than `auto`) maximum when there are unconstrained rows.
    let has_unconstrained_rows = rows.iter().any(|row| !row.is_constrained);
    style.grid_template_rows = rows
        .iter()
        .map(|row| {
            let min = match row.height {
                Some(height) => style_helpers::length(height),
                None => style_helpers::auto(),
            };
            let max = if row.is_constrained && has_unconstrained_rows {
                style_helpers::max_content()
            } else {
                style_helpers::auto()
            };
            style_helpers::minmax(min, max)
        })
        .collect();

    let mut collapsed_edges = Vec::new();
    let mut physical_gap = takia::Size::ZERO;
    style.gap = match border_collapse {
        BorderCollapse::Separate => {
            // In the separated borders model, `border-spacing` also applies between
            // the table border and the outermost cells, in addition to between cells.
            let spacing_x = border_spacing.width.px();
            let spacing_y = border_spacing.height.px();
            let padding = style.padding.resolve_or_zero(None, resolve_calc_value);
            style.padding = takia::Rect {
                left: style_helpers::length(padding.left + spacing_x),
                right: style_helpers::length(padding.right + spacing_x),
                top: style_helpers::length(padding.top + spacing_y),
                bottom: style_helpers::length(padding.bottom + spacing_y),
            };
            takia::Size {
                width: style_helpers::length(spacing_x),
                height: style_helpers::length(spacing_y),
            }
        }
        BorderCollapse::Collapse => {
            use apace_stylo_takia::WritingModeExt;
            let mut edges = Vec::with_capacity(cells.len());
            let mut uniform = cells.len() == num_columns.saturating_mul(rows.len());
            let mut paint = None;
            let mut has_cell_borders = false;
            let mut widths = |id: NodeId| {
                let Some(s) = doc.nodes[id].primary_styles() else {
                    return takia::Rect::ZERO;
                };
                let border = s.get_border();
                let w =
                    apace_stylo_takia::convert::border_widths(border, Some(doc.viewport.scale()));
                if paint.is_none() && w != takia::Rect::ZERO {
                    paint = Some(s.clone_border());
                }
                wm.logical_rect(w)
            };
            // Rows, columns and their groups own independent borders. Restrict
            // a group's edges to its perimeter; spanning cells have no seams.
            for cell in &cells {
                let r = usize::from(cell.row);
                let c = usize::from(cell.column);
                let (rowspan, colspan) = cell.spans();
                let end_r = (r + rowspan).min(rows.len());
                let end_c = (c + colspan).min(num_columns);
                let mut edge = widths(cell.node_id);
                has_cell_borders |= edge != takia::Rect::ZERO;
                let mut group_edge = takia::Rect::ZERO;
                if let Some(row) = rows.get(r) {
                    edge.top = edge.top.max(widths(row.node_id).top);
                    if let Some(group) = row.group
                        && (r == 0 || rows[r - 1].group != Some(group))
                    {
                        group_edge.top = widths(group).top;
                        edge.top = edge.top.max(group_edge.top);
                    }
                }
                if let Some(row) = rows.get(end_r.saturating_sub(1)) {
                    edge.bottom = edge.bottom.max(widths(row.node_id).bottom);
                    if let Some(group) = row.group
                        && rows.get(end_r).and_then(|r| r.group) != Some(group)
                    {
                        group_edge.bottom = widths(group).bottom;
                        edge.bottom = edge.bottom.max(group_edge.bottom);
                    }
                }
                if let Some(col) = columns.get(c) {
                    if col.group != Some(col.node_id) {
                        edge.left = edge.left.max(widths(col.node_id).left);
                    }
                    if let Some(group) = col.group
                        && (c == 0 || columns[c - 1].group != Some(group))
                    {
                        edge.left = edge.left.max(widths(group).left);
                    }
                }
                if let Some(col) = columns.get(end_c.saturating_sub(1)) {
                    if col.group != Some(col.node_id) {
                        edge.right = edge.right.max(widths(col.node_id).right);
                    }
                    if let Some(group) = col.group
                        && columns.get(end_c).and_then(|c| c.group) != Some(group)
                    {
                        edge.right = edge.right.max(widths(group).right);
                    }
                }
                let edge = wm.physical_rect(edge);
                physical_gap.width = physical_gap.width.max(edge.left.max(edge.right));
                physical_gap.height = physical_gap.height.max(edge.top.max(edge.bottom));
                uniform &= edge.left > 0.
                    && edge.top > 0.
                    && edge.bottom > 0.
                    && edge.right > 0.
                    && end_c == c + 1
                    && end_r == r + 1
                    && !wm.swaps_axes();
                edges.push(CollapsedEdges {
                    visible: edge.map(|w| w > 0.),
                    group: wm.physical_rect(group_edge).map(|w| w > 0.),
                });
            }
            // A single gutter per axis represents repeated rules inside a
            // frame (including a hidden frame), or between row groups.
            // Applying a lone interior edge to every track and the perimeter
            // would multiply its width. Keep the existing cell-based sizing
            // for unframed grids and borders wider than their frame until
            // the grid can carry independent widths for each track edge.
            let grouped = edges
                .iter()
                .any(|e| e.group.top || e.group.bottom || e.group.left || e.group.right);
            let fits_frame =
                |width: f32, a: f32, b: f32| (a == 0. || width <= a) && (b == 0. || width <= b);
            // In an unframed table only pure group rules are unambiguous.
            // Cell/group conflicts require independent per-edge resolution.
            if (framed || (grouped && !has_cell_borders))
                && fits_frame(physical_gap.width, frame_widths.left, frame_widths.right)
                && fits_frame(physical_gap.height, frame_widths.top, frame_widths.bottom)
            {
                if paint.is_some() && !uniform {
                    for cell in &mut cells {
                        if cell.spans().0 > 1 {
                            cell.stretch_to_rows();
                        }
                    }
                    collapsed_edges = edges;
                }
                first_cell_border = paint;
                wm.logical_size(physical_gap).map(style_helpers::length)
            } else {
                let border = cells
                    .first()
                    .and_then(|cell| doc.nodes[cell.node_id].primary_styles())
                    .map(|s| s.clone_border());
                let widths = border.as_ref().map_or(takia::Rect::ZERO, |b| {
                    apace_stylo_takia::convert::border_widths(b, Some(doc.viewport.scale()))
                });
                first_cell_border = border;
                takia::Size {
                    width: style_helpers::length(widths.left.max(widths.right)),
                    height: style_helpers::length(widths.top.max(widths.bottom)),
                }
            }
        }
    };

    if border_collapse == BorderCollapse::Collapse {
        // The collapsed border model has neither table padding nor border spacing.
        style.padding = takia::Rect::ZERO.map(style_helpers::length);
        style.border = takia::Rect {
            left: style.gap.width,
            right: style.gap.width,
            top: style.gap.height,
            bottom: style.gap.height,
        };
    }

    let captions_only =
        !captions.is_empty() && rows.is_empty() && num_columns == 0 && cells.is_empty();
    captions.sort_by_key(|&id| {
        doc.nodes[id].primary_styles().is_some_and(|s| {
            s.slow_clone_caption_side() == style::values::computed::table::CaptionSide::Bottom
        })
    });
    let layout_children = cells
        .iter()
        .map(|cell| cell.node_id)
        .chain(captions.iter().copied())
        .chain(oof_children.iter().map(|(node_id, _)| *node_id))
        .collect();
    let root_node = &mut doc.nodes[table_root_node_id];
    root_node.children = children;

    (
        TableContext {
            style,
            cells,
            captions_only,
            captions,
            oof_children,
            rows,
            columns,
            computed_grid_info: AtomicRefCell::new(None),
            border_collapse,
            border_style: first_cell_border,
            collapsed_edges,
            physical_gap,
            calc_values,
        },
        layout_children,
    )
}

/// Collect `<col>` elements (and `display: table-column` elements) along with their
/// widths, which take precedence over cell widths in the fixed table layout algorithm.
/// Columns without a specified width are recorded as `auto`.
fn collect_columns(
    doc: &mut BaseDocument,
    node_id: NodeId,
    wm: WritingMode,
    columns: &mut Vec<TableColumn>,
    column_sizes: &mut Vec<TrackSizingFunction>,
) {
    let node = &doc.nodes[node_id];
    if !node.is_element() {
        return;
    }
    let Some(display) = node.display_style() else {
        return;
    };

    match display.inside() {
        DisplayInside::TableColumnGroup => {
            let first_column = columns.len();
            let children = std::mem::take(&mut doc.nodes[node_id].children);
            for child_id in children.iter().copied() {
                collect_columns(doc, child_id, wm, columns, column_sizes);
            }
            doc.nodes[node_id].children = children;
            // Without child columns, a colgroup itself creates span columns.
            if columns.len() == first_column {
                let span = table_span(doc.nodes[node_id].attr(local_name!("span")), MAX_COLSPAN)
                    .min(MAX_TRACKS - columns.len());
                for _ in 0..span {
                    columns.push(TableColumn {
                        node_id,
                        group: Some(node_id),
                    });
                    column_sizes.push(style_helpers::auto());
                }
            }
            for column in &mut columns[first_column..] {
                column.group.get_or_insert(node_id);
            }
        }
        DisplayInside::TableColumn => {
            let style =
                table_takia_style(&node.primary_styles().unwrap(), wm, doc.viewport.scale());
            let span = table_span(node.attr(local_name!("span")), MAX_COLSPAN)
                .min(MAX_TRACKS - columns.len());
            let column: TrackSizingFunction = match style.size.width.tag() {
                takia::CompactLength::LENGTH_TAG => {
                    // A definite `max-width` clamps the column width; a zero width is treated as
                    // auto
                    let mut width = style.size.width.value();
                    if style.max_size.width.into_raw().tag() == takia::CompactLength::LENGTH_TAG {
                        width = width.min(style.max_size.width.into_raw().value());
                    }
                    if width > 0.0 {
                        style_helpers::length(width)
                    } else {
                        style_helpers::auto()
                    }
                }
                takia::CompactLength::PERCENT_TAG => {
                    style_helpers::percent(style.size.width.value())
                }
                // Browsers treat calc() widths on columns as auto
                _ => style_helpers::auto(),
            };
            // A definite `min-width` on a column acts as a floor on its width
            let column = match style.min_size.width.into_raw().tag() {
                takia::CompactLength::LENGTH_TAG
                    if column.max.is_auto() && style.min_size.width.into_raw().value() > 0.0 =>
                {
                    style_helpers::minmax(
                        style_helpers::length(style.min_size.width.into_raw().value()),
                        style_helpers::auto(),
                    )
                }
                _ => column,
            };
            for _ in 0..span {
                columns.push(TableColumn {
                    node_id,
                    group: None,
                });
                column_sizes.push(column);
            }
        }
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_table_cells(
    doc: &mut BaseDocument,
    node_id: NodeId,
    wm: WritingMode,
    is_fixed: bool,
    border_collapse: BorderCollapse,
    cursor: &mut ColumnCursor,
    cells: &mut Vec<TableCell>,
    oof_children: &mut Vec<(NodeId, takia::Position)>,
    rows: &mut Vec<TableRow>,
    columns: &mut Vec<TrackSizingFunction>,
    percent_columns: &mut Vec<(u16, f32, f32)>,
) {
    let node = &mut doc.nodes[node_id];

    // Generated cells are anonymous boxes with their own computed styles.
    if node.element_data().is_none() {
        return;
    }

    let Some(display) = node.display_style() else {
        #[cfg(feature = "tracing")]
        tracing::info!("Ignoring table descendent because it has no styles");
        return;
    };

    if display.outside() == DisplayOutside::None {
        node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
        return;
    }

    // Absolutely positioned boxes are out-of-flow: they are laid out by their containing
    // block rather than as part of the table grid.
    let position = node.primary_styles().unwrap().clone_position();
    if position.is_absolutely_positioned() {
        oof_children.push((node_id, apace_stylo_takia::convert::position(position)));
        return;
    }

    match display.inside() {
        DisplayInside::TableRowGroup
        | DisplayInside::TableHeaderGroup
        | DisplayInside::TableFooterGroup
        | DisplayInside::Contents => {
            let first_row = rows.len();
            let first_cell = cells.len();
            let children = std::mem::take(&mut doc.nodes[node_id].children);
            for child_id in children.iter().copied() {
                doc.nodes[child_id]
                    .remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
                collect_table_cells(
                    doc,
                    child_id,
                    wm,
                    is_fixed,
                    border_collapse,
                    cursor,
                    cells,
                    oof_children,
                    rows,
                    columns,
                    percent_columns,
                );
            }
            doc.nodes[node_id].children = children;
            if display.inside() != DisplayInside::Contents {
                // Row spans stop at their row group's boundary. Release just
                // the occupied columns, leaving the column count intact.
                for cell in &mut cells[first_cell..] {
                    let (rowspan, colspan) = cell.spans();
                    let remaining = rows.len().saturating_sub(usize::from(cell.row)).max(1);
                    if rowspan > remaining {
                        cell.style.grid_row.end = style_helpers::span(remaining as u16);
                        let col = usize::from(cell.column);
                        cursor.free_at[col..col + colspan].fill(rows.len());
                    }
                }
                for row in &mut rows[first_row..] {
                    row.group.get_or_insert(node_id);
                }
            }
        }
        DisplayInside::TableRow => {
            node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
            if rows.len() == MAX_TRACKS {
                return;
            }
            cursor.col = 0;

            let height = node.primary_styles().and_then(|style| {
                let height = apace_stylo_takia::convert::dimension(style.get_height());
                (height.tag() == takia::CompactLength::LENGTH_TAG).then(|| height.value())
            });
            rows.push(TableRow {
                node_id,
                group: None,
                height,
                is_constrained: height.is_some(),
            });

            // A row of bare text forms a single anonymous cell. Keep the
            // row as its formatting root so the text is shaped and painted.
            if doc.nodes[node_id]
                .children
                .iter()
                .all(|&id| doc.nodes[id].is_text_node())
                && doc.nodes[node_id]
                    .children
                    .iter()
                    .any(|&id| !doc.nodes[id].is_collapsible_whitespace_node())
            {
                let row = rows.len() - 1;
                let Some(col) = cursor.place(row, 1, 1) else {
                    return;
                };
                let mut style = table_takia_style(
                    &doc.nodes[node_id].primary_styles().unwrap(),
                    wm,
                    doc.viewport.scale(),
                );
                style.grid_column = takia::Line {
                    start: style_helpers::line(col as i16 + 1),
                    end: style_helpers::span(1),
                };
                style.grid_row = takia::Line {
                    start: style_helpers::line(row as i16 + 1),
                    end: style_helpers::span(1),
                };
                cells.push(TableCell {
                    measure_contents: false,
                    node_id,
                    row: row as u16,
                    column: col,
                    style,
                });
                doc.nodes[node_id]
                    .insert_damage(CONSTRUCT_BOX | CONSTRUCT_DESCENDENT | CONSTRUCT_FC);
                return;
            }
            // Row boxes are flattened into the table grid, so they do not
            // go through normal child construction. Include generated cells
            // in tree order without changing the row's DOM children.
            super::construct::flush_pseudo_elements(doc, node_id);
            let row = &mut doc.nodes[node_id];
            let children = std::mem::take(&mut row.children);
            let cells_in_order = row
                .before()
                .into_iter()
                .chain(children.iter().copied())
                .chain(row.after());
            for child_id in cells_in_order {
                collect_table_cells(
                    doc,
                    child_id,
                    wm,
                    is_fixed,
                    border_collapse,
                    cursor,
                    cells,
                    oof_children,
                    rows,
                    columns,
                    percent_columns,
                );
            }
            doc.nodes[node_id].children = children;
        }
        DisplayInside::TableCell => {
            let row = rows.len().saturating_sub(1);
            let colspan = table_span(node.attr(local_name!("colspan")), MAX_COLSPAN);
            let rowspan = table_span(node.attr(local_name!("rowspan")), MAX_TRACKS - row);
            let Some(col) = cursor.place(row, colspan, rowspan) else {
                node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
                return;
            };
            let stylo_style = &node.primary_styles().unwrap();
            let mut style = table_takia_style(stylo_style, wm, doc.viewport.scale());
            // In the collapsed borders model the borders are laid out as gutters between
            // the cells (see the table's `gap`) rather than as part of the cells
            if border_collapse == BorderCollapse::Collapse {
                style.border = takia::Rect::ZERO.map(style_helpers::length);
            }

            // In the fixed table layout algorithm the widths of columns are not
            // affected by cell contents, so cells must not impose a min-content
            // floor on their tracks.
            if is_fixed {
                style.min_size.width = style_helpers::length(0.0);
            }

            // Column widths from `<col>` elements take precedence over cell widths
            let col_needs_width =
                (col as usize) >= columns.len() || columns[col as usize].max.is_auto();
            if row == 0 && col_needs_width {
                let column: TrackSizingFunction = match style.size.width.tag() {
                    takia::CompactLength::LENGTH_TAG => {
                        let len = style.size.width.value();
                        let padding = style.padding.resolve_or_zero(None, resolve_calc_value);
                        let border = style.border.resolve_or_zero(None, resolve_calc_value);
                        match style.box_sizing {
                            takia::BoxSizing::ContentBox => style_helpers::length(
                                len + padding.left + padding.right + border.left + border.right,
                            ),
                            takia::BoxSizing::BorderBox => style_helpers::length(len),
                        }
                    }
                    takia::CompactLength::PERCENT_TAG => {
                        if is_fixed {
                            let extra = match style.box_sizing {
                                takia::BoxSizing::ContentBox => {
                                    let padding =
                                        style.padding.resolve_or_zero(None, resolve_calc_value);
                                    let border =
                                        style.border.resolve_or_zero(None, resolve_calc_value);
                                    padding.left + padding.right + border.left + border.right
                                }
                                takia::BoxSizing::BorderBox => 0.0,
                            };
                            // Resolved in `build_table_context` once the column count is known
                            percent_columns.push((col, style.size.width.value(), extra));
                            style_helpers::percent(style.size.width.value())
                        } else {
                            style_helpers::auto()
                        }
                    }
                    // A width mixing percentages and lengths does not give
                    // the table a definite column constraint.
                    _ => style_helpers::auto(),
                };
                if (col as usize) < columns.len() {
                    if !column.max.is_auto() {
                        columns[col as usize] = column;
                    }
                } else {
                    columns.resize(col as usize, style_helpers::auto());
                    columns.push(column);
                }
            }

            // The margin properties do not apply to table-internal elements
            style.margin = takia::Rect::ZERO.map(style_helpers::length);

            // Use the same origin for layout, column sizing and background painting.
            style.grid_column = takia::Line {
                start: style_helpers::line(col as i16 + 1),
                end: style_helpers::span(colspan as u16),
            };
            style.grid_row = takia::Line {
                start: style_helpers::line(row as i16 + 1),
                end: style_helpers::span(rowspan as u16),
            };
            if rowspan == 1 && style.size.height.tag() == takia::CompactLength::LENGTH_TAG {
                if let Some(row) = rows.last_mut() {
                    row.is_constrained = true;
                }
            }

            style.size.width = style_helpers::auto();
            let mut cell = TableCell {
                measure_contents: false,
                node_id,
                row: row as u16,
                column: col,
                style,
            };
            if cell.style.overflow.y.is_scroll_container() && !node.children.is_empty() {
                cell.stretch_to_rows();
            }
            cells.push(cell);
        }
        DisplayInside::Flow
        | DisplayInside::FlowRoot
        | DisplayInside::Flex
        | DisplayInside::Grid
        | DisplayInside::GridLanes
        | DisplayInside::Ruby
        | DisplayInside::RubyBase
        | DisplayInside::RubyBaseContainer
        | DisplayInside::RubyText
        | DisplayInside::RubyTextContainer
        | DisplayInside::WebkitBox
        | DisplayInside::Math => {
            node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
            // Probably a table caption: ignore
            // println!(
            //     "Warning: ignoring non-table typed descendent of table ({:?})",
            //     display.inside()
            // );
        }
        DisplayInside::TableColumnGroup | DisplayInside::TableColumn | DisplayInside::Table => {
            node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
            // Ignore
        }
        DisplayInside::None => {
            node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
            // Ignore
        }
    }
}

pub struct RangeIter(Range<usize>);

impl Iterator for RangeIter {
    type Item = takia::NodeId;

    fn next(&mut self) -> Option<Self::Item> {
        self.0.next().map(takia::NodeId::from)
    }
}

impl takia::TraversePartialTree for TableTreeWrapper<'_, '_> {
    type ChildIter<'a>
        = RangeIter
    where
        Self: 'a;

    #[inline(always)]
    fn child_ids(&self, _node_id: takia::NodeId) -> Self::ChildIter<'_> {
        RangeIter(0..self.ctx.cells.len())
    }

    #[inline(always)]
    fn child_count(&self, _node_id: takia::NodeId) -> usize {
        self.ctx.cells.len()
    }

    #[inline(always)]
    fn get_child_id(&self, _node_id: takia::NodeId, index: usize) -> takia::NodeId {
        index.into()
    }
}
impl takia::TraverseTree for TableTreeWrapper<'_, '_> {}

impl takia::LayoutPartialTree for TableTreeWrapper<'_, '_> {
    type CoreContainerStyle<'a>
        = &'a takia::Style<Atom>
    where
        Self: 'a;

    type CustomIdent = Atom;

    fn get_core_container_style(&self, _node_id: takia::NodeId) -> &takia::Style<Atom> {
        &self.ctx.style
    }

    fn resolve_calc_value(&self, calc_ptr: *const (), parent_size: f32) -> f32 {
        resolve_calc_value(calc_ptr, parent_size)
    }

    fn set_unrounded_layout(&mut self, node_id: takia::NodeId, layout: &takia::Layout) {
        let node_id = crate::takia_node_id(self.ctx.cells[usize::from(node_id)].node_id);
        self.doc.set_unrounded_layout(node_id, layout)
    }

    fn compute_child_layout(
        &mut self,
        node_id: takia::NodeId,
        inputs: takia::tree::LayoutInput,
    ) -> takia::LayoutOutput {
        let cell = &self.ctx.cells[usize::from(node_id)];
        let node_id = crate::takia_node_id(cell.node_id);
        // The grid already applied the cell's minimum. During measurement
        // the normal block algorithm would reapply the authored height and
        // discard any content taller than the specified minimum.
        let mut inputs = inputs;
        if inputs.known_dimensions.height.is_none() && cell.measure_contents {
            inputs.sizing_mode = takia::SizingMode::ContentSize;
        }
        self.doc.compute_child_layout(node_id, inputs)
    }
}

impl takia::LayoutGridContainer for TableTreeWrapper<'_, '_> {
    type GridContainerStyle<'a>
        = &'a takia::Style<Atom>
    where
        Self: 'a;

    type GridItemStyle<'a>
        = &'a takia::Style<Atom>
    where
        Self: 'a;

    fn get_grid_container_style(&self, node_id: takia::NodeId) -> Self::GridContainerStyle<'_> {
        self.get_core_container_style(node_id)
    }

    fn get_grid_child_style(&self, child_node_id: takia::NodeId) -> Self::GridItemStyle<'_> {
        &self.ctx.cells[usize::from(child_node_id)].style
    }

    fn set_detailed_grid_info(
        &mut self,
        _node_id: takia::NodeId,
        detailed_grid_info: DetailedGridInfo<Atom>,
    ) {
        *self.ctx.computed_grid_info.borrow_mut() = Some(detailed_grid_info);
    }
}

// A table wrapper exports the baseline of its first or last row. Both
// use the *first* baseline of each participating cell, excluding captions.
impl LayoutPassState<'_> {
    pub(super) fn layout_table_captions(
        &mut self,
        ctx: &TableContext,
        inputs: takia::LayoutInput,
        table_width: f32,
        grid_height: f32,
    ) -> (f32, f32) {
        use style::values::computed::table::CaptionSide;
        use takia::{CoreStyle, RunMode};
        let mut before = 0.;
        let mut after = 0.;
        for &id in &ctx.captions {
            let node = &self.nodes[id];
            let style = self.child_layout_style(node);
            let bottom = style.style.slow_clone_caption_side() == CaptionSide::Bottom;
            let margin = style
                .margin()
                .resolve_or_zero(Some(table_width), resolve_calc_value);
            let border = style
                .border()
                .resolve_or_zero(Some(table_width), resolve_calc_value);
            let padding = style
                .padding()
                .resolve_or_zero(Some(table_width), resolve_calc_value);
            drop(style);
            let width = (table_width - margin.horizontal_axis_sum()).max(0.);
            let layout = self.compute_child_layout(
                crate::takia_node_id(id),
                takia::LayoutInput {
                    known_dimensions: takia::Size {
                        width: Some(width),
                        height: None,
                    },
                    parent_size: takia::Size {
                        width: Some(table_width),
                        height: None,
                    },
                    available_space: takia::Size {
                        width: takia::AvailableSpace::Definite(width),
                        height: takia::AvailableSpace::MaxContent,
                    },
                    sizing_mode: takia::SizingMode::InherentSize,
                    ..inputs
                },
            );
            let offset = if bottom {
                before + grid_height + after
            } else {
                before
            };
            if inputs.run_mode == RunMode::PerformLayout {
                *self.nodes[id].unrounded_layout_mut() = takia::Layout {
                    size: layout.size,
                    margin,
                    border,
                    padding,
                    location: takia::Point {
                        x: margin.left,
                        y: offset + margin.top,
                    },
                    scrollable_overflow_rect: layout.scrollable_overflow_rect,
                    ..Default::default()
                };
            }
            let space = layout.size.height + margin.vertical_axis_sum();
            if bottom {
                after += space;
            } else {
                before += space;
            }
        }
        (before, after)
    }

    pub(super) fn layout_table_wrapper(
        &mut self,
        ctx: &TableContext,
        inputs: takia::LayoutInput,
        output: &mut takia::LayoutOutput,
    ) {
        use takia::RunMode;
        let (before, after) =
            self.layout_table_captions(ctx, inputs, output.size.width, output.size.height);
        output.size.height += before + after;
        if inputs.run_mode != RunMode::PerformLayout {
            return;
        }
        let mut first = None;
        let mut last = None;
        for cell in &ctx.cells {
            let node = &mut self.nodes[cell.node_id];
            let baseline = node.layout_data().baselines.first;
            let layout = node.unrounded_layout_mut();
            layout.location.y += before;
            let y = layout.location.y
                + baseline
                    .unwrap_or(layout.size.height - layout.padding.bottom - layout.border.bottom);
            if cell.row == 0 {
                first = Some(first.map_or(y, |b: f32| b.max(y)));
            }
            if usize::from(cell.row) + 1 == ctx.rows.len() {
                last = Some(last.map_or(y, |b: f32| b.max(y)));
            }
        }
        if output.baselines.first.is_some() {
            output.baselines.first = first.or(output.baselines.first);
            output.baselines.last = last;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn column_reservations_expire_on_the_first_unoccupied_row() {
        let mut cursor = ColumnCursor::default();
        assert_eq!(cursor.place(0, 1, 1), Some(0));
        assert_eq!(cursor.place(0, 1, 2), Some(1));
        assert_eq!(cursor.place(0, 1, 3), Some(2));
        cursor.col = 0;
        assert_eq!(cursor.place(1, 2, 1), Some(3));
        assert_eq!(cursor.place(1, 1, 1), Some(5));
        cursor.col = 0;
        assert_eq!(cursor.place(2, 2, 1), Some(0));
        assert_eq!(cursor.place(2, 1, 1), Some(3));
        cursor.col = 0;
        assert_eq!(cursor.place(3, 3, 1), Some(0));
    }

    #[test]
    fn spans_and_accumulated_columns_stay_within_the_grid() {
        assert_eq!(table_span(None, MAX_COLSPAN), 1);
        assert_eq!(table_span(Some("0"), MAX_COLSPAN), 1);
        assert_eq!(table_span(Some("  +2"), MAX_COLSPAN), 2);
        assert_eq!(
            table_span(Some("99999999999999999999999"), MAX_COLSPAN),
            MAX_COLSPAN
        );
        assert_eq!(table_span(Some("65534"), MAX_TRACKS - 9999), 1);
        let mut cursor = ColumnCursor::default();
        for col in (0..MAX_TRACKS).step_by(MAX_COLSPAN) {
            assert_eq!(cursor.place(0, MAX_COLSPAN, 1), Some(col as u16));
        }
        assert_eq!(cursor.place(0, 1, 1), None);
        assert_eq!(cursor.free_at.len(), MAX_TRACKS);
    }
}
