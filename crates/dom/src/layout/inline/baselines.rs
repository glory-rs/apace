//! Resolve CSS inline baselines that Parley cannot represent directly.
use std::collections::HashMap;

use parley::fontique::QueryStatus;
use parley::{AlignmentBaseline as Anchor, BaselineShift, FontContext, VerticalAlign};
use skrifa::instance::Size;
use skrifa::raw::TableProvider;
use skrifa::{MetadataProvider, Tag};
use style::properties::ComputedValues;
use style::values::computed::{AlignmentBaseline as Align, Display, DominantBaseline as Dominant};
use style::values::specified::box_::{DisplayInside, DisplayOutside};

use crate::font_metrics::query_for_font_styles;
use crate::layout::replaced::is_inline_box_element;
use crate::{NodeId, NodeTree, stylo_to_parley};

// Coordinates are positive upwards from the font's origin, in CSS pixels.
#[derive(Clone, Copy, Default)]
struct Metrics {
    ascent: f32,
    descent: f32,
    x_height: f32,
    roman: f32,
    has_roman: bool,
    ideographic: f32,
    central: f32,
    hanging: f32,
    math: f32,
}

impl Metrics {
    fn for_style(ctx: &mut FontContext, style: &ComputedValues) -> Self {
        let font = style.get_font();
        let size = font.font_size.used_size().px();
        let mut query = query_for_font_styles(ctx, font);
        let mut result = Self::default();
        query.matches_with(|matched| {
            let Ok(face) = skrifa::FontRef::from_index(matched.blob.as_ref(), matched.index) else {
                return QueryStatus::Continue;
            };
            let variations = stylo_to_parley::font_variations(&font.font_variation_settings);
            let location = face.axes().location(
                variations
                    .iter()
                    .map(|v| (Tag::from_be_bytes(v.tag.to_bytes()), v.value)),
            );
            let m = face.metrics(Size::new(size), &location);
            let vertical = style.writing_mode.is_text_vertical();
            let table = face.base().ok();
            let axis = table
                .as_ref()
                .and_then(|base| {
                    if vertical {
                        base.vert_axis()
                    } else {
                        base.horiz_axis()
                    }
                })
                .and_then(Result::ok);
            let tags = axis.as_ref().and_then(|a| a.base_tag_list()?.ok());
            let values = axis.as_ref().and_then(|a| {
                let scripts = a.base_script_list().ok()?;
                let records = scripts.base_script_records();
                let script = records
                    .iter()
                    .find(|s| s.base_script_tag() == Tag::new(b"DFLT"))
                    .or_else(|| {
                        records
                            .iter()
                            .find(|s| s.base_script_tag() == Tag::new(b"latn"))
                    })?;
                script
                    .base_script(scripts.offset_data())
                    .ok()?
                    .base_values()?
                    .ok()
            });
            let coord = |tag: &[u8; 4]| -> Option<f32> {
                let index = tags
                    .as_ref()?
                    .baseline_tags()
                    .iter()
                    .position(|t| t.get() == Tag::new(tag))?;
                let value = values.as_ref()?.base_coords().get(index).ok()?.coordinate();
                Some(f32::from(value) * size / f32::from(m.units_per_em.max(1)))
            };
            let ideographic = coord(b"ideo").unwrap_or(m.descent);
            let over = coord(b"idtp").unwrap_or(m.ascent);
            let x_height = m.x_height.unwrap_or(m.ascent * 0.56);
            result = Self {
                ascent: m.ascent,
                descent: m.descent,
                x_height,
                roman: coord(b"romn").unwrap_or(0.),
                has_roman: coord(b"romn").is_some(),
                ideographic,
                central: (ideographic + over) / 2.,
                hanging: coord(b"hang").unwrap_or(m.ascent * 0.8),
                math: coord(b"math").unwrap_or(x_height / 2.),
            };
            QueryStatus::Stop
        });
        result
    }

    fn position(self, align: Align) -> f32 {
        match align {
            Align::Alphabetic | Align::Baseline => self.roman,
            Align::Hanging => self.hanging,
            Align::Mathematical => self.math,
            Align::Ideographic => self.ideographic,
            Align::Central => self.central,
            Align::Middle => self.roman + (self.x_height - self.roman) / 2.,
            Align::TextTop => self.ascent,
            Align::TextBottom => self.descent,
        }
    }
}

pub(super) fn central_offset(ctx: &mut FontContext, style: &ComputedValues) -> Option<f32> {
    (style.writing_mode.is_text_vertical() && dominant(style) == Align::Central)
        .then(|| Metrics::for_style(ctx, style).central)
}

fn dominant(style: &ComputedValues) -> Align {
    match *style.get_inherited_box().get_dominant_baseline() {
        Dominant::Auto if style.writing_mode.is_text_vertical() => Align::Central,
        Dominant::Auto | Dominant::Alphabetic => Align::Alphabetic,
        Dominant::Ideographic => Align::Ideographic,
        Dominant::Middle => Align::Middle,
        Dominant::Central => Align::Central,
        Dominant::Hanging => Align::Hanging,
        Dominant::Mathematical => Align::Mathematical,
        Dominant::TextTop => Align::TextTop,
        Dominant::TextBottom => Align::TextBottom,
    }
}

