use apace_stylo_takia::CopyStyleGetters;
use apace_traits::node_id::NodeId;
use markup5ever::local_name;
use parley::{
    FontContext, InlineBox, InlineBoxKind, LayoutContext, TreeBuilder, WhiteSpaceCollapse,
};
use style::computed_values::direction::T as Direction;
use style::computed_values::position::T as PositionProperty;
use style::computed_values::unicode_bidi::T as UnicodeBidi;
use style::values::computed::{Display, Float};
use style::values::specified::box_::{DisplayInside, DisplayOutside};

use crate::layout::list::BULLET_FONT_FAMILY;
use crate::layout::replaced::is_inline_box_element;
use crate::layout::text_transform::{CaseTransform, TextTransformer};
use crate::node::{ListItemLayout, ListItemLayoutPosition, Marker, TextBrush, TextLayout};
use crate::{NodeData, stylo_to_parley};

// CSS Writing Modes 3, section 2.2. Use the Unicode bidi algorithm for
// visual order. Reversing the string would lose cluster and caret positions.
fn bidi_pair(mode: UnicodeBidi, dir: Direction) -> (&'static str, &'static str) {
    let rtl = dir == Direction::Rtl;
    match mode {
        UnicodeBidi::BidiOverride => (if rtl { "\u{202e}" } else { "\u{202d}" }, "\u{202c}"),
        UnicodeBidi::IsolateOverride => (
            if rtl {
                "\u{2068}\u{202e}"
            } else {
                "\u{2068}\u{202d}"
            },
            "\u{202c}\u{2069}",
        ),
        UnicodeBidi::Embed => (if rtl { "\u{202b}" } else { "\u{202a}" }, "\u{202c}"),
        UnicodeBidi::Isolate => (if rtl { "\u{2067}" } else { "\u{2066}" }, "\u{2069}"),
        UnicodeBidi::Plaintext => ("\u{2068}", "\u{2069}"),
        UnicodeBidi::Normal => ("", ""),
    }
}

struct Controls<'a> {
    positions: &'a mut Vec<(usize, usize)>,
    plaintext: bool,
    first_letter: bool,
    baselines: std::collections::HashMap<NodeId, parley::VerticalAlign>,
}

fn push_controls(builder: &mut TreeBuilder<TextBrush>, controls: &mut Controls<'_>, text: &str) {
    if text.is_empty() {
        return;
    }
    builder.push_text(text);
    // Pushing a control can flush pending collapsible whitespace.
    let start = builder.text().len() - text.len();
    for (index, ch) in text.char_indices() {
        debug_assert_eq!(ch.len_utf8(), 3);
        let offset = start + index;
        controls
            .positions
            .push((offset - controls.positions.len() * 3, offset));
    }
}

