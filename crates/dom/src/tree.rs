//! Versioned storage for the nodes of the DOM tree.

use std::ops::{Index, IndexMut};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use apace_traits::node_id::NodeId;
use slotmap::{Key as _, KeyData, SlotMap};

use crate::Node;

slotmap::new_key_type! {
    /// The internal [`slotmap`] key for node storage. Only used at the
    /// storage boundary: all public APIs use [`NodeId`].
    struct NodeKey;
}

#[inline(always)]
fn to_key(id: NodeId) -> NodeKey {
    NodeKey::from(KeyData::from_ffi(id.as_u64()))
}

#[inline(always)]
fn to_id(key: NodeKey) -> NodeId {
    NodeId::from_u64(key.data().as_ffi())
}

/// The versioned map in which the nodes of the DOM tree are stored, backed by
/// a [`slotmap::SlotMap`].
///
/// Nodes are addressed by [`NodeId`], which carries the slot's version in
/// addition to its index: when a node is dropped and its slot reused, ids
/// referring to the dropped node no longer resolve ([`NodeTree::get`] returns
/// `None`, and indexing panics) instead of aliasing the new occupant.
pub struct NodeTree {
    map: SlotMap<NodeKey, Node>,
    // A box can be laid out more than once in one pass. Compare against the
    // first size, before any of the intermediate measurements.
    pub(crate) query_sizes: std::collections::HashMap<NodeId, takia::Size<f32>>,
    /// Bumped whenever box geometry may have moved (layout ran or a scroll
    /// offset changed). Values derived from `final_layout()` (e.g. hoisted
    /// paint child offsets) are memoised against it. Starts at 1 so that a
    /// stamp of 0 is never current.
    geometry_generation: AtomicU64,
    // Coalesce writes between observations. Only painting opts into tracking.
    paint_observed: AtomicBool,
    paint_epoch: u64,
    /// Scale used by layout styles to resolve device-pixel border widths.
    pub(crate) layout_scale: f32,
    // Last single root rounded by Takia and its viewport size in app units.
    // A mutable node reference can change either layout, so only narrow writes
    // can preserve this proof.
    pub(crate) rounded_root: Option<NodeId>,
    #[cfg(not(feature = "writing-mode"))]
    pub(crate) rounded_viewport: Option<(i32, i32)>,
    /// Scroll offset of the viewport (the root element scrolls the viewport,
    /// so its offset lives here rather than on the node).
    viewport_scroll: crate::Point<f64>,
}

impl NodeTree {
    pub(crate) fn new(layout_scale: f32) -> Self {
        Self {
            map: SlotMap::with_key(),
            geometry_generation: AtomicU64::new(1),
            paint_observed: AtomicBool::new(false),
            paint_epoch: 0,
            layout_scale,
            query_sizes: Default::default(),
            rounded_root: None,
            #[cfg(not(feature = "writing-mode"))]
            rounded_viewport: None,
            viewport_scroll: crate::Point::ZERO,
        }
    }

    pub fn viewport_scroll(&self) -> crate::Point<f64> {
        self.viewport_scroll
    }

    /// Memoised paint geometry may depend on the viewport scroll, so this
    /// bumps the geometry generation like any other scroll write.
    pub(crate) fn set_viewport_scroll(&mut self, scroll: crate::Point<f64>) {
        self.viewport_scroll = scroll;
        self.bump_geometry_generation();
    }

    /// See the `geometry_generation` field.
    pub fn geometry_generation(&self) -> u64 {
        self.geometry_generation.load(Ordering::Relaxed)
    }

    pub(crate) fn bump_geometry_generation(&self) {
        self.geometry_generation.fetch_add(1, Ordering::Relaxed);
    }

    /// Version of this node and its regular paint descendants. Compare only
    /// within the same document and generational node identity. This tracks
    /// resolved tree writes, not external resources, selection or viewport.
    pub fn subtree_paint_version(&self, id: NodeId) -> u64 {
        self.paint_observed.store(true, Ordering::Relaxed);
        self[id].paint_version
    }

    /// Version of all observed node writes in this tree. External paint
    /// inputs, including viewport scrolling, must be checked separately.
    pub fn paint_epoch(&self) -> u64 {
        self.paint_observed.store(true, Ordering::Relaxed);
        self.paint_epoch
    }

    fn write_epoch(&mut self) -> u64 {
        if std::mem::take(self.paint_observed.get_mut()) {
            self.paint_epoch = self
                .paint_epoch
                .checked_add(1)
                .expect("paint version exhausted");
        }
        self.paint_epoch
    }

