//! Bounded display lists over consecutive entries in the resolved paint tree.
//! Validation uses the actual order and geometry after resolve. Style damage
//! bits may already have been consumed by layout at this point.
use std::collections::HashMap;

use anyrender::recording::RenderCommand as Cmd;
use anyrender::{Paint, PaintScene, Scene};
use apace_dom::NodeId;
use apace_dom::node::SpecialElementData;
use kurbo::{Affine, Rect, Vec2};
use style::properties::ComputedValues;
use style::servo_arc::Arc;
use style::values::generics::image::GenericImage;
use takia::Layout;

use super::ApaceDomPainter;

pub(super) const GROUP: usize = 32;
const MAX_GROUPS: usize = 64;
const MAX_NODES: usize = 64;
const MAX_DEPTH: usize = 8;
const MAX_PATH_ELEMENTS: usize = 4096;

type GroupKey = (usize, NodeId, NodeId);

#[derive(Default)]
pub(super) struct Lists {
    entries: HashMap<GroupKey, Entry>,
    // A single extra recording for a frequently toggled host background.
    // Its stamps and transform must pass the ordinary checks on every swap.
    alternate: Option<(GroupKey, Entry)>,
}

#[derive(PartialEq, Clone, Copy)]
struct Context {
    transform: Affine,
    clip: Rect,
    scale: f64,
    origin: (f64, f64),
    viewport: (u32, u32),
}

struct Entry {
    context: Context,
    nodes: Vec<Stamp>,
    // Extreme vertical edges of leaves visible at recording time.
    visible: Option<VisibleBand>,
    version: u64,
    roots: usize,
    // A negative entry prevents repeatedly recording unsupported primitives.
    list: Option<List>,
    seen: bool,
}

#[derive(Clone, Copy)]
struct VisibleBand {
    max_top: f64,
    min_bottom: f64,
}

fn integral(v: f64) -> bool {
    v.abs() <= 1_000_000. && v.fract() == 0.
}

struct Stamp {
    id: NodeId,
    children: usize,
    style: Arc<ComputedValues>,
    layout: Layout,
    overflow: Rect,
    transform: Affine,
    scroll: (f64, f64),
    text_version: Option<u64>,
    paint_background: Option<[u8; 4]>,
}

struct List {
    scene: std::sync::Arc<Scene>,
    clips: u32,
    glyphs: usize,
}

impl Lists {
    pub(super) fn begin(&mut self) {
        for entry in self.entries.values_mut() {
            entry.seen = false;
        }
    }
    pub(super) fn finish(&mut self) -> usize {
        let before = self.entries.len();
        self.entries.retain(|_, entry| entry.seen);
        if self
            .alternate
            .as_ref()
            .is_some_and(|(key, _)| !self.entries.contains_key(key))
        {
            self.alternate = None;
        }
        before - self.entries.len()
    }
    pub(super) fn storage(&self) -> (usize, usize) {
        self.entries
            .values()
            .chain(self.alternate.iter().map(|(_, entry)| entry))
            .filter_map(|e| e.list.as_ref())
            .fold((0, 0), |(n, c), l| (n + 1, c + l.scene.commands.len()))
    }
}

impl ApaceDomPainter<'_, '_> {
    // For flat, untransformed leaves with integral screen coordinates every
    // vertical step is exact. The largest top and smallest bottom suffice
    // to prove that all leaves still touch the same clip. A single culled
    // leaf needs a separate visibility test, so retain the general path.
    fn visible_band(&self, old: Context, nodes: &[Stamp]) -> Option<VisibleBand> {
        let t = old.transform.translation();
        if old.transform != Affine::translate(t)
            || !integral(t.y)
            || !integral(old.origin.1)
            || !old.clip.is_finite()
        {
            return None;
        }
        let origin = Affine::translate((-self.initial_x, -self.initial_y));
        let mut band = VisibleBand {
            max_top: f64::NEG_INFINITY,
            min_bottom: f64::INFINITY,
        };
        for stamp in nodes {
            if stamp.children != 0
                || stamp.transform != Affine::IDENTITY
                || !integral(f64::from(stamp.layout.location.y) * old.scale)
                || !integral(f64::from(stamp.layout.size.height))
                || !integral(stamp.overflow.y0)
                || !integral(stamp.overflow.y1)
            {
                return None;
            }
            let node = &self.dom.as_ref().tree()[stamp.id];
            let r = self.screen_bounds(node, origin * self.node_transform(node, old.transform));
            if !r.is_finite() || Self::outside(r, old.clip) {
                return None;
            }
            band.max_top = band.max_top.max(r.y0);
            band.min_bottom = band.min_bottom.min(r.y1);
        }
        Some(band)
    }