pub(crate) fn build_inline_layout_into(
    nodes: &crate::NodeTree,
    layout_ctx: &mut LayoutContext<TextBrush>,
    font_ctx: &mut FontContext,
    text_layout: &mut TextLayout,
    scale: f32,
    inline_context_root_node_id: NodeId,
    profile: Option<&crate::profile::Profile>,
) {
    // Rebuilding replaces all shaped runs and boxes. Never restore a
    // previous plain paragraph over newly constructed inline content.
    text_layout.first_line_style = None;
    // Get the inline context's root node's text styles
    let root_node = &nodes[inline_context_root_node_id];
    let root_node_style = root_node.primary_styles().or_else(|| {
        root_node
            .parent
            .and_then(|parent_id| nodes[parent_id].primary_styles())
    });

    let parley_style = root_node_style
        .as_ref()
        .map(|s| stylo_to_parley::style(inline_context_root_node_id, s))
        .unwrap_or_else(|| parley::TextStyle {
            white_space_collapse: WhiteSpaceCollapse::Collapse,
            ..Default::default()
        });

    text_layout.central_offset = root_node_style
        .as_ref()
        .and_then(|s| super::baselines::central_offset(font_ctx, s));
    let baselines = root_node_style
        .as_ref()
        .map(|s| super::baselines::collect(nodes, inline_context_root_node_id, s, font_ctx, scale))
        .unwrap_or_default();

    // Create a parley tree builder
    let mut builder = layout_ctx.tree_builder(font_ctx, scale, true, &parley_style);
    if let Some(style) = root_node_style.as_deref() {
        builder.set_base_direction(stylo_to_parley::base_direction(
            stylo_to_parley::used_direction(style),
            style.clone_unicode_bidi(),
        ));
    }

    let text_transform = root_node_style
        .as_deref()
        .map(|s| CaseTransform::from_style(s))
        .unwrap_or(CaseTransform::NONE);

    // Render position-inside list items
    if let Some(ListItemLayout {
        marker,
        position: ListItemLayoutPosition::Inside,
    }) = root_node
        .element_data()
        .and_then(|el| el.list_item_data.as_deref())
    {
        match marker {
            // Bullet glyphs live in the bundled bullet font. The position-outside
            // path already asks for it; without the same span here a marker like
            // disclosure-closed (U+25B8) falls back to the element's own font and
            // renders as a missing glyph.
            Marker::Char(char) => {
                let mut marker_style = parley_style.clone();
                marker_style.font_family = BULLET_FONT_FAMILY.into();
                builder.push_style_span(marker_style);
                builder.push_text(&format!("{char} "));
                builder.pop_style_span();
            }
            Marker::String(str) => builder.push_text(str),
        }
    };
    // The marker is a separate box, so words in the content don't continue from it.
    text_layout.bidi_controls.clear();
    // ::marker has its own box. Start searching for ::first-letter only
    // once the generated marker has been appended to the paragraph.
    text_layout.first_letter_style = root_node
        .try_stylo_element_data()
        .and_then(|s| s.get())
        .and_then(|data| {
            data.styles
                .pseudos
                .get(&style::selector_parser::PseudoElement::FirstLetter)
                // A pseudo without its own foreground must preserve the
                // originating inline's color (including display:contents).
                .filter(|letter| {
                    root_node_style.as_ref().is_some_and(|root| {
                        let text = letter.get_inherited_text();
                        let parent = root.get_inherited_text();
                        text.color != parent.color
                            || text._webkit_text_fill_color != parent._webkit_text_fill_color
                    })
                })
                .cloned()
        });
    let controls = &mut Controls {
        first_letter: text_layout.first_letter_style.is_some(),
        positions: &mut text_layout.bidi_controls,
        baselines,
        plaintext: root_node_style
            .as_ref()
            .is_some_and(|s| s.clone_unicode_bidi() == UnicodeBidi::Plaintext),
    };
    let mut text_transformer = TextTransformer::default();
    text_transformer.word_break(&builder);

    if let Some(before_id) = root_node.before() {
        build_inline_layout_recursive(
            &mut builder,
            controls,
            &mut text_transformer,
            nodes,
            before_id,
            &text_transform,
        );
    }
    for child_id in root_node.children.iter().copied() {
        build_inline_layout_recursive(
            &mut builder,
            controls,
            &mut text_transformer,
            nodes,
            child_id,
            &text_transform,
        );
    }
    if let Some(after_id) = root_node.after() {
        build_inline_layout_recursive(
            &mut builder,
            controls,
            &mut text_transformer,
            nodes,
            after_id,
            &text_transform,
        );
    }

    let mut span = profile.map(|profile| profile.span(crate::profile::Phase::TextShape));
    text_layout.text = builder.build_into(&mut text_layout.layout);
    if controls.plaintext {
        text_layout.resolve_paragraphs();
    } else {
        text_layout.paragraphs.clear();
    }
    let controls = &text_layout.bidi_controls;
    if !controls.is_empty() {
        let mut generated = controls.iter().peekable();
        let mut cursor = 0;
        text_layout.text.retain(|ch| {
            let keep = generated.next_if(|&&(_, index)| index == cursor).is_none();
            cursor += ch.len_utf8();
            keep
        });
    }
    if let Some(span) = &mut span {
        span.set_work(text_layout.text.len() as u64);
    }
    drop(span);
    return;

    fn build_inline_layout_recursive(
        builder: &mut TreeBuilder<TextBrush>,
        controls: &mut Controls<'_>,
        text_transformer: &mut TextTransformer,
        nodes: &crate::NodeTree,
        node_id: NodeId,
        parent_text_transform: &CaseTransform,
    ) {
        let node = &nodes[node_id];

        if node.flags.is_top_layer() {
            return;
        }

        let style = node.primary_styles();
        let style = style.as_ref();

        let text_transform = style
            .map(|s| CaseTransform::from_style(s))
            .unwrap_or(CaseTransform::NONE);

        match &node.data {
            NodeData::Element(element_data) | NodeData::AnonymousBlock(element_data) => {
                // if the input type is hidden, hide it
                if *element_data.name.local == *"input" {
                    if let Some("hidden") = element_data.attr(local_name!("type")) {
                        return;
                    }
                }

                let display = node.construction_display().unwrap_or(Display::inline());
                let position = style
                    .map(|s| s.clone_position())
                    .unwrap_or(PositionProperty::Static);
                let float = style.map(|s| s.clone_float()).unwrap_or(Float::None);
                let box_kind = if position.is_absolutely_positioned() {
                    InlineBoxKind::OutOfFlow
                } else if float.is_floating() {
                    InlineBoxKind::CustomOutOfFlow
                } else {
                    InlineBoxKind::InFlow
                };

                // Parley takes the wrap mode at an atomic inline from the
                // preceding text. At the start of a line it otherwise defaults
                // to wrapping, even in a pre or nowrap container. Give that
                // boundary the parent's style without adding DOM text.
                let prepare_box =
                    |builder: &mut TreeBuilder<TextBrush>,
                     controls: &mut Controls<'_>,
                     transformer: &mut TextTransformer| {
                        if box_kind != InlineBoxKind::InFlow {
                            return;
                        }
                        controls.first_letter = false;
                        transformer.word_break(builder);
                        if (builder.text().is_empty() || builder.text().ends_with('\n'))
                            && node
                                .parent
                                .and_then(|id| nodes[id].primary_styles())
                                .is_some_and(|s| {
                                    matches!(
                                        stylo_to_parley::text_wrap_mode(s.clone_text_wrap_mode()),
                                        parley::style::TextWrapMode::NoWrap
                                    )
                                })
                        {
                            push_controls(builder, controls, "\u{2060}");
                        }
                    };

                match (display.outside(), display.inside()) {
                    (DisplayOutside::None, DisplayInside::None) => {
                        // node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
                    }
                    (DisplayOutside::None, DisplayInside::Contents) => {
                        let whitespace = style.map(|s| {
                            [
                                parley::StyleProperty::WhiteSpaceCollapse(
                                    stylo_to_parley::white_space_collapse(
                                        s.clone_white_space_collapse(),
                                    ),
                                ),
                                parley::StyleProperty::TextWrapMode(
                                    stylo_to_parley::text_wrap_mode(s.clone_text_wrap_mode()),
                                ),
                            ]
                        });
                        builder.push_style_modification_span(
                            whitespace
                                .as_ref()
                                .map_or(&[][..], |styles| styles.as_slice()),
                        );
                        if let Some(before_id) = node.before() {
                            build_inline_layout_recursive(
                                builder,
                                controls,
                                text_transformer,
                                nodes,
                                before_id,
                                &text_transform,
                            );
                        }
                        for child_id in node.children.iter().copied() {
                            // node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC |
                            // CONSTRUCT_BOX);
                            build_inline_layout_recursive(
                                builder,
                                controls,
                                text_transformer,
                                nodes,
                                child_id,
                                &text_transform,
                            );
                        }
                        if let Some(after_id) = node.after() {
                            build_inline_layout_recursive(
                                builder,
                                controls,
                                text_transformer,
                                nodes,
                                after_id,
                                &text_transform,
                            );
                        }
                        builder.pop_style_span();
                    }
                    (DisplayOutside::Inline, DisplayInside::Flow) => {
                        let tag_name = &element_data.name.local;

                        if is_inline_box_element(tag_name) {
                            prepare_box(builder, controls, text_transformer);
                            builder.push_inline_box(InlineBox {
                                id: node_id.as_u64(),
                                kind: box_kind,
                                // Overridden by push_inline_box method
                                index: 0,
                                // Width and height are set during layout
                                width: 0.0,
                                height: 0.0,
                                baseline: None,
                                vertical_align: controls
                                    .baselines
                                    .get(&node_id)
                                    .copied()
                                    .unwrap_or_else(|| {
                                        style
                                            .map(|s| stylo_to_parley::vertical_align(s))
                                            .unwrap_or_default()
                                    }),
                            });
                        } else if *tag_name == local_name!("br") {
                            controls.first_letter = false;
                            // node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC |
                            // CONSTRUCT_BOX); TODO: update span id for br spans
                            // A forced break has no ink. Its fallback font must not
                            // enlarge a line that already has a text strut.
                            let collapse = parley::StyleProperty::WhiteSpaceCollapse(
                                WhiteSpaceCollapse::Preserve,
                            );
                            if builder.text().is_empty()
                                || builder.text().ends_with('\n')
                                || node
                                    .parent
                                    .filter(|&id| nodes[id].is_non_atomic_inline())
                                    .and_then(|id| nodes[id].primary_styles())
                                    .is_some_and(|s| {
                                        stylo_to_parley::vertical_align(&s)
                                            != parley::VerticalAlign::default()
                                    })
                            {
                                builder.push_style_modification_span(&[collapse]);
                            } else {
                                builder.push_style_modification_span(&[
                                    collapse,
                                    parley::StyleProperty::FontSize(0.),
                                    parley::StyleProperty::LineHeight(
                                        parley::LineHeight::Absolute(0.),
                                    ),
                                ]);
                            }
                            builder.push_text("\n");
                            builder.pop_style_span();
                            text_transformer.word_break(builder);
                        } else {
                            // node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC |
                            // CONSTRUCT_BOX);
                            let (open, close) = style
                                .map(|s| {
                                    bidi_pair(
                                        s.clone_unicode_bidi(),
                                        stylo_to_parley::used_direction(s),
                                    )
                                })
                                .unwrap_or_default();
                            let mut style = style
                                .map(|s| stylo_to_parley::style(node.id, s))
                                .unwrap_or_else(|| parley::TextStyle {
                                    white_space_collapse: WhiteSpaceCollapse::Collapse,
                                    ..Default::default()
                                });

                            if let Some(align) = controls.baselines.get(&node_id) {
                                style.vertical_align = *align;
                            }
                            builder.push_style_span(style);
                            push_controls(builder, controls, open);

                            if let Some(before_id) = node.before() {
                                build_inline_layout_recursive(
                                    builder,
                                    controls,
                                    text_transformer,
                                    nodes,
                                    before_id,
                                    &text_transform,
                                );
                            }

                            for child_id in node.children.iter().copied() {
                                build_inline_layout_recursive(
                                    builder,
                                    controls,
                                    text_transformer,
                                    nodes,
                                    child_id,
                                    &text_transform,
                                );
                            }
                            if let Some(after_id) = node.after() {
                                build_inline_layout_recursive(
                                    builder,
                                    controls,
                                    text_transformer,
                                    nodes,
                                    after_id,
                                    &text_transform,
                                );
                            }

                            push_controls(builder, controls, close);
                            builder.pop_style_span();
                        }
                    }
                    // Inline box
                    (..) => {
                        prepare_box(builder, controls, text_transformer);
                        builder.push_inline_box(InlineBox {
                            id: node_id.as_u64(),
                            kind: box_kind,
                            // Overridden by push_inline_box method
                            index: 0,
                            // Width and height are set during layout
                            width: 0.0,
                            height: 0.0,
                            baseline: None,
                            vertical_align: controls
                                .baselines
                                .get(&node_id)
                                .copied()
                                .unwrap_or_else(|| {
                                    style
                                        .map(|s| stylo_to_parley::vertical_align(s))
                                        .unwrap_or_default()
                                }),
                        });
                    }
                };
            }
            NodeData::Text(data) => {
                // node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
                // dbg!(&data.content);

                let text =
                    text_transformer.transform(&data.content, parent_text_transform, builder);
                if !controls.plaintext {
                    if controls.first_letter {
                        let collapse = node
                            .parent
                            .and_then(|id| nodes[id].primary_styles())
                            .map(|s| {
                                stylo_to_parley::white_space_collapse(
                                    s.clone_white_space_collapse(),
                                )
                            })
                            .unwrap_or(WhiteSpaceCollapse::Collapse);
                        let first = text.trim_start_matches([' ', '\t', '\n', '\r']);
                        let prefix = &text[..text.len() - first.len()];
                        if collapse != WhiteSpaceCollapse::Collapse && prefix.contains(['\n', '\r'])
                        {
                            controls.first_letter = false;
                        } else if !first.is_empty() {
                            controls.first_letter = false;
                            if let Some(range) = first_letter_range(first) {
                                // Mark only the paint run. Keep the enclosing inline's
                                // font, bidi controls and baseline during shaping.
                                let mut brush = TextBrush::from_id(node.parent.unwrap_or(node.id));
                                brush.first_letter = true;
                                builder.push_text(prefix);
                                builder.push_style_modification_span(&[
                                    parley::StyleProperty::Brush(brush),
                                ]);
                                builder.push_text(&first[range.clone()]);
                                builder.pop_style_span();
                                builder.push_text(&first[range.end..]);
                                return;
                            }
                        }
                    }
                    builder.push_text(text);
                    return;
                }
                // Parley has one base level per layout. Start a fresh first-strong
                // isolate after forced breaks. A paragraph separator terminates
                // the isolate. Keep generated controls out of DOM offsets.
                let mode = node
                    .parent
                    .and_then(|id| nodes[id].primary_styles())
                    .map(|s| {
                        stylo_to_parley::white_space_collapse(
                            s.get_inherited_text().white_space_collapse,
                        )
                    })
                    .unwrap_or(WhiteSpaceCollapse::Collapse);
                let preserve = !matches!(mode, WhiteSpaceCollapse::Collapse);
                for part in text.split_inclusive(|ch| preserve && ch == '\n') {
                    let mut part = part;
                    if builder.text().ends_with('\n') {
                        if matches!(
                            mode,
                            WhiteSpaceCollapse::Collapse | WhiteSpaceCollapse::PreserveBreaks
                        ) {
                            part = part.trim_start_matches(|ch| {
                                matches!(ch, ' ' | '\t') || (!preserve && matches!(ch, '\n' | '\r'))
                            });
                        }
                        if !part.is_empty() && !part.starts_with('\n') {
                            push_controls(builder, controls, "\u{2068}");
                        }
                    }
                    builder.push_text(part);
                }
            }
            NodeData::Comment { .. }
            | NodeData::Doctype { .. }
            | NodeData::ProcessingInstruction { .. } => {
                // node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
            }
            NodeData::Document(_) => unreachable!(),
        }
    }
}

// CSS Pseudo 4 includes adjacent punctuation and the entire first grapheme.
fn first_letter_range(text: &str) -> Option<std::ops::Range<usize>> {
    use icu_properties::CodePointMapData;
    use icu_properties::props::GeneralCategory as G;
    let start = 0;
    let cats = CodePointMapData::<G>::new();
    let mut found = false;
    let mut end = start;
    let mut indices = icu_segmenter::GraphemeClusterSegmenter::new().segment_str(&text[start..]);
    indices.next();
    for offset in indices {
        let c = text[end..].chars().next()?;
        let punctuation = matches!(
            cats.get(c),
            G::OpenPunctuation
                | G::ClosePunctuation
                | G::InitialPunctuation
                | G::FinalPunctuation
                | G::OtherPunctuation
        );
        if c.is_whitespace() || found && !punctuation {
            break;
        }
        found |= !punctuation;
        end = start + offset;
    }
    (end > start).then_some(start..end)
}
