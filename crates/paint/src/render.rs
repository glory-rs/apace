mod background;
mod border;
mod box_shadow;
pub(crate) mod cache;
mod clip_path;
mod display_list;
mod form_controls;
mod fragment;
mod mask;
mod overflow;

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

use anyrender::{PaintScene, Scene};
use apace_dom::node::{
    ListItemLayout, ListItemLayoutPosition, Marker, NodeData, RasterImageData, TextInputData,
    TextNodeData,
};
use apace_dom::{BaseDocument, CopyStyleGetters, ElementData, Node, NodeId, local_name};
use apace_traits::devtools::DevtoolSettings;
use apace_traits::events::Point as ApacePoint;
use kurbo::{self, Affine, Insets, Point, Rect, Shape, Size, Stroke, Vec2};
use peniko::{self, BlendMode, Fill, ImageData, ImageSampler};
use style::Zero as _;
use style::computed_values::isolation::T as Isolation;
use style::dom::TElement;
use style::properties::ComputedValues;
use style::properties::generated::longhands::visibility::computed_value::T as StyloVisibility;
use style::properties::style_structs::Font;
use style::values::computed::{BorderCornerRadius, CSSPixelLength, ColorOrAuto, Contain, Overflow};
use style::values::generics::color::GenericColor;
use style::values::specified::box_::{DisplayInside, DisplayOutside};
use style::values::specified::image::ImageRendering;
use takia::Layout;

use super::kurbo_css::CssBox;
use crate::blend::convert_blend_mode;
use crate::color::{Color, ToColorColor};
use crate::debug_overlay::render_debug_overlay;
use crate::filters::convert_filters;
use crate::kurbo_css::NonUniformRoundedRectRadii;
use crate::layers::LayerManager;
use crate::sizing::compute_object_fit;
use crate::text::{DrawTextContext, TextPaintOptions};
use crate::{CustomWidgetSceneMap, SELECTION_COLOR};

/// An opacity just below 1.0, used to force the renderer to allocate an isolated
/// buffer for mask and text-clip isolation layers. Renderers (e.g. vello_cpu) may optimize
/// layers with `Mix::Normal`/`Compose::SrcOver` and an opacity of exactly 1.0 into
/// plain non-isolated clip layers, in which case the `Compose::DestIn` mask
/// compositing would erase the backdrop behind the element rather than just the
/// element's own content.
pub(super) const ALMOST_OPAQUE: f32 = 1.0 - f32::EPSILON;

/// A view of the track positions reported by takia in physical (left-to-right /
/// top-to-bottom) order. Takia reports tracks in logical order, which for RTL grid
/// containers is physically reversed.
#[derive(Clone, Copy)]
pub(crate) struct PhysicalTracks<'a> {
    positions: &'a [takia::Line<f32>],
    reversed: bool,
}

impl<'a> PhysicalTracks<'a> {
    pub(crate) fn from_tracks<S: takia::CheapCloneStr>(
        tracks: &'a takia::DetailedGridTracksInfo<S>,
    ) -> Self {
        let positions = tracks.positions.as_slice();
        let reversed = positions
            .first()
            .zip(positions.last())
            .is_some_and(|(first, last)| first.start > last.start);
        Self {
            positions,
            reversed,
        }
    }

    fn get(self, index: usize) -> takia::Line<f32> {
        if self.reversed {
            self.positions[self.positions.len() - 1 - index]
        } else {
            self.positions[index]
        }
    }

    /// Iterate track positions in physical order
    pub(crate) fn iter(self) -> impl ExactSizeIterator<Item = takia::Line<f32>> + 'a {
        (0..self.positions.len()).map(move |index| self.get(index))
    }

    /// The physical start position of the first track
    pub(crate) fn origin(self) -> f32 {
        if self.positions.is_empty() {
            0.0
        } else {
            self.get(0).start
        }
    }

    /// Total distance from the start of the first track to the end of the last track
    pub(crate) fn span(self) -> f32 {
        if self.positions.is_empty() {
            0.0
        } else {
            self.get(self.positions.len() - 1).end - self.get(0).start
        }
    }
}

/// A short-lived struct which holds a bunch of parameters for rendering a scene so
/// that we don't have to pass them down as parameters
pub struct ApaceDomPainter<'dom, 'a> {
    /// Input parameters (read only) for generating the Scene
    pub(crate) dom: &'dom BaseDocument,
    pub(crate) scale: f64,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) initial_x: f64,
    pub(crate) initial_y: f64,
    /// The id of the document's root element (cached to avoid re-resolving it for every element)
    pub(crate) root_element_id: Option<NodeId>,
    pub(crate) canvas_background_node_id: Option<NodeId>,
    /// Scrollbar hover/drag state, resolved once per scene like the root element
    #[cfg(feature = "scrollbars")]
    pub(crate) hovered_scrollbar: Option<apace_dom::node::ScrollbarRef>,
    #[cfg(feature = "scrollbars")]
    pub(crate) scrollbar_drag_target: Option<apace_dom::node::ScrollbarRef>,
    pub(crate) layer_manager: LayerManager,
    /// Reusable scratch allocations shared by all text layouts painted for this document.
    pub(crate) draw_text_context: RefCell<DrawTextContext>,
    /// Cached selection ranges for O(1) lookup: node_id -> (start_offset, end_offset)
    pub(crate) selection_ranges: HashMap<NodeId, (usize, usize)>,

    // Pre-computed `Scene`s for each CustomWidget
    pub(crate) custom_widget_scenes: &'a CustomWidgetSceneMap,
    cache: Option<&'a cache::PaintCache>,
    pub(crate) path_cache: Option<&'a cache::PaintCache>,
}

impl<'dom, 'a> ApaceDomPainter<'dom, 'a> {
    /// Isolated child painter for recording a display-list group: starts with a
    /// fresh layer budget and disables recursive list/fragment/stats updates
    /// while sharing the document metadata and local BezPath geometry cache.
    pub(super) fn for_list_record(&self) -> Self {
        Self {
            dom: self.dom,
            scale: self.scale,
            width: self.width,
            height: self.height,
            initial_x: self.initial_x,
            initial_y: self.initial_y,
            root_element_id: self.root_element_id,
            canvas_background_node_id: self.canvas_background_node_id,
            #[cfg(feature = "scrollbars")]
            hovered_scrollbar: self.hovered_scrollbar,
            #[cfg(feature = "scrollbars")]
            scrollbar_drag_target: self.scrollbar_drag_target,
            layer_manager: LayerManager::default(),
            draw_text_context: RefCell::new(DrawTextContext::default()),
            selection_ranges: HashMap::new(),
            custom_widget_scenes: self.custom_widget_scenes,
            cache: None,
            path_cache: self.path_cache.or(self.cache),
        }
    }

