//! Prepare inline SVG with the document's font selection and loaded resources.
use std::collections::HashMap;
use std::sync::Arc;

use image::ImageEncoder;
use markup5ever::local_name;
use parley::fontique::QueryStatus;
use skrifa::MetadataProvider;
use style::values::computed::BaselineShift;
use style::values::generics::box_::BaselineShiftKeyword;

use crate::{BaseDocument, NodeId};

impl BaseDocument {
    pub(crate) fn inline_svg(&self, root: NodeId) -> (String, usvg::Options<'static>) {
        let mut opts = usvg::Options {
            fontdb: Arc::clone(&crate::util::FONT_DB),
            ..Default::default()
        };
        let mut fonts = HashMap::new();
        let mut images = HashMap::new();
        let mut styles = HashMap::new();
        let mut stack = vec![root];
        while let Some(id) = stack.pop() {
            let node = &self.nodes[id];
            stack.extend(node.children.iter().copied());
            let Some(el) = node.element_data() else {
                continue;
            };
            if el.name.local.as_str() == "image"
                && let Some(href) = el.attr(local_name!("href"))
                && let Some(image) = el.raster_image_data()
            {
                images.insert(href.to_owned(), image.clone());
            }
            if el.name.local.as_str() != "text" {
                continue;
            }
            let mut runs = vec![];
            let mut top = 0f32;
            let mut bottom = 0f32;
            let mut ctx = self.font_ctx.lock().unwrap();
            for run in std::iter::once(id).chain(node.children.iter().copied()) {
                let child = &self.nodes[run];
                if run != id
                    && !child
                        .element_data()
                        .is_some_and(|e| e.name.local.as_str() == "tspan")
                {
                    continue;
                }
                let Some(s) = child.primary_styles() else {
                    continue;
                };
                let font = s.get_font();
                let size = font.font_size.used_size().px();
                let mut query = crate::font_metrics::query_for_font_styles(&mut ctx, font);
                query.matches_with(|matched| {
                    let Ok(face) =
                        skrifa::FontRef::from_index(matched.blob.as_ref(), matched.index)
                    else {
                        return QueryStatus::Continue;
                    };
                    let m = face.metrics(
                        skrifa::instance::Size::new(size),
                        skrifa::instance::LocationRef::default(),
                    );
                    let family = fonts
                        .entry((matched.blob.id(), matched.index))
                        .or_insert_with(|| {
                            let db = Arc::make_mut(&mut opts.fontdb);
                            let ids = db.load_font_source(usvg::fontdb::Source::Binary(Arc::new(
                                matched.blob.clone(),
                            )));
                            ids.iter()
                                .filter_map(|id| db.face(*id))
                                .find(|f| f.index == matched.index)
                                .and_then(|f| f.families.first())
                                .map(|f| f.0.clone())
                                .unwrap_or_default()
                        });
                    // usvg parses individual font attributes, not the CSS font
                    // shorthand. Use the chosen face's internal family name.
                    let name = family.replace(['\'', '\\'], "");
                    styles.insert(run, format!("font-family:'{name}';font-size:{size}px"));
                    top = top.max(m.ascent);
                    bottom = bottom.max(-m.descent);
                    let shift = match s.get_box().get_baseline_shift() {
                        BaselineShift::Keyword(kw) => Ok(*kw),
                        _ => match crate::stylo_to_parley::vertical_align(&s).shift {
                            parley::BaselineShift::Length(px) => Err(px),
                            _ => Err(0.),
                        },
                    };
                    runs.push((run, shift, m.ascent, -m.descent));
                    QueryStatus::Stop
                });
            }
            // Align against the line's largest extents. A percentage is
            // relative to computed line-height, not the em square.
            for (run, shift, ascent, descent) in runs {
                let offset = match shift {
                    Ok(BaselineShiftKeyword::Top) => top - ascent,
                    Ok(BaselineShiftKeyword::Bottom) => descent - bottom,
                    Ok(BaselineShiftKeyword::Center) => (top - ascent + descent - bottom) / 2.,
                    Ok(_) => continue,
                    Err(px) => px,
                };
                styles
                    .get_mut(&run)
                    .unwrap()
                    .push_str(&format!(";baseline-shift:{offset}px"));
            }
        }
        // Resolve image URLs exclusively through the document loader.
        opts.image_href_resolver.resolve_string = Box::new(move |url, _| {
            let image = images.get(url)?;
            let mut data = vec![];
            image::codecs::png::PngEncoder::new(&mut data)
                .write_image(
                    image.data.as_ref(),
                    image.width,
                    image.height,
                    image::ExtendedColorType::Rgba8,
                )
                .ok()?;
            Some(usvg::ImageKind::PNG(Arc::new(data)))
        });
        (self.nodes[root].svg_source_with_styles(&styles), opts)
    }
}

