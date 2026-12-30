use anyrender::{ImageRenderer, Scene};
use anyrender_vello_cpu::VelloCpuImageRenderer;
use apace_dom::{BaseDocument, DocumentConfig, NodeId, UserAgentStylesheet, qual_name};
use apace_paint::{PaintCache, paint_scene};
use apace_traits::shell::Viewport;

fn cards(count: usize, varied: bool) -> (BaseDocument, NodeId) {
    let mut doc = BaseDocument::new(DocumentConfig {
        viewport: Some(Viewport::new(200, 160, 1., Default::default())),
        ..Default::default()
    });
    doc.add_user_agent_stylesheet(UserAgentStylesheet::parse(
        "html,body {margin:0} html {background:white}
         div {position:absolute; left:8px; top:8px; width:66px; height:48px;
              padding:5px; border:2px solid transparent; border-radius:13px 8px;
              overflow:hidden; background:red}
         .blue {background:blue; transform:translateX(10px)}
         .content {background:blue content-box}
         .wide {width:95px; border-radius:25%; opacity:0.7}
         .blank {background:transparent}",
    ));
    let root = doc.root_node().id;
    let mut m = doc.mutate();
    let html = m.create_element(qual_name!("html", html), vec![]);
    let body = m.create_element(qual_name!("body", html), vec![]);
    m.append_children(root, &[html]);
    m.append_children(html, &[body]);
    let rows: Vec<_> = (0..count)
        .map(|_| m.create_element(qual_name!("div", html), vec![]))
        .collect();
    if varied {
        for (i, &row) in rows.iter().enumerate() {
            m.set_attribute(
                row,
                qual_name!("style"),
                &format!("width:{}px", 60 + i % 50),
            );
        }
    }
    m.append_children(body, &rows);
    drop(m);
    doc.resolve(0.);
    (doc, rows[0])
}

fn pixels(doc: &mut BaseDocument, scale: f64, cache: Option<&mut PaintCache>) -> Vec<u8> {
    let mut renderer = VelloCpuImageRenderer::new(200, 160);
    let mut data = vec![0; 200 * 160 * 4];
    renderer.render(
        |scene| match cache {
            Some(c) => c.paint(scene, doc, scale, 200, 160, 0, 0),
            None => paint_scene(scene, doc, scale, 200, 160, 0, 0),
        },
        &mut data,
    );
    data
}

#[test]
fn warm_geometry_uses_current_clip_scale_transform_and_color() {
    let (mut doc, id) = cards(1, false);
    let mut cache = PaintCache::default();
    let mut previous = Vec::new();
    for (class, scale, hits, builds) in [
        ("", 1., 0, 1),
        ("blue", 1., 1, 0),
        ("content", 1., 0, 1),
        ("wide", 1., 0, 1),
        ("wide", 1.5, 0, 1),
        ("blank", 1., 0, 0),
    ] {
        doc.mutate().set_attribute(id, qual_name!("class"), class);
        doc.resolve(0.);
        let actual = pixels(&mut doc, scale, Some(&mut cache));
        assert!(
            actual == pixels(&mut doc, scale, None),
            "mismatch for {class} at {scale}"
        );
        assert!(actual != previous, "fixture did not change for {class}");
        previous = actual;
        let stats = cache.stats();
        assert!(stats.visited >= 3);
        assert_eq!(
            (stats.path_hits, stats.path_builds),
            (hits, builds),
            "{class}"
        );
    }
    cache.clear();
    assert_eq!(cache.stats(), Default::default());
}

#[test]
fn repeated_boxes_share_paths_and_eviction_rebuilds() {
    let (mut doc, _) = cards(8, false);
    let mut cache = PaintCache::default();
    for i in 0..24 {
        let scale = 1. + i as f64 / 32.;
        cache.paint(&mut Scene::new(), &mut doc, scale, 200, 160, 0, 0);
        assert_eq!(cache.stats().path_builds, 1);
        assert_eq!(cache.stats().path_hits, 7);
    }
    assert!(pixels(&mut doc, 1., Some(&mut cache)) == pixels(&mut doc, 1., None));
    assert_eq!(cache.stats().path_builds, 1);
    cache.clear();
    cache.paint(&mut Scene::new(), &mut doc, 1., 200, 160, 0, 0);
    assert_eq!(cache.stats().path_builds, 1);
}

#[test]
fn diverse_geometry_bypasses_until_next_frame() {
    let (mut doc, _) = cards(50, true);
    let mut cache = PaintCache::default();
    assert!(pixels(&mut doc, 1., Some(&mut cache)) == pixels(&mut doc, 1., None));
    assert_eq!(cache.stats().path_builds, 50);
    assert!(cache.stats().path_bypasses > 0);
    let (mut repeated, _) = cards(8, false);
    cache.paint(&mut Scene::new(), &mut repeated, 1., 200, 160, 0, 0);
    assert_eq!(cache.stats().path_bypasses, 0);
    assert!(cache.stats().path_hits >= 7);
}