    /// Create a new ApaceDomPainter for the given document
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        dom: &'dom BaseDocument,
        scale: f64,
        width: u32,
        height: u32,
        initial_x: f64,
        initial_y: f64,
        custom_widget_scenes: &'a CustomWidgetSceneMap,
        cache: Option<&'a cache::PaintCache>,
    ) -> Self {
        let selection_ranges: HashMap<NodeId, (usize, usize)> = if dom.has_text_selection() {
            dom.get_text_selection_ranges()
                .into_iter()
                .map(|(node_id, start, end)| (node_id, (start, end)))
                .collect()
        } else {
            HashMap::new()
        };

        let layer_manager = LayerManager::default();
        let root_element_id = dom.try_root_element().map(|el| el.id);
        let canvas_background_node_id = dom.try_root_element().and_then(|root| {
            let styles = root.primary_styles();
            let color = styles
                .as_ref()
                .map_or(&GenericColor::TRANSPARENT_BLACK, |s| {
                    s.get_background_color()
                });
            if *color == GenericColor::TRANSPARENT_BLACK {
                root.children.iter().find_map(|id| {
                    dom.get_node(*id)
                        .filter(|node| node.data.is_element_with_tag_name(&local_name!("body")))
                        .map(|body| body.id)
                })
            } else {
                Some(root.id)
            }
        });

        Self {
            dom,
            scale,
            width,
            height,
            initial_x,
            initial_y,
            root_element_id,
            canvas_background_node_id,
            #[cfg(feature = "scrollbars")]
            hovered_scrollbar: dom.hovered_scrollbar(),
            #[cfg(feature = "scrollbars")]
            scrollbar_drag_target: dom.scrollbar_drag_target(),
            layer_manager,
            draw_text_context: RefCell::new(DrawTextContext::default()),
            selection_ranges,
            custom_widget_scenes,
            cache,
            path_cache: cache,
        }
    }

    /// Draw the current tree to current render surface
    /// Eventually we'll want the surface itself to be passed into the render function, along with
    /// things like the viewport
    ///
    /// This assumes styles are resolved and layout is complete.
    /// Make sure you do those before trying to render
    pub fn paint_scene<S: PaintScene>(&self, scene: &mut S, sink: Option<crate::GroupSink<S>>) {
        if self.dom.has_pending_critical_resources() {
            return;
        }

        // Simply render the document (the root element (note that this is not the same as the root
        // node))) scene.reset();
        let viewport_scroll = self.dom.as_ref().viewport_scroll();

        // A document without a root element (e.g. an empty iframe sub-document) has
        // nothing to paint.
        let Some(root_element) = self.dom.as_ref().try_root_element() else {
            return;
        };
        let root_id = root_element.id;
        let bg_width = (self.width as f32).max(root_element.final_layout().size.width);
        let bg_height = (self.height as f32).max(root_element.final_layout().size.height);

        let background_color = self
            .canvas_background_node_id
            .and_then(|id| self.dom.get_node(id))
            .and_then(|node| node.primary_styles())
            .map(|style| {
                let current_color = style.clone_color();
                style
                    .get_background_color()
                    .resolve_to_absolute(&current_color)
            });

        if let Some(bg_color) = background_color {
            let bg_color = bg_color.as_srgb_color();
            let rect = Rect::from_origin_size(
                (self.initial_x, self.initial_y),
                (bg_width as f64, bg_height as f64),
            );
            scene.fill(Fill::NonZero, Affine::IDENTITY, bg_color, None, &rect);
        }

        // The root clip rectangle is the viewport (in screen coordinates, with the
        // initial offset already subtracted). Elements outside of this are culled, and
        // scrollports narrow this rectangle further for their descendants.
        let viewport_clip_rect = Rect::new(0.0, 0.0, self.width as f64, self.height as f64);

        self.render_element(
            scene,
            sink,
            root_id,
            Affine::translate(Vec2 {
                x: self.initial_x - (viewport_scroll.x * self.scale),
                y: self.initial_y - (viewport_scroll.y * self.scale),
            }),
            viewport_clip_rect,
        );

        // Top layers are independent viewport paint roots, escaping logical
        // ancestors' transforms, clips and opacity without reparenting the DOM.
        for layer in self.dom.as_ref().top_layers() {
            if !self.dom.as_ref().top_layer_is_rendered(layer.node_id) {
                continue;
            }
            if let Some(color) = layer.config.backdrop {
                let rect = Rect::from_origin_size(
                    (self.initial_x, self.initial_y),
                    (self.width as f64, self.height as f64),
                );
                scene.fill(Fill::NonZero, Affine::IDENTITY, color, None, &rect);
            }
            self.render_element(
                scene,
                sink,
                layer.node_id,
                Affine::translate((self.initial_x, self.initial_y)),
                viewport_clip_rect,
            );
        }

        // Render debug overlay
        if self.dom.devtools().highlight_hover {
            if let Some(node_id) = self.dom.as_ref().get_hover_node_id() {
                render_debug_overlay(
                    scene,
                    self.dom,
                    node_id,
                    self.scale,
                    self.initial_x,
                    self.initial_y,
                );
            }
        }
        if let Some(node_id) = self.dom.devtools().highlight_node {
            // Only nodes with element data have a layout to visualise
            if self
                .dom
                .as_ref()
                .get_node(node_id)
                .is_some_and(|node| node.element_data().is_some())
            {
                render_debug_overlay(
                    scene,
                    self.dom,
                    node_id,
                    self.scale,
                    self.initial_x,
                    self.initial_y,
                );
            }
        }
    }

    fn node_transform(&self, node: &Node, parent: Affine) -> Affine {
        let location = node.final_layout().location;
        let adjust = node.legend_scroll_adjustment();
        parent
            * Affine::translate(
                Vec2::new(location.x as f64 + adjust.x, location.y as f64 + adjust.y) * self.scale,
            )
            * node.transform().as_deref().copied().unwrap_or_default()
    }

    fn scrolled_transform(&self, node: &Node, transform: Affine) -> Affine {
        transform.then_translate(Vec2 {
            x: -node.scroll_offset().x * self.scale,
            y: -node.scroll_offset().y * self.scale,
        })
    }

    /// Paint an SVG image as its own isolated group, so blend modes inside the image
    /// composite with the image's own content rather than the page behind it.
    #[cfg(feature = "svg")]
    pub(crate) fn draw_svg_image(
        &self,
        scene: &mut impl PaintScene,
        tree: &anyrender_svg::usvg::Tree,
        transform: Affine,
    ) {
        // `1.0 - EPSILON` stops the layer from being demoted to a non-isolating clip layer.
        self.layer_manager.maybe_with_layer(
            scene,
            true,
            BlendMode::default(),
            1.0 - f32::EPSILON,
            Affine::IDENTITY,
            &Rect::new(
                self.initial_x,
                self.initial_y,
                self.initial_x + self.width as f64,
                self.initial_y + self.height as f64,
            ),
            None,
            None,
            |scene| anyrender_svg::render_svg_tree(scene, tree, transform),
        );
    }

    fn clipped_axes(&self, node: &Node, styles: &ComputedValues) -> ApacePoint<bool> {
        if self.root_element_id == Some(node.id) {
            return ApacePoint { x: false, y: false };
        }
        let box_style = styles.get_box();
        let contain_paint = box_style.slow_clone_contain().contains(Contain::PAINT) && {
            let display = styles.clone_display();
            let is_internal_table_box_other_than_cell = display.outside()
                == DisplayOutside::InternalTable
                && display.inside() != DisplayInside::TableCell;
            !display.is_inline_flow() && !is_internal_table_box_other_than_cell
        };
        let element = node.element_data();
        let clips_both_axes = contain_paint
            || element.and_then(|e| e.raster_image_data()).is_some()
            || element.and_then(|e| e.sub_doc_data()).is_some()
            || element.and_then(|e| e.text_input_data()).is_some();
        ApacePoint {
            x: clips_both_axes || !matches!(box_style.overflow_x, Overflow::Visible),
            y: clips_both_axes || !matches!(box_style.overflow_y, Overflow::Visible),
        }
    }

    fn draw_text_mask(
        &self,
        scene: &mut impl PaintScene,
        node_id: NodeId,
        transform: Affine,
        root: bool,
    ) {
        let node = &self.dom.as_ref().tree()[node_id];
        if matches!(node.takia_display(), takia::Display::None) || (!root && node.is_out_of_flow())
        {
            return;
        }
        let Some(styles) = node.primary_styles() else {
            return;
        };
        if styles.get_inherited_box().visibility == StyloVisibility::Collapse
            || node.element_data().is_none()
        {
            return;
        }
        let cx = self.element_cx(node, *node.final_layout(), transform, None);
        let clipped_axes = self.clipped_axes(node, &styles);
        let clip = if cx.text_input.is_some() {
            cx.frame.content_box_path()
        } else {
            overflow_clip_path(&cx.frame, clipped_axes)
        };
        let pushed = self.layer_manager.maybe_push_layer(
            scene,
            clipped_axes.x || clipped_axes.y,
            BlendMode::default(),
            1.0,
            transform,
            &clip,
            None,
            None,
        );
        let transform = self.scrolled_transform(node, transform);
        if node.flags.is_inline_root() {
            if let Some(layout) = &cx.element.inline_layout_data {
                let layout_box = node.final_layout();
                // The transform already includes the scroll offset.
                let x = (layout_box.padding.left + layout_box.border.left) as f64;
                let y = (layout_box.padding.top + layout_box.border.top) as f64;
                let text_transform = transform
                    * Affine::translate((x * self.scale, y * self.scale))
                    * node.text_to_content(layout, self.scale);
                cx.paint_lines(
                    scene,
                    layout,
                    text_transform,
                    TextPaintOptions {
                        scale: self.scale,
                        brush_override: Some(Color::BLACK),
                    },
                );
            }
        }
        if let Some(children) = &*node.layout_children.borrow() {
            for &child_id in children {
                if overflow::is_hidden(cx.hidden_boxes(), child_id) {
                    continue;
                }
                let child = &self.dom.as_ref().tree()[child_id];
                self.draw_text_mask(
                    scene,
                    child_id,
                    self.node_transform(child, transform),
                    false,
                );
            }
        }
        self.layer_manager.maybe_pop_layer(scene, pushed);
    }

    /// Renders a node, but is guaranteed that the node is an element
    /// This is because the font_size is calculated from layout resolution and all text is rendered
    /// directly here, instead of a separate text stroking phase.
    ///
    /// In Apace, text styling gets its attributes from its container element/resolved styles
    /// In other libraries, text gets its attributes from a `text` element - this is not how HTML
    /// works.
    ///
    /// Approaching rendering this way guarantees we have all the styles we need when rendering text
    /// with not having to traverse back to the parent for its styles, or needing to pass down
    /// styles
    // Shared with translated list replay. Both paths must make exactly the
    // same decision at a scrollport boundary, including edge contact.
    fn screen_bounds(&self, node: &Node, screen_transform: Affine) -> Rect {
        let layout = node.final_layout();
        let location = layout.location;
        let position = Vec2::new(location.x as f64, location.y as f64) * self.scale;
        let size = Size::new(layout.size.width as f64, layout.size.height as f64);
        let border_box = Rect::from_origin_size(position.to_point(), size);
        screen_transform.transform_rect_bbox(node.scrollable_overflow().union(border_box))
    }

    fn outside(bounds: Rect, clip: Rect) -> bool {
        bounds.x1 < clip.x0 || bounds.x0 > clip.x1 || bounds.y1 < clip.y0 || bounds.y0 > clip.y1
    }

    fn render_element<S: PaintScene>(
        &self,
        scene: &mut S,
        sink: Option<crate::GroupSink<S>>,
        node_id: NodeId,
        parent_style_transform: Affine,
        clip_rect: Rect,
    ) {
        let node = &self.dom.as_ref().tree()[node_id];

        if let Some(cache) = self.cache {
            cache.visited();
        }
        // Early return if the element is hidden
        if node.layout_data().clamped_out || matches!(node.takia_display(), takia::Display::None) {
            return;
        }

        // Only draw elements with a style
        let Some(styles) = node.primary_styles() else {
            return;
        };

        // Hide inputs with type=hidden
        // Implemented here rather than using the style engine for performance reasons
        if node.local_name() == "input" && node.attr(local_name!("type")) == Some("hidden") {
            return;
        }

        // Descendants can restore visibility. Keep the ancestor's clips,
        // transforms and compositing layers while skipping its own paint.
        let visible = match styles.get_inherited_box().visibility {
            StyloVisibility::Visible => true,
            StyloVisibility::Hidden => false,
            StyloVisibility::Collapse => return,
        };

        let effects = styles.get_effects();
        let mut opacity = effects.opacity;
        // An absolutely positioned box can survive a clamped line when
        // its containing block is outside it. Flattened inline ancestors
        // have no paint visit of their own, but their opacity still applies.
        if styles.clone_position().is_absolutely_positioned() && !node.flags.is_top_layer() {
            let mut parent = node.parent;
            while let Some(ancestor) = parent.and_then(|id| node.tree().get(id)) {
                if !ancestor.is_non_atomic_inline() {
                    break;
                }
                if let Some(style) = ancestor.primary_styles() {
                    opacity *= style.get_effects().opacity;
                }
                parent = ancestor.parent;
            }
        }
        if opacity == 0.0 {
            return;
        }
        let has_opacity = opacity < 1.0;

        let clipped_axes = self.clipped_axes(node, &styles);
        let should_clip = clipped_axes.x || clipped_axes.y;
        let is_text_input = node
            .element_data()
            .and_then(|el| el.text_input_data())
            .is_some();

        // Apply padding/border offset to inline root
        let takia::Layout {
            size,
            border,
            padding,
            ..
        } = *node.final_layout();
        let scaled_pb = (padding + border).map(f64::from);
        let content_position = kurbo::Point {
            x: scaled_pb.left,
            y: scaled_pb.top,
        };
        let content_box_size = kurbo::Size {
            width: (size.width as f64 - scaled_pb.left - scaled_pb.right) * self.scale,
            height: (size.height as f64 - scaled_pb.top - scaled_pb.bottom) * self.scale,
        };

        // Don't render things that are out of view
        let transform = self.node_transform(node, parent_style_transform);
        let screen_transform = Affine::translate(Vec2 {
            x: -self.initial_x,
            y: -self.initial_y,
        }) * transform;
        let screen_bbox = self.screen_bounds(node, screen_transform);

        // Cull elements that fall entirely outside the current clip rectangle. In addition to
        // the viewport, `clip_rect` is narrowed by any ancestor scrollport (see below), so this
        // also culls elements scrolled out of view inside a clipping/scrolling container.
        if Self::outside(screen_bbox, clip_rect) {
            if let Some(cache) = self.cache {
                cache.culled();
            }
            return;
        }

        // Cull elements whose transformed geometry is not representable in f32 (e.g.
        // `transform: scale(99e99)`): the renderer works in f32 and flattening such paths
        // can attempt to allocate an unbounded number of line segments.
        let f32_max = f64::from(f32::MAX);
        if !screen_bbox.is_finite()
            || [
                screen_bbox.x0,
                screen_bbox.y0,
                screen_bbox.x1,
                screen_bbox.y1,
            ]
            .iter()
            .any(|c| c.abs() > f32_max)
        {
            return;
        }

        // Optimise zero-area (/very small area) clips by not rendering at all
        let clip_area = content_box_size.width * content_box_size.height;
        let overflow_area =
            node.scrollable_overflow().width() * node.scrollable_overflow().height();
        if should_clip && clip_area < 0.01 && overflow_area < 0.01 {
            return;
        }

        #[cfg(feature = "custom-widget")]
        let custom_widget_scene = self.custom_widget_scenes.get(&(self.dom.id(), node_id));
        #[cfg(not(feature = "custom-widget"))]
        let custom_widget_scene = None;

        // Fast path for plain unclipped, undecorated layout containers (e.g.
        // flex/grid rows and structural div wrappers): traverse children directly
        // without cloning Arc<ComputedValues> or building a CssBox/ElementCx.
        if !should_clip
            && !has_opacity
            && custom_widget_scene.is_none()
            && self.is_plain_container(node, &styles, border)
        {
            let child_tx = self.scrolled_transform(node, transform);
            self.draw_children_of(node, scene, sink, child_tx, clip_rect, &[], |_| {});
            return;
        }

        // Apply CSS transform property (where transforms are 2d)

        let mut cx = self.element_cx(node, *node.final_layout(), transform, custom_widget_scene);

        // If this element clips its overflow it establishes a scrollport: narrow the clip
        // rectangle passed to descendants to the visible (clipped) region so that content
        // scrolled out of view is culled rather than drawn and clipped away. The box used
        // here matches the clip applied to the content below.
        // Use the very same path for culling and the actual clip layer.
        let clip = if !should_clip {
            kurbo::BezPath::new()
        } else if is_text_input {
            cx.frame.content_box_path()
        } else {
            overflow_clip_path(&cx.frame, clipped_axes)
        };
        let child_clip_rect = if should_clip {
            clip_rect.intersect(screen_transform.transform_rect_bbox(clip.bounding_box()))
        } else {
            clip_rect
        };

        // Compute clip-path (if any) and wrap all rendering in a clip layer
        let clip_path_shape = cx.clip_path_shape();
        let has_clip_path = clip_path_shape.is_some();
        let mut clip_path_for_layer = clip_path_shape.unwrap_or_default();
        if has_clip_path {
            clip_path_for_layer.apply_affine(Affine::scale(self.scale));
        }

        // CSS 2 `clip` property (absolutely positioned elements only). Applies to the whole of
        // the element's rendering (including outlines and shadows), so it is the outermost layer.
        let css_clip_rect = cx.css_clip_rect();
        if css_clip_rect.is_some_and(|rect| rect.is_zero_area()) {
            return;
        }
        let css_clip_layer_pushed = self.layer_manager.maybe_push_layer(
            scene,
            css_clip_rect.is_some(),
            BlendMode::default(),
            1.0,
            cx.transform,
            &css_clip_rect.unwrap_or(Rect::ZERO),
            None,
            None,
        );

        // Use the viewport in scene coordinates so outlines, shadows and overflowing
        // descendants are not clipped to the element's border box.
        let blend = convert_blend_mode(effects.mix_blend_mode);
        let isolate = styles.get_box().isolation == Isolation::Isolate;
        let viewport = Rect::new(
            self.initial_x,
            self.initial_y,
            self.initial_x + self.width as f64,
            self.initial_y + self.height as f64,
        );
        let blend_layer_pushed = self.layer_manager.maybe_push_layer(
            scene,
            isolate || blend != BlendMode::default(),
            blend,
            if isolate { 1.0 - f32::EPSILON } else { 1.0 },
            Affine::IDENTITY,
            &viewport,
            None,
            None,
        );

        let paints_own_box = visible && !node.is_inline_with_only_block_children();

        if visible {
            cx.draw_outline(scene);
        }
        if paints_own_box {
            cx.draw_outset_box_shadow(scene);
        }

        // clip-path clip ayer
        self.layer_manager.maybe_with_layer(
            scene,
            has_clip_path,
            BlendMode::default(),
            1.0,
            cx.transform,
            &clip_path_for_layer,
            None,
            None,
            |scene| {
                // If the element has a CSS `mask`, then push an isolation layer for the
                // masked content. The mask is applied when the layer is popped below.
                let mask_layer_pushed = cx.maybe_push_css_mask_layer(scene);
                // `cx.transform` is mutated to apply scroll offsets while drawing content.
                // Save it so that the mask can be drawn untransformed by scroll offsets.
                let unscrolled_transform = cx.transform;

                let filter = convert_filters(&effects.filter.0).map(Arc::new);
                let backdrop_filter = convert_filters(&effects.backdrop_filter.0).map(Arc::new);

                // Adjust effect layer clip by filter expansion area
                //
                // Returns a rectangle centered at the origin representing how much the filter
                // expands the processing region in each direction. The rect coordinates are:
                // - x0: negative left expansion
                // - y0: negative top expansion
                // - x1: positive right expansion
                // - y1: positive bottom expansion
                let filter_expansion_area = filter
                    .as_ref()
                    .map(|f| f.expansion_rect())
                    .unwrap_or(Rect::ZERO);

                let has_effect = has_opacity || filter.is_some() || backdrop_filter.is_some();
                // Opacity groups include overflowing descendants. Use scene
                // coordinates just as for blending, leaving CSS clipping to
                // the content layer. Filters still use local expansion bounds.
                let (effect_transform, mut effect_layer_clip) =
                    if filter.is_some() || backdrop_filter.is_some() {
                        (cx.transform, cx.frame.border_box_path().bounding_box())
                    } else {
                        (Affine::IDENTITY, viewport)
                    };
                effect_layer_clip.x0 += filter_expansion_area.x0;
                effect_layer_clip.y0 += filter_expansion_area.y0;
                effect_layer_clip.x1 += filter_expansion_area.x1;
                effect_layer_clip.y1 += filter_expansion_area.y1;

                // Opacity/Filter layer if box has opacity or a filter.
                self.layer_manager.maybe_with_layer(
                    scene,
                    has_effect,
                    BlendMode::default(),
                    opacity,
                    effect_transform,
                    &effect_layer_clip,
                    filter,
                    backdrop_filter,
                    |scene| {
                        if visible && (!paints_own_box || !cx.replay_decoration(scene)) {
                            if paints_own_box {
                                cx.draw_background(scene);
                                cx.draw_inset_box_shadow(scene);
                            }
                            cx.draw_table_row_backgrounds(scene);
                            cx.draw_table_borders(scene);
                            if paints_own_box {
                                cx.draw_border(scene);
                            }
                        }
                        cx.stroke_devtools(scene);

                        // TODO: allow layers with opacity to be unclipped (overflow: visible)
                        // Clip layer if box requires clipping. Opacity set to 1.0
                        self.layer_manager.maybe_with_layer(
                            scene,
                            // A redundant offscreen clip rounds antialiased
                            // glyph edges a second time during compositing.
                            should_clip && !cx.contains_text_ink(),
                            BlendMode::default(),
                            1.0, // opacity
                            cx.transform,
                            &clip,
                            None,
                            None,
                            |scene| {
                                // Now that background has been drawn, offset pos and cx in order to
                                // draw our contents scrolled
                                let scrolled_position = Point {
                                    x: content_position.x - node.scroll_offset().x,
                                    y: content_position.y - node.scroll_offset().y,
                                };

                                cx.transform = self.scrolled_transform(node, cx.transform);
                                self.draw_children_of(
                                    node,
                                    scene,
                                    sink,
                                    cx.transform,
                                    child_clip_rect,
                                    cx.hidden_boxes(),
                                    |scene| {
                                        if visible {
                                            cx.draw_image(scene);
                                            #[cfg(feature = "svg")]
                                            cx.draw_svg(scene);
                                            #[cfg(feature = "custom-widget")]
                                            cx.draw_custom_widget(scene);
                                            cx.draw_sub_document(scene);
                                            cx.draw_input(scene);
                                            cx.draw_text_input_text(scene, content_position);
                                        }
                                        // Inline descendants can override visibility per run.
                                        cx.draw_inline_layout(scene, content_position);
                                        if visible {
                                            cx.draw_marker(scene, scrolled_position);
                                        }
                                    },
                                );
                            },
                        );

                        // Overlay scrollbars, drawn unscrolled above the
                        // clipped content.
                        #[cfg(feature = "scrollbars")]
                        {
                            cx.transform = unscrolled_transform;
                            if visible {
                                cx.draw_scrollbars(scene);
                            }
                        }
                    },
                );

                // Apply the CSS `mask` (if any) to the content drawn above
                cx.transform = unscrolled_transform;
                cx.maybe_pop_css_mask_layer(scene, mask_layer_pushed);
            },
        );

        self.layer_manager
            .maybe_pop_layer(scene, blend_layer_pushed);
        self.layer_manager
            .maybe_pop_layer(scene, css_clip_layer_pushed);
    }

    fn render_node<S: PaintScene>(
        &self,
        scene: &mut S,
        sink: Option<crate::GroupSink<S>>,
        node_id: NodeId,
        parent_style_transform: Affine,
        clip_rect: Rect,
    ) {
        let node = &self.dom.as_ref().tree()[node_id];

        match &node.data {
            NodeData::Element(_) | NodeData::AnonymousBlock(_) => {
                // Clip in parent space so transforms on the float cannot
                // rotate the clamp edge. Only the block-end side clips.
                if let Some(bounds) = node.float_clamp_clip() {
                    // The viewport clip is screen-local, but the parent
                    // transform already includes the scene origin.
                    let scene_clip = clip_rect + Vec2::new(self.initial_x, self.initial_y);
                    let viewport = parent_style_transform
                        .inverse()
                        .transform_rect_bbox(scene_clip);
                    if !viewport.is_finite() {
                        return;
                    }
                    let clip = viewport.intersect(Rect::new(
                        bounds.x0 * self.scale,
                        bounds.y0 * self.scale,
                        bounds.x1 * self.scale,
                        bounds.y1 * self.scale,
                    ));
                    if clip.is_zero_area() {
                        return;
                    }
                    scene.push_clip_layer(Fill::NonZero, parent_style_transform, &clip);
                    self.render_element(scene, sink, node_id, parent_style_transform, clip_rect);
                    scene.pop_layer();
                } else {
                    self.render_element(scene, sink, node_id, parent_style_transform, clip_rect);
                }
            }
            NodeData::Text(TextNodeData { .. }) => {
                // Text nodes should never be rendered directly
                // (they should always be rendered as part of an inline layout)
                // unreachable!()
            }
            NodeData::Document(_) => {}

            NodeData::Comment { .. }
            | NodeData::Doctype { .. }
            | NodeData::ProcessingInstruction { .. } => {} /* NodeData::ProcessingInstruction {
                                                            * .. } => {} */
        }
    }

    fn element_cx(
        &'dom self,
        node: &'dom Node,
        layout: Layout,
        transform: Affine,
        custom_widget_scene: Option<&'a Scene>,
    ) -> ElementCx<'dom, 'a> {
        let style = node
            .stylo_element_data()
            .primary_styles()
            .as_ref()
            .map(|styles| (*styles).clone())
            .unwrap_or_else(|| {
                ComputedValues::initial_values_with_font_override(Font::initial_values()).to_arc()
            });

        let scale = self.scale;

        // todo: maybe cache this so we don't need to constantly be figuring it out
        // It is quite a bit of math to calculate during render/traverse
        // Also! we can cache the bezpaths themselves, saving us a bunch of work
        let frame = create_css_rect(&style, &layout, scale);

        let element = node.element_data().unwrap();

        ElementCx {
            context: self,
            frame,
            scale,
            style,
            node,
            element,
            transform,
            #[cfg(feature = "svg")]
            svg: match element.image_data() {
                Some(apace_dom::node::ImageData::Svg(svg)) => Some(svg),
                _ => None,
            },
            cuts: element
                .inline_layout_data
                .as_deref()
                .and_then(|text| overflow::Cuts::new(self.dom, text)),
            text_input: element.text_input_data(),
            list_item: element.list_item_data.as_deref(),
            devtools: self.dom.devtools(),
            custom_widget_scene,
        }
    }

    fn is_plain_container(
        &self,
        node: &Node,
        styles: &ComputedValues,
        border: takia::Rect<f32>,
    ) -> bool {
        use apace_dom::node::SpecialElementData;
        use style::computed_values::mix_blend_mode::T as MixBlendMode;
        use style::values::computed::basic_shape::ClipPath;
        use style::values::computed::{BorderStyle, OutlineStyle};
        use style::values::generics::ClipRectOrAuto;
        use style::values::generics::image::GenericImage;

        if self.dom.devtools().show_layout
            || self.canvas_background_node_id == Some(node.id)
            || node.paint_background().is_some()
            || node.flags.is_inline_root()
            || node.is_inline_with_only_block_children()
            || border != takia::Rect::ZERO
        {
            return false;
        }
        let Some(el) = node.element_data() else {
            return false;
        };
        if !el.is_static_container_tag()
            || !matches!(el.special_data, SpecialElementData::None)
            || el.list_item_data.is_some()
            || el.inline_layout_data.is_some()
        {
            return false;
        }
        #[cfg(feature = "scrollbars")]
        if node.wants_scrollbar(takia::AbsoluteAxis::Horizontal)
            || node.wants_scrollbar(takia::AbsoluteAxis::Vertical)
        {
            return false;
        }
        let effects = styles.get_effects();
        if !effects.box_shadow.0.is_empty()
            || !effects.filter.0.is_empty()
            || !effects.backdrop_filter.0.is_empty()
            || effects.mix_blend_mode != MixBlendMode::Normal
            || !matches!(effects.clip, ClipRectOrAuto::Auto)
            || styles.get_box().isolation != Isolation::Auto
        {
            return false;
        }
        let outline = styles.get_outline();
        if !matches!(
            outline.outline_style,
            OutlineStyle::Auto | OutlineStyle::BorderStyle(BorderStyle::None | BorderStyle::Hidden)
        ) && outline.outline_width.0.0 != 0
        {
            return false;
        }
        let b = styles.get_border();
        if ![
            b.border_top_style,
            b.border_right_style,
            b.border_bottom_style,
            b.border_left_style,
        ]
        .iter()
        .all(|s| s.none_or_hidden())
        {
            return false;
        }
        let bg = styles.get_background();
        if bg.background_color != GenericColor::TRANSPARENT_BLACK
            || !bg
                .background_image
                .0
                .iter()
                .all(|i| matches!(i, GenericImage::None))
        {
            return false;
        }
        matches!(styles.get_clip_path(), ClipPath::None)
            && styles
                .get_svg()
                .mask_image
                .0
                .iter()
                .all(|i| matches!(i, GenericImage::None))
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_children_of<S: PaintScene>(
        &self,
        node: &Node,
        scene: &mut S,
        sink: Option<crate::GroupSink<S>>,
        parent_style_transform: Affine,
        clip_rect: Rect,
        hidden: &[NodeId],
        paint_content: impl FnOnce(&mut S),
    ) {
        let mut hoisted_cuts = overflow::HoistedCuts::default();
        if let Some(hoisted) = &node.stacking_context {
            for hoisted_child in hoisted.neg_z_hoisted_children() {
                if hoisted_child.is_clamped(node.tree(), node.id)
                    || hoisted_cuts.hides(self.dom, node.id, hidden, hoisted_child.node_id)
                {
                    continue;
                }
                let position = hoisted_child.position(node.tree(), node.id);
                let pos = kurbo::Vec2 {
                    x: position.x as f64 * self.scale,
                    y: position.y as f64 * self.scale,
                };
                self.render_node(
                    scene,
                    sink,
                    hoisted_child.node_id,
                    parent_style_transform.pre_translate(pos),
                    clip_rect,
                );
            }
        }

        // Negative stacking levels paint above the stacking context's
        // background, but below its own inline backgrounds and text.
        paint_content(scene);

        if let Some(children) = &*node.paint_children.borrow() {
            let devtools = self.dom.devtools();
            let version = (hidden.is_empty()
                && children.len() >= 4
                && self.cache.is_some_and(|c| c.lists.is_some())
                && !devtools.show_layout
                && self.selection_ranges.is_empty())
            .then(|| self.dom.tree().subtree_paint_version(node.id));
            let mut remaining = children.as_slice();
            while !remaining.is_empty() {
                let (len, eligible) = version.map_or((remaining.len(), false), |version| {
                    self.group_run(node.id, remaining, version)
                });
                let (group, tail) = remaining.split_at(len);
                remaining = tail;
                if let Some(version) = version
                    && eligible
                    && self.replay_group(
                        node.id,
                        scene,
                        sink,
                        group,
                        parent_style_transform,
                        clip_rect,
                        version,
                    )
                {
                    continue;
                }
                for child_id in group {
                    if overflow::is_hidden(hidden, *child_id) {
                        continue;
                    }
                    let child = &self.dom.as_ref().tree()[*child_id];
                    let child_transform = if child.takia_position() == takia::Position::Fixed
                        && Some(node.id) == self.root_element_id
                    {
                        let scroll = self.dom.as_ref().viewport_scroll();
                        parent_style_transform.pre_translate(kurbo::Vec2 {
                            x: scroll.x * self.scale,
                            y: scroll.y * self.scale,
                        })
                    } else {
                        parent_style_transform
                    };
                    self.render_node(scene, sink, *child_id, child_transform, clip_rect);
                }
            }
        }

        if let Some(hoisted) = &node.stacking_context {
            for hoisted_child in hoisted.pos_z_hoisted_children() {
                if hoisted_child.is_clamped(node.tree(), node.id)
                    || hoisted_cuts.hides(self.dom, node.id, hidden, hoisted_child.node_id)
                {
                    continue;
                }
                let position = hoisted_child.position(node.tree(), node.id);
                let pos = kurbo::Vec2 {
                    x: position.x as f64 * self.scale,
                    y: position.y as f64 * self.scale,
                };
                self.render_node(
                    scene,
                    sink,
                    hoisted_child.node_id,
                    parent_style_transform.pre_translate(pos),
                    clip_rect,
                );
            }
        }
    }
}

