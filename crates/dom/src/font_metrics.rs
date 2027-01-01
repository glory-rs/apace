use std::sync::{Arc, Mutex};

use app_units::Au;
use parley::{FontContext, FontVariation};
use skrifa::MetadataProvider as _;
use skrifa::charmap::Charmap;
use style::device::servo::FontMetricsProvider;
use style::font_metrics::FontMetrics;
use style::properties::style_structs::Font as FontStyles;
use style::values::computed::CSSPixelLength;
use style::values::computed::font::QueryFontMetricsFlags;

use crate::stylo_to_parley;

/// Query fontique for the fonts matching `font_styles` (family list and attributes).
pub(crate) fn query_for_font_styles<'a>(
    font_ctx: &'a mut FontContext,
    font_styles: &'a FontStyles,
) -> parley::fontique::Query<'a> {
    use parley::fontique::Attributes;

    let mut query = font_ctx.collection.query(&mut font_ctx.source_cache);
    let families = &font_styles.font_family.families;
    let fallback = stylo_to_parley::fallback_font_family(families);
    query.set_families(
        families
            .iter()
            .map(stylo_to_parley::query_font_family)
            .chain(fallback.map(parley::fontique::QueryFamily::Generic)),
    );
    query.set_attributes(Attributes {
        width: stylo_to_parley::font_width(font_styles.font_width),
        weight: stylo_to_parley::font_weight(font_styles.font_weight),
        style: stylo_to_parley::font_style(font_styles.font_style),
    });
    query
}

/// Font measurements for boxes that need a line height before text layout.
/// Share the first available face between a control's width and height.
pub(crate) struct BoxFont<'a> {
    ctx: &'a Mutex<FontContext>,
    font: &'a FontStyles,
    scale: f32,
    metrics: std::cell::OnceCell<Option<skrifa::metrics::Metrics>>,
}

impl<'a> BoxFont<'a> {
    pub(crate) fn new(ctx: &'a Mutex<FontContext>, font: &'a FontStyles, scale: f32) -> Self {
        Self {
            ctx,
            font,
            scale,
            metrics: Default::default(),
        }
    }

    fn metrics(&self) -> Option<&skrifa::metrics::Metrics> {
        self.metrics
            .get_or_init(|| {
                primary_metrics(
                    &mut self.ctx.lock().unwrap(),
                    self.font,
                    self.font.font_size.used_size().px() * self.scale,
                )
            })
            .as_ref()
    }

    pub(crate) fn line_height(&self) -> f32 {
        use style::values::computed::font::LineHeight;
        let size = self.font.font_size.used_size().px();
        match self.font.line_height {
            // Match Parley's quantized normal line height in device pixels.
            LineHeight::Normal => self.metrics().map_or(size * 1.2, |m| {
                (m.ascent.round() - m.descent.round() + m.leading.round()) / self.scale
            }),
            LineHeight::Number(num) => size * num.0,
            LineHeight::Length(value) => value.0.px(),
        }
    }

    /// https://html.spec.whatwg.org/multipage/rendering.html#converting-a-character-width-to-pixels
    pub(crate) fn text_input_width(&self, columns: u32) -> Option<f32> {
        let metrics = self.metrics()?;
        let avg = metrics.average_width?;
        let max = metrics.max_width?;
        (avg > 0. && max > 0.).then(|| (columns.saturating_sub(1) as f32 * avg + max) / self.scale)
    }
}

fn primary_metrics(
    ctx: &mut FontContext,
    font: &FontStyles,
    size: f32,
) -> Option<skrifa::metrics::Metrics> {
    use parley::fontique::QueryStatus;
    use skrifa::instance::Size;

    let mut query = query_for_font_styles(ctx, font);
    let mut result = None;
    query.matches_with(|matched| {
        let Ok(face) = skrifa::FontRef::from_index(matched.blob.as_ref(), matched.index) else {
            return QueryStatus::Continue;
        };
        let variations = stylo_to_parley::font_variations(&font.font_variation_settings);
        let location = face.axes().location(
            variations
                .iter()
                .map(|v| (skrifa::Tag::from_be_bytes(v.tag.to_bytes()), v.value)),
        );
        result = Some(face.metrics(Size::new(size), &location));
        QueryStatus::Stop
    });
    result
}

#[derive(Clone)]
pub(crate) struct ApaceFontMetricsProvider {
    pub(crate) font_ctx: Arc<Mutex<FontContext>>,
}

impl core::fmt::Debug for ApaceFontMetricsProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ApaceFontMetricsProvider")
    }
}