#[test]
#[ignore = "manual release CPU recording benchmark, excludes raster and presentation"]
fn record_cards() {
    for varied in [false, true] {
        benchmark(varied, false);
    }
    benchmark(false, true);
}

fn benchmark(varied: bool, fragments: bool) {
    use std::time::Instant;
    let (mut doc, _) = cards(1000, varied);
    if fragments {
        doc.add_user_agent_stylesheet(UserAgentStylesheet::parse(
            "div {border:3px solid navy;border-left:6px double green}",
        ));
        doc.resolve(0.);
    }
    let mut cache = PaintCache::default();
    let mut samples = [Vec::new(), Vec::new()];
    for round in 0..35 {
        for i in 0..2 {
            let mode = (round + i) % 2;
            let start = Instant::now();
            for _ in 0..10 {
                let mut scene = Scene::new();
                if mode == 0 {
                    paint_scene(&mut scene, &mut doc, 1., 200, 160, 0, 0);
                } else {
                    cache.paint(&mut scene, &mut doc, 1., 200, 160, 0, 0);
                }
                std::hint::black_box(scene);
            }
            if round >= 5 {
                samples[mode].push(start.elapsed().as_secs_f64() * 1e5);
            }
        }
    }
    eprintln!("varied={varied} fragments={fragments} {:?}", cache.stats());
    if fragments {
        assert_eq!(cache.stats().fragment_hits, 1000);
        eprintln!("fragment storage {:?}", cache.fragment_storage());
    } else {
        assert_eq!(cache.stats().path_hits, if varied { 0 } else { 1000 });
    }
    for (name, mut times) in ["uncached", "cached"].into_iter().zip(samples) {
        times.sort_by(f64::total_cmp);
        eprintln!(
            "{name} us/record median={:.1} p95={:.1}",
            (times[14] + times[15]) / 2.,
            times[28]
        );
    }
}

fn decoration(doc: &mut BaseDocument, id: NodeId, color: &str) {
    doc.mutate().set_attribute(
        id,
        qual_name!("style"),
        &format!("background:{color};border:3px solid navy;border-left:6px double green"),
    );
}

fn compare(doc: &mut BaseDocument, cache: &mut PaintCache) -> Vec<u8> {
    doc.resolve(0.);
    let expected = pixels(doc, 1., None);
    let actual = pixels(doc, 1., Some(cache));
    assert!(actual == expected, "fragment replay changed pixels");
    actual
}

#[test]
fn decorations_follow_paint_order_lifetime_and_effects() {
    let (mut doc, a) = cards(1, false);
    let mut cache = PaintCache::default();
    decoration(&mut doc, a, "red");
    let red = compare(&mut doc, &mut cache);
    assert_eq!(cache.stats().fragment_builds, 1);
    assert!(red == compare(&mut doc, &mut cache));
    assert_eq!(cache.stats().fragment_hits, 1);
    assert!(cache.stats().reused_commands >= 3);
    let b = doc.mutate().deep_clone_node(a);
    decoration(&mut doc, b, "blue");
    doc.mutate().insert_nodes_after(a, &[b]);
    let blue = compare(&mut doc, &mut cache);
    assert!(blue != red);
    doc.mutate().insert_nodes_before(a, &[b]);
    let reordered = compare(&mut doc, &mut cache);
    assert!(reordered != blue);
    doc.mutate().remove_and_drop_node(a);
    let single_blue = compare(&mut doc, &mut cache);
    let center = 4 * (30 * 200 + 30);
    assert_eq!(single_blue[center..center + 4], [0, 0, 255, 255]);
    assert_eq!(reordered[center..center + 4], [255, 0, 0, 255]);
    assert_eq!(cache.stats().fragment_retired, 1);
    let c = doc.mutate().deep_clone_node(b);
    assert_ne!(a, c);
    doc.mutate().insert_nodes_after(b, &[c]);
    decoration(&mut doc, c, "orange");
    assert!(blue != compare(&mut doc, &mut cache));
    assert!(cache.stats().fragment_builds >= 1);
    doc.mutate()
        .set_style_property(c, "transform", "translateX(42px)");
    doc.mutate().set_style_property(c, "opacity", "0.5");
    let moved = compare(&mut doc, &mut cache);
    assert!(moved != blue);
    doc.set_viewport_scroll(apace_dom::Point { x: 0., y: 4. });
    assert!(moved != compare(&mut doc, &mut cache));
    doc.mutate()
        .set_style_property(c, "background-image", "linear-gradient(red, blue)");
    compare(&mut doc, &mut cache);
    assert_eq!(cache.stats().fragment_retired, 1);
}

#[test]
fn decoration_capacity_and_scale() {
    let (mut doc, _) = cards(1030, false);
    doc.add_user_agent_stylesheet(UserAgentStylesheet::parse(
        "div {border:3px solid navy;border-left:6px double green}",
    ));
    doc.resolve(0.);
    let mut cache = PaintCache::default();
    for scale in [1., 1., 1.25] {
        cache.paint(&mut Scene::new(), &mut doc, scale, 200, 160, 0, 0);
        assert_eq!(cache.fragment_storage().0, 1024);
        assert!(cache.fragment_storage().1 > 0);
    }
    assert_eq!(cache.stats().fragment_builds, 1024);
    cache.clear();
    assert_eq!(cache.fragment_storage(), (0, 0));
}

