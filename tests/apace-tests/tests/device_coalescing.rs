//! Device changes (viewport resizes, zoom, color-scheme, media-type) are
//! coalesced: they accumulate on the document and are applied to the stylist
//! as a single device rebuild at the start of the next resolve.

use std::sync::Arc;

use apace_dom::DocumentConfig;
use apace_html::{HtmlDocument, HtmlProvider};
use apace_traits::shell::{ColorScheme, Viewport};

const HTML: &str = r#"<!DOCTYPE html>
<html><head><style>
    body { margin: 0; }
    #static { width: 100px; height: 20px; }
    #vw { width: 50vw; height: 10vh; }
    #mq { width: 10px; }
    @media (min-width: 850px) {
        #mq { width: 30px; }
    }
</style></head>
<body><div id="static"></div><div id="vw"></div><div id="mq"></div></body></html>
"#;

fn make_doc(width: u32, height: u32) -> HtmlDocument {
    HtmlDocument::from_html(
        HTML,
        DocumentConfig {
            viewport: Some(Viewport::new(width, height, 1.0, ColorScheme::Light)),
            html_parser_provider: Some(Arc::new(HtmlProvider) as _),
            ..Default::default()
        },
    )
}

fn used_width(doc: &HtmlDocument, selector: &str) -> f32 {
    let id = doc.query_selector(selector).unwrap().unwrap();
    doc.get_node(id).unwrap().final_layout().size.width
}

fn style_ptr(doc: &HtmlDocument, selector: &str) -> *const () {
    let id = doc.query_selector(selector).unwrap().unwrap();
    let node = doc.get_node(id).unwrap();
    let styles = node.primary_styles().unwrap();
    std::ptr::from_ref(&**styles).cast()
}

#[test]
fn multiple_resizes_between_resolves_apply_latest_size() {
    let mut doc = make_doc(800, 600);
    doc.resolve(0.0);

    // Several resizes before the next resolve: only the latest matters.
    doc.viewport_mut().window_size = (900, 600);
    doc.viewport_mut().window_size = (1000, 700);
    doc.viewport_mut().window_size = (700, 500);
    doc.resolve(0.0);

    assert_eq!(used_width(&doc, "#vw"), 350.0);
    // 700px is below the 850px breakpoint, so #mq must have its narrow width
    // even though intermediate sizes crossed the breakpoint.
    assert_eq!(used_width(&doc, "#mq"), 10.0);
}

#[test]
fn resize_and_zoom_coalesce() {
    let mut doc = make_doc(800, 600);
    doc.resolve(0.0);

    {
        let mut viewport = doc.viewport_mut();
        viewport.window_size = (800, 600);
        *viewport.zoom_mut() = 2.0;
    }
    doc.resolve(0.0);

    // CSS viewport is 400x300; 50vw = 200 CSS px.
    assert_eq!(used_width(&doc, "#vw"), 200.0);
    assert_eq!(used_width(&doc, "#mq"), 10.0);
}

#[test]
fn stylist_device_read_flushes_pending_changes() {
    let mut doc = make_doc(800, 600);
    doc.resolve(0.0);

    doc.viewport_mut().window_size = (700, 500);

    // Reading the stylist device before the next resolve must observe the
    // pending viewport change.
    let size = doc.stylist_device().au_viewport_size();
    assert_eq!(size.width.to_f32_px(), 700.0);
    assert_eq!(size.height.to_f32_px(), 500.0);
}

#[test]
fn color_scheme_change_recascades_styles() {
    let mut doc = make_doc(800, 600);
    doc.resolve(0.0);

    let static_style = style_ptr(&doc, "#static");

    doc.viewport_mut().color_scheme = ColorScheme::Dark;
    doc.resolve(0.0);

    // Color-scheme-dependent values (light-dark(), system colors) resolve at
    // cascade time without necessarily flipping a media query, so a
    // color-scheme change must recascade even viewport-independent elements.
    assert_ne!(style_ptr(&doc, "#static"), static_style);
    // Layout is unaffected.
    assert_eq!(used_width(&doc, "#static"), 100.0);
}

