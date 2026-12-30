//! Drag text selection must work over bare text that gets wrapped in an
//! anonymous block during box-tree construction.
//!
//! Mirrors the `mutations` example: `<body>Outer<div>Inner</div></body>`.
//! The bare "Outer" text next to a block sibling is wrapped in an anonymous
//! block, so text hits report the anonymous block as the hit node while the
//! pointer event's target is the canonicalized DOM node (the body). The
//! selection drag path must not require these to be the same node.

use std::sync::Arc;

use apace_dom::{Document, DocumentConfig, NodeId};
use apace_html::{HtmlDocument, HtmlProvider};
use apace_traits::events::{
    ApacePointerEvent, ApacePointerId, MouseEventButton, MouseEventButtons, Point, PointerCoords,
    PointerDetails, UiEvent,
};
use apace_traits::shell::{ColorScheme, Viewport};

const HTML: &str = r#"<!DOCTYPE html>
<html><head><style> body { margin: 0; } </style></head>
<body>Outer<div id="inner">Inner</div></body></html>
"#;

/// A point inside the "Outer" text (near its start).
const OUTER_POS: (f32, f32) = (2.0, 8.0);

fn make_doc() -> HtmlDocument {
    let mut doc = HtmlDocument::from_html(
        HTML,
        DocumentConfig {
            viewport: Some(Viewport::new(400, 300, 1.0, ColorScheme::Light)),
            html_parser_provider: Some(Arc::new(HtmlProvider) as _),
            ..Default::default()
        },
    );
    doc.resolve(0.0);
    doc
}

fn pointer_event(x: f32, y: f32, buttons: MouseEventButtons) -> ApacePointerEvent {
    ApacePointerEvent {
        id: ApacePointerId::Mouse,
        is_primary: true,
        coords: PointerCoords {
            page_x: x,
            page_y: y,
            screen_x: x,
            screen_y: y,
            client_x: x,
            client_y: y,
        },
        button: MouseEventButton::Main,
        buttons,
        mods: Default::default(),
        details: PointerDetails::default(),
        element: Point::default(),
        active_pointers: Default::default(),
    }
}

/// Verify that OUTER_POS hits text inside an anonymous block. Returns false
/// (skip the test) if no usable font is available, in which case text
/// measures 0x0 and text hits are impossible.
fn hit_is_text_in_anonymous_block(doc: &HtmlDocument) -> bool {
    let Some(hit) = doc.hit(OUTER_POS.0, OUTER_POS.1) else {
        return false;
    };
    if !hit.is_text {
        return false;
    }
    assert!(
        doc.get_node(hit.node_id).unwrap().is_anonymous(),
        "expected the text hit to be inside an anonymous block"
    );
    true
}

/// Press at `from` and drag to `to` with the main button held.
fn drag(doc: &mut HtmlDocument, from: (f32, f32), to: (f32, f32)) {
    let held = MouseEventButtons::from(MouseEventButton::Main);
    doc.handle_ui_event(UiEvent::PointerDown(pointer_event(from.0, from.1, held)));
    doc.handle_ui_event(UiEvent::PointerMove(pointer_event(to.0, to.1, held)));
    doc.handle_ui_event(UiEvent::PointerUp(pointer_event(
        to.0,
        to.1,
        MouseEventButtons::None,
    )));
}

fn node_center(doc: &HtmlDocument, node_id: NodeId) -> (f32, f32) {
    let rect = doc.get_client_bounding_rect(node_id).unwrap();
    (
        (rect.x + rect.width / 2.0) as f32,
        (rect.y + rect.height / 2.0) as f32,
    )
}

/// Regression test: dragging across "Outer" (wrapped in an anonymous block)
/// must extend the selection, even though the pointer event's canonical
/// target (the body) differs from the precise hit node (the anonymous block).
#[test]
fn drag_selection_within_anonymous_block_wrapped_text() {
    let mut doc = make_doc();
    if !hit_is_text_in_anonymous_block(&doc) {
        eprintln!("skipping: no usable font (text measures 0x0)");
        return;
    }

    drag(&mut doc, OUTER_POS, (35.0, OUTER_POS.1));

    assert!(
        doc.has_text_selection(),
        "expected an active text selection"
    );
    let selected = doc.get_selected_text().expect("expected selected text");
    assert!(
        !selected.is_empty() && "Outer".contains(&selected),
        "expected a non-empty part of \"Outer\" to be selected, got {selected:?}"
    );
}

/// Dragging from the anonymous-block-wrapped "Outer" into the "Inner" div
/// must produce a selection spanning both inline roots.
#[test]
fn drag_selection_extends_from_anonymous_block_into_sibling_block() {
    let mut doc = make_doc();
    if !hit_is_text_in_anonymous_block(&doc) {
        eprintln!("skipping: no usable font (text measures 0x0)");
        return;
    }

    let inner_id = doc.query_selector("#inner").unwrap().expect("#inner");
    let inner_center = node_center(&doc, inner_id);
    drag(&mut doc, OUTER_POS, inner_center);

    assert!(
        doc.has_text_selection(),
        "expected an active text selection"
    );
    let selected = doc.get_selected_text().expect("expected selected text");
    let (outer_part, inner_part) = selected
        .split_once(' ')
        .expect("expected selection to span both inline roots");
    assert!(
        !outer_part.is_empty() && "Outer".ends_with(outer_part),
        "expected the first part to be a suffix of \"Outer\", got {outer_part:?}"
    );
    assert!(
        !inner_part.is_empty() && "Inner".starts_with(inner_part),
        "expected the second part to be a prefix of \"Inner\", got {inner_part:?}"
    );
}