impl FontMetricsProvider for ApaceFontMetricsProvider {
    fn query_font_metrics(
        &self,
        _vertical: bool,
        font_styles: &FontStyles,
        font_size: CSSPixelLength,
        _flags: QueryFontMetricsFlags,
    ) -> FontMetrics {
        use parley::fontique::{Query, QueryFont, QueryStatus};
        use skrifa::instance::{LocationRef, Size};
        use skrifa::metrics::{GlyphMetrics, Metrics};

        // Lock font_ctx. Explicit reborrow required for borrow checker.
        let mut font_ctx = self.font_ctx.lock().unwrap();
        let font_ctx = &mut *font_ctx;

        // Query fontique for the font that matches the font styles
        let mut query = query_for_font_styles(font_ctx, font_styles);
        // let fb_script = crate::swash_convert::script_to_fontique(script);
        // let fb_language = locale.and_then(crate::swash_convert::locale_to_fontique);
        // query.set_fallbacks(fontique::FallbackKey::new(fb_script, fb_language.as_ref()));

        let variations = stylo_to_parley::font_variations(&font_styles.font_variation_settings);
        // let features = self.rcx.features(style.font_features).unwrap_or(&[]);

        // fn name_of(font_ref: &skrifa::FontRef) -> String {
        //     use skrifa::string::StringId;
        //     font_ref
        //         .localized_strings(StringId::POSTSCRIPT_NAME)
        //         .english_or_first()
        //         .unwrap()
        //         .chars()
        //         .collect()
        // }

        fn find_font_for(query: &mut Query, ch: char) -> Option<QueryFont> {
            let mut font = None;
            query.matches_with(|q_font: &QueryFont| {
                use skrifa::MetadataProvider;

                let Ok(font_ref) = skrifa::FontRef::from_index(q_font.blob.as_ref(), q_font.index)
                else {
                    return QueryStatus::Continue;
                };

                let charmap = font_ref.charmap();
                if charmap.map(ch).is_some() {
                    font = Some(q_font.clone());
                    QueryStatus::Stop
                } else {
                    QueryStatus::Continue
                }
            });
            font
        }

        /// Scales the advance the same way as Parley's shaped glyph advances (font units × size /
        /// upem) rather than with skrifa's FreeType-compatible fixed-point scale, so that `ch`/`ic`
        /// lengths exactly match the width of the corresponding laid-out text.
        fn advance_of(
            query: &mut Query,
            ch: char,
            font_size: f32,
            variations: &[FontVariation],
        ) -> Option<f32> {
            let font = find_font_for(query, ch)?;
            let font_ref = skrifa::FontRef::from_index(font.blob.as_ref(), font.index).ok()?;
            let location = font_ref.axes().location(
                variations
                    .iter()
                    .map(|v| (skrifa::Tag::from_be_bytes(v.tag.to_bytes()), v.value)),
            );
            let location_ref = LocationRef::from(&location);
            let upem = Metrics::new(&font_ref, Size::unscaled(), location_ref).units_per_em;
            if upem == 0 {
                return None;
            }
            let glyph_metrics = GlyphMetrics::new(&font_ref, Size::unscaled(), location_ref);
            let char_map = Charmap::new(&font_ref);
            let glyph_id = char_map.map(ch)?;
            let advance = glyph_metrics.advance_width(glyph_id)?;
            Some(advance * (font_size / upem as f32))
        }

        fn metrics_of(
            query: &mut Query,
            ch: char,
            font_size: Size,
            variations: &[FontVariation],
        ) -> Option<(f32, Option<f32>, Option<f32>)> {
            let font = find_font_for(query, ch)?;
            let font_ref = skrifa::FontRef::from_index(font.blob.as_ref(), font.index).ok()?;
            let location = font_ref.axes().location(
                variations
                    .iter()
                    .map(|v| (skrifa::Tag::from_be_bytes(v.tag.to_bytes()), v.value)),
            );
            let location_ref = LocationRef::from(&location);
            let metrics = Metrics::new(&font_ref, font_size, location_ref);
            Some((metrics.ascent, metrics.x_height, metrics.cap_height))
        }

        let zero_advance = advance_of(&mut query, '0', font_size.px(), &variations);
        let ic_advance = advance_of(&mut query, '\u{6C34}', font_size.px(), &variations);
        let (ascent, x_height, cap_height) =
            metrics_of(&mut query, ' ', Size::new(font_size.px()), &variations)
                .unwrap_or((0.0, None, None));

        FontMetrics {
            ascent: CSSPixelLength::new(ascent),
            x_height: x_height.filter(|xh| *xh != 0.0).map(CSSPixelLength::new),
            cap_height: cap_height.map(CSSPixelLength::new),
            zero_advance_measure: zero_advance.map(CSSPixelLength::new),
            ic_width: ic_advance.map(CSSPixelLength::new),
            script_percent_scale_down: None,
            script_script_percent_scale_down: None,
        }
    }

    fn base_size_for_generic(
        &self,
        generic: style::values::computed::font::GenericFontFamily,
    ) -> style::values::computed::Length {
        let size = match generic {
            style::values::computed::font::GenericFontFamily::Monospace => 13.0,
            _ => 16.0,
        };
        style::values::computed::Length::from(Au::from_f32_px(size))
    }
}
