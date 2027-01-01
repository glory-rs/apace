//! Enable the dom to lay itself out using takia
//!
//! In servo, style and layout happen together during traversal
//! However, in Apace, we do a style pass then a layout pass.
//! This is slower, yes, but happens fast enough that it's not a huge issue.

use std::cell::Ref;
use std::ops::{Deref, DerefMut};
use std::sync::Arc;

use apace_stylo_takia::TakiaStyloStyle;
use markup5ever::{LocalName, local_name};
use style::Atom;
use style::values::computed::CSSPixelLength;
use style::values::computed::length_percentage::CalcLengthPercentage;
use takia::prelude::*;
use takia::{
    AxisStaticEdge, AxisStaticPosition, BlockContext, CoreStyle as _, DetailedLayoutInfo,
    FlexDirection, LayoutContainingBlock, LayoutPartialTree, MaybeMath as _, NodeId, OofCandidate,
    ResolveOrZero, RoundTree, RunMode, TraversePartialTree, TraverseTree, compute_block_layout,
    compute_cached_layout, compute_flexbox_layout, compute_grid_layout, compute_leaf_layout,
    compute_oof_layout,
};

use crate::document::BaseDocument;
use crate::node::{ComputedStyleRef, ImageData, Node, NodeData, SpecialElementData};
use crate::{dom_node_id, takia_node_id};

mod baselines;
mod clamp;
pub(crate) mod construct;
pub(crate) mod damage;
pub(crate) mod inline;
pub(crate) mod list;
pub(crate) mod paint_tree;
pub(crate) mod replaced;
pub(crate) mod table;
pub(crate) mod text_transform;
#[cfg(feature = "writing-mode")]
pub(crate) mod writing_mode;

use self::replaced::{
    IntrinsicSizes, ReplacedContext, compute_replaced_layout, is_replaced_element,
};
use self::table::TableTreeWrapper;

/// The default object size for replaced elements
/// (https://drafts.csswg.org/css-images/#default-object-size).
const DEFAULT_OBJECT_SIZE: takia::Size<f32> = takia::Size {
    width: 300.0,
    height: 150.0,
};

/// The intrinsic dimensions and default object size for a replaced element
/// whose intrinsic dimensions are determined by its tag: an image with no
/// loaded resource has no intrinsic dimensions and a zero default object size;
/// a canvas has an intrinsic size and aspect ratio given by its width/height
/// attributes (defaulting to 300x150); other replaced elements (video, iframe,
/// embed) have no intrinsic dimensions and the 300x150 default object size.
fn tag_intrinsic_sizes(
    tag_name: &LocalName,
    attr_size: takia::Size<Option<f32>>,
) -> (IntrinsicSizes, takia::Size<f32>) {
    if *tag_name == local_name!("img") || *tag_name == local_name!("svg") {
        return (IntrinsicSizes::default(), takia::Size::ZERO);
    }
    if *tag_name == local_name!("canvas") {
        let width = attr_size.width.unwrap_or(300.0);
        let height = attr_size.height.unwrap_or(150.0);
        return (
            IntrinsicSizes {
                width: Some(width),
                height: Some(height),
                ratio: Some(width / height),
            },
            DEFAULT_OBJECT_SIZE,
        );
    }
    (IntrinsicSizes::default(), DEFAULT_OBJECT_SIZE)
}

pub(crate) fn resolve_calc_value(calc_ptr: *const (), parent_size: f32) -> f32 {
    let calc = unsafe { &*(calc_ptr as *const CalcLengthPercentage) };
    let result = calc.resolve(CSSPixelLength::new(parent_size));
    result.px()
}

/// Per-pass layout state: wraps the document for the duration of a layout pass and carries
/// the Takia tree trait implementations. Derefs to [`BaseDocument`].
///
/// Public so that embedders can drive Takia over a Apace document themselves (e.g. a
/// custom `LayoutPartialTree` wrapper which intercepts some nodes — multi-column or
/// paginated layout — and delegates everything else to Apace).
pub struct LayoutPassState<'doc> {
    doc: &'doc mut BaseDocument,
    clamp_target: Option<clamp::Target>,
    /// The writing mode of the box whose layout algorithm is currently running (see
    /// `layout::writing_mode`). Child styles read during that algorithm are expressed in its axes.
    #[cfg(feature = "writing-mode")]
    pub(crate) layout_wm: apace_stylo_takia::WritingMode,
    /// The root element and the writing mode its algorithm runs in (see
    /// `BaseDocument::root_layout_wm`).
    #[cfg(feature = "writing-mode")]
    root_id: Option<crate::NodeId>,
    #[cfg(feature = "writing-mode")]
    root_wm: apace_stylo_takia::WritingMode,
    /// Whether the node whose layout algorithm is running aligns its children's `align-self` in
    /// its inline axis (a column flex container).
    #[cfg(feature = "writing-mode")]
    pub(crate) current_align_axis_is_inline: bool,
    /// The box currently being laid out in an orthogonal flow and its containing block's inline
    /// size, against which its percentage padding resolves (see `layout::writing_mode`).
    #[cfg(feature = "writing-mode")]
    pub(crate) orthogonal_percent_basis: Option<(crate::NodeId, f32)>,
}

impl<'doc> LayoutPassState<'doc> {
    /// The containing block's inline size when `dom_id` is the box currently laid out in an
    /// orthogonal flow: its percentage padding resolves against it (see `layout::writing_mode`).
    #[inline]
    fn orthogonal_percent_basis_of(&self, dom_id: crate::NodeId) -> Option<f32> {
        #[cfg(feature = "writing-mode")]
        {
            self.orthogonal_percent_basis
                .filter(|(node, _)| *node == dom_id)
                .map(|(_, basis)| basis)
        }
        #[cfg(not(feature = "writing-mode"))]
        {
            let _ = dom_id;
            None
        }
    }