fn to_image_quality(image_rendering: ImageRendering) -> peniko::ImageQuality {
    match image_rendering {
        ImageRendering::Auto => peniko::ImageQuality::Medium,
        ImageRendering::CrispEdges => peniko::ImageQuality::Low,
        ImageRendering::Pixelated => peniko::ImageQuality::Low,
    }
}

/// The transform from an SVG's rendered tree to a viewport of the given size.
#[cfg(feature = "svg")]
fn svg_viewport_affine(svg: &apace_dom::node::SvgImageData, width: f32, height: f32) -> Affine {
    let t = svg.viewport_transform(width, height);
    Affine::new([t.sx, t.ky, t.kx, t.sy, t.tx, t.ty].map(f64::from))
}

/// Ensure that the `resized_image` field has a correctly sized image
fn to_peniko_image(image: &RasterImageData, quality: peniko::ImageQuality) -> peniko::ImageBrush {
    peniko::ImageBrush {
        image: ImageData {
            data: image.data.clone(),
            format: peniko::ImageFormat::Rgba8,
            width: image.width,
            height: image.height,
            alpha_type: peniko::ImageAlphaType::Alpha,
        },
        sampler: ImageSampler {
            x_extend: peniko::Extend::Repeat,
            y_extend: peniko::Extend::Repeat,
            quality,
            alpha: 1.0,
        },
    }
}