    fn translation(
        &self,
        old: Context,
        new: Context,
        nodes: &[Stamp],
        visible: Option<VisibleBand>,
    ) -> Option<Vec2> {
        if old == new {
            return Some(Vec2::ZERO);
        }
        if (Context {
            transform: new.transform,
            ..old
        }) != new
        {
            return None;
        }
        let delta = new.transform.translation() - old.transform.translation();
        if !delta.is_finite()
            || delta.round() != delta
            || old.transform.then_translate(delta) != new.transform
        {
            return None;
        }
        if let Some(band) = visible
            && delta.x == 0.
            && integral(delta.y)
        {
            return (band.max_top + delta.y <= new.clip.y1
                && band.min_bottom + delta.y >= new.clip.y0)
                .then_some(delta);
        }
        let origin = Affine::translate((-self.initial_x, -self.initial_y));
        for stamp in nodes {
            // Nested clips can change independently as their parent moves.
            if stamp.children != 0 {
                return None;
            }
            let node = &self.dom.as_ref().tree()[stamp.id];
            let a = self.node_transform(node, old.transform);
            let b = self.node_transform(node, new.transform);
            if a.then_translate(delta) != b {
                return None;
            }
            let before = self.screen_bounds(node, origin * a);
            let after = self.screen_bounds(node, origin * b);
            if !before.is_finite()
                || !after.is_finite()
                || Self::outside(before, old.clip) != Self::outside(after, new.clip)
            {
                return None;
            }
        }
        Some(delta)
    }

    fn plain_text_root(&self, node: &apace_dom::Node) -> bool {
        node.flags.is_inline_root()
            // A marker may depend on the scroll and focus of an owner
            // outside this group, which the inline root's stamp cannot see.
            && !node.element_data().is_some_and(|el| {
                el.inline_layout_data.as_deref().is_some_and(|text| text.overflow_marker.is_some() || text.clamped_lines.is_some())
            })
            && node.before().is_none()
            && node.after().is_none()
            && !node.children.is_empty()
            && node
                .children
                .iter()
                .all(|&child| self.dom.tree()[child].is_text_node())
    }

    // Fast structural budget pre-check before touching styles or cloning Arcs.
    // Container-of-rows hierarchies exceed MAX_NODES within a few children.
    fn within_node_budget(&self, ids: &[NodeId], depth: usize, remaining: &mut usize) -> bool {
        if depth > MAX_DEPTH || ids.len() > *remaining {
            return false;
        }
        *remaining -= ids.len();
        let tree = self.dom.as_ref().tree();
        for &id in ids {
            let children = tree[id].paint_children.borrow();
            let children = children.as_deref().unwrap_or_default();
            if !children.is_empty() && !self.within_node_budget(children, depth + 1, remaining) {
                return false;
            }
        }
        true
    }

