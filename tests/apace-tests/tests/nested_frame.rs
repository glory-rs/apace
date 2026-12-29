use std::sync::Arc;

use anyrender::render_to_buffer;
use anyrender_vello_cpu::VelloCpuImageRenderer;
use apace_dom::{
    BaseDocument, DocumentConfig, EventDriver, NoopEventHandler, PlainDocument, Point,
};
use apace_html::{HtmlDocument, HtmlProvider};
use apace_paint::paint_scene;
use apace_test_harness::pointer_event;
use apace_traits::events::{ApacePointerId, MouseEventButton, MouseEventButtons, UiEvent};
use apace_traits::shell::{ColorScheme, Viewport};

fn document(html: &str) -> BaseDocument {
    HtmlDocument::from_html(
        html,
        DocumentConfig {
            viewport: Some(Viewport::new(300, 300, 1.25, ColorScheme::Light)),
            html_parser_provider: Some(Arc::new(HtmlProvider) as _),
            ..Default::default()
        },
    )
    .into_inner()
}

#[test]
fn nested_frame_pixels_and_click_agree_at_fractional_dpi() {
    let mut outer = document(
        r#"<body style="margin:0;background:white">
        <iframe id="outer" style="position:absolute;left:160px;top:32px;border:0;width:128px;height:128px;transform-origin:0 0;transform:rotate(90deg)"></iframe>"#,
    );
    let mut middle = document(
        r#"<body style="margin:0;background:white">
        <iframe id="inner" style="position:absolute;left:4px;top:20px;box-sizing:content-box;border:4px solid black;padding:4px;width:64px;height:65px;transform-origin:0 0;transform:scale(1.5,0.5)"></iframe>"#,
    );
    let leaf = document(
        r#"<body style="margin:0;height:200px;background:white">
        <div style="position:absolute;left:8px;top:32px;width:16px;height:16px;background:red">
            <input id="hit" type="checkbox" style="margin:0;width:100%;height:100%;opacity:0">
        </div>
        <div style="position:absolute;left:56px;top:32px;width:32px;height:16px;background:blue"></div>"#,
    );
    let a = outer.query_selector("#outer").unwrap().unwrap();
    let b = middle.query_selector("#inner").unwrap().unwrap();
    let hit = leaf.query_selector("#hit").unwrap().unwrap();
    middle.set_sub_document(b, Box::new(PlainDocument(leaf)));
    outer.set_sub_document(a, Box::new(PlainDocument(middle)));
    outer.resolve(0.);
    {
        let mut middle = outer.subdoc_mut(a).unwrap().inner_mut();
        let mut leaf = middle.subdoc_mut(b).unwrap().inner_mut();
        // The content edges at 28 and 93 CSS px snap to 35 and 116 device px.
        assert_eq!(leaf.viewport().window_size, (80, 81));
        assert_eq!(leaf.query_selector("#hit:checked").unwrap(), None);
        leaf.set_viewport_scroll(Point { x: 0., y: 16. });
    }
    let pixels = render_to_buffer::<VelloCpuImageRenderer, _>(
        |scene| paint_scene(scene, &mut outer, 1.25, 300, 300, 0, 0),
        300,
        300,
    );
    // In CSS pixels (x, y) maps to (160 - 24 - (y - 16) / 2, 32 + 16 + 1.5x).
    // Sample the red center and both sides of the inner frame's right edge.
    let pixel = |x: usize, y: usize| {
        let i = (y * 300 + x) * 4;
        &pixels[i..i + 3]
    };
    assert_eq!(pixel(155, 90), [255, 0, 0]);
    assert_eq!(pixel(155, 172), [0, 0, 255]);
    assert_eq!(pixel(155, 184), [255, 255, 255]);
    assert_eq!(pixel(155, 191), [0, 0, 0]);

    let mouse = |buttons| {
        pointer_event(
            ApacePointerId::Mouse,
            124.,
            72.,
            MouseEventButton::Main,
            buttons,
            Default::default(),
        )
    };
    let mut doc = PlainDocument(outer);
    let mut driver = EventDriver::new(&mut doc, NoopEventHandler);
    driver.handle_ui_event(UiEvent::PointerMove(mouse(MouseEventButtons::None)));
    driver.handle_ui_event(UiEvent::PointerDown(mouse(MouseEventButtons::Primary)));
    driver.handle_ui_event(UiEvent::PointerUp(mouse(MouseEventButtons::None)));
    let middle = doc.0.subdoc(a).unwrap().inner();
    let leaf = middle.subdoc(b).unwrap().inner();
    assert_eq!(leaf.get_hover_node_id(), Some(hit));
    assert_eq!(leaf.get_focussed_node_id(), Some(hit));
    assert_eq!(
        leaf.get_node(hit)
            .unwrap()
            .element_data()
            .unwrap()
            .checkbox_input_checked(),
        Some(true)
    );
}