/// A context of loaded and hot data to draw the element from
struct ElementCx<'dom, 'a> {
    context: &'dom ApaceDomPainter<'dom, 'a>,
    frame: CssBox,
    style: style::servo_arc::Arc<ComputedValues>,
    scale: f64,
    node: &'dom Node,
    element: &'dom ElementData,
    transform: Affine,
    #[cfg(feature = "svg")]
    svg: Option<&'dom apace_dom::node::SvgImageData>,
    cuts: Option<overflow::Cuts>,
    text_input: Option<&'dom TextInputData>,
    list_item: Option<&'dom ListItemLayout>,
    devtools: &'dom DevtoolSettings,
    custom_widget_scene: Option<&'a Scene>,
}

/// Converts parley BoundingBox into peniko Rect
fn convert_rect(rect: &parley::BoundingBox) -> kurbo::Rect {
    peniko::kurbo::Rect::new(rect.x0, rect.y0, rect.x1, rect.y1)
}

impl ElementCx<'_, '_> {
    /// Paint overlay scrollbar thumbs for scroll containers: `overflow:
    /// scroll`, or `auto` when the content overflows (never `hidden`/`clip`,
    /// which scroll only programmatically). Thumbs appear on scroll and fade
    /// out after a delay ([`BaseDocument::scrollbar_opacity`]); never-scrolled
    /// containers paint nothing, keeping thumbs out of static reftest
    /// screenshots.
    ///
    /// Geometry comes from [`Node::scrollbar_thumb`], shared with the
    /// thumb-drag hit testing in apace-dom.
    #[cfg(feature = "scrollbars")]
    fn draw_scrollbars(&self, scene: &mut impl PaintScene) {
        // css-scrollbars-1 scrollbar-color: author thumb/track colors
        use apace_dom::node::{ScrollbarColor, ScrollbarRef};
        use takia::AbsoluteAxis;
        let (custom_thumb, custom_track) = match self.node.scrollbar_color() {
            ScrollbarColor::Auto => (None, None),
            ScrollbarColor::Colors { thumb, track } => {
                (Some(thumb.as_srgb_color()), Some(track.as_srgb_color()))
            }
        };

        let drag_target = self.context.scrollbar_drag_target;
        let hovered_thumb = self.context.hovered_scrollbar;

        // scrollbar-color doesn't affect overlay visibility: persistence is
        // UA policy, not author styling.
        let node_id = self.node.id;
        let opacity = self.context.dom.scrollbar_opacity(node_id);
        if opacity == 0.0 {
            return;
        }

        // Default thumb palette for the used color scheme; thumbs paint as
        // fill plus a thin contrast stroke so they read over same-colored
        // content.
        let dark_scheme =
            self.context.dom.viewport().color_scheme == apace_traits::shell::ColorScheme::Dark;
        let (thumb_rest, thumb_hover, thumb_active, stroke_color) = if dark_scheme {
            (
                Color::from_rgba8(214, 214, 214, 178),
                Color::from_rgba8(190, 190, 190, 222),
                Color::from_rgba8(172, 172, 172, 255),
                Color::from_rgba8(0, 0, 0, 102),
            )
        } else {
            (
                Color::from_rgba8(128, 128, 128, 178),
                Color::from_rgba8(152, 152, 152, 222),
                Color::from_rgba8(170, 170, 170, 255),
                Color::from_rgba8(255, 255, 255, 102),
            )
        };

        // Chromium's hovered/pressed scrollbar contrast ratios.
        const HOVER_CONTRAST: f32 = 1.8;
        const ACTIVE_CONTRAST: f32 = 1.3;

        for axis in [AbsoluteAxis::Vertical, AbsoluteAxis::Horizontal] {
            if !self.node.wants_scrollbar(axis) {
                continue;
            }
            let Some(thumb) = self.node.scrollbar_thumb(axis) else {
                continue;
            };

            let rect = thumb.scale_from_origin(self.scale);

            // Track (only when the author specified a track color)
            if let Some(track_color) = custom_track {
                let padding_box = self.frame.padding_box;
                let track_rect = match axis {
                    AbsoluteAxis::Horizontal => {
                        Rect::new(padding_box.x0, rect.y0, padding_box.x1, rect.y1)
                    }
                    AbsoluteAxis::Vertical => {
                        Rect::new(rect.x0, padding_box.y0, rect.x1, padding_box.y1)
                    }
                };
                scene.fill(
                    Fill::NonZero,
                    self.transform,
                    track_color.multiply_alpha(opacity),
                    None,
                    &track_rect,
                );
            }

            let this = ScrollbarRef { node_id, axis };
            let is_active = drag_target == Some(this);
            let is_hovered = hovered_thumb == Some(this);
            let color = match custom_thumb {
                Some(base) if is_active => crate::color::blend_for_contrast(base, ACTIVE_CONTRAST),
                Some(base) if is_hovered => crate::color::blend_for_contrast(base, HOVER_CONTRAST),
                Some(base) => base,
                None if is_active => thumb_active,
                None if is_hovered => thumb_hover,
                None => thumb_rest,
            };
            let radius = match axis {
                AbsoluteAxis::Horizontal => rect.height() / 2.0,
                AbsoluteAxis::Vertical => rect.width() / 2.0,
            };
            scene.fill(
                Fill::NonZero,
                self.transform,
                color.multiply_alpha(opacity),
                None,
                &rect.to_rounded_rect(radius),
            );
            // Contrast stroke, default thumbs only: an author-specified
            // scrollbar-color is rendered exactly as given.
            if custom_thumb.is_none() {
                let stroke_width = self.scale;
                let stroke_rect = rect.inset(-stroke_width / 2.0);
                scene.stroke(
                    &Stroke::new(stroke_width),
                    self.transform,
                    stroke_color.multiply_alpha(opacity),
                    None,
                    &stroke_rect.to_rounded_rect(radius - stroke_width / 2.0),
                );
            }
        }
    }