    /// Start a layout pass over `doc`.
    pub fn new(doc: &'doc mut BaseDocument) -> Self {
        #[cfg(feature = "writing-mode")]
        let root_id = doc.try_root_element().map(|root| root.id);
        Self {
            clamp_target: None,
            #[cfg(feature = "writing-mode")]
            root_wm: root_id.map_or(apace_stylo_takia::WritingMode::empty(), |id| {
                doc.root_layout_wm(id)
            }),
            doc,
            #[cfg(feature = "writing-mode")]
            root_id,
            #[cfg(feature = "writing-mode")]
            layout_wm: apace_stylo_takia::WritingMode::empty(),
            #[cfg(feature = "writing-mode")]
            current_align_axis_is_inline: false,
            #[cfg(feature = "writing-mode")]
            orthogonal_percent_basis: None,
        }
    }
}

impl Deref for LayoutPassState<'_> {
    type Target = BaseDocument;
    fn deref(&self) -> &BaseDocument {
        self.doc
    }
}

impl DerefMut for LayoutPassState<'_> {
    fn deref_mut(&mut self) -> &mut BaseDocument {
        self.doc
    }
}

impl LayoutPassState<'_> {
    fn node_from_id(&self, node_id: takia::prelude::NodeId) -> &Node {
        &self.nodes[dom_node_id(node_id)]
    }
    fn node_from_id_mut(&mut self, node_id: takia::prelude::NodeId) -> &mut Node {
        &mut self.nodes[dom_node_id(node_id)]
    }
}

