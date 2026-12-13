//! Paired, offline Hybrid frames. The GPU target stays fixed even when the
//! document viewport changes. Each submission is drained before the next.
use std::time::{Duration, Instant};

use anyrender::ImageRenderer;
use anyrender_vello_cpu::VelloCpuImageRenderer;
use apace_dom::{BaseDocument, DocumentConfig, Point, qual_name};
use apace_html::HtmlDocument;
use apace_paint::{PaintCache, paint_scene};
use apace_traits::shell::Viewport;

fn viewport(width: u32) -> Viewport {
    Viewport::new(width, 540, 1., Default::default())
}

fn document() -> BaseDocument {
    let html = format!(
        r#"<!doctype html><style>
        html {{background:white}} body {{margin:0}}
        input {{display:block; width:180px; height:32px; font:18px sans-serif}}
        main {{display:flex; flex-wrap:wrap}}
        div {{width:110px; height:50px; margin:4px; background:#5588cc;
             border-radius:10px; font:16px sans-serif; color:white}}
        div:hover {{background:#dd4422}}
    </style><input id="field" value="A"><main>{}</main>"#,
        "<div>Card</div>".repeat(160)
    );
    HtmlDocument::from_html(
        &html,
        DocumentConfig {
            viewport: Some(viewport(960)),
            ..Default::default()
        },
    )
    .into()
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Case {
    Static,
    Hover,
    Input,
    Scroll,
    Resize,
}

impl Case {
    fn update(self, doc: &mut BaseDocument, alternate: bool) {
        match self {
            Self::Static => (),
            Self::Hover => {
                if alternate {
                    doc.set_hover_to(30., 65.);
                } else {
                    doc.clear_hover();
                }
            }
            Self::Input => {
                let id = doc.get_element_by_id("field").unwrap();
                doc.mutate().set_attribute(
                    id,
                    qual_name!("value"),
                    if alternate { "AB" } else { "A" },
                );
            }
            Self::Scroll => doc.set_viewport_scroll(Point {
                x: 0.,
                y: if alternate { 32. } else { 0. },
            }),
            Self::Resize => doc.set_viewport(viewport(if alternate { 840 } else { 960 })),
        }
    }
}

// Check both transitions outside the measured loop. Catch silent no-op
// workloads (e.g. a hover point missing the first card) before timing them.
fn verify(case: Case) {
    let mut doc = document();
    let mut cache = PaintCache::default();
    let mut renderer = VelloCpuImageRenderer::new(960, 540);
    let mut previous = Vec::new();
    for step in 0..3 {
        if step > 0 {
            case.update(&mut doc, step == 1);
        }
        doc.resolve(0.);
        let mut reference = vec![0; 960 * 540 * 4];
        let mut actual = vec![0; reference.len()];
        renderer.render(
            |s| paint_scene(s, &mut doc, 1., 960, 540, 0, 0),
            &mut reference,
        );
        renderer.render(
            |s| cache.paint(s, &mut doc, 1., 960, 540, 0, 0),
            &mut actual,
        );
        assert!(reference == actual, "{case:?} cache pixel mismatch");
        if step > 0 {
            assert_eq!(
                previous == actual,
                case == Case::Static,
                "{case:?} unexpected pixel change"
            );
        }
        previous = actual;
    }
}

pub(super) fn run(
    frames: usize,
    draw: &mut impl FnMut(&mut BaseDocument, Option<&mut PaintCache>) -> [Duration; 5],
) {
    let cases = [
        Case::Static,
        Case::Hover,
        Case::Input,
        Case::Scroll,
        Case::Resize,
    ];
    for case in cases {
        verify(case);
    }
    println!(
        "case,mode,frame,update_ns,resolve_ns,paint_ns,encode_ns,submit_ns,wait_ns,draw_ns,total_ns,hits,builds,visited,culled,paths,path_bytes"
    );
    for case in cases {
        let mut docs = [document(), document()];
        let mut cache = PaintCache::default();
        let mut samples = Vec::with_capacity(2 * (frames + 1));
        for step in 0..=frames + super::WARMUP_ITERS {
            for index in 0..2 {
                // Reverse each pair every two steps so both directions of
                // each interaction run first and second equally often.
                let mode = (step / 2 + index) % 2;
                let doc = &mut docs[mode];
                let start = Instant::now();
                if step > 0 {
                    case.update(doc, step % 2 == 1);
                }
                let updated = Instant::now();
                doc.resolve(0.);
                let resolved = Instant::now();
                let [paint, encode, submit, wait, draw_time] =
                    draw(doc, (mode == 1).then_some(&mut cache));
                let elapsed = start.elapsed();
                if step != 0 && step <= super::WARMUP_ITERS {
                    continue;
                }
                let frame = step.saturating_sub(super::WARMUP_ITERS);
                let counters = (mode == 1).then(|| (cache.stats(), cache.path_storage()));
                samples.push((
                    frame,
                    counters,
                    [
                        updated - start,
                        resolved - updated,
                        paint,
                        encode,
                        submit,
                        wait,
                        draw_time,
                        elapsed,
                    ],
                ));
            }
        }
        for (frame, counters, times) in samples {
            let name = if counters.is_some() {
                "cached"
            } else {
                "plain"
            };
            print!("{case:?},{name},{frame}");
            for t in times {
                print!(",{}", t.as_nanos());
            }
            if let Some((stats, (paths, bytes))) = counters {
                println!(
                    ",{},{},{},{},{paths},{bytes}",
                    stats.path_hits, stats.path_builds, stats.visited, stats.culled_by_clip
                );
            } else {
                println!(",,,,,,");
            }
        }
        cache.clear();
        assert_eq!(cache.path_storage(), (0, 0));
    }
}
