use anyrender::PaintScene;
use apace_dom::node::{ImageData, ImageResourceData, SpecialElementData, TextBrush};
use apace_dom::{CopyStyleGetters, NodeId};
use kurbo::{self, Affine, BezPath, Point, Rect, Shape, Size, Vec2};
use peniko::{self, BlendMode, Compose, Fill, Mix};
use style::computed_values::border_collapse::T as BorderCollapse;
use style::properties::generated::longhands::background_attachment::single_value::computed_value::T as StyloBackgroundAttachment;
use style::properties::generated::longhands::background_clip::single_value::computed_value::T as StyloBackgroundClip;
use style::properties::generated::longhands::background_origin::single_value::computed_value::T as StyloBackgroundOrigin;
use style::properties::style_structs::{Background, SVG};
use style::values::computed::background::BackgroundSize;
use style::values::computed::{BackgroundRepeat, Image as ComputedImage, LengthPercentage};
use style::values::generics::image::GenericImage;
use style::values::specified::background::BackgroundRepeatKeyword;
#[cfg(feature = "tracing")]
use tracing::warn;

use super::{ALMOST_OPAQUE, ElementCx, to_image_quality, to_peniko_image};
use crate::color::{Color, ToColorColor};
use crate::gradient::to_peniko_gradient;

/// A box from the CSS box model. Abstracts over the (structurally identical)
/// computed value types of the `background-clip`/`background-origin` and
/// `mask-clip`/`mask-origin` properties.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(clippy::enum_variant_names)] // The variants are named after the CSS keywords
pub(super) enum BoxModelBox {
    BorderBox,
    PaddingBox,
    ContentBox,
}

// Box clips can use a path directly. The remaining values need the union
// of glyph coverage and/or the painted border geometry.
pub(super) fn background_mask(clip: StyloBackgroundClip) -> Option<StyloBackgroundClip> {
    match clip {
        StyloBackgroundClip::BorderArea
        | StyloBackgroundClip::BorderAreaText
        | StyloBackgroundClip::Text => Some(clip),
        _ => None,
    }
}

pub(super) fn clips_text(clip: &StyloBackgroundClip) -> bool {
    matches!(
        clip,
        StyloBackgroundClip::Text | StyloBackgroundClip::BorderAreaText
    )
}

// Also covers MaskClip as the type is the same
impl From<StyloBackgroundClip> for BoxModelBox {
    fn from(value: StyloBackgroundClip) -> Self {
        match value {
            StyloBackgroundClip::BorderBox => Self::BorderBox,
            StyloBackgroundClip::PaddingBox => Self::PaddingBox,
            StyloBackgroundClip::ContentBox => Self::ContentBox,

            // Masking happens after positioning and tiling in the border box.
            StyloBackgroundClip::BorderArea
            | StyloBackgroundClip::Text
            | StyloBackgroundClip::BorderAreaText => Self::BorderBox,
        }
    }
}

// Also covers MaskOrigin as the type is the same
impl From<StyloBackgroundOrigin> for BoxModelBox {
    fn from(value: StyloBackgroundOrigin) -> Self {
        match value {
            StyloBackgroundOrigin::BorderBox => Self::BorderBox,
            StyloBackgroundOrigin::PaddingBox => Self::PaddingBox,
            StyloBackgroundOrigin::ContentBox => Self::ContentBox,
        }
    }
}

/// The styles and image data for a single layer of a CSS image layer list
/// (`background-image` or `mask-image`). The `background-*` and `mask-*`
/// properties share computed value types, which allows the layer painting code
/// to be shared.
pub(super) struct ImageLayerStyles<'a> {
    /// The computed value of the `background-image`/`mask-image` layer
    pub stylo_image: &'a ComputedImage,
    /// The loaded image resource if `stylo_image` is a `url()` image
    pub image_data: Option<&'a ImageResourceData>,
    pub position_x: &'a LengthPercentage,
    pub position_y: &'a LengthPercentage,
    pub repeat: &'a BackgroundRepeat,
    pub size: &'a BackgroundSize,
    pub clip: BoxModelBox,
    pub origin: BoxModelBox,
    pub attachment: StyloBackgroundAttachment,
}

impl<'a> ImageLayerStyles<'a> {
    pub(super) fn from_background(
        bg_styles: &'a Background,
        image_data: &'a [Option<ImageResourceData>],
        idx: usize,
    ) -> Self {
        Self {
            stylo_image: &bg_styles.background_image.0[idx],
            image_data: image_data.get(idx).and_then(Option::as_ref),
            position_x: get_cyclic(&bg_styles.background_position_x.0, idx),
            position_y: get_cyclic(&bg_styles.background_position_y.0, idx),
            repeat: get_cyclic(&bg_styles.background_repeat.0, idx),
            size: get_cyclic(&bg_styles.background_size.0, idx),
            clip: (*get_cyclic(&bg_styles.background_clip.0, idx)).into(),
            origin: (*get_cyclic(&bg_styles.background_origin.0, idx)).into(),
            attachment: *get_cyclic(&bg_styles.background_attachment.0, idx),
        }
    }

    pub(super) fn from_svg(
        svg_styles: &'a SVG,
        image_data: &'a [Option<ImageResourceData>],
        idx: usize,
    ) -> Self {
        Self {
            stylo_image: &svg_styles.mask_image.0[idx],
            image_data: image_data.get(idx).and_then(Option::as_ref),
            position_x: get_cyclic(&svg_styles.mask_position_x.0, idx),
            position_y: get_cyclic(&svg_styles.mask_position_y.0, idx),
            repeat: get_cyclic(&svg_styles.mask_repeat.0, idx),
            size: get_cyclic(&svg_styles.mask_size.0, idx),
            clip: (*get_cyclic(&svg_styles.mask_clip.0, idx)).into(),
            origin: (*get_cyclic(&svg_styles.mask_origin.0, idx)).into(),
            // There is no `mask-attachment` property
            attachment: StyloBackgroundAttachment::Scroll,
        }
    }
}