fn overflow_doc(css: &str, content: &str) -> HtmlDocument {
    let mut doc = HtmlDocument::from_html(
        &format!(
            r#"<!doctype html><style>
            body {{ margin:0 }}
            main {{ font:20px/32px monospace; width:8.5ch; overflow:hidden;
                    white-space:pre; text-overflow:'!!'; {css} }}
        </style><main id="box">{content}</main>"#
        ),
        DocumentConfig {
            viewport: Some(Viewport::new(600, 300, 1.5, ColorScheme::Light)),
            html_parser_provider: Some(Arc::new(HtmlProvider) as _),
            ..Default::default()
        },
    );
    doc.resolve(0.);
    doc
}

#[test]
fn marker_drag_selects_source_but_click_still_targets_the_underlying_link() {
    let mut doc = overflow_doc("", "012345<a id='link'>6789abcdef</a><div>next</div>");
    let owner = doc.get_element_by_id("box").unwrap();
    let link = doc.get_element_by_id("link").unwrap();
    let ch = doc.get_node(owner).unwrap().final_layout().size.width / 8.5;
    let near = (6.25 * ch, 15.);
    let far = (7.75 * ch, 15.);
    assert_eq!(doc.element_from_point(far.0, far.1), Some(link));
    assert_ne!(doc.element_from_point(10. * ch, 15.), Some(link));
    for (a, b) in [(near, far), (far, near)] {
        drag(&mut doc, a, b);
        assert_eq!(doc.get_selected_text().as_deref(), Some("6789abcdef"));
    }
    doc.get_node_mut(owner).unwrap().scroll_offset_mut().x = (2.0 * ch).into();
    drag(&mut doc, near, far);
    assert_eq!(doc.get_selected_text().as_deref(), Some("89abcdef"));
}

#[test]
fn rtl_marker_hit_uses_visual_edges_and_utf8_offsets() {
    let mut doc = overflow_doc(
        "direction:rtl;text-overflow:ellipsis;",
        "אבגדהוזחטיכלמנסעפצקרשת",
    );
    let id = doc.get_element_by_id("box").unwrap();
    let layout = doc
        .get_node(id)
        .unwrap()
        .element_data()
        .unwrap()
        .inline_layout_data
        .as_ref()
        .unwrap();
    let cut = layout
        .overflow_view(doc.tree())
        .unwrap()
        .cut(&layout.layout.get(0).unwrap())
        .unwrap();
    let x = cut.marker_bounds();
    let left = (x.start + 1.) / 1.5;
    let right = (x.end - 1.) / 1.5;
    let text = layout.text.clone();
    assert_eq!(doc.find_text_position(left, 15.), Some((id, text.len())));
    let (node, start) = doc.find_text_position(right, 15.).unwrap();
    assert_eq!(node, id);
    assert!(start > 0 && start < text.len() && text.is_char_boundary(start));
    drag(&mut doc, (left, 15.), (right, 15.));
    assert_eq!(doc.get_selected_text().as_deref(), Some(&text[start..]));
}

#[test]
fn marker_selection_excludes_line_break_and_respects_editing_focus() {
    let mut doc = overflow_doc(
        "height:128px;align-content:center;",
        "0123456789abcdef\nshort",
    );
    let id = doc.get_element_by_id("box").unwrap();
    let ch = doc.get_node(id).unwrap().final_layout().size.width / 8.5;
    assert_eq!(doc.find_text_position(7.75 * ch, 48.), Some((id, 16)));
    assert_eq!(doc.find_text_position(1.1 * ch, 80.), Some((id, 18)));
    doc.mutate()
        .set_attribute(id, apace_dom::qual_name!("contenteditable"), "true");
    assert!(doc.set_focus_to(id));
    doc.resolve(0.);
    assert_eq!(doc.find_text_position(7.75 * ch, 48.), Some((id, 8)));
    doc.clear_focus();
    doc.resolve(0.);
    assert_eq!(doc.find_text_position(7.75 * ch, 48.), Some((id, 16)));
}

#[test]
fn selection_on_a_hoisted_box_uses_the_outer_line() {
    let doc = overflow_doc(
        "",
        "012345<span id='atom' style='display:inline-block;position:relative;z-index:1;width:6ch;height:30px'>abc</span>6789abcdef",
    );
    let id = doc.get_element_by_id("box").unwrap();
    let ch = doc.get_node(id).unwrap().final_layout().size.width / 8.5;
    let atom = doc.get_element_by_id("atom").unwrap();
    assert_eq!(doc.element_from_point(ch * 7.75, 15.), Some(atom));
    assert_eq!(doc.find_text_position(ch * 6.25, 15.), Some((id, 6)));
    assert_eq!(doc.find_text_position(ch * 7.75, 15.), Some((id, 16)));
}