#[test]
fn nested_documents_and_top_layers_are_replayed_in_place() {
    use apace_dom::TopLayerConfig;
    let (mut doc, a) = cards(1, false);
    let (mut sub, b) = cards(1, false);
    decoration(&mut doc, a, "red");
    decoration(&mut sub, b, "blue");
    sub.resolve(0.);
    doc.set_sub_document(a, Box::new(sub));
    let mut cache = PaintCache::default();
    compare(&mut doc, &mut cache);
    compare(&mut doc, &mut cache);
    assert_eq!(cache.stats().fragment_hits, 2);
    doc.set_top_layer(a, Some(TopLayerConfig::default()))
        .unwrap();
    compare(&mut doc, &mut cache);
    compare(&mut doc, &mut cache);
    assert_eq!(cache.stats().fragment_hits, 2);
    doc.remove_sub_document(a);
    compare(&mut doc, &mut cache);
    assert_eq!(cache.stats().fragment_retired, 1);
}

#[test]
fn display_lists_reuse_and_invalidate_in_paint_order() {
    let (mut doc, a) = cards(64, false);
    let mut cache = PaintCache::with_display_lists();
    let red = compare(&mut doc, &mut cache);
    assert_eq!(cache.stats().list_builds, 2, "{:?}", cache.stats());
    assert!(red == compare(&mut doc, &mut cache));
    assert_eq!(cache.stats().list_hits, 2);
    assert_eq!(cache.stats().skipped_elements, 64);
    assert_eq!(cache.stats().version_hits, 2);
    assert_eq!(cache.list_storage().0, 2);
    doc.mutate().set_attribute(a, qual_name!("class"), "blue");
    let blue = compare(&mut doc, &mut cache);
    assert!(red != blue);
    assert_eq!(cache.stats().list_builds, 1);
    assert_eq!(cache.stats().list_hits, 1);
    let clone = doc.mutate().deep_clone_node(a);
    doc.mutate().insert_nodes_before(a, &[clone]);
    compare(&mut doc, &mut cache);
    doc.mutate().insert_nodes_after(a, &[clone]);
    compare(&mut doc, &mut cache);
    doc.mutate().remove_and_drop_node(clone);
    compare(&mut doc, &mut cache);
    doc.set_viewport_scroll(apace_dom::Point { x: 0., y: 7. });
    compare(&mut doc, &mut cache);
    assert_eq!(cache.stats().list_hits, 2);
    doc.set_viewport_scroll(apace_dom::Point { x: 0., y: 120. });
    compare(&mut doc, &mut cache);
    assert_eq!(cache.stats().list_retired, 2);
    doc.set_viewport_scroll(apace_dom::Point { x: 0., y: 0. });
    compare(&mut doc, &mut cache);
    assert_eq!(cache.stats().list_builds, 2);
    assert!(pixels(&mut doc, 1.25, Some(&mut cache)) == pixels(&mut doc, 1.25, None));
    assert_eq!(cache.stats().list_hits, 0);
    cache.clear();
    assert_eq!(cache.list_storage(), (0, 0));
    compare(&mut doc, &mut cache);
    assert_eq!(cache.stats().list_builds, 2);
}

#[test]
fn display_lists_track_descendants_and_bypass_dynamic_content() {
    let (mut doc, a) = cards(8, false);
    let child = doc.mutate().deep_clone_node(a);
    doc.mutate().append_children(a, &[child]);
    doc.mutate().set_style_property(child, "position", "static");
    let mut cache = PaintCache::with_display_lists();
    compare(&mut doc, &mut cache);
    compare(&mut doc, &mut cache);
    assert_eq!(cache.stats().skipped_elements, 9);
    doc.mutate().set_style_property(child, "background", "blue");
    compare(&mut doc, &mut cache);
    assert_eq!(cache.stats().list_builds, 1);
    doc.mutate()
        .set_style_property(child, "background-image", "linear-gradient(red,blue)");
    compare(&mut doc, &mut cache);
    assert_eq!(cache.list_storage(), (0, 0));
    doc.mutate().remove_and_drop_node(child);
    compare(&mut doc, &mut cache);
    assert_eq!(cache.stats().list_builds, 1);
    let (sub, _) = cards(1, false);
    doc.set_sub_document(a, Box::new(sub));
    compare(&mut doc, &mut cache);
    assert_eq!(cache.list_storage(), (0, 0));
}