/// A visual fragment can contain several runs due to font fallback or bidi shaping.
struct InlineFragment<'a> {
    id: NodeId,
    line: usize,
    bounds: Rect,
    runs: smallvec::SmallVec<[(parley::GlyphRun<'a, TextBrush>, std::ops::Range<usize>); 1]>,
}

/// The positioning area of a sliced inline is its fragments joined end to end.
#[derive(Default)]
struct InlineStrip {
    width: f64,
    ascent: f64,
    descent: f64,
    consumed: f64,
}

impl ElementCx<'_, '_> {
    /// Parley positions each inline run in device pixels relative to the inline root.
    /// The root itself already has a box background.
    pub(super) fn draw_inline_backgrounds<'a>(
        &self,
        scene: &mut impl PaintScene,
        lines: impl Iterator<Item = parley::Line<'a, TextBrush>>,
        transform: Affine,
    ) {
        use style::computed_values::{box_decoration_break, direction};

        let mut ancestors = Vec::new();
        let mut fills = Vec::<(Color, Rect)>::new();
        let mut latest = std::collections::HashMap::<NodeId, usize>::new();
        let mut fragments: Vec<InlineFragment<'a>> = Vec::new();
        let mut strips = std::collections::HashMap::<NodeId, InlineStrip>::new();
        for (line_index, line) in lines.enumerate() {
            let cut = self.cuts.as_ref().and_then(|cuts| cuts.line(line_index));
            let block_cut = self
                .element
                .inline_layout_data
                .as_deref()
                .and_then(|text| text.block_cut(line_index));
            let mut cursor = 0;
            for item in line.items() {
                let parley::PositionedLayoutItem::GlyphRun(run) = item else {
                    continue;
                };
                let visible =
                    cut.map_or(0..usize::MAX, |cut| cut.visible_glyphs(&run, &mut cursor));
                let id = run.style().brush.id;
                if id == self.node.id {
                    continue;
                }
                let Some(node) = self.context.dom.get_node(id) else {
                    continue;
                };
                let Some(styles) = node.primary_styles() else {
                    continue;
                };
                // A hidden descendant suppresses its own paint, but a
                // visible ancestor still paints behind its fragment.
                let visible_box =
                    styles.get_inherited_box().visibility == super::StyloVisibility::Visible;
                let bg = styles.get_background();
                let clip_text = visible_box && bg.background_clip.0.iter().any(clips_text);
                let color = if visible_box {
                    bg.background_color
                        .resolve_to_absolute(&styles.clone_color())
                        .as_srgb_color()
                } else {
                    Color::TRANSPARENT
                };
                // The run's brush identifies the innermost span. Ancestor
                // inline backgrounds also extend through this fragment.
                ancestors.clear();
                let mut parent = node.parent;
                while let Some(id) = parent
                    && id != self.node.id
                {
                    let Some(ancestor) = self.context.dom.get_node(id) else {
                        break;
                    };
                    let Some(style) = ancestor.primary_styles() else {
                        break;
                    };
                    let display = style.clone_display();
                    if !display.is_inline_flow() && !display.is_contents() {
                        break;
                    }
                    let bg = style.get_background();
                    if display.is_inline_flow()
                        && style.get_inherited_box().visibility == super::StyloVisibility::Visible
                        && !bg.background_clip.0.iter().any(clips_text)
                    {
                        let fill = bg
                            .background_color
                            .resolve_to_absolute(&style.clone_color())
                            .as_srgb_color();
                        if fill != Color::TRANSPARENT {
                            ancestors.push((id, fill));
                        }
                    }
                    parent = ancestor.parent;
                }
                if ancestors.is_empty() && !clip_text && color == Color::TRANSPARENT {
                    continue;
                }

                let metrics = run.run().font_metrics();
                // A block ellipsis replaces the discarded part of the
                // line, including the backgrounds of hanging spaces.
                // Ordinary text-overflow still paints the inline box.
                let mut x = run.offset();
                let mut end = x + run.advance();
                // Collapsed end-of-line spaces have no box to paint. Actual
                // hanging spaces under pre-wrap still have a background.
                let m = line.metrics();
                if m.hanging_advance > 0.
                    && matches!(
                        styles.clone_white_space_collapse(),
                        style::computed_values::white_space_collapse::T::Collapse
                            | style::computed_values::white_space_collapse::T::PreserveBreaks
                    )
                {
                    let start = m.inline_min_coord + m.offset;
                    if self
                        .element
                        .inline_layout_data
                        .as_ref()
                        .is_some_and(|t| t.layout.is_rtl())
                    {
                        x = x.max(start + m.hanging_advance);
                    } else {
                        end = end.min(start + m.advance - m.hanging_advance);
                    }
                    if end <= x {
                        continue;
                    }
                }
                if let Some(cut) = block_cut {
                    if cut.rtl {
                        x = x.max(cut.edge + cut.cloned_end.map_or(0., |(_, pad)| pad));
                    } else {
                        end = end.min(cut.edge - cut.cloned_end.map_or(0., |(_, pad)| pad));
                    }
                    if end <= x {
                        continue;
                    }
                }
                let width = f64::from(end - x);
                let x = f64::from(x);
                let y = f64::from(run.baseline()) - f64::from(metrics.ascent);
                let height = f64::from(metrics.ascent) + f64::from(metrics.descent);
                // Fill each continuous background once. Separate subpixel
                // edges leave a translucent seam where two runs meet.
                let rect = Rect::new(x, y, x + width, y + height);
                if !clip_text && color != Color::TRANSPARENT {
                    ancestors.insert(0, (id, color));
                }
                for &(owner, fill) in ancestors.iter().rev() {
                    let mut rect = rect;
                    if let Some(cut) = block_cut
                        && let Some((id, pad)) = cut.cloned_end
                        && id == owner
                    {
                        if cut.rtl && (rect.x0 - f64::from(cut.edge + pad)).abs() < 0.01 {
                            rect.x0 = f64::from(cut.edge);
                        } else if !cut.rtl && (rect.x1 - f64::from(cut.edge - pad)).abs() < 0.01 {
                            rect.x1 = f64::from(cut.edge);
                        }
                    }
                    if let Some(&index) = latest.get(&owner) {
                        let prev = &mut fills[index].1;
                        if prev.y0 == rect.y0
                            && prev.y1 == rect.y1
                            && (prev.x1 - rect.x0).abs() < 0.01
                        {
                            prev.x1 = rect.x1;
                            continue;
                        }
                    }
                    latest.insert(owner, fills.len());
                    fills.push((fill, rect));
                }
                if !clip_text {
                    continue;
                }
                if node.element_data().is_none() {
                    continue;
                }

                let bounds = Rect::new(x, y, x + width, y + height);
                if *styles.get_box_decoration_break() == box_decoration_break::T::Slice {
                    let strip = strips.entry(id).or_default();
                    strip.width += width;
                    strip.ascent = strip.ascent.max(f64::from(metrics.ascent));
                    strip.descent = strip.descent.max(f64::from(metrics.descent));
                }
                if let Some(last) = fragments.last_mut()
                    && last.id == id
                    && last.line == line_index
                    && (last.bounds.x1 - x).abs() < 0.01
                {
                    last.bounds = last.bounds.union(bounds);
                    last.runs.push((run, visible));
                } else {
                    fragments.push(InlineFragment {
                        id,
                        line: line_index,
                        bounds,
                        runs: smallvec::smallvec![(run, visible)],
                    });
                }
            }
            for (fill, rect) in fills.drain(..) {
                scene.fill(Fill::NonZero, transform, fill, None, &rect);
            }
            latest.clear();
        }

        for fragment in fragments {
            let node = &self.context.dom.as_ref().tree()[fragment.id];
            let bounds = fragment.bounds;
            let mut area = bounds;
            if let Some(strip) = strips.get_mut(&fragment.id) {
                let rtl = node
                    .primary_styles()
                    .is_some_and(|s| s.clone_direction() == direction::T::Rtl);
                let offset = if rtl {
                    strip.width - strip.consumed - bounds.width()
                } else {
                    strip.consumed
                };
                strip.consumed += bounds.width();
                let x = bounds.x0 - offset;
                let y = f64::from(fragment.runs[0].0.baseline()) - strip.ascent;
                area = Rect::new(x, y, x + strip.width, y + strip.ascent + strip.descent);
            }

            // Position every layer against the joined strip. Only this line's slice
            // is visible, including when some layers use a non-text clip.
            let mut layout = takia::Layout::new();
            layout.size.width = (area.width() / self.scale) as f32;
            layout.size.height = (area.height() / self.scale) as f32;
            let cx = self.context.element_cx(
                node,
                layout,
                transform * Affine::translate((area.x0, area.y0)),
                None,
            );
            if area != bounds {
                scene.push_clip_layer(Fill::NonZero, transform, &bounds);
            }
            cx.draw_background_layers(scene, |scene| {
                for (run, visible) in &fragment.runs {
                    if !visible.is_empty() {
                        crate::text::draw_glyph_run(
                            scene,
                            run,
                            transform,
                            self.scale,
                            Color::BLACK,
                            visible.clone(),
                        );
                    }
                }
            });
            if area != bounds {
                scene.pop_layer();
            }
        }
    }

    pub(super) fn draw_background(&self, scene: &mut impl PaintScene) {
        self.draw_background_layers(scene, |scene| {
            self.context
                .draw_text_mask(scene, self.node.id, self.transform, true);
        });
    }

    fn draw_background_layers<S: PaintScene>(
        &self,
        scene: &mut S,
        draw_text_mask: impl Fn(&mut S),
    ) {
        let bg_styles = &self.style.get_background();
        let image_data = &self.element.background_images;
        let layer_count = bg_styles.background_image.0.len();

        // The background color is clipped by the clip of the last layer in the list
        let last_clip = *get_cyclic(&bg_styles.background_clip.0, layer_count - 1);
        let background_clip = self.background_paint_box(last_clip.into());

        // With only a color, fill the border directly. This avoids applying
        // a second antialiased clip to rounded dotted or dashed edges.
        if last_clip == StyloBackgroundClip::BorderArea
            && bg_styles
                .background_image
                .0
                .iter()
                .all(|img| matches!(img, GenericImage::None))
        {
            if self.context.canvas_background_node_id != Some(self.node.id) {
                self.draw_border_area(scene, self.solid_background_color());
            }
            return;
        }

        let blends = &bg_styles.background_blend_mode.0;
        let isolated = blends
            .iter()
            .any(|mode| *mode != crate::blend::StyloBlendMode::Normal);
        if isolated {
            // Blend only with lower layers of this background, never the page.
            self.begin_background_group(scene, BlendMode::default());
        }
        let normal = BlendMode::default();
        let mut mask = background_mask(last_clip);
        if mask.is_some() {
            self.begin_background_group(scene, normal);
        }
        if self.context.canvas_background_node_id != Some(self.node.id) {
            self.draw_solid_bg(scene, background_clip);
        }

        for idx in (0..layer_count).rev() {
            let layer = ImageLayerStyles::from_background(bg_styles, image_data, idx);
            if layer_paints_nothing(&layer) {
                continue;
            }
            let next = background_mask(*get_cyclic(&bg_styles.background_clip.0, idx));
            let blend = crate::blend::convert_blend_mode(*get_cyclic(blends, idx));
            // A blended layer needs its own coverage before it is composited.
            if next != mask || blend != normal {
                if let Some(clip) = mask {
                    self.end_background_mask(scene, clip, &draw_text_mask);
                }
                if next.is_some() {
                    self.begin_background_group(scene, blend);
                }
                mask = next;
            }
            let background_clip_path = self.box_path(self.background_paint_box(layer.clip));
            self.context.layer_manager.maybe_with_layer(
                scene,
                true,
                if mask.is_some() { normal } else { blend },
                1.0,
                self.transform,
                &background_clip_path,
                None,
                None,
                |scene| self.draw_image_layer(scene, &layer),
            );
            if blend != normal
                && let Some(clip) = mask.take()
            {
                self.end_background_mask(scene, clip, &draw_text_mask);
            }
        }
        if let Some(clip) = mask {
            self.end_background_mask(scene, clip, &draw_text_mask);
        }
        if isolated {
            scene.pop_layer();
        }
    }

    // A square, opaque bevel fully covers the border. Avoid leaking the
    // background through the antialiased join between its differently shaded sides.
    fn background_paint_box(&self, clip: BoxModelBox) -> BoxModelBox {
        use style::values::computed::BorderStyle;
        if !matches!(clip, BoxModelBox::BorderBox) || self.frame.has_border_radius() {
            return clip;
        }
        let b = self.style.get_border();
        if [
            b.border_top_style,
            b.border_right_style,
            b.border_bottom_style,
            b.border_left_style,
        ]
        .into_iter()
        .all(|s| matches!(s, BorderStyle::Inset | BorderStyle::Outset))
            && [
                &b.border_top_color,
                &b.border_right_color,
                &b.border_bottom_color,
                &b.border_left_color,
            ]
            .into_iter()
            .all(|c| {
                c.resolve_to_absolute(&self.style.clone_color())
                    .as_srgb_color()
                    .components[3]
                    == 1.
            })
        {
            BoxModelBox::PaddingBox
        } else {
            clip
        }
    }

    /// Adjacent backgrounds with identical coverage share a single mask.
    fn begin_background_group(&self, scene: &mut impl PaintScene, blend: BlendMode) {
        scene.push_layer(
            Fill::NonZero,
            blend,
            ALMOST_OPAQUE,
            self.transform,
            &self.frame.border_box_path(),
            None,
            None,
        );
    }

    fn end_background_mask<S: PaintScene>(
        &self,
        scene: &mut S,
        clip: StyloBackgroundClip,
        draw_text_mask: &impl Fn(&mut S),
    ) {
        scene.push_layer(
            Fill::NonZero,
            BlendMode::new(Mix::Normal, Compose::DestIn),
            1.0,
            self.transform,
            // The outer group already clips the background. Cover its fractional
            // edges fully here: applying the same antialiased clip again leaves
            // a sliver of unmasked color between adjacent inline runs.
            &self.frame.border_box.inflate(1.0, 1.0),
            None,
            None,
        );
        // Both shapes go into the same alpha layer: two DestIn passes
        // would intersect the border and glyphs instead of uniting them.
        if matches!(
            clip,
            StyloBackgroundClip::BorderArea | StyloBackgroundClip::BorderAreaText
        ) {
            self.draw_border_area(scene, Color::BLACK);
        }
        if clips_text(&clip) {
            draw_text_mask(scene);
        }
        scene.pop_layer();
        scene.pop_layer();
    }

    /// The path of the given CSS box model box for this element
    pub(super) fn box_path(&self, css_box: BoxModelBox) -> BezPath {
        match css_box {
            BoxModelBox::BorderBox => self.frame.border_box_path(),
            BoxModelBox::PaddingBox => self.frame.padding_box_path(),
            BoxModelBox::ContentBox => self.frame.content_box_path(),
        }
    }

    /// The rect of the given CSS box model box for this element
    fn box_rect(&self, css_box: BoxModelBox) -> Rect {
        match css_box {
            BoxModelBox::BorderBox => self.frame.border_box,
            BoxModelBox::PaddingBox => self.frame.padding_box,
            BoxModelBox::ContentBox => self.frame.content_box,
        }
    }

    /// Draw a single layer of a CSS image layer list (`background-image` or `mask-image`)
    pub(super) fn draw_image_layer(&self, scene: &mut impl PaintScene, layer: &ImageLayerStyles) {
        match layer.stylo_image {
            GenericImage::None => {
                // Do nothing
            }
            GenericImage::Gradient(_) | GenericImage::Image(_) => {
                self.draw_generated_layer(scene, layer)
            }
            GenericImage::Url(_) => {
                self.draw_raster_image_layer(scene, layer);
                #[cfg(feature = "svg")]
                self.draw_svg_image_layer(scene, layer);
            }
            GenericImage::LightDark(_) => {
                #[cfg(feature = "tracing")]
                warn!("Implement image layer drawing for ImageLightDark")
            }
            GenericImage::PaintWorklet(_) => {
                #[cfg(feature = "tracing")]
                warn!("Implement image layer drawing for Image::PaintWorklet")
            }
            GenericImage::CrossFade(_) => {
                #[cfg(feature = "tracing")]
                warn!("Implement image layer drawing for Image::CrossFade")
            }
            GenericImage::ImageSet(_) => {
                #[cfg(feature = "tracing")]
                warn!("Implement image layer drawing for Image::ImageSet")
            }
        }
    }

    /// Paint the backgrounds of the table's column groups, columns, row groups and rows
    /// (in that order, bottom to top: CSS 2.1 §17.5.1).
    ///
    /// These backgrounds are only painted behind the table's cells (not in the
    /// `border-spacing` between them, nor where a row has no cell), so they are
    /// painted cell by cell.
    pub(super) fn draw_table_row_backgrounds(&self, scene: &mut impl PaintScene) {
        let SpecialElementData::TableRoot(table) = &self.element.special_data else {
            return;
        };

        let background_color = |node_id: NodeId| -> Option<Color> {
            let node = self.context.dom.get_node(node_id)?;
            let style = node.primary_styles()?;
            let current_color = style.clone_color();
            let color = style
                .get_background()
                .background_color
                .resolve_to_absolute(&current_color)
                .as_srgb_color();
            (color != Color::TRANSPARENT).then_some(color)
        };

        // Resolve the (group, track) background colors once per track rather than once per cell
        let column_colors: Vec<[Option<Color>; 2]> = table
            .columns
            .iter()
            .map(|col| {
                [
                    col.group.and_then(background_color),
                    background_color(col.node_id),
                ]
            })
            .collect();
        let row_colors: Vec<[Option<Color>; 2]> = table
            .rows
            .iter()
            .map(|row| {
                [
                    row.group.and_then(background_color),
                    background_color(row.node_id),
                ]
            })
            .collect();
        let has_color =
            |colors: &[[Option<Color>; 2]]| colors.iter().flatten().any(Option::is_some);
        if !has_color(&column_colors) && !has_color(&row_colors) {
            return;
        }

        let cell_rect = |cell_id: NodeId| -> Option<Rect> {
            let layout = self.context.dom.get_node(cell_id)?.final_layout();
            Some(Rect::new(
                layout.location.x as f64,
                layout.location.y as f64,
                (layout.location.x + layout.size.width) as f64,
                (layout.location.y + layout.size.height) as f64,
            ))
        };

        // In the collapsed borders model the borders are laid out as gutters between the
        // cells, but a cell's border box (and so its background) extends to the middle of
        // the borders around it. The gutter is split on a whole pixel so that the
        // backgrounds of adjacent cells tile exactly.
        let collapsed = table.border_collapse == BorderCollapse::Collapse;
        let (gutter, bounds) = if collapsed {
            let gap = table.style.gap.map(|gap| gap.into_raw().value() as f64);
            let bounds = table
                .cells
                .iter()
                .filter_map(|cell| cell_rect(cell.node_id))
                .reduce(|a, b| a.union(b));
            (Size::new(gap.width, gap.height), bounds)
        } else {
            (Size::ZERO, None)
        };
        let before = Size::new((gutter.width / 2.0).ceil(), (gutter.height / 2.0).ceil());
        let after = gutter - before;

        for cell in &table.cells {
            let no_colors = [None, None];
            let column = column_colors
                .get(cell.column as usize)
                .unwrap_or(&no_colors);
            let row = row_colors.get(cell.row as usize).unwrap_or(&no_colors);
            let mut colors = column.iter().chain(row).flatten().peekable();
            if colors.peek().is_none() {
                continue;
            }
            let Some(mut rect) = cell_rect(cell.node_id) else {
                continue;
            };
            if let Some(bounds) = bounds {
                rect = Rect::new(
                    rect.x0 - before.width,
                    rect.y0 - before.height,
                    rect.x1 + after.width,
                    rect.y1 + after.height,
                )
                .intersect(bounds);
            }

            let shape = rect.scale_from_origin(self.scale);
            for color in colors {
                scene.fill(Fill::NonZero, self.transform, *color, None, &shape);
            }
        }
    }

    pub(super) fn solid_background_color(&self) -> Color {
        if let Some([r, g, b, a]) = self.node.paint_background() {
            return Color::from_rgba8(r, g, b, a);
        }
        self.style
            .get_background()
            .background_color
            .resolve_to_absolute(&self.style.clone_color())
            .as_srgb_color()
    }

    fn draw_solid_bg(&self, scene: &mut impl PaintScene, clip: BoxModelBox) {
        let bg_color = self.solid_background_color();

        if bg_color != Color::TRANSPARENT {
            let mut fill = |shape: &BezPath| {
                scene.fill(Fill::NonZero, self.transform, bg_color, None, shape);
            };
            if let Some(cache) = self.context.cache {
                cache.fill_path(&self.frame, clip, || self.box_path(clip), fill);
            } else if let Some(cache) = self.context.path_cache {
                cache.fill_path_quiet(&self.frame, clip, || self.box_path(clip), fill);
            } else {
                fill(&self.box_path(clip));
            }
        }
    }

    /// Whether the layer is positioned against the viewport
    /// (`background-attachment: fixed`) rather than the element's origin box.
    /// `fixed` behaves as `scroll` on elements affected by a CSS transform
    /// (the transformed element acts as the layer's containing block).
    fn layer_is_fixed(&self, layer: &ImageLayerStyles) -> bool {
        layer.attachment == StyloBackgroundAttachment::Fixed && !self.is_transformed()
    }

    /// The background positioning area and the transform from its coordinate
    /// space to the scene for a fixed layer: the viewport, unaffected by any
    /// scrolling.
    fn fixed_positioning_area(&self) -> (Rect, Affine) {
        let viewport_rect = Rect::new(
            0.0,
            0.0,
            self.context.width as f64,
            self.context.height as f64,
        );
        let transform = Affine::translate((self.context.initial_x, self.context.initial_y));
        (viewport_rect, transform)
    }

    /// Whether this element or any of its ancestors has a CSS transform
    ///
    /// TODO: this misses transformed elements whose resolved transform is the
    /// identity (e.g. `transform: translate(0)`), and elements with
    /// `will-change: transform`, both of which should also degrade `fixed`
    /// to `scroll` (see WPT css/css-transforms/transform-fixed-bg-005/008)
    fn is_transformed(&self) -> bool {
        let mut current = Some(self.node.id);
        while let Some(node) = current.and_then(|id| self.context.dom.get_node(id)) {
            if node.transform().is_some() {
                return true;
            }
            current = node.parent;
        }
        false
    }

    #[cfg(feature = "svg")]
    fn draw_svg_image_layer(&self, scene: &mut impl PaintScene, layer: &ImageLayerStyles) {
        let Some(bg_image) = layer.image_data else {
            return;
        };
        let ImageData::Svg(svg) = &bg_image.image else {
            return;
        };

        // A zero-sized `viewBox` disables rendering of the SVG
        if svg.intrinsic_dimensions.degenerate_view_box {
            return;
        }

        let (origin_rect, base_transform) = if self.layer_is_fixed(layer) {
            self.fixed_positioning_area()
        } else {
            (self.box_rect(layer.origin), self.transform)
        };

        let frame_w = (origin_rect.width() / self.scale) as f32;
        let frame_h = (origin_rect.height() / self.scale) as f32;

        // Size the SVG per the CSS default sizing algorithm
        // (https://drafts.csswg.org/css-images/#default-sizing). An SVG image
        // may lack an intrinsic width, height, and/or aspect ratio, so each is
        // passed separately (usvg's resolved `Tree::size` is only used as the
        // source coordinate space of the rendered tree).
        let intrinsic_width = svg.intrinsic_width().filter(|w| w.is_finite() && *w > 0.0);
        let intrinsic_height = svg.intrinsic_height().filter(|h| h.is_finite() && *h > 0.0);
        let aspect_ratio = match (intrinsic_width, intrinsic_height) {
            (Some(w), Some(h)) => Some(w / h),
            _ => svg.viewbox_aspect_ratio(),
        }
        .filter(|r| r.is_finite() && *r > 0.0);

        let bg_size = compute_layer_size(
            layer,
            frame_w,
            frame_h,
            BackgroundSizeComputeMode::Intrinsic {
                width: intrinsic_width,
                height: intrinsic_height,
                ratio: aspect_ratio,
            },
        );

        if bg_size.width <= 0.0 || bg_size.height <= 0.0 {
            return;
        }

        let viewport = super::svg_viewport_affine(
            svg,
            (bg_size.width * self.scale) as f32,
            (bg_size.height * self.scale) as f32,
        );

        let bg_pos = compute_layer_position(
            layer,
            frame_w - bg_size.width as f32,
            frame_h - bg_size.height as f32,
        );

        let transform = base_transform
            * kurbo::Affine::translate((
                origin_rect.x0 + bg_pos.x * self.scale,
                origin_rect.y0 + bg_pos.y * self.scale,
            ))
            * viewport;

        self.context.draw_svg_image(scene, &svg.tree, transform);
    }

    fn draw_raster_image_layer(&self, scene: &mut impl PaintScene, layer: &ImageLayerStyles) {
        let Some(bg_image) = layer.image_data else {
            return;
        };
        let ImageData::Raster(image_data) = &bg_image.image else {
            return;
        };

        let image_rendering = self.style.clone_image_rendering();
        let quality = to_image_quality(image_rendering);

        let (origin_rect, base_transform, clip_rect) = if self.layer_is_fixed(layer) {
            let (viewport_rect, transform) = self.fixed_positioning_area();
            (viewport_rect, transform, viewport_rect)
        } else {
            (
                self.box_rect(layer.origin),
                self.transform,
                self.box_rect(layer.clip),
            )
        };

        let image_width = image_data.width as f64;
        let image_height = image_data.height as f64;

        let (bg_pos, bg_size) = compute_layer_position_and_size(
            layer,
            origin_rect.width() / self.scale,
            origin_rect.height() / self.scale,
            BackgroundSizeComputeMode::Size(image_width as f32, image_height as f32),
        );

        let bg_pos = (bg_pos.to_vec2() * self.scale).to_point();
        let bg_size = bg_size * self.scale;

        if !(bg_size.width > 0.0 && bg_size.height > 0.0) {
            return;
        }
        let x_ratio = bg_size.width / image_width;
        let y_ratio = bg_size.height / image_height;

        let BackgroundRepeat(repeat_x, repeat_y) = layer.repeat;

        let x = image_axis_tiling(
            *repeat_x,
            origin_rect.x0,
            origin_rect.width(),
            clip_rect.x0,
            clip_rect.width(),
            bg_pos.x,
            bg_size.width,
        )
        .for_raster(*repeat_x, x_ratio);
        let y = image_axis_tiling(
            *repeat_y,
            origin_rect.y0,
            origin_rect.height(),
            clip_rect.y0,
            clip_rect.height(),
            bg_pos.y,
            bg_size.height,
        )
        .for_raster(*repeat_y, y_ratio);

        let transform = base_transform
            .pre_scale_non_uniform(x_ratio, y_ratio)
            .then_translate(Vec2 {
                x: x.translate,
                y: y.translate,
            });
        let tile_rect = Rect::new(0.0, 0.0, x.rect_len, y.rect_len);

        for hc in 0..y.count {
            for wc in 0..x.count {
                let transform = transform.then_translate(Vec2 {
                    x: wc as f64 * x.stride,
                    y: hc as f64 * y.stride,
                });

                scene.fill(
                    peniko::Fill::NonZero,
                    transform,
                    to_peniko_image(image_data, quality).as_ref(),
                    None,
                    &tile_rect,
                );
            }
        }
    }

    fn draw_generated_layer(&self, scene: &mut impl PaintScene, layer: &ImageLayerStyles) {
        // For a fixed layer the positioning area (the viewport) already covers
        // everything visible, so it also serves as the clip rect (no extension
        // towards the clip box is needed).
        let (origin_rect, base_transform, clip_rect) = if self.layer_is_fixed(layer) {
            let (viewport_rect, transform) = self.fixed_positioning_area();
            (viewport_rect, transform, viewport_rect)
        } else {
            (
                self.box_rect(layer.origin),
                self.transform,
                self.box_rect(layer.clip),
            )
        };

        let (bg_pos, bg_size) = compute_layer_position_and_size(
            layer,
            origin_rect.width() / self.scale,
            origin_rect.height() / self.scale,
            BackgroundSizeComputeMode::Auto,
        );

        let bg_pos = (bg_pos.to_vec2() * self.scale).to_point();
        let bg_size = bg_size * self.scale;

        let BackgroundRepeat(repeat_x, repeat_y) = layer.repeat;

        let x = image_axis_tiling(
            *repeat_x,
            origin_rect.x0,
            origin_rect.width(),
            clip_rect.x0,
            clip_rect.width(),
            bg_pos.x,
            bg_size.width,
        );
        let y = image_axis_tiling(
            *repeat_y,
            origin_rect.y0,
            origin_rect.height(),
            clip_rect.y0,
            clip_rect.height(),
            bg_pos.y,
            bg_size.height,
        );

        // FIXME: https://wpt.live/css/css-backgrounds/background-size/background-size-near-zero-gradient.html
        if x.count as u64 * y.count as u64 > 500 {
            return;
        }

        let tile_rect = Rect::new(0.0, 0.0, x.rect_len, y.rect_len);
        let bounding_box = self.frame.border_box.bounding_box();
        let current_color = self.style.clone_color();

        let gradient;
        let (brush, gradient_transform) = match layer.stylo_image {
            GenericImage::Gradient(value) => {
                let (paint, transform) =
                    to_peniko_gradient(value, tile_rect, bounding_box, self.scale, &current_color);
                gradient = paint;
                (anyrender::Paint::Gradient(&gradient), transform)
            }
            GenericImage::Image(color) => (
                anyrender::Paint::Solid(color.resolve_to_absolute(&current_color).as_srgb_color()),
                None,
            ),
            _ => unreachable!(),
        };
        let transform = base_transform.then_translate(Vec2 {
            x: x.translate,
            y: y.translate,
        });

        for hc in 0..y.count {
            for wc in 0..x.count {
                let transform = transform.then_translate(Vec2 {
                    x: wc as f64 * x.stride,
                    y: hc as f64 * y.stride,
                });

                scene.fill(
                    peniko::Fill::NonZero,
                    transform,
                    brush.clone(),
                    gradient_transform,
                    &tile_rect,
                );
            }
        }
    }
}