    // Mutable node access is conservative. Each ancestor is visited at most
    // once per observed epoch, including when many siblings change together.
    fn invalidate_paint(&mut self, id: NodeId) {
        let version = self.write_epoch();
        if version == 0 {
            return;
        }
        let mut next = Some(id);
        while let Some(node) = next.and_then(|id| self.map.get_mut(to_key(id))) {
            if node.paint_version == version {
                break;
            }
            node.paint_version = version;
            next = node.paint_parent.or(node.parent);
        }
    }

    /// The number of live nodes in the map.
    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// Whether `id` resolves to a live node.
    pub fn contains_key(&self, id: NodeId) -> bool {
        self.map.contains_key(to_key(id))
    }

    /// Get a reference to the node with the given id, if it is still live.
    pub fn get(&self, id: NodeId) -> Option<&Node> {
        self.map.get(to_key(id))
    }

    /// Get a mutable reference to the node with the given id, if it is still live.
    pub fn get_mut(&mut self, id: NodeId) -> Option<&mut Node> {
        self.rounded_root = None;
        self.invalidate_paint(id);
        self.map.get_mut(to_key(id))
    }

    // Intermediate Takia coordinates are rewritten during layout. Painting
    // depends on the final rounded layout and resolved overflow instead.
    pub(crate) fn set_unrounded_layout(&mut self, id: NodeId, layout: takia::Layout) {
        // Even on a cache hit Takia rewrites the root box.
        if self.rounded_root != Some(id) || *self[id].unrounded_layout() != layout {
            self.rounded_root = None;
        }
        let node = &self[id];
        let old = node.unrounded_layout().content_box_size();
        if old != layout.content_box_size()
            && node.primary_styles().is_some_and(|style| {
                style
                    .get_box()
                    .get_container_type()
                    .is_size_container_type()
            })
        {
            self.query_sizes.entry(id).or_insert(old);
        }
        let data = self.map[to_key(id)].layout_data_mut();
        data.unrounded_layout = layout;
        data.clamped_out = false;
    }

    // Only invalidate the regular paint chain. The host color has no
    // selector, geometry or layout dependencies.
    pub(crate) fn set_paint_background(
        &mut self,
        id: NodeId,
        rgba: Option<[u8; 4]>,
    ) -> Option<bool> {
        let node = self.map.get_mut(to_key(id))?;
        if !node.is_element() {
            return None;
        }
        if node.paint_background == rgba {
            return Some(false);
        }
        node.paint_background = rgba;
        self.invalidate_paint(id);
        Some(true)
    }

    // Scrolling affects paint and geometry, never the rounded boxes.
    pub(crate) fn scroll_offset_mut(&mut self, id: NodeId) -> Option<&mut crate::Point<f64>> {
        self.invalidate_paint(id);
        Some(self.map.get_mut(to_key(id))?.scroll_offset_mut())
    }

    /// Insert a node constructed with knowledge of its own id.
    pub(crate) fn insert_with_key(&mut self, f: impl FnOnce(NodeId) -> Node) -> NodeId {
        self.rounded_root = None;
        self.write_epoch();
        to_id(self.map.insert_with_key(|key| f(to_id(key))))
    }

    /// Remove the node with the given id, returning it if it was still live.
    pub(crate) fn remove(&mut self, id: NodeId) -> Option<Node> {
        self.rounded_root = None;
        self.invalidate_paint(id);
        self.map.remove(to_key(id))
    }

    /// Iterate over all live `(NodeId, &Node)` pairs.
    pub fn iter(&self) -> impl Iterator<Item = (NodeId, &Node)> {
        self.map.iter().map(|(key, node)| (to_id(key), node))
    }

    /// Iterate over all live `(NodeId, &mut Node)` pairs.
    pub fn iter_mut(&mut self) -> impl Iterator<Item = (NodeId, &mut Node)> {
        self.rounded_root = None;
        let epoch = self.write_epoch();
        // An iterator may be dropped early, so invalidate all ancestors upfront.
        if epoch != 0 {
            for node in self.map.values_mut() {
                node.paint_version = epoch;
            }
        }
        self.map.iter_mut().map(|(key, node)| (to_id(key), node))
    }
}

impl Index<NodeId> for NodeTree {
    type Output = Node;

    #[track_caller]
    #[inline]
    fn index(&self, id: NodeId) -> &Node {
        &self.map[to_key(id)]
    }
}

impl IndexMut<NodeId> for NodeTree {
    #[track_caller]
    #[inline]
    fn index_mut(&mut self, id: NodeId) -> &mut Node {
        self.rounded_root = None;
        self.invalidate_paint(id);
        &mut self.map[to_key(id)]
    }
}