#[test]
#[ignore = "manual release comparison with the existing geometry and decoration caches"]
fn record_lists() {
    use std::time::Instant;
    for case in ["static", "varied", "edges", "hover", "scroll"] {
        let (mut doc, id) = cards(1000, case == "varied");
        if case == "edges" {
            doc.add_user_agent_stylesheet(UserAgentStylesheet::parse(
                "div {border:3px solid navy;border-left:6px double green}",
            ));
            doc.resolve(0.);
        }
        let mut caches = [PaintCache::default(), PaintCache::with_display_lists()];
        let mut samples = [Vec::new(), Vec::new()];
        for i in 0..110 {
            if case == "hover" {
                doc.mutate().set_attribute(
                    id,
                    qual_name!("class"),
                    if i % 2 == 0 { "blue" } else { "" },
                );
                doc.resolve(0.);
            }
            if case == "scroll" {
                doc.set_viewport_scroll(apace_dom::Point {
                    x: 0.,
                    y: (i % 10) as f64,
                });
            }
            for mode in [i % 2, 1 - i % 2] {
                let start = Instant::now();
                let mut scene = Scene::new();
                caches[mode].paint(&mut scene, &mut doc, 1., 200, 160, 0, 0);
                std::hint::black_box(scene);
                if i >= 10 {
                    samples[mode].push(start.elapsed().as_secs_f64() * 1e6);
                }
            }
        }
        for (i, mut times) in samples.into_iter().enumerate() {
            times.sort_by(f64::total_cmp);
            eprintln!(
                "{case} mode={i} median={:.1} p95={:.1} visited={} hits={} builds={} storage={:?}",
                times[49],
                times[94],
                caches[i].stats().visited,
                caches[i].stats().list_hits,
                caches[i].stats().list_builds,
                caches[i].list_storage()
            );
        }
    }
}

#[test]
fn display_lists_respect_clip_budget_and_capacity() {
    let (mut doc, _) = cards(2100, false);
    let mut cache = PaintCache::with_display_lists();
    let mut reference = Scene::new();
    paint_scene(&mut reference, &mut doc, 1., 200, 160, 0, 0);
    for _ in 0..2 {
        let mut actual = Scene::new();
        cache.paint(&mut actual, &mut doc, 1., 200, 160, 0, 0);
        assert!(actual.commands == reference.commands);
        assert_eq!(cache.list_storage().0, 64);
    }
    // The first 32 groups consume 1,024 clips. The next group must
    // preserve the live painter's behavior at the layer budget boundary.
    assert_eq!(cache.stats().list_hits, 32);
    assert_eq!(cache.stats().skipped_elements, 1024);
}

#[test]
fn display_lists_recheck_visibility_when_scrolling() {
    let (mut doc, id) = cards(8, false);
    doc.add_user_agent_stylesheet(UserAgentStylesheet::parse("html{height:450px}"));
    doc.mutate().set_style_property(id, "top", "180px");
    let mut cache = PaintCache::with_display_lists();
    compare(&mut doc, &mut cache);
    let initial = cache.list_storage().1;
    doc.set_viewport_scroll(apace_dom::Point { x: 0., y: 40. });
    compare(&mut doc, &mut cache);
    assert_eq!(cache.stats().list_builds, 1);
    assert!(cache.list_storage().1 > initial);
    doc.set_viewport_scroll(apace_dom::Point { x: 0., y: 41. });
    compare(&mut doc, &mut cache);
    assert_eq!(cache.stats().list_hits, 1);
    doc.set_viewport_scroll(apace_dom::Point { x: 0., y: 41.5 });
    compare(&mut doc, &mut cache);
    assert_eq!(cache.stats().list_builds, 1);
}

fn labels(count: usize) -> (BaseDocument, NodeId, NodeId) {
    let (mut doc, first) = cards(count, false);
    let body = doc.get_node(first).unwrap().parent.unwrap();
    let ids = doc.get_node(body).unwrap().children.clone();
    let mut m = doc.mutate();
    let mut first_text = None;
    for id in ids {
        let text = m.create_text_node("Glory");
        first_text.get_or_insert(text);
        m.append_children(id, &[text]);
    }
    drop(m);
    doc.resolve(0.);
    (doc, first, first_text.unwrap())
}

fn overflow_owner(style: &str) -> (BaseDocument, NodeId) {
    let (mut doc, owner) = cards(1, false);
    let mut m = doc.mutate();
    m.set_attribute(
        owner,
        qual_name!("style"),
        &format!(
            "width:80px;height:100px;white-space:nowrap;text-overflow:ellipsis;
         background:none;border:none;padding:0;border-radius:0;outline:none;{style}"
        ),
    );
    m.set_attribute(owner, qual_name!("contenteditable"), "true");
    // Alternate text with blocks to get anonymous inline roots in a group
    // large enough for display-list admission.
    for _ in 0..3 {
        let text = m.create_text_node("A sufficiently long line of text");
        let block = m.create_element(qual_name!("section", html), vec![]);
        m.append_children(owner, &[text, block]);
    }
    drop(m);
    (doc, owner)
}