fn compute_layer_position_and_size(
    layer: &ImageLayerStyles,
    container_w: f64,
    container_h: f64,
    size_mode: BackgroundSizeComputeMode,
) -> (Point, Size) {
    use BackgroundRepeatKeyword::*;

    let bg_size = compute_layer_size(layer, container_w as f32, container_h as f32, size_mode);

    let bg_pos = compute_layer_position(
        layer,
        (container_w - bg_size.width) as f32,
        (container_h - bg_size.height) as f32,
    );

    let BackgroundRepeat(repeat_x, repeat_y) = layer.repeat;

    let bg_size = if matches!(repeat_x, Round) && matches!(repeat_y, Round) {
        let count = (container_w / bg_size.width).round();
        let width = container_w / count;

        let count = (container_h / bg_size.height).round();
        let height = container_h / count;

        Size::new(width, height)
    } else if matches!(repeat_x, Round) {
        let count = (container_w / bg_size.width).round();
        let width = container_w / count;
        Size::new(width, bg_size.height)
    } else if matches!(repeat_y, Round) {
        let count = (container_h / bg_size.height).round();
        let height = container_h / count;
        Size::new(bg_size.width, height)
    } else {
        bg_size
    };

    (bg_pos, bg_size)
}

#[inline]
fn compute_layer_position(layer: &ImageLayerStyles, width: f32, height: f32) -> Point {
    use style::values::computed::Length;

    let bg_pos_x = layer.position_x.resolve(Length::new(width)).px() as f64;
    let bg_pos_y = layer.position_y.resolve(Length::new(height)).px() as f64;

    Point::new(bg_pos_x, bg_pos_y)
}