#[test]
fn fractional_scale_keeps_borders_and_shared_edges_on_device_pixels() {
    let mut doc = HtmlDocument::from_html(
        r#"<!doctype html><style>
          body { margin: 0; display: flex; padding: 0.35px }
          div { box-sizing: border-box; width: 40.3px; height: 23.5px;
                border: 1px solid; border-radius: 6px }
        </style><div id="a"></div><div id="b"></div>"#,
        DocumentConfig {
            viewport: Some(Viewport::new(800, 600, 1.0, ColorScheme::Light)),
            html_parser_provider: Some(Arc::new(HtmlProvider) as _),
            ..Default::default()
        },
    );
    doc.resolve(0.0);
    for (dpi, zoom) in [(1.5, 1.0), (1.0, 1.25), (2.625, 1.0), (1.0, 1.0)] {
        doc.viewport_mut().set_hidpi_scale(dpi);
        doc.zoom_to(zoom);
        doc.resolve(0.0);
        let scale = dpi * zoom;
        let layout = |selector| {
            *doc.get_node(doc.query_selector(selector).unwrap().unwrap())
                .unwrap()
                .final_layout()
        };
        let a = layout("#a");
        let b = layout("#b");
        for edge in [
            a.border.left,
            a.border.right,
            a.border.top,
            a.border.bottom,
            b.border.left,
        ] {
            assert!(
                (edge * scale - scale.floor()).abs() < 0.001,
                "{scale}: {edge}"
            );
        }
        assert!((a.location.x + a.size.width - b.location.x).abs() < 0.001);
        assert!((b.location.x * scale - (b.location.x * scale).round()).abs() < 0.001);
    }
}

#[test]
fn empty_boxes_fit_their_borders_at_fractional_scale() {
    let mut doc = HtmlDocument::from_html(
        r#"<!doctype html><style>
          body { margin: 0; padding: 1.43333px }
          div { width: 0; height: 0; border: 1px solid }
        </style><div id="empty"></div>"#,
        DocumentConfig {
            viewport: Some(Viewport::new(800, 600, 1.75, ColorScheme::Light)),
            ..Default::default()
        },
    );
    doc.resolve(0.0);
    let node = doc
        .get_node(doc.get_element_by_id("empty").unwrap())
        .unwrap();
    let layout = node.final_layout();
    // At this offset the two app-unit widths span only one pixel when
    // rounding the outside edges, but each border needs a full pixel.
    assert_eq!(layout.content_box_width(), 0.0);
    assert_eq!(layout.content_box_height(), 0.0);
    assert!((layout.size.width * 1.75 - 2.0).abs() < 0.001);
    assert!((layout.size.height * 1.75 - 2.0).abs() < 0.001);
}

#[test]
fn animated_borders_stay_visible_at_fractional_scale() {
    use anyrender::render_to_buffer;
    use anyrender_vello_cpu::VelloCpuImageRenderer;

    // Position the empty boxes where the 175% app-unit residue costs a
    // pixel. Drive both CSS animation paths with the document clock.
    let html = r#"<!doctype html><style>
        body { margin:0; background:white }
        div { position:absolute; top:1.43333px; left:0; width:32px; height:0;
              border:0 solid red }
        @keyframes grow { from { border-width:0 } to { border-width:4px } }
        #keyframes { animation:grow 1s linear 2 alternate both }
        #transition { left:60px; transition:border-width 1s linear }
        #transition.active { border-width:4px }
    </style><div id="keyframes"></div><div id="transition"></div>"#;
    for (scale, widths) in [
        (1.0, [0, 1, 1, 2, 3, 4]),
        (1.5, [0, 1, 1, 3, 4, 6]),
        (1.75, [0, 1, 1, 3, 5, 7]),
    ] {
        let mut doc = HtmlDocument::from_html(
            html,
            DocumentConfig {
                viewport: Some(Viewport::new(200, 32, scale, ColorScheme::Light)),
                ..Default::default()
            },
        );
        doc.resolve(0.0);
        let keyframes = doc.get_element_by_id("keyframes").unwrap();
        let transition = doc.get_element_by_id("transition").unwrap();
        doc.mutate()
            .set_attribute(transition, apace_dom::qual_name!("class"), "active");

        // At 5% the nominal CSS width is only 0.2px. The cascade snaps
        // it before layout. Both paths must also reach zero on reversal.
        let samples = [0.0, 0.05, 0.25, 0.5, 0.75, 1.0].into_iter().zip(widths);
        for (time, width) in samples.chain([(1.95, 1), (2.0, 0)]) {
            doc.resolve(time);
            let pixels = render_to_buffer::<VelloCpuImageRenderer, _>(
                |scene| apace_paint::paint_scene(scene, &mut doc, scale.into(), 200, 32, 0, 0),
                200,
                32,
            );
            for id in [keyframes, transition] {
                let node = doc.get_node(id).unwrap();
                let layout = node.final_layout();
                let x = ((layout.location.x + 16.) * scale) as usize;
                let red_rows = (0..32)
                    .filter(|y| {
                        let i = (y * 200 + x) * 4;
                        pixels[i..i + 3] == [255, 0, 0]
                    })
                    .count();
                for side in [layout.border.top, layout.border.bottom] {
                    assert!(
                        (side * scale - width as f32).abs() < 0.001,
                        "{id:?} at {scale}x, t={time}"
                    );
                }
                assert_eq!(layout.content_box_height(), 0.0);
                assert_eq!(red_rows, 2 * width, "{id:?} at {scale}x, t={time}");
            }
            if time == 1.0 {
                doc.mutate()
                    .set_attribute(transition, apace_dom::qual_name!("class"), "");
                doc.resolve(time);
            }
        }
    }
}