impl LayoutPassState<'_> {
    /// Run the node's layout algorithm, then lay out the out-of-flow (absolute/fixed)
    /// boxes for which it is the containing block. Must be called inside the layout
    /// cache wrapper so that cache hits do not re-run the out-of-flow pass.
    fn compute_child_layout_internal(
        &mut self,
        node_id: NodeId,
        inputs: takia::tree::LayoutInput,
        block_ctx: Option<&mut BlockContext<'_>>,
    ) -> takia::tree::LayoutOutput {
        #[cfg(feature = "writing-mode")]
        {
            self.compute_child_layout_in_own_wm(node_id, inputs, block_ctx)
        }
        #[cfg(not(feature = "writing-mode"))]
        {
            self.compute_child_layout_in_current_wm(node_id, inputs, block_ctx)
        }
    }

    /// Lay out `node_id` in the writing mode of the currently running algorithm (its parent's)
    pub(crate) fn compute_child_layout_in_current_wm(
        &mut self,
        node_id: NodeId,
        inputs: takia::tree::LayoutInput,
        block_ctx: Option<&mut BlockContext<'_>>,
    ) -> takia::tree::LayoutOutput {
        // These wrappers depend on the *placed* children even for intrinsic
        // block-size queries. Measuring with the unadjusted stack height would
        // leave a parent grid's tracks larger than the final content.
        let mut inputs = inputs;
        if inputs.run_mode == RunMode::ComputeSize
            && inputs.axis != takia::RequestedAxis::Horizontal
            && (clamp::is_fieldset(self.node_from_id(node_id))
                || self
                    .node_from_id(node_id)
                    .primary_styles()
                    .is_some_and(|s| s.get_column().is_multicol()))
        {
            inputs.run_mode = RunMode::PerformLayout;
        }
        let mut output = self.dispatch_child_layout(node_id, inputs, block_ctx);
        if inputs.run_mode == RunMode::PerformLayout {
            if self
                .node_from_id(node_id)
                .primary_styles()
                .is_some_and(|s| s.get_column().is_multicol())
            {
                self.balance_block_columns(node_id, inputs, &mut output);
            }
            if clamp::is_fieldset(self.node_from_id(node_id)) {
                self.place_legend(node_id, inputs, &mut output);
            }
            self.export_baselines(node_id, &mut output);
            compute_oof_layout(self, node_id, &mut output);
        }
        output
    }

    /// The style of a node being laid out *by* the node whose algorithm is currently running,
    /// expressed in that node's writing mode (see `layout::writing_mode`).
    #[inline]
    pub(crate) fn child_layout_style<'a>(
        &self,
        node: &'a Node,
    ) -> apace_stylo_takia::TakiaStyloStyle<ComputedStyleRef<'a>> {
        #[cfg(feature = "writing-mode")]
        {
            let mut style = node.layout_style_in(self.layout_wm);
            style.align_axis_is_inline = self.current_align_axis_is_inline;
            style
        }
        #[cfg(not(feature = "writing-mode"))]
        {
            node.layout_style()
        }
    }

    fn dispatch_child_layout(
        &mut self,
        node_id: NodeId,
        inputs: takia::tree::LayoutInput,
        block_ctx: Option<&mut BlockContext<'_>>,
    ) -> takia::tree::LayoutOutput {
        let orthogonal_percent_basis = self.orthogonal_percent_basis_of(dom_node_id(node_id));
        let node = &mut self.doc.nodes[dom_node_id(node_id)];

        let scale = self.doc.viewport.scale();
        use crate::font_metrics::BoxFont;

        match &mut node.data {
            NodeData::Text(data) => {
                // With the new "inline context" architecture all text nodes should be wrapped in an
                // "inline layout context" and should therefore never be measured individually.
                #[cfg(feature = "tracing")]
                tracing::error!(
                    node_id = ?dom_node_id(node_id),
                    data = ?data,
                    "Tried to lay out text node individually",
                );

                #[cfg(not(feature = "tracing"))]
                let _ = data;

                takia::LayoutOutput::HIDDEN
                // unreachable!();

                // compute_leaf_layout(inputs, &node.style, |known_dimensions, available_space| {
                //     let context = TextContext {
                //         text_content: &data.content.trim(),
                //         writing_mode: WritingMode::Horizontal,
                //     };
                //     let font_metrics = FontMetrics {
                //         char_width: 8.0,
                //         char_height: 16.0,
                //     };
                //     text_measure_function(
                //         known_dimensions,
                //         available_space,
                //         &context,
                //         &font_metrics,
                //     )
                // })
            }
            NodeData::Element(element_data) | NodeData::AnonymousBlock(element_data) => {
                // TODO: deduplicate with single-line text input
                if *element_data.name.local == *"textarea" {
                    let rows = element_data
                        .attr(local_name!("rows"))
                        .and_then(|val| val.parse::<f32>().ok())
                        .unwrap_or(2.0);

                    let cols = element_data
                        .attr(local_name!("cols"))
                        .and_then(|val| val.parse::<f32>().ok());

                    let (font_size, line_height) = node.primary_styles().map_or((16., 16.), |s| {
                        let font = s.get_font();
                        (
                            font.font_size.used_size().px(),
                            BoxFont::new(&self.doc.font_ctx, font, scale).line_height(),
                        )
                    });
                    let mut output = compute_leaf_layout(
                        inputs,
                        &node.layout_style(),
                        resolve_calc_value,
                        |_known_size, _available_space| takia::Size {
                            width: cols.map(|cols| cols * font_size * 0.6).unwrap_or(300.0),
                            height: line_height * rows,
                        },
                    );
                    if node.primary_styles().is_some_and(|s| {
                        *s.get_box().get_baseline_source()
                            == style::values::computed::BaselineSource::First
                    }) {
                        let style = node.layout_style();
                        let pb = style
                            .padding()
                            .resolve_or_zero(inputs.parent_size.width, resolve_calc_value)
                            + style
                                .border()
                                .resolve_or_zero(inputs.parent_size.width, resolve_calc_value);
                        let line = resolved_line_height.unwrap_or(16.);
                        let vertical = style.style.writing_mode.is_text_vertical();
                        let base = if vertical {
                            line / 2.
                        } else {
                            let font = style.style.get_font();
                            let mut ctx = self.doc.font_ctx.lock().unwrap();
                            let mut query =
                                crate::font_metrics::query_for_font_styles(&mut ctx, font);
                            let mut ascent = line * 0.8;
                            query.matches_with(|matched| {
                                use skrifa::MetadataProvider;
                                if let Ok(face) = skrifa::FontRef::from_index(
                                    matched.blob.as_ref(),
                                    matched.index,
                                ) {
                                    let m = face.metrics(
                                        skrifa::instance::Size::new(font_size.unwrap_or(16.)),
                                        skrifa::instance::LocationRef::default(),
                                    );
                                    ascent = (line + m.ascent + m.descent) / 2.;
                                }
                                parley::fontique::QueryStatus::Stop
                            });
                            ascent
                        };
                        output.baselines.first = Some((pb.top + base).min(output.size.height));
                    }
                    if inputs.run_mode == RunMode::PerformLayout {
                        let pb = {
                            let style = node.layout_style();
                            style
                                .padding()
                                .resolve_or_zero(inputs.parent_size.width, resolve_calc_value)
                                + style
                                    .border()
                                    .resolve_or_zero(inputs.parent_size.width, resolve_calc_value)
                        };
                        let content_width = (output.size.width - pb.horizontal_axis_sum()).max(0.0);
                        let padding = node
                            .layout_style()
                            .padding()
                            .resolve_or_zero(inputs.parent_size.width, resolve_calc_value);
                        let doc = &mut *self.doc;
                        let scale = doc.viewport.scale();
                        let marker = doc.editor_marker(dom_node_id(node_id), content_width * scale);
                        let node = &mut doc.nodes[dom_node_id(node_id)];
                        if let Some(input) = node
                            .data
                            .downcast_element_mut()
                            .and_then(|el| el.text_input_data_mut())
                        {
                            input.overflow_marker = marker;
                            input.set_width(Some(content_width * scale));
                            input.editor.refresh_layout(
                                &mut doc.font_ctx.lock().unwrap(),
                                &mut doc.layout_ctx,
                            );
                            input.refresh_display_config(
                                &mut doc.font_ctx.lock().unwrap(),
                                &mut doc.layout_ctx,
                            );
                            // The leaf's intrinsic width is based on cols. Its
                            // scrollable width comes from the full editor text.
                            if let Some(layout) = input.display_editor().try_layout() {
                                let extra = (layout.full_width() / scale - content_width).max(0.);
                                let rtl = layout.is_rtl();
                                let overflow = output.scrollable_overflow_rect;
                                let client = content_width + padding.horizontal_axis_sum();
                                output.scrollable_overflow_rect = takia::ScrollableOverflow::new(
                                    takia::Rect {
                                        left: if rtl { -extra } else { 0. },
                                        right: if rtl { client } else { client + extra },
                                        top: overflow.top(),
                                        bottom: overflow.bottom(),
                                    },
                                    takia::Point { x: rtl, y: false },
                                );
                            }
                        }
                    }
                    return output;
                }

                if *element_data.name.local == *"input" {
                    match element_data.attr(local_name!("type")) {
                        // if the input type is hidden, hide it
                        Some("hidden") => {
                            return takia::LayoutOutput::HIDDEN;
                        }
                        Some("checkbox") => {
                            return compute_leaf_layout(
                                inputs,
                                &node.layout_style(),
                                resolve_calc_value,
                                |_known_size, _available_space| {
                                    let size = node.layout_style().size();
                                    let width = size.width.resolve_or_zero(
                                        inputs.parent_size.width,
                                        resolve_calc_value,
                                    );
                                    let height = size.height.resolve_or_zero(
                                        inputs.parent_size.height,
                                        resolve_calc_value,
                                    );
                                    let min_size = width.min(height);
                                    takia::Size {
                                        width: min_size,
                                        height: min_size,
                                    }
                                },
                            );
                        }
                        None | Some("text" | "password" | "email" | "tel" | "url" | "search") => {
                            let columns = element_data
                                .attr(local_name!("size"))
                                .and_then(|v| {
                                    style::servo::attr::parse_unsigned_integer(v.chars()).ok()
                                })
                                .filter(|&n| n > 0)
                                .unwrap_or(20);
                            let style = node.primary_styles();
                            let font = style
                                .as_ref()
                                .map(|s| BoxFont::new(&self.doc.font_ctx, s.get_font(), scale));
                            let output = compute_leaf_layout(
                                inputs,
                                &node.layout_style(),
                                resolve_calc_value,
                                |known_size, _available_space| takia::Size {
                                    width: known_size
                                        .width
                                        .or_else(|| font.as_ref()?.text_input_width(columns))
                                        .unwrap_or(300.),
                                    height: known_size.height.unwrap_or_else(|| {
                                        font.as_ref().map_or(16., |f| f.line_height())
                                    }),
                                },
                            );
                            drop(style);
                            if inputs.run_mode == RunMode::PerformLayout {
                                let pb = {
                                    let style = node.layout_style();
                                    style.padding().resolve_or_zero(
                                        inputs.parent_size.width,
                                        resolve_calc_value,
                                    ) + style.border().resolve_or_zero(
                                        inputs.parent_size.width,
                                        resolve_calc_value,
                                    )
                                };
                                let content_width =
                                    (output.size.width - pb.horizontal_axis_sum()).max(0.0);
                                let doc = &mut *self.doc;
                                let scale = doc.viewport.scale();
                                let marker =
                                    doc.editor_marker(dom_node_id(node_id), content_width * scale);
                                if let Some(input) = doc.nodes[dom_node_id(node_id)]
                                    .element_data_mut()
                                    .and_then(|e| e.text_input_data_mut())
                                {
                                    // Only the hint uses the viewport width. The editable
                                    // single-line layout must keep its intrinsic width for caret
                                    // scrolling.
                                    input.overflow_marker = marker;
                                    input.set_placeholder_width(Some(content_width * scale));
                                    input.refresh_display(
                                        &mut doc.font_ctx.lock().unwrap(),
                                        &mut doc.layout_ctx,
                                    );
                                }
                            }
                            return output;
                        }
                        _ => {}
                    }
                }

                if is_replaced_element(&element_data.name.local) {
                    // Width/height attributes are presentational hints mapped to the CSS
                    // width/height properties by
                    // `synthesize_presentational_hints_for_legacy_attributes`, so they
                    // are already part of the style. They are only read here for the
                    // elements whose attributes determine their *intrinsic* size
                    // (canvas, and custom widgets on canvas tags).
                    let attr_size = takia::Size {
                        width: element_data
                            .attr(local_name!("width"))
                            .and_then(|val| val.parse::<f32>().ok()),
                        height: element_data
                            .attr(local_name!("height"))
                            .and_then(|val| val.parse::<f32>().ok()),
                    };

                    // Get the element's intrinsic dimensions and default object size
                    let (intrinsic_sizes, default_object_size) = match &element_data.special_data {
                        SpecialElementData::Image(image_data) => match &**image_data {
                            ImageData::Raster(image) => {
                                let (width, height) = (image.width as f32, image.height as f32);
                                (
                                    IntrinsicSizes {
                                        width: Some(width),
                                        height: Some(height),
                                        ratio: Some(width / height),
                                    },
                                    DEFAULT_OBJECT_SIZE,
                                )
                            }
                            #[cfg(feature = "svg")]
                            ImageData::Svg(svg) => {
                                let mut width = svg.intrinsic_width();
                                let mut height = svg.intrinsic_height();
                                // An SVG with no declared dimensions and no viewBox has no
                                // intrinsic dimensions per CSS, but usvg still resolves a
                                // concrete size; use it in place of the default object size.
                                if width.is_none()
                                    && height.is_none()
                                    && svg.viewbox_aspect_ratio().is_none()
                                {
                                    let size = svg.tree.size();
                                    width = Some(size.width());
                                    height = Some(size.height());
                                }
                                (
                                    IntrinsicSizes {
                                        width,
                                        height,
                                        ratio: Some(svg.aspect_ratio()),
                                    },
                                    DEFAULT_OBJECT_SIZE,
                                )
                            }
                            ImageData::None => (IntrinsicSizes::default(), takia::Size::ZERO),
                        },
                        SpecialElementData::Canvas(_)
                        | SpecialElementData::SubDocument(_)
                        | SpecialElementData::None => {
                            tag_intrinsic_sizes(&element_data.name.local, attr_size)
                        }
                        #[cfg(feature = "custom-widget")]
                        SpecialElementData::CustomWidget(widget_data) => {
                            let (fallback, default_object_size) =
                                tag_intrinsic_sizes(&element_data.name.local, attr_size);
                            // A canvas's content attributes determine its intrinsic size,
                            // overriding the widget-reported one; the widget-reported size
                            // in turn overrides the tag's fallback.
                            let attr_intrinsic =
                                if *element_data.name.local == local_name!("canvas") {
                                    attr_size
                                } else {
                                    takia::Size::NONE
                                };
                            let attr_ratio = match (attr_intrinsic.width, attr_intrinsic.height) {
                                (Some(w), Some(h)) => Some(w / h),
                                _ => None,
                            };
                            let widget_sizes = widget_data.widget.intrinsic_sizes();
                            (
                                IntrinsicSizes {
                                    width: attr_intrinsic
                                        .width
                                        .or(widget_sizes.width)
                                        .or(fallback.width),
                                    height: attr_intrinsic
                                        .height
                                        .or(widget_sizes.height)
                                        .or(fallback.height),
                                    ratio: attr_ratio.or(widget_sizes.ratio).or(fallback.ratio),
                                },
                                default_object_size,
                            )
                        }
                        _ => unreachable!(),
                    };

                    #[cfg(feature = "writing-mode")]
                    let (intrinsic_sizes, default_object_size) =
                        if node.writing_mode().is_vertical() {
                            // Intrinsic sizes are physical; the element's algorithm runs in its own
                            // writing mode
                            (
                                crate::layout::replaced::IntrinsicSizes {
                                    width: intrinsic_sizes.height,
                                    height: intrinsic_sizes.width,
                                    ratio: intrinsic_sizes.ratio.map(|ratio| 1.0 / ratio),
                                },
                                default_object_size.transpose(),
                            )
                        } else {
                            (intrinsic_sizes, default_object_size)
                        };

                    let replaced_context = ReplacedContext {
                        intrinsic_sizes,
                        default_object_size,
                    };

                    let mut style = node.layout_style();
                    style.set_percent_basis(orthogonal_percent_basis);
                    return compute_replaced_layout(
                        inputs,
                        &style,
                        resolve_calc_value,
                        &replaced_context,
                    );
                }

                if node.flags.is_table_root() {
                    // The space available to an absolutely positioned table never exceeds
                    // the size of its containing block (less the table's margins), even
                    // when negative insets would otherwise add to it
                    // (https://drafts.csswg.org/css-tables-3/#abspos).
                    let mut inputs = inputs;
                    if self.nodes[dom_node_id(node_id)].is_out_of_flow() {
                        let margin = self.nodes[dom_node_id(node_id)]
                            .layout_style()
                            .margin()
                            .resolve_or_zero(inputs.parent_size.width, resolve_calc_value);
                        let max_available_space = inputs
                            .parent_size
                            .maybe_sub(margin.sum_axes())
                            .maybe_max(takia::Size::ZERO);
                        inputs.available_space =
                            inputs.available_space.maybe_min(max_available_space);
                    }

                    let SpecialElementData::TableRoot(context) = &self.nodes[dom_node_id(node_id)]
                        .data
                        .downcast_element()
                        .unwrap()
                        .special_data
                    else {
                        panic!("Node marked as table root but doesn't have TableContext");
                    };
                    if context.captions_only {
                        // No cell tracks or border spacing separate the captions.
                        return compute_block_layout(self, node_id, inputs, None);
                    }
                    let context = Arc::clone(context);

                    let mut table_wrapper = TableTreeWrapper {
                        doc: self,
                        ctx: context,
                    };
                    // A known block size belongs to the wrapper. Captions
                    // sit outside the cell grid and must not stretch its tracks.
                    let mut grid_inputs = inputs;
                    if !table_wrapper.ctx.captions.is_empty()
                        && let Some(height) = inputs.known_dimensions.height
                    {
                        let width = inputs
                            .known_dimensions
                            .width
                            .or(inputs.available_space.width.into_option())
                            .unwrap_or_default();
                        let (top, bottom) = table_wrapper.doc.layout_table_captions(
                            &table_wrapper.ctx,
                            takia::LayoutInput {
                                run_mode: RunMode::ComputeSize,
                                axis: takia::RequestedAxis::Both,
                                ..inputs
                            },
                            width,
                            0.,
                        );
                        grid_inputs.known_dimensions.height = Some((height - top - bottom).max(0.));
                    }
                    let mut output = compute_grid_layout(&mut table_wrapper, node_id, grid_inputs);

                    // Absolutely positioned children take no part in the table grid. Their
                    // static position is the top-left of the table's content box.
                    let context = table_wrapper.ctx;
                    if inputs.run_mode == RunMode::PerformLayout && !context.oof_children.is_empty()
                    {
                        let style = &context.style;
                        let parent_width = inputs.parent_size.width;
                        let padding = style
                            .padding
                            .resolve_or_zero(parent_width, resolve_calc_value);
                        let border = style
                            .border
                            .resolve_or_zero(parent_width, resolve_calc_value);
                        let static_position = takia::Point {
                            x: padding.left + border.left,
                            y: padding.top + border.top,
                        }
                        .map(|pos| AxisStaticPosition::from_edge(pos, AxisStaticEdge::Start));
                        let in_flow_count = context.cells.len();
                        for (idx, (child_id, position)) in context.oof_children.iter().enumerate() {
                            output.oof_candidates.push(OofCandidate {
                                node: takia_node_id(*child_id),
                                order: (in_flow_count + idx) as u32,
                                position: *position,
                                static_position,
                            });
                        }
                    }

                    self.layout_table_wrapper(&context, inputs, &mut output);
                    // HACK: Cap scrollable overflow at node size to prevent scrolling
                    let overflow = output.scrollable_overflow_rect;
                    output.scrollable_overflow_rect = takia::ScrollableOverflow::new(
                        takia::Rect {
                            left: 0.0,
                            top: 0.0,
                            right: overflow.right().min(output.size.width),
                            bottom: overflow.bottom().min(output.size.height),
                        },
                        output.scrollable_overflow_rect.is_reversed(),
                    );

                    return output;
                }

                if node.flags.contains(crate::node::NodeFlags::SIMPLE_RUBY)
                    && let Some((font, line)) = node.primary_styles().map(|style| {
                        let font = style.get_font();
                        (
                            font.font_size.used_size().px(),
                            BoxFont::new(&self.doc.font_ctx, font, scale).line_height(),
                        )
                    })
                {
                    use style::values::specified::text::RubyPosition;
                    let under = node.primary_styles().is_some_and(|s| {
                        matches!(
                            s.get_inherited_text().ruby_position,
                            RubyPosition::Under | RubyPosition::AlternateUnder
                        )
                    });
                    // Lay out the base and annotation as two centered lines. Use
                    // the base baseline in the parent and share its half-leading
                    // with the annotation on the corresponding side.
                    let mut output = compute_block_layout(self, node_id, inputs, None);
                    let annotation = (output.size.height - line).max(0.);
                    let shared = annotation.min(((line - font) / 2.).max(0.));
                    let extra = annotation - shared;
                    output.size.height -= shared;
                    if !under {
                        output.baselines.first = output.baselines.first.map(|v| v + extra);
                    }
                    output.baselines.last = output.baselines.first;
                    if inputs.run_mode == RunMode::PerformLayout && self.child_count(node_id) == 2 {
                        let base = self.get_child_id(node_id, 0);
                        let rt = self.get_child_id(node_id, 1);
                        if under {
                            self.node_from_id_mut(rt).unrounded_layout_mut().location.y -= shared;
                        } else {
                            self.node_from_id_mut(base)
                                .unrounded_layout_mut()
                                .location
                                .y += extra;
                            self.node_from_id_mut(rt).unrounded_layout_mut().location.y = 0.;
                        }
                    }
                    return output;
                }

                if node.flags.is_inline_root() {
                    return self.compute_inline_layout(dom_node_id(node_id), inputs, block_ctx);
                }

                // The default CSS file will set
                match node.takia_display() {
                    Display::Block | Display::FlowRoot
                        if let Some(budget) = clamp::Budget::new(node) =>
                    {
                        self.layout_clamped_blocks(node_id, inputs, budget)
                    }
                    Display::Block => compute_block_layout(self, node_id, inputs, block_ctx),
                    Display::FlowRoot => compute_block_layout(self, node_id, inputs, None),
                    Display::Flex => {
                        #[cfg(feature = "writing-mode")]
                        {
                            self.current_align_axis_is_inline = node.is_column_flex_container();
                        }
                        compute_flexbox_layout(self, node_id, inputs)
                    }
                    Display::Grid => compute_grid_layout(self, node_id, inputs),
                    Display::None => takia::LayoutOutput::HIDDEN,
                }
            }
            NodeData::Document(_) => compute_block_layout(self, node_id, inputs, None),

            _ => takia::LayoutOutput::HIDDEN,
        }
    }
}

