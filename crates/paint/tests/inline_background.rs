use anyrender::ImageRenderer;
use anyrender_vello_cpu::VelloCpuImageRenderer;
use apace_dom::{BaseDocument, DocumentConfig, UserAgentStylesheet, qual_name};
use apace_traits::shell::Viewport;

const WIDTH: u32 = 240;

fn render(text: &str, scale: u32) -> Vec<u8> {
    let width = WIDTH * scale;
    let height = 80 * scale;
    let mut doc = BaseDocument::new(DocumentConfig {
        viewport: Some(Viewport::new(
            width,
            height,
            scale as f32,
            Default::default(),
        )),
        ..Default::default()
    });
    doc.add_user_agent_stylesheet(UserAgentStylesheet::parse(
        "html, body { display: block; margin: 0; background: white; font: 24px/40px monospace }
             span { white-space: pre; color: transparent;
                    background: linear-gradient(to right, red 50%, blue 50%) no-repeat;
                    background-clip: text }",
    ));
    let root = doc.root_node().id;
    let mut m = doc.mutate();
    let html = m.create_element(qual_name!("html", html), vec![]);
    let body = m.create_element(qual_name!("body", html), vec![]);
    let span = m.create_element(qual_name!("span", html), vec![]);
    let text = m.create_text_node(text);
    m.append_children(root, &[html]);
    m.append_children(html, &[body]);
    m.append_children(body, &[span]);
    m.append_children(span, &[text]);
    drop(m);
    doc.resolve(0.);

    let mut pixels = vec![0; (width * height * 4) as usize];
    VelloCpuImageRenderer::new(width, height).render(
        |scene| apace_paint::paint_scene(scene, &mut doc, scale as f64, width, height, 0, 0),
        &mut pixels,
    );
    pixels
}

fn red(pixel: &[u8; 4]) -> bool {
    pixel[0] > 200 && pixel[2] < 50
}

fn blue(pixel: &[u8; 4]) -> bool {
    pixel[2] > 200 && pixel[0] < 50
}

#[test]
fn a_text_clipped_gradient_is_sliced_across_lines() {
    for scale in [1, 2] {
        let pixels = render("XXXX\nXXXX", scale);
        // Each line consumes half the unbroken span. Restarting the gradient on
        // either line would give both red and blue pixels on that line.
        let (first, second) = pixels.split_at(pixels.len() / 2);
        assert!(first.as_chunks::<4>().0.iter().any(red));
        assert!(!first.as_chunks::<4>().0.iter().any(blue));
        assert!(second.as_chunks::<4>().0.iter().any(blue));
        assert!(!second.as_chunks::<4>().0.iter().any(red));
    }
}

#[test]
fn bidi_runs_share_a_single_gradient_on_one_line() {
    let pixels = render("XXXXאבגXXXX", 1);
    let columns = |matches: fn(&[u8; 4]) -> bool| {
        pixels
            .as_chunks::<4>()
            .0
            .iter()
            .enumerate()
            .filter_map(move |(index, pixel)| matches(pixel).then_some(index % WIDTH as usize))
    };
    // A repeated gradient would put red pixels to the right of some blue ones.
    assert!(columns(red).max().unwrap() < columns(blue).min().unwrap());
}