    fn hidden_boxes(&self) -> &[NodeId] {
        self.cuts.as_ref().map_or(&[], overflow::Cuts::hidden)
    }

    /// A rectangular scrollport containing only a short, undecorated line
    /// needs no content clip if every glyph fits, including ink overhangs.
    /// Fall back to clipping whenever we cannot prove containment.
    fn contains_text_ink(&self) -> bool {
        use skrifa::instance::Size;
        use skrifa::raw::TableProvider;
        use skrifa::{FontRef, GlyphId, MetadataProvider};
        let Some(text) = self.element.inline_layout_data.as_deref() else {
            return false;
        };
        if !self.element.is_static_container_tag()
            || !self.node.flags.is_plain_text_leaf()
            || self.node.vertical_inline_text(text)
            || self.cuts.is_some()
            || self.list_item.is_some()
            || self.custom_widget_scene.is_some()
            || self.frame.border_radii != Default::default()
            || self.context.selection_ranges.contains_key(&self.node.id)
            || self.node.scroll_offset().x != 0.
            || self.node.scroll_offset().y != 0.
            || !self.style.get_text().text_decoration_line.is_empty()
            || text.layout.len() != 1
            || text.layout.inline_boxes().next().is_some()
            || text.text.len() > 256
            || crate::FONT_EMBOLDEN_ENABLED
        {
            return false;
        }

        let [a, b, c, d, tx, ty] = self.transform.as_coeffs();
        if [a, b, c, d] != [1., 0., 0., 1.] || tx.fract() != 0. || ty.fract() != 0. {
            return false;
        }
        let origin = self.frame.content_box.origin();
        let clip = self.frame.padding_box;
        let line = text.layout.get(0).unwrap();
        line.items().all(|item| {
            let parley::PositionedLayoutItem::GlyphRun(glyphs) = item else {
                return false;
            };
            let run = glyphs.run();
            if glyphs.style().brush.id != self.node.id || run.synthesis().skew().is_some() {
                return false;
            }
            let font = run.font();
            let Ok(face) = FontRef::from_index(font.data.as_ref(), font.index) else {
                return false;
            };
            // Fast bounds from static TrueType outlines only. Color strikes,
            // variations and synthesized fonts can have different extents.
            if face.glyf().is_err()
                || face.fvar().is_ok()
                || face.gvar().is_ok()
                || face.colr().is_ok()
                || face.cbdt().is_ok()
                || face.sbix().is_ok()
            {
                return false;
            }
            let metrics = face.glyph_metrics(Size::new(run.font_size()), &[][..]);
            glyphs.positioned_glyphs().all(|glyph| {
                let Some(b) = metrics.bounds(GlyphId::new(glyph.id)) else {
                    return false;
                };
                let x = origin.x + f64::from(glyph.x);
                let y = origin.y + f64::from(glyph.y) + self.scale * f64::from(text.block_offset);
                // Test the whole pixels touched by the outline, including
                // partial coverage at the edges of the scrollport.
                let ink = Rect::new(
                    x + f64::from(b.x_min),
                    y - f64::from(b.y_max),
                    x + f64::from(b.x_max),
                    y - f64::from(b.y_min),
                )
                .expand();
                clip.contains_rect(ink)
            })
        })
    }