impl TraversePartialTree for LayoutPassState<'_> {
    type ChildIter<'a>
        = RefCellChildIter<'a>
    where
        Self: 'a;

    fn child_ids(&self, node_id: NodeId) -> Self::ChildIter<'_> {
        let layout_children = self.node_from_id(node_id).layout_children.borrow(); //.unwrap().as_ref();
        RefCellChildIter::new(Ref::map(layout_children, |children| {
            children.as_ref().map(|c| c.as_slice()).unwrap_or(&[])
        }))
    }

    fn child_count(&self, node_id: NodeId) -> usize {
        self.node_from_id(node_id)
            .layout_children
            .borrow()
            .as_ref()
            .map(|c| c.len())
            .unwrap_or(0)
    }

    fn get_child_id(&self, node_id: NodeId, index: usize) -> NodeId {
        takia_node_id(
            self.node_from_id(node_id)
                .layout_children
                .borrow()
                .as_ref()
                .unwrap()[index],
        )
    }
}
impl TraverseTree for LayoutPassState<'_> {}

impl LayoutPartialTree for LayoutPassState<'_> {
    type CoreContainerStyle<'a>
        = TakiaStyloStyle<ComputedStyleRef<'a>>
    where
        Self: 'a;

    type CustomIdent = Atom;

    fn get_core_container_style(&self, node_id: NodeId) -> Self::CoreContainerStyle<'_> {
        #[cfg(feature = "writing-mode")]
        {
            // Container styles are read by the node's own algorithm (or, for the containing block
            // of an out-of-flow box, by that box's algorithm) and are expressed in the node's
            // writing mode.
            let dom_id = dom_node_id(node_id);
            let mut style = self.nodes[dom_id].layout_style_in(self.layout_wm_of(dom_id));
            style.set_percent_basis(self.orthogonal_percent_basis_of(dom_id));
            style
        }
        #[cfg(not(feature = "writing-mode"))]
        {
            self.node_from_id(node_id).layout_style()
        }
    }

    fn set_unrounded_layout(&mut self, node_id: NodeId, layout: &Layout) {
        self.nodes
            .set_unrounded_layout(dom_node_id(node_id), *layout);
    }

    fn resolve_calc_value(&self, calc_ptr: *const (), parent_size: f32) -> f32 {
        resolve_calc_value(calc_ptr, parent_size)
    }

    #[inline(always)]
    fn compute_child_layout(
        &mut self,
        node_id: NodeId,
        inputs: takia::LayoutInput,
    ) -> takia::LayoutOutput {
        compute_cached_layout(self, node_id, inputs, |tree, node_id, inputs| {
            tree.compute_child_layout_internal(node_id, inputs, None)
        })
    }
}