#[test]
fn overflow_display_lists_follow_owner_scroll() {
    let (mut doc, owner) = overflow_owner("");
    let mut cache = PaintCache::with_display_lists();
    let initial = compare(&mut doc, &mut cache);
    doc.get_node_mut(owner).unwrap().scroll_offset_mut().x = 22.0;
    assert!(initial != compare(&mut doc, &mut cache));
}

#[test]
fn overflow_display_lists_follow_owner_focus() {
    let (mut doc, owner) = overflow_owner("direction:rtl;text-overflow:'!'");
    let mut cache = PaintCache::with_display_lists();
    let initial = compare(&mut doc, &mut cache);
    assert!(doc.set_focus_to(owner));
    assert!(initial != compare(&mut doc, &mut cache));
    doc.clear_focus();
    assert!(initial == compare(&mut doc, &mut cache));
}

#[test]
fn overflow_keeps_italic_ink_and_decorates_the_marker_once() {
    // Compare an actual marker with the same glyph at the end of the
    // original text. A separate clip or underline splits the ink after f.
    let render = |truncate| {
        let (mut doc, owner) = cards(1, false);
        let mut m = doc.mutate();
        m.set_attribute(
            owner,
            qual_name!("style"),
            "width:90px;height:70px;white-space:nowrap;text-overflow:'!';
             font:italic 24px serif;font-kerning:none;text-decoration:underline rgba(0,0,0,0.5);
             text-decoration-inset:3px;background:none;border:none;padding:0;border-radius:0",
        );
        let text = m.create_text_node(if truncate { "ffif" } else { "ffif!" });
        m.append_children(owner, &[text]);
        if truncate {
            let atom = m.create_element(qual_name!("span", html), vec![]);
            m.set_attribute(
                atom,
                qual_name!("style"),
                "display:inline-block;width:120px",
            );
            m.append_children(owner, &[atom]);
        }
        drop(m);
        doc.resolve(0.);
        let line = doc
            .get_node(owner)
            .unwrap()
            .element_data()
            .unwrap()
            .inline_layout_data
            .as_ref()
            .unwrap();
        assert_eq!(line.overflow_marker.is_some(), truncate);
        pixels(&mut doc, 1., None)
    };
    assert!(render(true) == render(false));
}

#[test]
fn text_edit_only_rebuilds_its_group() {
    let (mut doc, _, text) = labels(64);
    let mut cache = PaintCache::with_display_lists();
    cache.paint(&mut Scene::new(), &mut doc, 1., 200, 160, 0, 0);
    doc.mutate().set_node_text(text, "World");
    doc.resolve(0.);
    let mut full = Scene::new();
    let mut current = Scene::new();
    paint_scene(&mut full, &mut doc, 1., 200, 160, 0, 0);
    cache.paint(&mut current, &mut doc, 1., 200, 160, 0, 0);
    assert!(current.commands == full.commands);
    assert_eq!(cache.stats().list_hits, 1, "{:?}", cache.stats());
    assert_eq!(cache.stats().list_builds, 1);
}

#[test]
fn nested_inline_boundary_preserves_both_adjacent_groups() {
    let (mut doc, first) = cards(9, false);
    let parent = doc.get_node(first).unwrap().parent.unwrap();
    let middle = doc.get_node(parent).unwrap().children[4];
    let mut m = doc.mutate();
    let span = m.create_element(qual_name!("span", html), vec![]);
    let text = m.create_text_node("live");
    m.append_children(span, &[text]);
    m.append_children(middle, &[span]);
    drop(m);
    doc.resolve(0.);
    let mut cache = PaintCache::with_display_lists();
    compare(&mut doc, &mut cache);
    assert_eq!(cache.stats().list_builds, 2);
    doc.mutate().set_node_text(text, "changed");
    doc.resolve(0.);
    compare(&mut doc, &mut cache);
    assert_eq!(cache.stats().list_hits, 2);
}

#[test]
fn group_sink_can_decline_or_consume_in_paint_order() {
    fn accept(out: &mut Scene, group: &std::sync::Arc<Scene>, delta: kurbo::Vec2) -> bool {
        assert_eq!(delta, kurbo::Vec2::ZERO);
        out.commands.extend(group.commands.iter().cloned());
        true
    }
    let (mut doc, ..) = labels(64);
    let mut cache = PaintCache::with_display_lists();
    let mut full = Scene::new();
    paint_scene(&mut full, &mut doc, 1., 200, 160, 0, 0);
    for sink in [
        accept as apace_paint::GroupSink<Scene>,
        |_, _, _| false,
        accept,
    ] {
        let mut scene = Scene::new();
        cache.paint_with_groups(&mut scene, &mut doc, 1., 200, 160, 0, 0, Some(sink));
        assert!(scene.commands == full.commands);
        assert_eq!(cache.stats().list_builds + cache.stats().list_hits, 2);
    }
}