    fn draw_inline_layout(&self, scene: &mut impl PaintScene, pos: Point) {
        if self.node.flags.is_inline_root() {
            let text_layout = self.element
                .inline_layout_data
                .as_ref()
                .unwrap_or_else(|| {
                    panic!("Tried to render node marked as inline root that does not have an inline layout: {:?}", self.node);
                });

            let transform = self.transform
                * Affine::translate((pos.x * self.scale, pos.y * self.scale))
                * self.node.text_to_content(text_layout, self.scale);

            // Render inline element backgrounds (e.g. `<span style="background: ...">`)
            // behind the text and selection highlight.
            self.draw_inline_backgrounds(
                scene,
                text_layout.layout.lines().take(text_layout.visible_lines()),
                transform,
            );

            // Render text selection highlight (if any) using cached selection ranges
            if let Some(&(sel_start, sel_end)) = self.context.selection_ranges.get(&self.node.id) {
                self.draw_text_selection(scene, text_layout, transform, sel_start, sel_end);
            }

            self.paint_lines(
                scene,
                text_layout,
                transform,
                TextPaintOptions {
                    scale: self.scale,
                    brush_override: None,
                },
            );
        }
    }

    fn draw_text_input_text(&self, scene: &mut impl PaintScene, pos: Point) {
        // Render the text in text inputs
        if let Some(input_data) = self.text_input {
            if let Some(hint) = input_data.placeholder_layout() {
                // Hints never share raw editor scrolling, selection or password masking.
                // Clip the independent layout to the content box, including decorations.
                let box_size = self.node.final_layout();
                let width = f64::from(box_size.content_box_width());
                let height = f64::from(box_size.content_box_height());
                let y = if input_data.is_multiline {
                    0.0
                } else {
                    ((height - f64::from(hint.height()) / self.scale) / 2.0).max(0.0)
                };
                let base =
                    self.transform * Affine::translate((pos.x * self.scale, pos.y * self.scale));
                scene.push_clip_layer(
                    Fill::NonZero,
                    base,
                    &Rect::new(0.0, 0.0, width * self.scale, height * self.scale),
                );
                crate::text::stroke_text(
                    scene,
                    hint.lines().map(|line| (line, None)),
                    self.context.dom,
                    base * Affine::translate((0.0, y * self.scale)),
                    TextPaintOptions {
                        scale: self.scale,
                        brush_override: Some(Color::from_rgba8(117, 117, 117, 255)),
                    },
                    self.node.id,
                    &mut self.context.draw_text_context.borrow_mut(),
                );
                scene.pop_layer();
            }
            // For single-line inputs, add an offset to vertically center the text input layout
            // within the content box of it's node.
            let y_offset = self.node.text_input_v_centering_offset(self.scale);
            let pos = Point {
                x: pos.x,
                y: pos.y + y_offset,
            };

            // Apply the scroll offset (stored in CSS pixels, scaled here to device pixels) so
            // that the caret stays visible. Single-line inputs scroll horizontally; multi-line
            // inputs scroll vertically.
            let scroll_offset = input_data.scroll_offset as f64 * self.scale;
            let (scroll_x, scroll_y) = if input_data.is_multiline {
                (0.0, scroll_offset)
            } else {
                (scroll_offset, 0.0)
            };

            let transform = self.transform
                * Affine::translate((pos.x * self.scale - scroll_x, pos.y * self.scale - scroll_y));

            if self.node.is_focussed() {
                // Render selection/caret
                for (rect, _line_idx) in input_data.display_editor().selection_geometry().iter() {
                    scene.fill(
                        Fill::NonZero,
                        transform,
                        SELECTION_COLOR,
                        None,
                        &convert_rect(rect),
                    );
                }
                if let Some(cursor) = input_data.cursor_geometry(1.5) {
                    let color = self.style.get_inherited_text().color;
                    let caret_color = match &self.style.get_inherited_ui().caret_color.0 {
                        ColorOrAuto::Auto => color,
                        ColorOrAuto::Color(caret_color) => caret_color.resolve_to_absolute(&color),
                    };

                    scene.fill(
                        Fill::NonZero,
                        transform,
                        caret_color.as_srgb_color(),
                        None,
                        &convert_rect(&cursor),
                    );
                };
            }

            // Use the display editor (masked for passwords). A focused
            // control must show the actual scrollable caret and selection.
            let layout = input_data.display_editor().try_layout().unwrap();
            let marker = input_data
                .overflow_marker
                .as_deref()
                .filter(|_| !self.node.is_focussed() && scroll_x == 0.);
            let cuts = marker.map(|marker| {
                let view = marker.view(
                    layout.is_rtl(),
                    (self.node.scroll_offset().x * self.scale) as f32,
                );
                layout
                    .lines()
                    .map(|line| view.cut(&line))
                    .collect::<Vec<_>>()
            });
            let lines = layout.lines().enumerate().map(|(i, line)| {
                let cut = cuts.as_ref().and_then(|cuts| cuts[i].as_ref());
                (line, cut.zip(marker))
            });
            let mut draw_text_context = self.context.draw_text_context.borrow_mut();
            crate::text::stroke_text(
                scene,
                lines,
                self.context.dom,
                transform,
                TextPaintOptions {
                    scale: self.scale,
                    brush_override: None,
                },
                self.node.id,
                &mut draw_text_context,
            );
        }
    }