    // Preorder plus child counts captures both membership and structure.
    fn validate_group(
        &self,
        ids: &[NodeId],
        depth: usize,
        stamps: &mut Vec<Stamp>,
        index: &mut usize,
        changed: &mut bool,
    ) -> Option<()> {
        if depth > MAX_DEPTH || ids.len() + *index > MAX_NODES {
            return None;
        }
        for &id in ids {
            let node = &self.dom.as_ref().tree()[id];
            let el = node.element_data()?;
            if !el.is_static_container_tag()
                || !matches!(el.special_data, SpecialElementData::None)
                || el.list_item_data.is_some()
                || node.is_inline_with_only_block_children()
                || node.takia_position() == takia::Position::Fixed
                || self.canvas_background_node_id == Some(id)
                || node.stacking_context.as_ref().is_some_and(|sc| {
                    sc.neg_z_hoisted_children().len() != 0 || sc.pos_z_hoisted_children().len() != 0
                })
            {
                return None;
            }
            #[cfg(feature = "scrollbars")]
            if node.wants_scrollbar(takia::AbsoluteAxis::Horizontal)
                || node.wants_scrollbar(takia::AbsoluteAxis::Vertical)
            {
                return None;
            }
            let text_version = if node.flags.is_inline_root() || el.inline_layout_data.is_some() {
                // Only plain text belonging to this inline root. Styled spans,
                // pseudo content, selection and editing remain live.
                if !self.plain_text_root(node) {
                    return None;
                }
                Some(self.dom.tree().subtree_paint_version(id))
            } else {
                None
            };
            let style = node.primary_styles()?;
            let children = node.paint_children.borrow();
            let children = children.as_deref().unwrap_or_default();
            let transform = node.transform().as_deref().copied().unwrap_or_default();
            let scroll = (node.scroll_offset().x, node.scroll_offset().y);
            let same = stamps.get(*index).is_some_and(|old| {
                old.id == id
                    && old.children == children.len()
                    && Arc::ptr_eq(&old.style, &style)
                    && old.layout == *node.final_layout()
                    && old.overflow == *node.scrollable_overflow()
                    && old.transform == transform
                    && old.scroll == scroll
                    && old.text_version == text_version
                    && old.paint_background == node.paint_background()
            });
            if !same {
                if !style
                    .get_background()
                    .background_image
                    .0
                    .iter()
                    .all(|i| matches!(i, GenericImage::None))
                    || !style
                        .get_svg()
                        .mask_image
                        .0
                        .iter()
                        .all(|i| matches!(i, GenericImage::None))
                    || !style.get_effects().box_shadow.0.is_empty()
                {
                    return None;
                }
                let stamp = Stamp {
                    id,
                    children: children.len(),
                    style: (*style).clone(),
                    layout: *node.final_layout(),
                    overflow: *node.scrollable_overflow(),
                    transform,
                    scroll,
                    text_version,
                    paint_background: node.paint_background(),
                };
                if *index == stamps.len() {
                    stamps.push(stamp);
                } else {
                    stamps[*index] = stamp;
                }
                *changed = true;
            }
            *index += 1;
            if !children.is_empty() {
                self.validate_group(children, depth + 1, stamps, index, changed)?;
            }
        }
        Some(())
    }
}

impl List {
    fn record(painter: &ApaceDomPainter<'_, '_>, ids: &[NodeId], key: &Context) -> Option<Self> {
        // Isolate the layer counter and disable recursive list/fragment admission
        // while still reusing local box BezPath geometry.
        let p = painter.for_list_record();
        let mut scene = Scene::new();
        for &id in ids {
            p.render_node(&mut scene, None, id, key.transform, key.clip);
        }
        let mut clips = 0;
        let mut elements = 0;
        let mut glyphs = 0;
        for c in &scene.commands {
            elements += match c {
                Cmd::Fill(f) if matches!(f.brush, Paint::Solid(_)) => f.shape.elements().len(),
                Cmd::PushClipLayer(l) => {
                    clips += 1;
                    l.clip.elements().len()
                }
                Cmd::GlyphRun(g) if matches!(g.brush, Paint::Solid(_)) => {
                    glyphs += g.glyphs.len();
                    if glyphs > 4096 {
                        return None;
                    }
                    0
                }
                Cmd::PopLayer => 0,
                _ => return None,
            };
            if elements > MAX_PATH_ELEMENTS {
                return None;
            }
        }
        Some(Self {
            scene: std::sync::Arc::new(scene),
            clips,
            glyphs,
        })
    }
    fn replay(&self, scene: &mut impl PaintScene, delta: Vec2) {
        for c in &self.scene.commands {
            match c {
                Cmd::Fill(f) => scene.fill(
                    f.fill,
                    f.transform.then_translate(delta),
                    &f.brush,
                    f.brush_transform,
                    &f.shape,
                ),
                Cmd::PushClipLayer(l) => {
                    scene.push_clip_layer(l.fill, l.transform.then_translate(delta), &l.clip)
                }
                Cmd::GlyphRun(g) => scene.draw_glyphs(
                    &g.font_data,
                    g.font_size,
                    g.hint,
                    &g.normalized_coords,
                    g.embolden,
                    &g.style,
                    &g.brush,
                    g.brush_alpha,
                    g.transform.then_translate(delta),
                    g.glyph_transform,
                    g.glyphs.iter().copied(),
                ),
                Cmd::PopLayer => scene.pop_layer(),
                _ => unreachable!("checked at admission"),
            }
        }
    }
}