fn compute_layer_size(
    layer: &ImageLayerStyles,
    container_w: f32,
    container_h: f32,
    mode: BackgroundSizeComputeMode,
) -> kurbo::Size {
    use style::values::computed::Length;
    use style::values::generics::length::GenericLengthPercentageOrAuto as Lpa;

    let (width, height): (f32, f32) = match layer.size {
        BackgroundSize::ExplicitSize { width, height } => {
            let width = width.map(|w| w.0.resolve(Length::new(container_w)));
            let height = height.map(|h| h.0.resolve(Length::new(container_h)));

            match (width, height) {
                (Lpa::LengthPercentage(width), Lpa::LengthPercentage(height)) => {
                    let width = width.px();
                    let height = height.px();
                    match mode {
                        BackgroundSizeComputeMode::Auto => (width, height),
                        BackgroundSizeComputeMode::Size(..) => (width, height),
                        BackgroundSizeComputeMode::Intrinsic { .. } => (width, height),
                    }
                }
                (Lpa::LengthPercentage(width), Lpa::Auto) => {
                    let width = width.px();
                    let height = match mode {
                        BackgroundSizeComputeMode::Auto => container_h,
                        BackgroundSizeComputeMode::Size(bg_w, bg_h) => bg_h / bg_w * width,
                        BackgroundSizeComputeMode::Intrinsic { height, ratio, .. } => ratio
                            .map(|ratio| width / ratio)
                            .or(height)
                            .unwrap_or(container_h),
                    };
                    (width, height)
                }
                (Lpa::Auto, Lpa::LengthPercentage(height)) => {
                    let height = height.px();
                    let width = match mode {
                        BackgroundSizeComputeMode::Auto => container_w,
                        BackgroundSizeComputeMode::Size(bg_w, bg_h) => bg_w / bg_h * height,
                        BackgroundSizeComputeMode::Intrinsic { width, ratio, .. } => ratio
                            .map(|ratio| height * ratio)
                            .or(width)
                            .unwrap_or(container_w),
                    };
                    (width, height)
                }
                (Lpa::Auto, Lpa::Auto) => match mode {
                    BackgroundSizeComputeMode::Auto => (container_w, container_h),
                    BackgroundSizeComputeMode::Size(bg_w, bg_h) => (bg_w, bg_h),
                    BackgroundSizeComputeMode::Intrinsic {
                        width,
                        height,
                        ratio,
                    } => default_sizing(width, height, ratio, container_w, container_h),
                },
            }
        }
        BackgroundSize::Cover => match mode {
            BackgroundSizeComputeMode::Auto => (container_w, container_h),
            BackgroundSizeComputeMode::Size(bg_w, bg_h) => {
                // Scale to the smallest size that covers both axes
                let ratio = (container_w / bg_w).max(container_h / bg_h);
                (bg_w * ratio, bg_h * ratio)
            }
            BackgroundSizeComputeMode::Intrinsic { ratio, .. } => match ratio {
                // Scale the aspect ratio to the smallest size that covers both axes
                Some(ratio) => {
                    let scale = (container_w / ratio).max(container_h);
                    (scale * ratio, scale)
                }
                // No intrinsic aspect ratio: fill the positioning area
                None => (container_w, container_h),
            },
        },
        BackgroundSize::Contain => match mode {
            BackgroundSizeComputeMode::Auto => (container_w, container_h),
            BackgroundSizeComputeMode::Size(bg_w, bg_h) => {
                // Scale to the largest size contained by both axes
                let ratio = (container_w / bg_w).min(container_h / bg_h);
                (bg_w * ratio, bg_h * ratio)
            }
            BackgroundSizeComputeMode::Intrinsic { ratio, .. } => match ratio {
                // Scale the aspect ratio to the largest size contained by both axes
                Some(ratio) => {
                    let scale = (container_w / ratio).min(container_h);
                    (scale * ratio, scale)
                }
                // No intrinsic aspect ratio: fill the positioning area
                None => (container_w, container_h),
            },
        },
    };

    kurbo::Size {
        width: width as f64,
        height: height as f64,
    }
}