#[test]
fn display_lists_track_text_edits_fonts_and_selection() {
    let (mut doc, first, text) = labels(8);
    let mut cache = PaintCache::with_display_lists();
    let before = compare(&mut doc, &mut cache);
    assert!(before == compare(&mut doc, &mut cache));
    assert!(cache.stats().reused_glyphs > 0, "{:?}", cache.stats());
    assert_eq!(cache.stats().version_hits, 1);
    doc.mutate().set_style_property(first, "left", "100px");
    let moved = compare(&mut doc, &mut cache);
    assert!(before != moved);
    doc.mutate().set_node_text(text, "Apace");
    let edited = compare(&mut doc, &mut cache);
    assert!(moved != edited);
    assert_eq!(cache.stats().list_builds, 1);
    doc.mutate().set_style_property(first, "font-size", "23px");
    let larger = compare(&mut doc, &mut cache);
    assert!(larger != edited);
    doc.set_text_selection(first, 0, first, 3);
    let selected = compare(&mut doc, &mut cache);
    assert!(selected != larger);
    assert_eq!(cache.stats().reused_glyphs, 0);
    doc.clear_text_selection();
    assert!(larger == compare(&mut doc, &mut cache));
    assert!(larger == compare(&mut doc, &mut cache));
    assert!(cache.stats().reused_glyphs > 0);
}

#[test]
fn paint_versions_propagate_to_resolved_owner_and_survive_multiple_consumers() {
    let (mut doc, id) = cards(8, false);
    let root = doc.try_root_element().unwrap().id;
    let sibling = doc.get_node(id).unwrap().parent.unwrap();
    let other = doc.get_node(sibling).unwrap().children[1];
    let version = |doc: &BaseDocument, id| doc.tree().subtree_paint_version(id);
    let initial = version(&doc, root);
    let unchanged = version(&doc, other);
    doc.resolve(0.);
    assert_eq!(initial, version(&doc, root));
    let mut a = PaintCache::with_display_lists();
    let mut b = PaintCache::with_display_lists();
    compare(&mut doc, &mut a);
    compare(&mut doc, &mut b);
    doc.get_node_mut(id).unwrap().final_layout_mut().location.x += 5.;
    assert_ne!(initial, version(&doc, root));
    assert_eq!(unchanged, version(&doc, other));
    for cache in [&mut a, &mut b] {
        assert!(pixels(&mut doc, 1., Some(cache)) == pixels(&mut doc, 1., None));
        assert_eq!(cache.stats().version_hits, 0);
    }
    let stamp = version(&doc, root);
    doc.resolve(0.);
    assert_ne!(stamp, version(&doc, root));
    compare(&mut doc, &mut a);
    assert_eq!(a.stats().list_builds, 1);
}

#[test]
#[ignore = "manual release benchmark for version checks and plain text"]
fn record_versions() {
    use std::time::Instant;
    for case in ["boxes", "labels", "edit", "scroll"] {
        let fixture = || {
            if case == "boxes" {
                let (doc, id) = cards(1000, false);
                (doc, id)
            } else {
                let (doc, _, id) = labels(1000);
                (doc, id)
            }
        };
        let mut docs = [fixture(), fixture()];
        let mut caches = [
            if case == "boxes" {
                PaintCache::with_display_lists()
            } else {
                PaintCache::default()
            },
            PaintCache::with_display_lists(),
        ];
        let mut samples = [Vec::new(), Vec::new()];
        for i in 0..110 {
            for mode in [i % 2, 1 - i % 2] {
                let (doc, id) = &mut docs[mode];
                if case == "edit" {
                    doc.mutate()
                        .set_node_text(*id, if i % 2 == 0 { "World" } else { "Glory" });
                }
                if case == "scroll" {
                    doc.set_viewport_scroll(apace_dom::Point {
                        x: 0.,
                        y: (i % 10) as f64,
                    });
                }
                doc.resolve(0.);
                if case == "boxes" && mode == 0 {
                    // Force the same dependency checks as the previous lists
                    // without changing output or evicting their recordings.
                    let owner = doc.try_root_element().unwrap().id;
                    std::hint::black_box(doc.get_node_mut(owner));
                }
                let start = Instant::now();
                let mut scene = Scene::new();
                caches[mode].paint(&mut scene, doc, 1., 200, 160, 0, 0);
                std::hint::black_box(scene);
                if i >= 10 {
                    samples[mode].push(start.elapsed().as_secs_f64() * 1e6);
                }
            }
        }
        for (i, mut times) in samples.into_iter().enumerate() {
            times.sort_by(f64::total_cmp);
            let s = caches[i].stats();
            eprintln!(
                "{case} mode={i} median={:.1} p95={:.1} versions={} hits={} builds={} glyphs={}",
                times[49], times[94], s.version_hits, s.list_hits, s.list_builds, s.reused_glyphs
            );
        }
    }
}