impl LayoutContainingBlock for LayoutPassState<'_> {
    type OofItemStyle<'a>
        = TakiaStyloStyle<ComputedStyleRef<'a>>
    where
        Self: 'a;

    fn get_oof_item_style(&self, node_id: NodeId) -> Self::OofItemStyle<'_> {
        self.child_layout_style(self.node_from_id(node_id))
    }

    fn clear_hoisted_children(&mut self, node_id: NodeId) {
        let containing_block = dom_node_id(node_id);
        let mut hoisted = self.node_from_id(node_id).hoisted_children.borrow_mut();
        for &hoisted_id in hoisted.iter() {
            // A box which has since been claimed by another containing block
            // must keep pointing at that one.
            if let Some(node) = self.nodes.get(hoisted_id) {
                if node.oof_containing_block.get() == Some(containing_block) {
                    node.oof_containing_block.set(None);
                }
            }
        }
        hoisted.clear();
    }

    fn add_hoisted_children(&mut self, node_id: NodeId, hoisted: &[NodeId]) {
        let containing_block = dom_node_id(node_id);
        let node = self.node_from_id(node_id);
        node.hoisted_children
            .borrow_mut()
            .extend(hoisted.iter().copied().map(dom_node_id));
        for &hoisted_id in hoisted {
            self.node_from_id(hoisted_id)
                .oof_containing_block
                .set(Some(containing_block));
        }
    }

    fn get_detailed_layout_info(&self, node_id: NodeId) -> &DetailedLayoutInfo<Atom> {
        self.node_from_id(node_id)
            .element_data()
            .map(|element| &element.detailed_layout_info)
            .unwrap_or(&DetailedLayoutInfo::None)
    }
}