enum BackgroundSizeComputeMode {
    Auto,
    Size(f32, f32),
    /// Intrinsic dimensions of an image which may lack an intrinsic width,
    /// height, and/or aspect ratio (e.g. SVG), sized per the CSS default
    /// sizing algorithm (https://drafts.csswg.org/css-images/#default-sizing)
    #[allow(dead_code)] // Upstream mode is unused when the SVG feature is off.
    Intrinsic {
        width: Option<f32>,
        height: Option<f32>,
        ratio: Option<f32>,
    },
}

/// The CSS default sizing algorithm for the unconstrained (`auto auto`) case:
/// resolve the concrete object size from whichever intrinsic dimensions exist,
/// falling back to the default object size (the background positioning area).
fn default_sizing(
    width: Option<f32>,
    height: Option<f32>,
    ratio: Option<f32>,
    container_w: f32,
    container_h: f32,
) -> (f32, f32) {
    match (width, height) {
        (Some(w), Some(h)) => (w, h),
        (Some(w), None) => (w, ratio.map(|r| w / r).unwrap_or(container_h)),
        (None, Some(h)) => (ratio.map(|r| h * r).unwrap_or(container_w), h),
        (None, None) => match ratio {
            // Intrinsic aspect ratio only: size as if `contain` were specified
            Some(ratio) => {
                let scale = (container_w / ratio).min(container_h);
                (scale * ratio, scale)
            }
            None => (container_w, container_h),
        },
    }
}

