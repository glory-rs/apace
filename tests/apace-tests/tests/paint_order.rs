//! CSS 2.1 Appendix E: all positioned descendants with z-index: auto share
//! one paint level (step 8) and paint in tree order among themselves.

use std::sync::Arc;

use anyrender::render_to_buffer;
use anyrender_vello_cpu::VelloCpuImageRenderer;
use apace_dom::DocumentConfig;
use apace_html::{HtmlDocument, HtmlProvider};
use apace_paint::paint_scene;
use apace_traits::shell::{ColorScheme, Viewport};

fn center_pixel(html: &str) -> [u8; 3] {
    let mut doc = HtmlDocument::from_html(
        html,
        DocumentConfig {
            viewport: Some(Viewport::new(100, 100, 1.0, ColorScheme::Light)),
            html_parser_provider: Some(Arc::new(HtmlProvider) as _),
            ..Default::default()
        },
    );
    doc.resolve(0.0);
    let buffer = render_to_buffer::<VelloCpuImageRenderer, _>(
        |scene| paint_scene(scene, &mut doc, 1.0, 100, 100, 0, 0),
        100,
        100,
    );
    let idx = (50 * 100 + 50) * 4;
    [buffer[idx], buffer[idx + 1], buffer[idx + 2]]
}

#[test]
fn later_relative_sibling_paints_above_earlier_abspos() {
    let px = center_pixel(
        r#"<html><body style="margin:0">
            <div style="position:relative; width:100px; height:100px;">
                <div style="position:absolute; inset:0; background:#0000ff;"></div>
                <div style="position:relative; width:100px; height:100px; background:#ff0000;"></div>
            </div>
        </body></html>"#,
    );
    assert_eq!(
        px,
        [255, 0, 0],
        "later positioned (z-index auto) sibling must paint above earlier abspos sibling"
    );
}

#[test]
fn abspos_paints_above_earlier_static_sibling() {
    let px = center_pixel(
        r#"<html><body style="margin:0">
            <div style="position:relative; width:100px; height:100px;">
                <div style="width:100px; height:100px; background:#0000ff;"></div>
                <div style="position:absolute; inset:0; background:#ff0000;"></div>
            </div>
        </body></html>"#,
    );
    assert_eq!(px, [255, 0, 0], "abspos must paint above in-flow content");
}

#[test]
fn earlier_abspos_stays_below_static_when_later_in_tree_order_is_static() {
    // In-flow content paints below positioned content even when the
    // positioned element comes first in tree order.
    let px = center_pixel(
        r#"<html><body style="margin:0">
            <div style="position:relative; width:100px; height:100px;">
                <div style="position:absolute; inset:0; background:#ff0000;"></div>
                <div style="width:100px; height:100px; background:#0000ff;"></div>
            </div>
        </body></html>"#,
    );
    assert_eq!(
        px,
        [255, 0, 0],
        "positioned content paints above in-flow content regardless of tree order"
    );
}

#[test]
fn abspos_hoisted_from_inline_block_in_span_paints_in_tree_order() {
    // The abspos is hoisted past its layout parent (an inline-block nested in
    // a span) to the positioned inline root, and must still paint before the
    // later positioned inline-block.
    let px = center_pixel(
        r#"<html><body style="margin:0">
            <div style="position:relative; width:100px; height:100px; font-size:0;"><span><span style="display:inline-block"><div style="position:absolute; left:0; top:0; width:100px; height:100px; background:#ff0000;"></div></span></span><span style="display:inline-block; position:relative; vertical-align:top; width:100px; height:100px; background:#0000ff;"></span></div>
        </body></html>"#,
    );
    assert_eq!(
        px,
        [0, 0, 255],
        "later positioned inline-block must paint above the earlier hoisted abspos"
    );
}

#[test]
fn overflow_hides_atomic_boxes_across_stacking_contexts() {
    // The leading character stays and the boxes overlap the marker. The block
    // sibling puts the line inside an anonymous layout parent.
    for (owner, atom) in [
        (
            "position:relative;z-index:0",
            "position:relative;z-index:-1",
        ),
        ("", "position:relative;z-index:1"),
        ("", "width:0;outline:5px solid red"),
        ("", "margin-right:-16px"),
    ] {
        let page = |overflow| {
            format!(
                r#"<!doctype html><style>
            body {{margin:0;background:blue}}
            main {{width:60px;overflow:hidden;white-space:nowrap;
                   color:transparent;font:20px monospace;text-overflow:{overflow};{owner}}}
            i {{font-size:1px}}
            span {{display:inline-block;width:47px;height:80px;vertical-align:top}}
            .atom {{background:red;width:11px;{atom}}}
            </style><main><i>A</i><span></span><span class="atom"></span>longtext<div></div></main>"#
            )
        };
        assert_eq!(center_pixel(&page("clip")), [255, 0, 0], "{atom}");
        assert_eq!(center_pixel(&page("'WWW'")), [0, 0, 255], "{atom}");
    }
}