    fn draw_marker(&self, scene: &mut impl PaintScene, pos: Point) {
        if let Some(ListItemLayout {
            marker,
            position: ListItemLayoutPosition::Outside(layout),
        }) = self.list_item
        {
            // Right align and pad the bullet when rendering outside
            let x_padding = match marker {
                Marker::Char(_) => 8.0,
                Marker::String(_) => 0.0,
            };
            // Outside markers are placed outside the list item's border box
            // (`pos` is the origin of its content box)
            let item_layout = self.node.final_layout();
            let x_offset = -(layout.full_width() / layout.scale()
                + x_padding
                + item_layout.padding.left
                + item_layout.border.left);

            // Align the marker with the baseline of the first line of text in the list item
            let y_offset = if let Some((text_layout, first_text_line)) = &self
                .element
                .inline_layout_data
                .as_ref()
                .and_then(|text_layout| Some((text_layout, text_layout.layout.lines().next()?)))
            {
                (first_text_line.metrics().baseline
                    - layout.lines().next().unwrap().metrics().baseline)
                    / layout.scale()
                    + text_layout.block_offset
            } else {
                0.0
            };

            let pos = Point {
                x: pos.x + x_offset as f64,
                y: pos.y + y_offset as f64,
            };

            let transform =
                self.transform * Affine::translate((pos.x * self.scale, pos.y * self.scale));

            let mut draw_text_context = self.context.draw_text_context.borrow_mut();
            crate::text::stroke_text(
                scene,
                layout.lines().map(|line| (line, None)),
                self.context.dom,
                transform,
                TextPaintOptions {
                    scale: self.scale,
                    brush_override: None,
                },
                self.node.id,
                &mut draw_text_context,
            );
        }
    }

    #[cfg(feature = "svg")]
    fn draw_svg(&self, scene: &mut impl PaintScene) {
        use style::properties::generated::longhands::object_fit::computed_value::T as ObjectFit;

        let Some(svg) = self.svg else {
            return;
        };

        let width = self.frame.content_box.width() as f32;
        let height = self.frame.content_box.height() as f32;
        let svg_size = svg.tree.size();

        let x = self.frame.content_box.origin().x;
        let y = self.frame.content_box.origin().y;

        // An SVG with an aspect ratio but no natural size is sized by the default sizing
        // algorithm, which for `none` and `scale-down` contains it within the content box.
        let object_fit = match self.style.clone_object_fit() {
            ObjectFit::None | ObjectFit::ScaleDown
                if svg.intrinsic_width().is_none()
                    && svg.intrinsic_height().is_none()
                    && svg.viewbox_aspect_ratio().is_some() =>
            {
                ObjectFit::Contain
            }
            object_fit => object_fit,
        };
        let object_position = self.style.get_object_position();

        // Apply object-fit algorithm
        let container_size = takia::Size { width, height };
        let object_size = takia::Size {
            width: svg_size.width(),
            height: svg_size.height(),
        };
        let paint_size = compute_object_fit(container_size, Some(object_size), object_fit);

        // Compute object-position
        let x_offset = object_position.horizontal.resolve(
            CSSPixelLength::new(container_size.width - paint_size.width) / self.scale as f32,
        ) * self.scale as f32;
        let y_offset = object_position.vertical.resolve(
            CSSPixelLength::new(container_size.height - paint_size.height) / self.scale as f32,
        ) * self.scale as f32;
        let x = x + x_offset.px() as f64;
        let y = y + y_offset.px() as f64;

        let viewport = svg_viewport_affine(svg, paint_size.width, paint_size.height);
        let transform = (self.transform * viewport).then_translate(Vec2 { x, y });

        // An inline `<svg>`'s `transform` attribute is applied inside the tree, so its
        // viewport clip is left to `overflow`.
        if self.node.data.is_element_with_tag_name(&local_name!("svg")) {
            self.with_replaced_content_clip(
                scene,
                container_size,
                paint_size,
                x_offset.px(),
                y_offset.px(),
                |scene| {
                    self.draw_svg_image(scene, &svg.tree, transform);
                },
            );
            return;
        }

        // An SVG image's root viewport clips its content, as does the content box when
        // the object-fit rect overflows it. The viewport is rounded out to whole pixels
        // so its clip doesn't anti-alias the content's own edges a second time.
        let viewport_rect = Rect::new(
            x,
            y,
            x + paint_size.width as f64,
            y + paint_size.height as f64,
        )
        .expand();
        self.with_replaced_content_clip(
            scene,
            container_size,
            paint_size,
            x_offset.px(),
            y_offset.px(),
            |scene| {
                self.context.layer_manager.maybe_with_layer(
                    scene,
                    true,
                    BlendMode::default(),
                    1.0,
                    self.transform,
                    &viewport_rect,
                    None,
                    None,
                    |scene| {
                        self.draw_svg_image(scene, &svg.tree, transform);
                    },
                );
            },
        );
    }