impl takia::CacheTree for LayoutPassState<'_> {
    #[inline]
    fn cache_get(
        &self,
        node_id: NodeId,
        inputs: &takia::LayoutInput,
    ) -> Option<takia::LayoutOutput> {
        self.node_from_id(node_id)
            .try_layout_data()?
            .cache
            .get(inputs)
    }

    #[inline]
    fn cache_store(
        &mut self,
        node_id: NodeId,
        inputs: &takia::LayoutInput,
        layout_output: takia::LayoutOutput,
    ) {
        self.node_from_id_mut(node_id)
            .cache_mut()
            .store(inputs, layout_output);
    }

    #[inline]
    fn cache_clear(&mut self, node_id: NodeId) {
        self.node_from_id_mut(node_id).clear_layout_cache();
    }
}

impl takia::LayoutBlockContainer for LayoutPassState<'_> {
    type BlockContainerStyle<'a>
        = TakiaStyloStyle<ComputedStyleRef<'a>>
    where
        Self: 'a;

    type BlockItemStyle<'a>
        = TakiaStyloStyle<ComputedStyleRef<'a>>
    where
        Self: 'a;

    fn get_block_container_style(&self, node_id: NodeId) -> Self::BlockContainerStyle<'_> {
        self.get_core_container_style(node_id)
    }

    fn get_block_child_style(&self, child_node_id: NodeId) -> Self::BlockItemStyle<'_> {
        self.child_layout_style(self.node_from_id(child_node_id))
    }

    #[inline(always)]
    fn compute_block_child_layout(
        &mut self,
        node_id: NodeId,
        inputs: takia::LayoutInput,
        block_ctx: Option<&mut BlockContext<'_>>,
    ) -> takia::LayoutOutput {
        compute_cached_layout(self, node_id, inputs, |tree, node_id, inputs| {
            tree.compute_child_layout_internal(node_id, inputs, block_ctx)
        })
    }
}

