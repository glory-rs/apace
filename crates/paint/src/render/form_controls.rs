use anyrender::PaintScene;
use apace_dom::{CopyStyleGetters, local_name};
use kurbo::{Affine, BezPath, Cap, Circle, Join, Point, RoundedRect, Stroke, Vec2};
use peniko::Fill;
use style::dom::TElement as _;
use style::values::computed::ColorOrAuto;

use super::ElementCx;
use crate::color::{Color, ToColorColor as _};

impl ElementCx<'_, '_> {
    pub(super) fn draw_input(&self, scene: &mut impl PaintScene) {
        if self.node.local_name() != "input" {
            return;
        }
        let Some(checked) = self.element.checkbox_input_checked() else {
            return;
        };

        let type_attr = self.node.attr(local_name!("type"));
        let disabled = self.node.attr(local_name!("disabled")).is_some();

        let indeterminate = self.element.checkbox_input_indeterminate().unwrap_or(false);
        let foreground = self.style.clone_color();
        let accent_color = if disabled {
            Color::from_rgba8(209, 209, 209, 255)
        } else if checked || indeterminate {
            match &self.style.get_inherited_ui().accent_color {
                ColorOrAuto::Auto => foreground.as_srgb_color(),
                ColorOrAuto::Color(color) => color.resolve_to_absolute(&foreground).as_srgb_color(),
            }
        } else {
            foreground.as_srgb_color()
        };

        let width = self.frame.border_box.width();
        let height = self.frame.border_box.height();
        let min_dimension = width.min(height);
        let scale = (min_dimension - 4.0).max(0.0) / 16.0;

        let frame = self.frame.border_box.to_rounded_rect(scale * 2.0);

        match type_attr {
            Some("checkbox") => {
                draw_checkbox(
                    scene,
                    checked,
                    indeterminate,
                    frame,
                    self.transform,
                    accent_color,
                    scale,
                );
            }
            Some("radio") => {
                let center = frame.center();
                draw_radio_button(scene, checked, center, self.transform, accent_color, scale);
            }
            _ => {}
        }
    }
}

// Light accents need a dark mark to keep the selected state legible.
fn mark_color(accent: Color) -> Color {
    if crate::color::contrast_ratio(accent, Color::WHITE) < 3.0 {
        Color::BLACK
    } else {
        Color::WHITE
    }
}

fn draw_checkbox(
    scene: &mut impl PaintScene,
    checked: bool,
    indeterminate: bool,
    frame: RoundedRect,
    transform: Affine,
    accent_color: Color,
    scale: f64,
) {
    if checked || indeterminate {
        scene.fill(Fill::NonZero, transform, accent_color, None, &frame);
        // Tick code derived from masonry
        let mut path = BezPath::new();
        if indeterminate {
            path.move_to((3.0, 8.0));
            path.line_to((13.0, 8.0));
        } else {
            path.move_to((2.0, 9.0));
            path.line_to((6.0, 13.0));
            path.line_to((14.0, 2.0));
        }

        path.apply_affine(Affine::translate(Vec2 { x: 2.0, y: 1.0 }).then_scale(scale));

        let style = Stroke {
            width: 2.0 * scale,
            join: Join::Round,
            miter_limit: 10.0,
            start_cap: Cap::Round,
            end_cap: Cap::Round,
            dash_pattern: Default::default(),
            dash_offset: 0.0,
        };

        scene.stroke(&style, transform, mark_color(accent_color), None, &path);
    } else {
        scene.fill(Fill::NonZero, transform, Color::WHITE, None, &frame);
        scene.stroke(&Stroke::default(), transform, accent_color, None, &frame);
    }
}

fn draw_radio_button(
    scene: &mut impl PaintScene,
    checked: bool,
    center: Point,
    transform: Affine,
    accent_color: Color,
    scale: f64,
) {
    let outer_ring = Circle::new(center, 8.0 * scale);
    let gap = Circle::new(center, 6.0 * scale);
    let inner_circle = Circle::new(center, 4.0 * scale);
    if checked {
        scene.fill(Fill::NonZero, transform, accent_color, None, &outer_ring);
        scene.fill(
            Fill::NonZero,
            transform,
            mark_color(accent_color),
            None,
            &gap,
        );
        scene.fill(Fill::NonZero, transform, accent_color, None, &inner_circle);
    } else {
        const GRAY: Color = color::palette::css::GRAY;
        scene.fill(Fill::NonZero, transform, GRAY, None, &outer_ring);
        scene.fill(Fill::NonZero, transform, Color::WHITE, None, &gap);
    }
}