impl ApaceDomPainter<'_, '_> {
    /// An unchanged owner also guarantees the previous partition of its
    /// regular children. Skip the element-name walk on that path.
    pub(super) fn group_run(
        &self,
        owner_id: NodeId,
        ids: &[NodeId],
        version: u64,
    ) -> (usize, bool) {
        if ids.len() < 4 {
            return (ids.len(), false);
        }
        let key = (self.dom.id(), owner_id, ids[0]);
        if let Some(lists) = self.cache.and_then(|c| c.lists.as_ref())
            && let Some(entry) = lists.borrow().entries.get(&key)
            && entry.version == version
            && entry.roots <= ids.len()
        {
            return (entry.roots, true);
        }
        let is_box = |id: NodeId| {
            let node = &self.dom.tree()[id];
            // A complex inline root must not prevent adjacent boxes from
            // forming their own group. Nested nodes are still validated below.
            node.element_data().is_some_and(|e| {
                e.is_static_container_tag()
                    && ((!node.flags.is_inline_root() && e.inline_layout_data.is_none())
                        || self.plain_text_root(node))
            })
        };
        let first = is_box(ids[0]);
        // Walk unsupported runs once without allocating a transient list entry.
        let limit = if first { GROUP } else { ids.len() };
        let len = 1 + ids[1..]
            .iter()
            .take(limit - 1)
            .take_while(|&&id| is_box(id) == first)
            .count();
        (len, first && len >= 4)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn replay_group<S: PaintScene>(
        &self,
        owner_id: NodeId,
        scene: &mut S,
        sink: Option<crate::GroupSink<S>>,
        ids: &[NodeId],
        transform: Affine,
        clip: Rect,
        version: u64,
    ) -> bool {
        let Some(cache) = self.cache else {
            return false;
        };
        let Some(lists) = &cache.lists else {
            return false;
        };
        let mut lists = lists.borrow_mut();
        let key = (self.dom.id(), owner_id, ids[0]);
        let clean = lists
            .entries
            .get(&key)
            .is_some_and(|e| e.roots == ids.len() && e.version == version);
        if !clean {
            let mut budget = MAX_NODES;
            if !self.within_node_budget(ids, 0, &mut budget) {
                lists.entries.remove(&key);
                return false;
            }
        }
        let context = Context {
            transform,
            clip,
            scale: self.scale,
            origin: (self.initial_x, self.initial_y),
            viewport: (self.width, self.height),
        };
        if lists.entries.len() >= MAX_GROUPS && !lists.entries.contains_key(&key) {
            return false;
        }
        let empty = || Entry {
            context,
            nodes: Vec::new(),
            visible: None,
            version: 0,
            roots: 0,
            list: None,
            seen: false,
        };
        let Lists { entries, alternate } = &mut *lists;
        if entries.len() == MAX_GROUPS - 1 && !entries.contains_key(&key) {
            *alternate = None;
        }
        let allow_alternate = entries.len() < MAX_GROUPS;
        let stored = entries.entry(key).or_insert_with(empty);
        // Version changes can affect several groups. Only displace the group
        // whose background changed. Never trust the alternate's old version.
        if !clean
            && allow_alternate
            && stored.list.is_some()
            && stored.nodes.iter().any(|stamp| {
                self.dom
                    .tree()
                    .get(stamp.id)
                    .is_some_and(|node| node.paint_background() != stamp.paint_background)
            })
        {
            let candidate = alternate
                .take()
                .filter(|(k, _)| *k == key)
                .map_or_else(empty, |(_, entry)| entry);
            *alternate = Some((key, std::mem::replace(stored, candidate)));
        }
        let mut changed = false;
        let mut count = 0;
        if !clean
            && self
                .validate_group(ids, 0, &mut stored.nodes, &mut count, &mut changed)
                .is_none()
        {
            entries.remove(&key);
            return false;
        }
        if clean {
            count = stored.nodes.len();
        } else {
            changed |= stored.nodes.len() != count;
            stored.nodes.truncate(count);
            stored.version = version;
            stored.roots = ids.len();
        }
        stored.seen = true;
        let delta = if changed {
            None
        } else {
            self.translation(stored.context, context, &stored.nodes, stored.visible)
        };
        if delta.is_none() {
            changed = true;
            stored.context = context;
            stored.list = List::record(self, ids, &context);
            stored.visible = stored
                .list
                .as_ref()
                .and_then(|_| self.visible_band(context, &stored.nodes));
        }
        let Some(list) = &stored.list else {
            return false;
        };
        if !self.layer_manager.reserve_clips(list.clips) {
            return false;
        }
        let delta = delta.unwrap_or_default();
        if !sink.is_some_and(|submit| submit(scene, &list.scene, delta)) {
            list.replay(scene, delta);
        }
        cache.stats.update(|mut s| {
            if changed {
                s.list_builds += 1;
                s.visited += count;
            } else {
                s.list_hits += 1;
                s.version_hits += usize::from(clean);
                s.reused_glyphs += list.glyphs;
                s.skipped_elements += count;
                s.reused_commands += list.scene.commands.len();
            }
            s
        });
        true
    }
}