// usvg keeps positioned glyphs but flattens tspans. Recover the span's
// text range in its enclosing text element, ignoring collapsed spaces.
impl super::Node {
    pub fn svg_bbox(&self) -> Option<[f32; 4]> {
        let mut root = self;
        while !root.data.is_element_with_tag_name(&local_name!("svg")) {
            root = self.with(root.parent?);
        }
        let tree = root.element_data()?.svg_data()?;
        if self.id == root.id {
            let b = tree.root().bounding_box();
            return Some([b.x(), b.y(), b.width(), b.height()]);
        }
        if let Some(n) = self
            .attr(local_name!("id"))
            .and_then(|id| tree.node_by_id(id))
        {
            let b = n.bounding_box();
            return Some([b.x(), b.y(), b.width(), b.height()]);
        }
        let mut text = self;
        let mut start = 0;
        let chars = |s: &str| s.chars().filter(|c| !c.is_ascii_whitespace()).count();
        while !text.data.is_element_with_tag_name(&local_name!("text")) {
            let parent = self.with(text.parent?);
            for &id in parent.children.iter().take_while(|&&id| id != text.id) {
                start += chars(&self.with(id).text_content());
            }
            text = parent;
        }
        let end = start + chars(&self.text_content());
        let mut order = 0;
        let mut stack = vec![root];
        while let Some(n) = stack.pop() {
            if n.id == text.id {
                break;
            }
            if n.data.is_element_with_tag_name(&local_name!("text")) {
                order += 1;
            }
            stack.extend(n.children.iter().rev().map(|&id| self.with(id)));
        }
        let mut stack = vec![tree.root().children().iter()];
        let mut pos = 0;
        let mut bounds: Option<kurbo::Rect> = None;
        while let Some(it) = stack.last_mut() {
            let Some(n) = it.next() else {
                stack.pop();
                continue;
            };
            if let usvg::Node::Group(g) = n {
                stack.push(g.children().iter());
            }
            let usvg::Node::Text(t) = n else { continue };
            if order != 0 {
                order -= 1;
                continue;
            }
            for g in t.layouted().iter().flat_map(|s| &s.positioned_glyphs) {
                let count = chars(&g.text);
                let overlaps = count != 0 && pos < end && pos + count > start;
                pos += count;
                if !overlaps {
                    continue;
                }
                let rect = tree.fontdb().with_face_data(g.font, |bytes, index| {
                    use skrifa::instance::{LocationRef, Size};
                    let face = skrifa::FontRef::from_index(bytes, index).ok()?;
                    let m = face.metrics(Size::unscaled(), LocationRef::default());
                    let advance = face
                        .glyph_metrics(Size::unscaled(), LocationRef::default())
                        .advance_width(skrifa::GlyphId::new(g.id.0))?;
                    let ts = g.transform();
                    let affine = kurbo::Affine::new(
                        [ts.sx, ts.ky, ts.kx, ts.sy, ts.tx, ts.ty].map(f64::from),
                    );
                    Some(affine.transform_rect_bbox(kurbo::Rect::new(
                        0.,
                        -f64::from(m.ascent),
                        advance.into(),
                        -f64::from(m.descent),
                    )))
                })??;
                bounds = Some(bounds.map_or(rect, |b| b.union(rect)));
            }
            break;
        }
        bounds.map(|r| [r.x0, r.y0, r.width(), r.height()].map(|v| v as f32))
    }
}
