//! Retain only resource-free box fragments. Traversal still owns stacking,
//! clipping, subdocuments, selection and content. A moved box replays its
//! local paths at the current transform, never at its previous screen origin.
use std::collections::HashMap;

use anyrender::recording::RenderCommand;
use anyrender::{Paint, PaintScene, Scene};
use apace_dom::NodeId;
use apace_dom::node::SpecialElementData;
use kurbo::Affine;
use style::properties::ComputedValues;
use style::servo_arc::Arc;
use style::values::computed::BorderStyle;
use style::values::generics::image::GenericImage;

use super::ElementCx;
use crate::kurbo_css::CssBox;

const MAX_FRAGMENTS: usize = 1024;

#[derive(Default)]
pub(super) struct Fragments {
    // NodeId includes the arena generation. Nested documents own separate arenas.
    entries: HashMap<(usize, NodeId), Decoration>,
}

struct Decoration {
    style: Arc<ComputedValues>,
    frame: CssBox,
    paint_background: Option<[u8; 4]>,
    scale: f64,
    commands: Scene,
    seen: bool,
}

impl Fragments {
    pub(super) fn begin(&mut self) {
        for entry in self.entries.values_mut() {
            entry.seen = false;
        }
    }

    pub(super) fn storage(&self) -> (usize, usize) {
        let path_bytes = self
            .entries
            .values()
            .flat_map(|entry| &entry.commands.commands)
            .map(|cmd| match cmd {
                RenderCommand::Fill(f) => size_of_val(f.shape.elements()),
                _ => 0,
            })
            .sum();
        (self.entries.len(), path_bytes)
    }

    pub(super) fn finish(&mut self) -> usize {
        let before = self.entries.len();
        self.entries.retain(|_, entry| entry.seen);
        before - self.entries.len()
    }
}

impl ElementCx<'_, '_> {
    // Cache the expensive multi-edge path case. Keep native ellipse and
    // rounded-rect strokes on their original backend-specific fast path.
    fn eligible(&self) -> bool {
        let w = self.frame.border_width;
        if w.x0 == w.x1 && w.y0 == w.y1 && w.x0 == w.y0 {
            return false;
        }
        let b = self.style.get_border();
        let bg = self.style.get_background();
        !matches!(self.element.special_data, SpecialElementData::TableRoot(_))
            && self.context.canvas_background_node_id != Some(self.node.id)
            && self.style.get_effects().box_shadow.0.is_empty()
            && bg
                .background_image
                .0
                .iter()
                .all(|img| matches!(img, GenericImage::None))
            && !bg
                .background_clip
                .0
                .iter()
                .any(|clip| super::background::background_mask(*clip).is_some())
            && [
                b.border_left_style,
                b.border_right_style,
                b.border_top_style,
                b.border_bottom_style,
            ]
            .iter()
            .all(|s| !matches!(s, BorderStyle::Dashed | BorderStyle::Dotted))
    }

    pub(super) fn replay_decoration(&self, scene: &mut impl PaintScene) -> bool {
        let Some(cache) = self.context.cache else {
            return false;
        };
        if !self.eligible() {
            return false;
        }
        let key = (self.dom.id(), self.node.id);
        let mut fragments = cache.fragments.borrow_mut();
        let entries = &mut fragments.entries;
        let mut stats = cache.stats.get();
        if let Some(old) = entries.get_mut(&key)
            && Arc::ptr_eq(&old.style, &self.style)
            && old.frame == self.frame
            && old.paint_background == self.node.paint_background()
            && old.scale == self.scale
        {
            old.seen = true;
            stats.fragment_hits += 1;
            stats.reused_commands += old.commands.commands.len();
            cache.stats.set(stats);
            old.replay(scene, self.transform);
            return true;
        }
        if entries.len() >= MAX_FRAGMENTS && !entries.contains_key(&key) {
            return false;
        }
        let mut commands = Scene::new();
        self.draw_background(&mut commands);
        self.draw_border(&mut commands);
        // Fail closed if a future producer introduces a resource, clip or
        // different transform. No output has been committed yet.
        if !commands.commands.iter().all(|c| {
            matches!(c, RenderCommand::Fill(f)
            if matches!(f.brush, Paint::Solid(_)) && f.transform == self.transform
               && f.brush_transform.is_none())
        }) {
            return false;
        }
        let entry = Decoration {
            style: self.style.clone(),
            frame: self.frame.clone(),
            paint_background: self.node.paint_background(),
            scale: self.scale,
            commands,
            seen: true,
        };
        entry.replay(scene, self.transform);
        entries.insert(key, entry);
        cache.stats.update(|mut s| {
            s.fragment_builds += 1;
            s
        });
        true
    }
}

impl Decoration {
    fn replay(&self, scene: &mut impl PaintScene, transform: Affine) {
        for command in &self.commands.commands {
            if let RenderCommand::Fill(f) = command
                && let Paint::Solid(color) = f.brush
            {
                scene.fill(f.fill, transform, color, None, &f.shape);
            }
        }
    }
}