/// The placement and tiling of a background layer along one axis: a
/// translation applied to the layer as a whole, the length of each filled
/// rect, and the number of explicit tiles with the stride between them.
struct AxisTiling {
    /// Translation (in device pixels) positioning the first tile
    translate: f64,
    /// Length of each filled rect, in the coordinate space of the fill's transform
    rect_len: f64,
    /// Number of explicitly drawn tiles
    count: u32,
    /// Stride (in device pixels) between the starts of consecutive tiles
    stride: f64,
}

impl AxisTiling {
    // The raster brush repeats internally. Preserve the phase from the
    // positioning box, extending the fill all the way across the clip box.
    fn for_raster(mut self, repeat: BackgroundRepeatKeyword, ratio: f64) -> Self {
        self.rect_len /= ratio;
        if matches!(
            repeat,
            BackgroundRepeatKeyword::Repeat | BackgroundRepeatKeyword::Round
        ) {
            self.rect_len *= f64::from(self.count);
            self.count = 1;
            self.stride = 0.;
        }
        self
    }
}

/// Both raster and generated images use the same tile origin and clip extent.
fn image_axis_tiling(
    repeat: BackgroundRepeatKeyword,
    origin_start: f64,
    origin_len: f64,
    clip_start: f64,
    clip_len: f64,
    bg_pos: f64,
    tile_len: f64,
) -> AxisTiling {
    use BackgroundRepeatKeyword::*;

    match repeat {
        Repeat | Round => {
            // The clip and origin boxes are nested, so the clip box extends
            // beyond the origin box iff it does so at either end
            let clip_is_outer =
                clip_start < origin_start || clip_start + clip_len > origin_start + origin_len;
            let (area_start, area_len) = if clip_is_outer {
                (clip_start, clip_len)
            } else {
                (origin_start, origin_len)
            };
            let extend_len = extend((origin_start - area_start) + bg_pos, tile_len);
            let count = ((area_len + extend_len) / tile_len).ceil() as u32;
            AxisTiling {
                translate: area_start - extend_len,
                rect_len: tile_len,
                count,
                stride: tile_len,
            }
        }
        Space => {
            let (count, stride) = compute_space_count_and_stride(origin_len, tile_len);
            if count == 1 {
                return AxisTiling {
                    translate: origin_start + bg_pos,
                    rect_len: tile_len,
                    count,
                    stride,
                };
            }
            // Determine spacing from the origin box first, then extend the
            // same grid into any exposed border, including partial tiles.
            let before = ((origin_start - clip_start).max(0.) / stride).ceil() as u32;
            let after = ((clip_start + clip_len - origin_start - origin_len).max(0.) / stride)
                .ceil() as u32;
            AxisTiling {
                translate: origin_start - f64::from(before) * stride,
                rect_len: tile_len,
                count: count.saturating_add(before).saturating_add(after),
                stride,
            }
        }
        NoRepeat => AxisTiling {
            translate: origin_start + bg_pos,
            rect_len: tile_len,
            count: 1,
            stride: 0.0,
        },
    }
}

fn compute_space_count_and_stride(bg_size: f64, size: f64) -> (u32, f64) {
    let modulo = bg_size % size;
    let count = (((bg_size - modulo) / size) as u32).max(1);
    let stride = if count > 1 {
        modulo / (count - 1) as f64
    } else {
        0.0
    } + size;

    (count, stride)
}

/// Whether drawing the layer is guaranteed to paint nothing, making its clip
/// layer unnecessary
fn layer_paints_nothing(layer: &ImageLayerStyles) -> bool {
    match layer.stylo_image {
        GenericImage::None => true,
        GenericImage::Url(_) => layer.image_data.is_none(),
        _ => false,
    }
}

#[inline]
pub(super) fn get_cyclic<T>(values: &[T], layer_index: usize) -> &T {
    &values[layer_index % values.len()]
}

fn extend(offset: f64, length: f64) -> f64 {
    let extend_length = offset % length;
    if extend_length > 0.0 {
        length - extend_length
    } else {
        -extend_length
    }
}
