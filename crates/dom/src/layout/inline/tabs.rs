use apace_traits::node_id::NodeId;
use parley::WhiteSpaceCollapse;
use style::values::generics::length::LengthOrNumber;

use crate::layout::LayoutPassState;
use crate::node::TextLayout;
use crate::stylo_to_parley;

impl LayoutPassState<'_> {
    // A preserved tab advances to a stop measured from this line's origin.
    // Shape it as one space with adjusted spacing. Both occupy a single byte,
    // preserving the source offsets used by selection and marker fitting.
    pub(super) fn shape_tabs(&mut self, id: NodeId, inline: &mut TextLayout, width: Option<f32>) {
        let Some(root) = self.doc.nodes[id].primary_styles() else {
            return;
        };
        let mut root = stylo_to_parley::style(id, &root);
        root.white_space_collapse = WhiteSpaceCollapse::Preserve;
        let scale = self.viewport.scale();
        let mut fonts = self.doc.font_ctx.lock().unwrap();
        let mut spaces = std::collections::HashMap::<NodeId, (f32, f32)>::new();
        // Changes to tab advances can move a later tab to a different line.
        // Bound the amount of reflow on pathological inputs.
        for round in 0..3 {
            inline.layout.break_all_lines(width);
            let mut spans: Vec<(NodeId, std::ops::Range<usize>, Option<f32>)> = Vec::new();
            let mut changed = false;
            for line in inline.layout.lines() {
                let mut x = 0.;
                for run in line.runs() {
                    if run.is_rtl() {
                        return;
                    }
                    for c in run.clusters() {
                        let range = c.text_range();
                        let brush = c.style().brush.id;
                        if inline.text.get(range.clone()) != Some("\t") {
                            x += c.advance();
                            if let Some((last, prev, None)) = spans.last_mut()
                                && *last == brush
                                && prev.end == range.start
                            {
                                prev.end = range.end;
                            } else {
                                spans.push((brush, range, None));
                            }
                            continue;
                        }
                        let (space, stop) = if let Some(&(space, stop)) = spaces.get(&brush) {
                            (space, stop)
                        } else {
                            let Some(style) = self.doc.nodes[brush].primary_styles() else {
                                return;
                            };
                            let mut font = stylo_to_parley::style(brush, &style);
                            font.white_space_collapse = WhiteSpaceCollapse::Preserve;
                            let mut b = self
                                .doc
                                .layout_ctx
                                .tree_builder(&mut fonts, scale, true, &font);
                            b.push_text(" ");
                            let (mut l, _) = b.build();
                            l.break_all_lines(None);
                            let space = l.full_width();
                            let stop = match &style.get_inherited_text().tab_size {
                                LengthOrNumber::Length(length) => length.0.px() * scale,
                                LengthOrNumber::Number(n) => n.0 * space,
                            };
                            spaces.insert(brush, (space, stop));
                            (space, stop)
                        };
                        let mut advance = if stop > 0. {
                            stop - x.rem_euclid(stop)
                        } else {
                            0.
                        };
                        if advance < space * 0.5 {
                            advance += stop;
                        }
                        changed |= (advance - c.advance()).abs() > 0.01;
                        x += advance;
                        spans.push((brush, range, Some((advance - space) / scale)));
                    }
                }
            }
            if !changed && round > 0 {
                break;
            }
            let mut builder = self
                .doc
                .layout_ctx
                .tree_builder(&mut fonts, scale, true, &root);
            builder.set_base_direction(parley::BaseDirection::Ltr);
            let mut offset = 0;
            for (brush, range, extra) in spans {
                if offset != range.start {
                    return;
                }
                offset = range.end;
                let Some(style) = self.doc.nodes[brush].primary_styles() else {
                    return;
                };
                let mut font = stylo_to_parley::style(brush, &style);
                if font.white_space_collapse != WhiteSpaceCollapse::BreakSpaces {
                    font.white_space_collapse = WhiteSpaceCollapse::Preserve;
                }
                font.word_spacing += extra.unwrap_or(0.);
                builder.push_style_span(font);
                builder.push_text(if extra.is_some() {
                    " "
                } else {
                    &inline.text[range]
                });
                builder.pop_style_span();
            }
            if offset != inline.text.len() {
                return;
            }
            builder.build_into(&mut inline.layout);
            if width.is_none() || !changed {
                break;
            }
        }
    }
}