#[test]
fn highlight_covers_the_marker_only_when_its_whole_source_is_selected() {
    use anyrender::render_to_buffer;
    use anyrender_vello_cpu::VelloCpuImageRenderer;
    let mut doc = overflow_doc("color:transparent;background:white", "0123456789abcdef");
    let id = doc.get_element_by_id("box").unwrap();
    let ch = doc.get_node(id).unwrap().final_layout().size.width * 1.5 / 8.5;
    let mut render = |start, end| {
        doc.set_text_selection(id, start, id, end);
        let pixels = render_to_buffer::<VelloCpuImageRenderer, _>(
            |scene| apace_paint::paint_scene(scene, &mut doc, 1.5, 600, 300, 0, 0),
            600,
            300,
        );
        let sample = |x: f32| {
            let i = (20 * 600 + (x * ch) as usize) * 4;
            [pixels[i], pixels[i + 1], pixels[i + 2]]
        };
        [sample(5.5), sample(6.25), sample(7.75), sample(8.25)]
    };
    let white = [255, 255, 255];
    let blue = [180, 213, 255];
    assert_eq!(render(5, 7), [blue, white, white, white]);
    assert_eq!(render(6, 16), [white, blue, blue, white]);
    assert_eq!(render(16, 0), [blue, blue, blue, white]);
}

#[test]
fn bidi_override_marker_and_visible_hits_use_logical_offsets() {
    let mut doc = overflow_doc(
        "direction:rtl; width:10ch; text-overflow:ellipsis",
        "<bdo dir=rtl>ABCDEF</bdo> 123456",
    );
    let id = doc.get_element_by_id("box").unwrap();
    let layout = doc
        .get_node(id)
        .unwrap()
        .element_data()
        .unwrap()
        .inline_layout_data
        .as_ref()
        .unwrap();
    assert_eq!(layout.text, "ABCDEF 123456");
    let line = layout.layout.get(0).unwrap();
    let cut = layout
        .overflow_view(doc.tree())
        .unwrap()
        .cut(&line)
        .unwrap();
    let marker = cut.marker_bounds();
    let scale = layout.layout.scale();
    let left = (marker.start + 1.0) / scale;
    let right = (marker.end - 1.0) / scale;
    // The left-hand marker replaces the beginning of the LTR number.
    assert_eq!(doc.find_text_position(left, 15.), Some((id, 7)));
    let (root, end) = doc.find_text_position(right, 15.).unwrap();
    assert_eq!(root, id);
    assert!((8..13).contains(&end));
    let width = doc.get_node(id).unwrap().final_layout().size.width;
    assert_eq!(doc.find_text_position(width - 1., 15.), Some((id, 0)));
    drag(&mut doc, (left, 15.), (right, 15.));
    assert_eq!(doc.get_selected_text().unwrap(), &"ABCDEF 123456"[7..end]);
    doc.set_text_selection(id, 0, id, 13);
    assert_eq!(doc.get_selected_text().as_deref(), Some("ABCDEF 123456"));
}

#[test]
fn positioned_text_over_the_marker_keeps_its_own_selection() {
    for overlay in [
        "<span id='label' style='position:absolute;left:6ch;top:0'>XY</span>",
        "<span style='position:fixed;left:6ch;top:0;z-index:1'><span id='label' style='display:block'>XY</span></span>",
    ] {
        let mut doc = overflow_doc("position:relative", &format!("0123456789abcdef{overlay}"));
        let id = doc.get_element_by_id("label").unwrap();
        let ch = doc.get_node(id).unwrap().final_layout().size.width / 2.;
        let near = (6.25 * ch, 15.);
        let far = (7.75 * ch, 15.);
        assert_eq!(doc.element_from_point(near.0, near.1), Some(id));
        assert_eq!(doc.find_text_position(near.0, near.1), Some((id, 0)));
        assert_eq!(doc.find_text_position(far.0, far.1), Some((id, 2)));
        drag(&mut doc, near, far);
        assert_eq!(doc.get_selected_text().as_deref(), Some("XY"));
    }
}

#[test]
fn marker_over_an_inline_box_uses_the_outer_logical_offsets() {
    let mut doc = overflow_doc(
        "",
        "<bdo dir='rtl'>ABCDEF</bdo><span id='atom' style='display:inline-block;width:3ch'>XYZ</span>hidden",
    );
    let id = doc.get_element_by_id("box").unwrap();
    let atom = doc.get_element_by_id("atom").unwrap();
    let ch = doc.get_node(id).unwrap().final_layout().size.width / 8.5;
    let near = (6.25 * ch, 15.);
    let far = (7.75 * ch, 15.);
    assert_eq!(doc.element_from_point(far.0, far.1), Some(atom));
    assert_eq!(doc.find_text_position(near.0, near.1), Some((id, 6)));
    assert_eq!(doc.find_text_position(far.0, far.1), Some((id, 12)));
    drag(&mut doc, near, far);
    assert_eq!(doc.get_selected_text().as_deref(), Some("hidden"));
}