#[test]
fn display_lists_keep_both_visible_edges_until_a_leaf_leaves_the_clip() {
    let (mut doc, id) = cards(8, false);
    doc.add_user_agent_stylesheet(UserAgentStylesheet::parse("html{height:520px}"));
    doc.mutate().set_style_property(id, "top", "120px");
    let mut cache = PaintCache::with_display_lists();
    compare(&mut doc, &mut cache);
    for y in [1., 8., 16., 25., 0., 65., 71., 90., 128., 45., 22., 1., 0.] {
        doc.set_viewport_scroll(apace_dom::Point { x: 0., y });
        compare(&mut doc, &mut cache);
    }
    doc.mutate()
        .set_style_property(id, "transform", "translateY(70px)");
    for y in [0., 12., 60., 72., 11.5, 0.] {
        doc.set_viewport_scroll(apace_dom::Point { x: 0., y });
        compare(&mut doc, &mut cache);
    }
}

#[test]
fn paint_only_class_changes_match_fresh_layout_and_full_paint() {
    let (mut incremental, a) = cards(1, false);
    let (mut full, b) = cards(1, false);
    incremental.set_incremental_layout(true);
    full.set_incremental_layout(false);
    let mut cache = PaintCache::with_display_lists();
    let red = compare(&mut incremental, &mut cache);
    for class in ["blank", "content", "wide", "blank", "blue", "content", ""] {
        for (doc, id) in [(&mut incremental, a), (&mut full, b)] {
            if class.is_empty() {
                doc.mutate().clear_attribute(id, qual_name!("class"));
            } else {
                doc.mutate().set_attribute(id, qual_name!("class"), class);
            }
            doc.resolve(0.);
        }
        let actual = pixels(&mut incremental, 1., Some(&mut cache));
        assert!(actual == pixels(&mut full, 1., None), "class {class}");
        assert_eq!(actual == red, class.is_empty());
    }
}

#[test]
fn host_background_invalidates_only_the_painted_list_without_resolving() {
    let (mut doc, id) = cards(64, false);
    doc.mutate().set_style_property(id, "left", "90px");
    let mut cache = PaintCache::with_display_lists();
    let original = compare(&mut doc, &mut cache);
    assert_eq!(cache.stats().list_builds, 2);
    let geometry = doc.tree().geometry_generation();
    let blue = Some([0, 0, 255, 255]);
    assert_eq!(doc.set_paint_background(id, blue), Some(true));
    let updated = pixels(&mut doc, 1., Some(&mut cache));
    assert_eq!(cache.stats().list_builds, 1);
    assert_eq!(cache.stats().list_hits, 1);
    assert!(updated != original);
    assert!(updated == pixels(&mut doc, 1., None));
    let epoch = doc.tree().subtree_paint_version(id);
    assert_eq!(doc.set_paint_background(id, blue), Some(false));
    assert_eq!(doc.tree().subtree_paint_version(id), epoch);
    assert_eq!(doc.set_paint_background(id, None), Some(true));
    assert!(original == pixels(&mut doc, 1., Some(&mut cache)));
    assert_eq!(cache.stats().list_builds, 0);
    for color in [blue, None, blue, None] {
        assert_eq!(doc.set_paint_background(id, color), Some(true));
        assert!(pixels(&mut doc, 1., Some(&mut cache)) == pixels(&mut doc, 1., None));
        assert_eq!(cache.stats().list_hits, 2);
        assert_eq!(cache.list_storage().0, 3);
    }
    assert_eq!(doc.tree().geometry_generation(), geometry);
    // The older blue list has the right color but stale geometry.
    doc.mutate().set_style_property(id, "width", "12px");
    doc.resolve(1.);
    assert_eq!(doc.set_paint_background(id, blue), Some(true));
    assert!(pixels(&mut doc, 1., Some(&mut cache)) == pixels(&mut doc, 1., None));
    assert_eq!(cache.stats().list_builds, 1);
    doc.mutate().remove_and_drop_node(id);
    assert_eq!(doc.set_paint_background(id, blue), None);
}

#[test]
fn host_background_tracks_decoration_cache_and_shadow_clipping() {
    let (mut doc, id) = cards(1, false);
    let (mut reference, other) = cards(1, false);
    let mut cache = PaintCache::default();
    for shadow in ["none", "0 0 6px 4px black"] {
        let style = |color: &str| {
            format!(
                "background:{color};border:3px solid navy;border-left:6px double green;box-shadow:{shadow}"
            )
        };
        doc.mutate()
            .set_attribute(id, qual_name!("style"), &style("red"));
        doc.resolve(0.);
        for (paint, css) in [
            (Some([0, 0, 255, 255]), "blue"),
            (Some([0, 0, 0, 0]), "transparent"),
            (Some([0, 255, 0, 128]), "#00ff0080"),
            (None, "red"),
        ] {
            doc.set_paint_background(id, paint).unwrap();
            reference
                .mutate()
                .set_attribute(other, qual_name!("style"), &style(css));
            reference.resolve(0.);
            let actual = pixels(&mut doc, 1., Some(&mut cache));
            assert!(
                actual == pixels(&mut reference, 1., None),
                "{shadow}, {css}"
            );
        }
    }
}