impl takia::LayoutFlexboxContainer for LayoutPassState<'_> {
    type FlexboxContainerStyle<'a>
        = TakiaStyloStyle<ComputedStyleRef<'a>>
    where
        Self: 'a;

    type FlexboxItemStyle<'a>
        = TakiaStyloStyle<ComputedStyleRef<'a>>
    where
        Self: 'a;

    fn get_flexbox_container_style(&self, node_id: NodeId) -> Self::FlexboxContainerStyle<'_> {
        self.get_core_container_style(node_id)
    }

    fn get_flexbox_child_style(&self, child_node_id: NodeId) -> Self::FlexboxItemStyle<'_> {
        self.child_layout_style(self.node_from_id(child_node_id))
    }
}

impl takia::LayoutGridContainer for LayoutPassState<'_> {
    type GridContainerStyle<'a>
        = TakiaStyloStyle<ComputedStyleRef<'a>>
    where
        Self: 'a;

    type GridItemStyle<'a>
        = TakiaStyloStyle<ComputedStyleRef<'a>>
    where
        Self: 'a;

    fn get_grid_container_style(&self, node_id: NodeId) -> Self::GridContainerStyle<'_> {
        self.get_core_container_style(node_id)
    }

    fn get_grid_child_style(&self, child_node_id: NodeId) -> Self::GridItemStyle<'_> {
        self.child_layout_style(self.node_from_id(child_node_id))
    }

    fn set_detailed_grid_info(
        &mut self,
        node_id: NodeId,
        detailed_grid_info: takia::DetailedGridInfo<Atom>,
    ) {
        let node = self.node_from_id_mut(node_id);
        if let Some(element) = node.element_data_mut() {
            element.detailed_layout_info = DetailedLayoutInfo::Grid(Box::new(detailed_grid_info));
        }
    }
}

// The rounding pass works in device pixels. Keep both the cached layout
// and the final layout in CSS pixels so hit testing and paint agree.
fn scale_layout(mut layout: Layout, factor: f32) -> Layout {
    if factor == 1.0 {
        return layout;
    }
    let scale = |v: f32| v * factor;
    layout.location = layout.location.map(scale);
    layout.size = layout.size.map(scale);
    layout.scrollbar_size = layout.scrollbar_size.map(scale);
    layout.padding = layout.padding.map(scale);
    layout.border = layout.border.map(scale);
    let overflow = layout.scrollable_overflow_rect;
    layout.scrollable_overflow_rect =
        takia::ScrollableOverflow::new(overflow.rect().map(scale), overflow.is_reversed());
    // Margins do not participate in rounding and pass through unchanged.
    layout
}