    /// Clip replaced content to the content box when its object-fit/object-position
    /// rect overflows it.
    fn with_replaced_content_clip<S: PaintScene>(
        &self,
        scene: &mut S,
        container_size: takia::Size<f32>,
        paint_size: takia::Size<f32>,
        x_offset: f32,
        y_offset: f32,
        paint: impl FnOnce(&mut S),
    ) {
        let overflows = x_offset < 0.0
            || y_offset < 0.0
            || x_offset + paint_size.width > container_size.width
            || y_offset + paint_size.height > container_size.height;
        self.context.layer_manager.maybe_with_layer(
            scene,
            overflows,
            BlendMode::default(),
            1.0,
            self.transform,
            &self.frame.content_box_path(),
            None,
            None,
            paint,
        );
    }

    fn draw_image(&self, scene: &mut impl PaintScene) {
        if let Some(image) = self.element.raster_image_data() {
            let width = self.frame.content_box.width() as u32;
            let height = self.frame.content_box.height() as u32;
            let x = self.frame.content_box.origin().x;
            let y = self.frame.content_box.origin().y;

            let object_fit = self.style.clone_object_fit();
            let object_position = self.style.get_object_position();
            let image_rendering = self.style.clone_image_rendering();
            let quality = to_image_quality(image_rendering);

            // Apply object-fit algorithm
            let container_size = takia::Size {
                width: width as f32,
                height: height as f32,
            };
            let object_size = takia::Size {
                width: image.width as f32,
                height: image.height as f32,
            };
            let paint_size = compute_object_fit(container_size, Some(object_size), object_fit);

            // Compute object-position
            let x_offset = object_position.horizontal.resolve(
                CSSPixelLength::new(container_size.width - paint_size.width) / self.scale as f32,
            ) * self.scale as f32;
            let y_offset = object_position.vertical.resolve(
                CSSPixelLength::new(container_size.height - paint_size.height) / self.scale as f32,
            ) * self.scale as f32;
            let x = x + x_offset.px() as f64;
            let y = y + y_offset.px() as f64;

            let x_scale = paint_size.width as f64 / object_size.width as f64;
            let y_scale = paint_size.height as f64 / object_size.height as f64;
            let transform = self
                .transform
                .pre_translate(Vec2 { x, y })
                .pre_scale_non_uniform(x_scale, y_scale);

            self.with_replaced_content_clip(
                scene,
                container_size,
                paint_size,
                x_offset.px(),
                y_offset.px(),
                |scene| {
                    scene.draw_image(to_peniko_image(image, quality).as_ref(), transform);
                },
            );
        }
    }

    #[cfg(feature = "custom-widget")]
    fn draw_custom_widget(&self, scene: &mut impl PaintScene) {
        if let Some(widget_scene) = self.custom_widget_scene {
            let x = self.frame.content_box.origin().x;
            let y = self.frame.content_box.origin().y;
            let transform = self.transform.then_translate(Vec2 { x, y });

            // TODO: eliminate clone
            scene.append_scene(widget_scene.clone(), transform);
        }
    }

    fn draw_sub_document<S: PaintScene>(&self, scene: &mut S) {
        let Some(sub_doc) = self.element.sub_doc_data().map(|doc| doc.inner()) else {
            return;
        };
        let bounds = self.frame.content_box;
        if bounds.width() <= 0.0 || bounds.height() <= 0.0 {
            return;
        }
        // The child paints in its own device pixels. Keep its culling and
        // scrolling local and compose the parent transform only on replay.
        let (width, height) = sub_doc.viewport().window_size;
        let painter = ApaceDomPainter::new(
            &sub_doc,
            self.scale,
            width,
            height,
            0.0,
            0.0,
            self.custom_widget_scenes,
            self.cache,
        );
        let mut child = Scene::new();
        painter.paint_scene(&mut child, None);
        scene.push_clip_layer(Fill::NonZero, self.transform, &bounds);
        scene.append_scene(
            child,
            self.transform * Affine::translate(bounds.origin().to_vec2()),
        );
        scene.pop_layer();
    }

    fn stroke_devtools(&self, scene: &mut impl PaintScene) {
        if self.devtools.show_layout {
            let shape = &self.frame.border_box;
            let stroke = Stroke::new(self.scale);

            let stroke_color = match self.node.takia_display() {
                takia::Display::Block | takia::Display::FlowRoot => {
                    Color::new([1.0, 0.0, 0.0, 1.0])
                }
                takia::Display::Flex => Color::new([0.0, 1.0, 0.0, 1.0]),
                takia::Display::Grid => Color::new([0.0, 0.0, 1.0, 1.0]),
                takia::Display::None => Color::new([0.0, 0.0, 1.0, 1.0]),
            };

            scene.stroke(&stroke, self.transform, stroke_color, None, &shape);
        }
    }
}
impl<'dom, 'a> std::ops::Deref for ElementCx<'dom, 'a> {
    type Target = ApaceDomPainter<'dom, 'a>;
    fn deref(&self) -> &Self::Target {
        self.context
    }
}

fn insets_from_takia_rect(input: takia::Rect<f64>) -> Insets {
    Insets {
        x0: input.left,
        y0: input.top,
        x1: input.right,
        y1: input.bottom,
    }
}

/// Convert Stylo and Takia types into Kurbo types
fn create_css_rect(style: &ComputedValues, layout: &Layout, scale: f64) -> CssBox {
    // Resolve and rescale
    // We have to scale since document pixels are not same same as rendered pixels
    let width: f64 = layout.size.width as f64;
    let height: f64 = layout.size.height as f64;
    let border_box = Rect::new(0.0, 0.0, width * scale, height * scale);
    let border = insets_from_takia_rect(layout.border.map(|p| p as f64 * scale));
    let padding = insets_from_takia_rect(layout.padding.map(|p| p as f64 * scale));
    let outline_width = style.get_outline().outline_width.0.to_f64_px() * scale;

    let s_border = style.get_border();
    let border_radii = if s_border.border_top_left_radius.0.is_zero()
        && s_border.border_top_right_radius.0.is_zero()
        && s_border.border_bottom_right_radius.0.is_zero()
        && s_border.border_bottom_left_radius.0.is_zero()
    {
        NonUniformRoundedRectRadii::default()
    } else {
        // Resolve the radii to a length. need to downscale since the radii are in document pixels
        let resolve_w = CSSPixelLength::new(width as _);
        let resolve_h = CSSPixelLength::new(height as _);
        let resolve_radii = |radius: &BorderCornerRadius| -> Vec2 {
            Vec2 {
                x: scale * radius.0.width.0.resolve(resolve_w).px() as f64,
                y: scale * radius.0.height.0.resolve(resolve_h).px() as f64,
            }
        };
        NonUniformRoundedRectRadii {
            top_left: resolve_radii(&s_border.border_top_left_radius),
            top_right: resolve_radii(&s_border.border_top_right_radius),
            bottom_right: resolve_radii(&s_border.border_bottom_right_radius),
            bottom_left: resolve_radii(&s_border.border_bottom_left_radius),
        }
    };

    CssBox::new(border_box, border, padding, outline_width, border_radii)
}

// Keep the open edge outside normal viewport extents without losing precision
// on the clipped edge when the renderer converts the path to f32.
const UNCLIPPED_REACH: f64 = 1.0e6;

fn overflow_clip_path(frame: &CssBox, clipped_axes: ApacePoint<bool>) -> kurbo::BezPath {
    let rect = frame.padding_box;
    match (clipped_axes.x, clipped_axes.y) {
        (true, false) => Rect::new(
            rect.x0,
            rect.y0 - UNCLIPPED_REACH,
            rect.x1,
            rect.y1 + UNCLIPPED_REACH,
        )
        .to_path(0.1),
        (false, true) => Rect::new(
            rect.x0 - UNCLIPPED_REACH,
            rect.y0,
            rect.x1 + UNCLIPPED_REACH,
            rect.y1,
        )
        .to_path(0.1),
        _ => frame.padding_box_path(),
    }
}