#[test]
fn semantic_html_containers_form_reusable_display_list_groups() {
    let mut doc = BaseDocument::new(DocumentConfig {
        viewport: Some(Viewport::new(240, 160, 1., Default::default())),
        ..Default::default()
    });
    doc.add_user_agent_stylesheet(UserAgentStylesheet::parse(
        "html,body{margin:0;padding:0;background:white}\
         section,article,p,h2{margin:0;height:20px;background:teal}",
    ));
    let root = doc.root_node().id;
    let mut m = doc.mutate();
    let html = m.create_element(qual_name!("html", html), vec![]);
    let body = m.create_element(qual_name!("body", html), vec![]);
    let items = [
        m.create_element(qual_name!("section", html), vec![]),
        m.create_element(qual_name!("article", html), vec![]),
        m.create_element(qual_name!("p", html), vec![]),
        m.create_element(qual_name!("h2", html), vec![]),
    ];
    m.append_children(root, &[html]);
    m.append_children(html, &[body]);
    m.append_children(body, &items);
    drop(m);
    doc.resolve(0.);
    let mut cache = PaintCache::with_display_lists();
    let first = compare(&mut doc, &mut cache);
    assert_eq!(cache.stats().list_builds, 1);
    let second = pixels(&mut doc, 1., Some(&mut cache));
    assert_eq!(cache.stats().list_hits, 1);
    assert!(first == second);
}

#[test]
fn plain_containers_and_large_grids_preserve_decorations_and_list_parity() {
    let mut doc = BaseDocument::new(DocumentConfig {
        viewport: Some(Viewport::new(256, 160, 1., Default::default())),
        ..Default::default()
    });
    doc.add_user_agent_stylesheet(UserAgentStylesheet::parse(
        "html,body{margin:0;padding:0;background:white}\
         .port{display:block;width:256px;height:120px;overflow:scroll;scrollbar-width:none}\
         .row{display:flex;flex-direction:row;width:256px;height:20px}\
         .cell{display:block;width:32px;height:20px;background:#3366cc;border-radius:6px}",
    ));
    let root = doc.root_node().id;
    let mut m = doc.mutate();
    let html = m.create_element(qual_name!("html", html), vec![]);
    let body = m.create_element(qual_name!("body", html), vec![]);
    let port = m.create_element(qual_name!("div", html), vec![]);
    m.set_attribute(port, qual_name!("class"), "port");
    let mut rows = Vec::new();
    let mut cells = Vec::new();
    // 10 rows * 8 cells = 80 cells (> 64 node budget on .port), so .row groups cache while .port
    // skips stamp churn.
    for _ in 0..10 {
        let row = m.create_element(qual_name!("div", html), vec![]);
        m.set_attribute(row, qual_name!("class"), "row");
        let mut row_cells = Vec::new();
        for _ in 0..8 {
            let cell = m.create_element(qual_name!("div", html), vec![]);
            m.set_attribute(cell, qual_name!("class"), "cell");
            row_cells.push(cell);
            cells.push(cell);
        }
        m.append_children(row, &row_cells);
        rows.push(row);
    }
    m.append_children(port, &rows);
    m.append_children(body, &[port]);
    m.append_children(html, &[body]);
    m.append_children(root, &[html]);
    drop(m);
    doc.resolve(0.);

    let mut cache = PaintCache::with_display_lists();
    compare(&mut doc, &mut cache);
    assert_eq!(cache.stats().list_builds, 7);
    assert_eq!(cache.stats().path_hits, 0);
    assert_eq!(cache.stats().path_builds, 1);

    // Mutate one cell's host background so its row display list rebuilds using shared rounded
    // paths.
    assert_eq!(
        doc.set_paint_background(cells[11], Some([220, 60, 80, 204])),
        Some(true)
    );
    assert!(pixels(&mut doc, 1., Some(&mut cache)) == pixels(&mut doc, 1., None));
    assert_eq!(cache.stats().list_builds, 1);
    assert_eq!(cache.stats().list_hits, 6);
    assert_eq!(cache.stats().path_hits, 1);
    assert_eq!(cache.stats().path_builds, 0);

    // Cached and uncached paints can both take the plain-container shortcut.
    // Force the regular element painter without changing layout or visible ink.
    let plain = pixels(&mut doc, 1., Some(&mut cache));
    doc.mutate().set_attribute(
        rows[1],
        qual_name!("style"),
        "outline:1px solid transparent",
    );
    doc.resolve(0.);
    assert!(plain == pixels(&mut doc, 1., None));

    // Turning a plain row into a decorated/clipped/translucent/hidden container must still match
    // uncached rendering.
    for style in [
        "opacity:0.5",
        "border:2px solid black",
        "outline:2px solid green",
        "background:#fedcba",
        "overflow:hidden;width:100px",
        "visibility:hidden",
        "",
    ] {
        if style.is_empty() {
            doc.mutate().clear_attribute(rows[1], qual_name!("style"));
        } else {
            doc.mutate()
                .set_attribute(rows[1], qual_name!("style"), style);
        }
        doc.resolve(0.);
        assert!(
            pixels(&mut doc, 1., Some(&mut cache)) == pixels(&mut doc, 1., None),
            "row style {style}"
        );
    }
}