// The Parley tree builder exclusively borrows the font context. Resolve offsets
// before starting it, stopping at independent formatting contexts.
pub(super) fn collect(
    nodes: &NodeTree,
    root: NodeId,
    parent: &ComputedValues,
    ctx: &mut FontContext,
    scale: f32,
) -> HashMap<NodeId, VerticalAlign> {
    let mut offsets = HashMap::new();
    walk(nodes, root, parent, ctx, &mut offsets, scale, 0.);
    offsets
}

fn walk(
    nodes: &NodeTree,
    root: NodeId,
    parent: &ComputedValues,
    ctx: &mut FontContext,
    offsets: &mut HashMap<NodeId, VerticalAlign>,
    scale: f32,
    residual: f32,
) {
    let node = &nodes[root];
    let mut metrics = None;
    for id in node
        .before()
        .into_iter()
        .chain(node.children.iter().copied())
        .chain(node.after())
    {
        let child = &nodes[id];
        let Some(element) = child.element_data() else {
            continue;
        };
        let Some(style) = child.primary_styles() else {
            continue;
        };
        let display = child.construction_display().unwrap_or(Display::inline());
        let atomic = match (display.outside(), display.inside()) {
            (DisplayOutside::None, DisplayInside::Contents) => {
                walk(nodes, id, parent, ctx, offsets, scale, residual);
                continue;
            }
            (DisplayOutside::None, _) => continue,
            (DisplayOutside::Inline, DisplayInside::Flow) => {
                is_inline_box_element(&element.name.local)
            }
            _ => true,
        };
        let mut remainder = residual;
        if let Some(mut resolved) = resolve(
            ctx,
            &mut metrics,
            parent,
            &style,
            atomic,
            is_inline_box_element(&element.name.local),
        ) {
            if let BaselineShift::Length(delta) = &mut resolved.shift {
                if atomic {
                    // TreeBuilder scales text styles but takes InlineBox offsets in device pixels.
                    *delta *= scale;
                } else if resolved.alignment == Anchor::Baseline && scale > 0. {
                    // Snap in physical coordinates. Positive offsets move up in
                    // horizontal lines and right in vertical-rl lines. Carry
                    // fractions to descendants to avoid accumulating roundoff.
                    let exact = residual + *delta * scale;
                    let sign = if parent.writing_mode.is_vertical_rl() {
                        1.
                    } else {
                        -1.
                    };
                    let snapped = sign * (sign * exact + 0.5).floor();
                    remainder = exact - snapped;
                    *delta = snapped / scale;
                }
            }
            offsets.insert(id, resolved);
        }
        if !atomic {
            walk(nodes, id, &style, ctx, offsets, scale, remainder);
        }
    }
}

fn resolve(
    ctx: &mut FontContext,
    metrics: &mut Option<Metrics>,
    parent: &ComputedValues,
    style: &ComputedValues,
    atomic: bool,
    replaced: bool,
) -> Option<VerticalAlign> {
    use style::values::computed::BaselineShift as Shift;
    use style::values::generics::box_::BaselineShiftKeyword as Keyword;
    // Line-relative values are independent of the parent's baseline.
    if matches!(
        style.get_box().get_baseline_shift(),
        Shift::Keyword(Keyword::Top | Keyword::Bottom | Keyword::Center)
    ) {
        return None;
    }
    let mut align = *style.get_box().get_alignment_baseline();
    if align == Align::Baseline {
        // A non-replaced atomic box exports its own first/last baseline.
        if atomic
            && !replaced
            && *parent.get_inherited_box().get_dominant_baseline() == Dominant::Auto
        {
            return None;
        }
        align = dominant(parent);
    }
    let mut v = stylo_to_parley::vertical_align(style);
    let native = match align {
        Align::TextTop => Some(Anchor::TextTop),
        Align::TextBottom => Some(Anchor::TextBottom),
        // A font without a baseline table uses CSS 2 midpoint alignment.
        Align::Middle
            if !metrics
                .get_or_insert_with(|| Metrics::for_style(ctx, parent))
                .has_roman =>
        {
            Some(Anchor::Middle)
        }
        _ => None,
    };
    if let Some(anchor) = native {
        if v.alignment == anchor {
            return None;
        }
        v.alignment = anchor;
        return Some(v);
    }

    let (anchor, offset) = if !atomic && std::ptr::eq(parent.get_font(), style.get_font()) {
        (Anchor::Baseline, 0.)
    } else {
        let p = *metrics.get_or_insert_with(|| Metrics::for_style(ctx, parent));
        // Parley computes the size of an atomic inline later. Use its native
        // margin-box anchor and adjust only the parent's reference coordinate.
        let (anchor, reference) = if atomic {
            match align {
                Align::Hanging => (Anchor::TextTop, p.ascent),
                Align::Central | Align::Middle | Align::Mathematical => {
                    (Anchor::Middle, p.x_height / 2.)
                }
                _ => (Anchor::Baseline, 0.),
            }
        } else {
            (
                Anchor::Baseline,
                Metrics::for_style(ctx, style).position(align),
            )
        };
        (anchor, p.position(align) - reference)
    };
    if offset == 0. && v.alignment == anchor {
        return None;
    }
    let shift = match v.shift {
        BaselineShift::Length(px) => px,
        BaselineShift::Sub => -parent.get_font().font_size.used_size().px() / 5.,
        BaselineShift::Super => parent.get_font().font_size.used_size().px() / 3.,
        BaselineShift::Top | BaselineShift::Bottom => return None,
    };
    Some(VerticalAlign::new(
        anchor,
        BaselineShift::Length(shift + offset),
    ))
}