impl RoundTree for LayoutPassState<'_> {
    fn get_unrounded_layout(&self, node_id: NodeId) -> Layout {
        scale_layout(
            *self.node_from_id(node_id).unrounded_layout(),
            self.viewport.scale(),
        )
    }

    fn set_final_layout(&mut self, node_id: NodeId, layout: &Layout) {
        let mut layout = scale_layout(*layout, self.viewport.scale().recip());
        let node = self.node_from_id(node_id);
        // Parley positions glyphs and atomic inlines at fractional advances.
        // Keep text in an inline-block on the same horizontal grid as the
        // preceding glyphs, including when the last line ends in a marker.
        if node.flags.is_inline_root()
            && node.display_style() == Some(style::values::computed::Display::InlineBlock)
            && let Some(parent) = node.layout_parent.get()
            && self.nodes[parent].flags.is_inline_root()
            && self.nodes[parent]
                .primary_styles()
                .is_some_and(|s| !s.writing_mode.is_vertical())
            && !self.is_out_of_flow(node_id)
        {
            layout.location.x = node.unrounded_layout().location.x;
        }
        let layout = &layout;
        // Rounding visits clean descendants too. Preserve their paint versions.
        if self.node_from_id(node_id).final_layout() != layout {
            *self.node_from_id_mut(node_id).final_layout_mut() = *layout;
        }
    }

    fn is_out_of_flow(&self, node_id: NodeId) -> bool {
        self.node_from_id(node_id)
            .out_of_flow
            .load(core::sync::atomic::Ordering::Relaxed)
    }

    fn hoisted_child_count(&self, node_id: NodeId) -> usize {
        self.node_from_id(node_id).hoisted_children.borrow().len()
    }

    fn get_hoisted_child_id(&self, node_id: NodeId, index: usize) -> NodeId {
        takia_node_id(self.node_from_id(node_id).hoisted_children.borrow()[index])
    }
}

pub(crate) struct TakiaDebugTree<'doc>(pub(crate) &'doc BaseDocument);

impl TakiaDebugTree<'_> {
    fn node_from_id(&self, node_id: NodeId) -> &Node {
        &self.0.nodes[dom_node_id(node_id)]
    }
}

impl TraversePartialTree for TakiaDebugTree<'_> {
    type ChildIter<'a>
        = RefCellChildIter<'a>
    where
        Self: 'a;

    fn child_ids(&self, node_id: NodeId) -> Self::ChildIter<'_> {
        let layout_children = self.node_from_id(node_id).layout_children.borrow();
        RefCellChildIter::new(Ref::map(layout_children, |children| {
            children.as_ref().map(|c| c.as_slice()).unwrap_or(&[])
        }))
    }

    fn child_count(&self, node_id: NodeId) -> usize {
        self.node_from_id(node_id)
            .layout_children
            .borrow()
            .as_ref()
            .map(|c| c.len())
            .unwrap_or(0)
    }

    fn get_child_id(&self, node_id: NodeId, index: usize) -> NodeId {
        takia_node_id(
            self.node_from_id(node_id)
                .layout_children
                .borrow()
                .as_ref()
                .unwrap()[index],
        )
    }
}

impl TraverseTree for TakiaDebugTree<'_> {}

impl PrintTree for TakiaDebugTree<'_> {
    fn get_debug_label(&self, node_id: NodeId) -> &'static str {
        let node = &self.node_from_id(node_id);

        match node.data {
            NodeData::Document(_) => "DOCUMENT",
            NodeData::Doctype { .. } => "DOCTYPE",
            NodeData::ProcessingInstruction { .. } => "PROCESSING INSTRUCTION",
            NodeData::Text { .. } => node.node_debug_str().leak(),
            NodeData::Comment { .. } => "COMMENT",
            NodeData::AnonymousBlock(_) => "ANONYMOUS BLOCK",
            NodeData::Element(_) => {
                let style = node.layout_style();
                let display = match node.takia_display() {
                    Display::Flex => match takia::FlexboxContainerStyle::flex_direction(&style) {
                        FlexDirection::Row | FlexDirection::RowReverse => "FLEX ROW",
                        FlexDirection::Column | FlexDirection::ColumnReverse => "FLEX COL",
                    },
                    Display::Grid => "GRID",
                    Display::Block => "BLOCK",
                    Display::FlowRoot => "FLOW ROOT",
                    Display::None => "NONE",
                };
                format!("{} ({})", node.node_debug_str(), display).leak()
            }
        }
    }

    fn get_final_layout(&self, node_id: NodeId) -> Layout {
        *self.node_from_id(node_id).final_layout()
    }
}

// pub struct ChildIter<'a>(std::slice::Iter<'a, usize>);
// impl<'a> Iterator for ChildIter<'a> {
//     type Item = NodeId;
//     fn next(&mut self) -> Option<Self::Item> {
//         self.0.next().copied().map(NodeId::from)
//     }
// }

pub struct RefCellChildIter<'a> {
    items: Ref<'a, [crate::NodeId]>,
    idx: usize,
}
impl<'a> RefCellChildIter<'a> {
    fn new(items: Ref<'a, [crate::NodeId]>) -> RefCellChildIter<'a> {
        RefCellChildIter { items, idx: 0 }
    }
}

impl Iterator for RefCellChildIter<'_> {
    type Item = NodeId;
    fn next(&mut self) -> Option<Self::Item> {
        self.items.get(self.idx).map(|id| {
            self.idx += 1;
            takia_node_id(*id)
        })
    }
}
