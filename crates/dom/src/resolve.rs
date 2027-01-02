//! Resolve style and layout

use std::cell::RefCell;

use apace_debug_timing::apace_debug_timing;
use apace_traits::node_id::NodeId;
use kurbo::{Affine, Rect};
use parley::LayoutContext;
#[cfg(feature = "parallel-construct")]
use rayon::prelude::*;
use selectors::Element as _;
use style::dom::TDocument;

// FIXME: static thread_local FontCtx isn't necessarily correct in multi-document context.
// Should use thread_local crate with ThreadLocal value store in the Document.
thread_local! {
    pub(crate) static LAYOUT_CTX: RefCell<Option<Box<LayoutContext<TextBrush>>>> = const { RefCell::new(None) };
}

use takia::AvailableSpace;

use crate::BaseDocument;
use crate::document::DocumentFlags;
use crate::layout::LayoutPassState;
use crate::layout::construct::{
    ConstructionTask, ConstructionTaskData, ConstructionTaskResult, ConstructionTaskResultData,
    LayoutChildren, collect_layout_children,
};
use crate::layout::damage::{ALL_DAMAGE, CONSTRUCT_BOX, CONSTRUCT_DESCENDENT, CONSTRUCT_FC};
use crate::layout::inline::build_inline_layout_into;
use crate::node::TextBrush;
use crate::profile::Phase;

impl BaseDocument {
    /// Restyle the tree and then relayout it.
    pub fn resolve(&mut self, current_time_for_animations: f64) {
        use style::invalidation::element::restyle_hints::RestyleHint;
        use style::values::computed::ContainerType;

        // Nested queries can change a descendant container on the next pass.
        // Bound the work even for cyclic or oscillating intrinsic sizes.
        for pass in 0..8 {
            self.resolve_pass(current_time_for_animations);
            if pass == 7 {
                self.nodes.query_sizes.clear();
                break;
            }
            let mut changes = std::mem::take(&mut self.nodes.query_sizes);
            let mut dirty = false;
            for (id, old) in changes.drain() {
                let Some(node) = self.nodes.get(id) else {
                    continue;
                };
                let Some(style) = node.primary_styles() else {
                    continue;
                };
                let size = node.unrounded_layout().content_box_size();
                let axes = *style.get_box().get_container_type();
                let changed = if axes.intersects(ContainerType::SIZE) {
                    old != size
                } else if style.writing_mode.is_vertical() {
                    old.height != size.height
                } else {
                    old.width != size.width
                };
                drop(style);
                if changed {
                    self.nodes[id].set_restyle_hint(RestyleHint::restyle_subtree());
                    dirty = true;
                }
            }
            self.nodes.query_sizes = changes;
            if !dirty {
                break;
            }
        }
    }

    fn resolve_pass(&mut self, current_time_for_animations: f64) {
        if TDocument::as_node(&self.root_node())
            .first_element_child()
            .is_none()
        {
            #[cfg(feature = "tracing")]
            tracing::warn!("No DOM - not resolving");
            return;
        }

        // Process messages that have been sent to our message channel (e.g. loaded resource)
        self.handle_messages();

        // While render-blocking resources (e.g. stylesheets linked from the `<head>`) are
        // still loading, don't resolve styles or layout (matching how browsers block
        // rendering). Resolving styles before the document's stylesheets have loaded would
        // give elements computed styles based on an incomplete cascade, and a later restyle
        // (once the stylesheet loads) would treat those as genuine "before-change styles",
        // spuriously starting CSS transitions from unstyled values. See issue #689.
        //
        // `handle_messages` above must still run so that loaded resources are ingested and
        // this state can clear.
        if self.has_pending_critical_resources() {
            return;
        }

        self.resolve_scroll_animation();

        // Drop scrollbar-activity entries whose fade-out has finished (also
        // sheds entries for removed nodes).
        {
            use crate::node::scrollbar::{FADE_DELAY, FADE_DURATION};
            self.scrollbar_activity
                .retain(|_, last| last.elapsed() < FADE_DELAY + FADE_DURATION);
        }

        let root_node_id = self.root_element().id;
        apace_debug_timing!(timer, feature = "log-phase-times");

        // Apply any device changes (viewport resize, zoom, color-scheme, etc)
        // accumulated since the last resolve as a single device rebuild.
        let style_span = self.profile_span(Phase::Style);
        self.flush_pending_device_changes();

        // we need to resolve stylist first since it will need to drive our layout bits
        self.resolve_stylist(current_time_for_animations);
        drop(style_span);
        timer.record_time("style");

        // Non-incremental mode is "every node is damaged every frame": mark the
        // whole tree and let the same damage pipeline reconstruct and relayout
        // everything.
        let damage_span = self.profile_span(Phase::Damage);
        if !self.incremental_layout {
            self.mark_all_damaged();
            timer.record_time("mark_all");
        }

        // Propagate damage flags (from mutation and restyles) up and down the tree
        self.propagate_damage_flags(root_node_id);
        drop(damage_span);
        timer.record_time("damage");

        // Fix up tree for layout (insert anonymous blocks as necessary, etc)
        let construct_span = self.profile_span(Phase::Construct);
        let clean = self.incremental_layout
            && self.nodes.rounded_root == Some(root_node_id)
            && self.top_layers.is_empty()
            && self.root_node().damage().is_some_and(|d| d.is_empty())
            && self.nodes[root_node_id].damage().is_some();
        if !clean {
            self.resolve_layout_children();
        }
        #[cfg(debug_assertions)]
        self.assert_layout_parents_consistent();
        drop(construct_span);
        timer.record_time("construct");

        let post_construct_span = self.profile_span(Phase::PostConstruct);
        self.resolve_deferred_tasks();
        // Flush background/mask images from style to dedicated storage on the
        // nodes whose style changed (queued by the style traversal and by
        // pseudo-element box construction), fetching any not-yet-loaded images.
        self.flush_pending_style_images();
        drop(post_construct_span);
        timer.record_time("pconstruct");

        // Next we resolve layout with the data resolved by stlist
        let layout_span = self.profile_span(Phase::BoxLayout);
        let reused_layout = self.resolve_layout_impl(root_node_id);
        // Transform resolution, paint-tree updates and damage cleanup borrow
        // nodes mutably but leave Takia's boxes and layout topology intact.
        let rounded_root = self.nodes.rounded_root.take();
        drop(layout_span);
        timer.record_time("layout");
        let resolve_all = self.flags.contains(DocumentFlags::RESOLVE_ALL_TRANSFORMS);
        let root_empty = self.root_node().damage().is_some_and(|d| d.is_empty())
            && !self.root_node().has_damaged_descendants()
            && self.nodes[root_node_id]
                .damage()
                .is_some_and(|d| d.is_empty())
            && !self.nodes[root_node_id].has_damaged_descendants();
        let geometry_unchanged = clean && reused_layout && root_empty && !resolve_all;
        if !geometry_unchanged {
            self.nodes.bump_geometry_generation();
        }

        if geometry_unchanged && self.focus_node_id.is_none() {
            self.nodes.rounded_root = rounded_root;
        } else {
            // Resolve transforms
            let transform_span = self.profile_span(Phase::Transforms);
            self.flags.remove(DocumentFlags::RESOLVE_ALL_TRANSFORMS);
            self.resolve_transforms(root_node_id, resolve_all);
            for index in 0..self.top_layers.len() {
                if !self.top_layer_is_rendered(self.top_layers[index].node_id) {
                    continue;
                }
                self.resolve_transforms(self.top_layers[index].node_id, resolve_all);
            }
            timer.record_time("transform");
            // Only the current editor needs caret scrolling/IME placement after
            // value, purpose, DPI or viewport changes. Never walk all inputs.
            if let Some(focus) = self.focus_node_id {
                self.clamp_text_input_scroll(focus);
            }
            drop(transform_span);

            // Build paint children / stacking contexts for damaged subtrees. Runs
            // after layout and transforms so that stacking-context roots created by
            // this frame's transforms are picked up, and before damage is cleared.
            let paint_tree_span = self.profile_span(Phase::PaintTree);
            self.build_paint_tree(root_node_id);
            for index in 0..self.top_layers.len() {
                if !self.top_layer_is_rendered(self.top_layers[index].node_id) {
                    continue;
                }
                self.build_paint_tree(self.top_layers[index].node_id);
            }
            drop(paint_tree_span);
            timer.record_time("paint_tree");

            // Clear all damage and dirty flags, walking only subtrees which are
            // marked as (potentially) containing damage.
            let doc_node_id = self.root_node().id;
            let cleanup_span = self.profile_span(Phase::Cleanup);
            self.clear_damage_and_dirty_flags(doc_node_id);
            self.nodes.rounded_root = rounded_root;
            drop(cleanup_span);
            timer.record_time("c_damage");
        }

        // Re-resolve the hover node from the pointer position against the fresh
        // layout. This must run *after* the damage/dirty flags are cleared
        // above, so that the restyle hint and ancestor `dirty_descendants`
        // flags set by any resulting hover change survive into the next resolve
        // pass (the clearing loop would otherwise wipe them). Any resulting
        // restyle is picked up on the next resolve pass; a redraw is requested
        // if the hovered node actually changes.
        let hover_span = self.profile_span(Phase::Hover);
        self.refresh_hover();
        drop(hover_span);

        let subdocuments_span = self.profile_span(Phase::Subdocuments);
        let mut subdoc_is_animating = false;
        for &node_id in &self.sub_document_nodes {
            let node = &mut self.nodes[node_id];
            // The child viewport starts inside the host's border and padding.
            // Final edges are snapped to device pixels. Round away any error
            // from converting the content box back through CSS coordinates.
            let size = node.final_layout().content_box_size();
            if let Some(mut sub_doc) = node.subdoc_mut().map(|doc| doc.inner_mut()) {
                // Set viewport
                // viewport_mut handles change detection. So we just unconditionally set the values;
                let mut sub_viewport = sub_doc.viewport_mut();
                sub_viewport.hidpi_scale = self.viewport.hidpi_scale;
                sub_viewport.zoom = self.viewport.zoom;
                sub_viewport.color_scheme = self.viewport.color_scheme;

                let viewport_scale = self.viewport.scale();
                sub_viewport.window_size = (
                    (size.width * viewport_scale).round() as u32,
                    (size.height * viewport_scale).round() as u32,
                );
                drop(sub_viewport);

                sub_doc.resolve(current_time_for_animations);

                subdoc_is_animating |= sub_doc.is_animating();
            }
        }
        self.subdoc_is_animating = subdoc_is_animating;
        drop(subdocuments_span);
        timer.record_time("subdocs");

        #[cfg(feature = "log-phase-times")]
        timer.print_times(&format!("Resolve({}): ", self.id()));
    }

    fn resolve_transforms(&mut self, node_id: NodeId, resolve_all: bool) -> Rect {
        if !self.nodes.contains_key(node_id) {
            return Rect::ZERO;
        }

        let scale = self.viewport.scale_f64();

        // Damage propagation follows DOM parents and can bypass anonymous boxes.
        if !resolve_all
            && !self.nodes[node_id].is_anonymous()
            && !self.nodes[node_id]
                .damage()
                .map(|d| d.contains(style::selector_parser::RestyleDamage::RECALCULATE_OVERFLOW))
                .unwrap_or(false)
        {
            let node = &self.nodes[node_id];
            let location = node.final_layout().location.map(|v| v as f64 * scale);

            let mut transform = Affine::translate((location.x, location.y));
            if let Some(t) = node.transform().as_deref() {
                transform *= *t
            }

            let overflow = *node.scrollable_overflow();
            return transform.transform_rect_bbox(overflow);
        }

        let transform = self.nodes[node_id].set_transform(scale as f32);

        let w = self.nodes[node_id].final_layout().size.width as f64 * scale;
        let h = self.nodes[node_id].final_layout().size.height as f64 * scale;
        let mut overflow = Rect::new(0.0, 0.0, w, h);

        let layout_children = std::mem::take(self.nodes[node_id].layout_children.get_mut());

        if let Some(ref children) = layout_children {
            for &child_id in children {
                // Out-of-flow children are laid out relative to their containing
                // block, not their DOM parent: they are visited (and their overflow
                // accounted for) via the containing block's hoisted list below.
                if self.nodes[child_id].is_out_of_flow() {
                    continue;
                }
                let child_rect_in_self = self.resolve_transforms(child_id, resolve_all);
                overflow = overflow.union(child_rect_in_self);
            }
        }
        let hoisted_children =
            std::mem::take(&mut *self.nodes[node_id].hoisted_children.borrow_mut());
        for &child_id in &hoisted_children {
            if !self.nodes.contains_key(child_id) {
                continue;
            }
            let child_rect_in_self = self.resolve_transforms(child_id, resolve_all);
            overflow = overflow.union(child_rect_in_self);
        }
        *self.nodes[node_id].hoisted_children.borrow_mut() = hoisted_children;
        for pseudo in [self.nodes[node_id].before(), self.nodes[node_id].after()] {
            let Some(pseudo) = pseudo else { continue };
            if self.nodes[pseudo].is_out_of_flow() {
                continue;
            }
            let child_rect_in_self = self.resolve_transforms(pseudo, resolve_all);
            overflow = overflow.union(child_rect_in_self);
        }

        *self.nodes[node_id].scrollable_overflow_mut() = overflow;
        *self.nodes[node_id].layout_children.get_mut() = layout_children;

        let scaled_x = self.nodes[node_id].final_layout().location.x as f64 * scale;
        let scaled_y = self.nodes[node_id].final_layout().location.y as f64 * scale;

        let full = if let Some(t) = transform {
            Affine::translate((scaled_x, scaled_y)) * t
        } else {
            Affine::translate((scaled_x, scaled_y))
        };

        full.transform_rect_bbox(overflow)
    }

    /// Ensure that the layout_children field is populated for all nodes
    pub fn resolve_layout_children(&mut self) {
        self.nodes.rounded_root = None;
        resolve_layout_children_recursive(self, self.root_node().id);
        for index in 0..self.top_layers.len() {
            let id = self.top_layers[index].node_id;
            if !self.top_layer_is_rendered(id) {
                continue;
            }
            resolve_layout_children_recursive(self, id);
            self.nodes[id].layout_parent.set(None);
            self.nodes[id].oof_containing_block.set(None);
        }

        fn resolve_layout_children_recursive(doc: &mut BaseDocument, node_id: NodeId) {
            // Anonymous blocks and pseudo-elements can be removed from the slab
            // between render passes. Bail out rather than panicking on a stale key.
            if doc.nodes.get(node_id).is_none() {
                return;
            }

            let mut damage = doc.nodes[node_id].damage().unwrap_or(ALL_DAMAGE);
            let _flags = doc.nodes[node_id].flags;

            if damage.intersects(CONSTRUCT_FC | CONSTRUCT_BOX) {
                //} || flags.contains(NodeFlags::IS_INLINE_ROOT) {

                // Deallocate the anonymous blocks created for this node in the
                // previous construction round. They live only in the slab, so
                // reconstructing without freeing them would leak a slab entry per
                // anonymous block per reconstruction.
                let old_anonymous_blocks = std::mem::take(&mut doc.nodes[node_id].anonymous_blocks);
                for anon_id in old_anonymous_blocks {
                    doc.deallocate_anonymous_block(anon_id);
                }

                let mut collected = LayoutChildren::default();
                collect_layout_children(doc, node_id, &mut collected);
                let mut layout_children = collected.children;
                layout_children.retain(|id| !doc.nodes[*id].flags.is_top_layer());
                doc.nodes[node_id].anonymous_blocks = collected.anonymous_blocks;

                // Recurse into newly collected layout children
                for child_id in layout_children.iter().copied() {
                    resolve_layout_children_recursive(doc, child_id);
                    doc.nodes[child_id].layout_parent.set(Some(node_id));
                    let cleared = CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX;
                    if doc.nodes[child_id]
                        .damage()
                        .is_some_and(|d| d.intersects(cleared))
                    {
                        doc.nodes[child_id].remove_damage(cleared);
                    }
                }

                *doc.nodes[node_id].layout_children.borrow_mut() = Some(layout_children.clone());
                // *doc.nodes[node_id].paint_children.borrow_mut() = Some(layout_children);

                damage.remove(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
                // damage.insert(RestyleDamage::RELAYOUT | RestyleDamage::REPAINT);
            } else {
                // if damage.contains(CONSTRUCT_DESCENDENT) {
                let layout_children = doc.nodes[node_id].layout_children.borrow_mut().take();
                if let Some(layout_children) = layout_children {
                    for child_id in layout_children.iter().copied() {
                        // Anonymous blocks and pseudo-elements can be removed from the
                        // slab between render passes; skip stale IDs.
                        if !doc.nodes.contains_key(child_id) {
                            continue;
                        }
                        resolve_layout_children_recursive(doc, child_id);
                        doc.nodes[child_id].layout_parent.set(Some(node_id));
                    }

                    *doc.nodes[node_id].layout_children.borrow_mut() = Some(layout_children);
                }

                // damage.remove(CONSTRUCT_DESCENDENT);
                // damage.insert(RestyleDamage::RELAYOUT | RestyleDamage::REPAINT);
            }

            // Avoid a mutable tree access on every clean node on every resolve.
            if doc.nodes[node_id].damage() != Some(damage) {
                doc.nodes[node_id].set_damage(damage);
            }
        }
    }

    /// Every layout child must point back at its container via
    /// `layout_parent`, which `propagate_damage_flags` relies on to reach
    /// anonymous boxes.
    #[cfg(debug_assertions)]
    fn assert_layout_parents_consistent(&self) {
        use crate::node::NodeFlags;

        for (parent_id, node) in self.nodes.iter() {
            if !node.flags.contains(NodeFlags::IS_IN_DOCUMENT) {
                continue;
            }
            let Some(children) = node.layout_children.borrow().clone() else {
                continue;
            };
            for child_id in children {
                let Some(child) = self.nodes.get(child_id) else {
                    panic!("layout child {child_id:?} of {parent_id:?} is not in the slab");
                };
                debug_assert_eq!(
                    child.layout_parent.get(),
                    Some(parent_id),
                    "layout_parent of {child_id:?} does not point at its layout container {parent_id:?}"
                );
            }
        }
    }

    pub fn resolve_deferred_tasks(&mut self) {
        if self.deferred_construction_nodes.is_empty() {
            return;
        }
        let mut deferred_construction_nodes = std::mem::take(&mut self.deferred_construction_nodes);

        // Deduplicate deferred tasks by node_id to avoid redundant work
        deferred_construction_nodes.sort_unstable_by_key(|task| task.node_id);
        deferred_construction_nodes.dedup_by_key(|task| task.node_id);

        #[cfg(feature = "parallel-construct")]
        let iter = deferred_construction_nodes.into_par_iter();
        #[cfg(not(feature = "parallel-construct"))]
        let iter = deferred_construction_nodes.into_iter();

        let results: Vec<ConstructionTaskResult> = iter
            .map(|task: ConstructionTask| match task.data {
                ConstructionTaskData::InlineLayout(mut layout) => {
                    #[cfg(feature = "parallel-construct")]
                    let mut layout_ctx = LAYOUT_CTX
                        .take()
                        .unwrap_or_else(|| Box::new(LayoutContext::new()));
                    #[cfg(feature = "parallel-construct")]
                    let layout_ctx_mut = &mut layout_ctx;

                    #[cfg(feature = "parallel-construct")]
                    let mut font_ctx = self
                        .thread_font_contexts
                        .get_or(|| RefCell::new(Box::new(self.font_ctx.lock().unwrap().clone())))
                        .borrow_mut();
                    #[cfg(feature = "parallel-construct")]
                    let font_ctx_mut = &mut *font_ctx;

                    #[cfg(not(feature = "parallel-construct"))]
                    let layout_ctx_mut = &mut self.layout_ctx;
                    #[cfg(not(feature = "parallel-construct"))]
                    let font_ctx_mut = &mut *self.font_ctx.lock().unwrap();

                    layout.content_widths = None;
                    build_inline_layout_into(
                        &self.nodes,
                        layout_ctx_mut,
                        font_ctx_mut,
                        &mut layout,
                        self.viewport.scale(),
                        task.node_id,
                        self.profile.as_ref(),
                    );

                    #[cfg(feature = "parallel-construct")]
                    {
                        LAYOUT_CTX.set(Some(layout_ctx));
                    }

                    // If layout doesn't contain any inline boxes, then it is safe to populate the
                    // content_widths cache during this parallelized stage.
                    // if layout.layout.inline_boxes().is_empty() {
                    //     layout.content_widths();
                    // }

                    ConstructionTaskResult {
                        node_id: task.node_id,
                        data: ConstructionTaskResultData::InlineLayout(layout),
                    }
                }
            })
            .collect();

        for result in results {
            match result.data {
                ConstructionTaskResultData::InlineLayout(layout) => {
                    self.nodes[result.node_id].clear_layout_cache();
                    self.nodes[result.node_id]
                        .element_data_mut()
                        .unwrap()
                        .inline_layout_data = Some(layout);
                }
            }
        }

        self.deferred_construction_nodes.clear();
    }

    /// Walk the nodes now that they're properly styled and transfer their styles to the takia style
    /// system
    ///
    /// TODO: update takia to use an associated type instead of slab key
    /// TODO: update takia to support traited styles so we don't even need to rely on takia for
    /// storage
    pub fn resolve_layout(&mut self) {
        self.resolve_layout_impl(self.root_element().id);
    }

    // Rounding can restore the same root ID after changing descendant boxes.
    // Report reuse before that marker is restored.
    fn resolve_layout_impl(&mut self, root_id: NodeId) -> bool {
        let size = self.stylist.device().au_viewport_size();
        #[cfg(not(feature = "writing-mode"))]
        let au_size = (size.width.0, size.height.0);
        #[cfg(not(feature = "writing-mode"))]
        if self.incremental_layout
            && self.top_layers.is_empty()
            && self.nodes.rounded_root == Some(root_id)
            && self.nodes.rounded_viewport == Some(au_size)
        {
            return true;
        }

        let available_space = takia::Size {
            width: AvailableSpace::Definite(size.width.to_f32_px()),
            height: AvailableSpace::Definite(size.height.to_f32_px()),
        };

        let root_element_id = crate::takia_node_id(root_id);
        let layers: Vec<_> = self
            .top_layers
            .iter()
            .map(|layer| layer.node_id)
            .filter(|id| self.top_layer_is_rendered(*id))
            .collect();

        // println!("\n\nRESOLVE LAYOUT\n===========\n");

        let mut state = LayoutPassState::new(self);
        #[cfg(feature = "writing-mode")]
        let available_space = {
            state.layout_wm = state.layout_wm_of(crate::dom_node_id(root_element_id));
            if state.layout_wm.is_vertical() {
                available_space.transpose()
            } else {
                available_space
            }
        };
        takia::compute_root_layout(&mut state, root_element_id, available_space);
        #[cfg(feature = "writing-mode")]
        let reused = {
            state.physicalise_and_round_layout(root_element_id);
            false
        };
        #[cfg(not(feature = "writing-mode"))]
        let reused = {
            let root = crate::dom_node_id(root_element_id);
            let single = state.incremental_layout && state.top_layers.is_empty();
            let reused = single && state.nodes.rounded_root == Some(root);
            if !reused {
                state.nodes.rounded_root = None;
                state.nodes.rounded_viewport = None;
                takia::round_layout(&mut state, root_element_id);
                state.nodes.rounded_root = single.then_some(root);
                state.nodes.rounded_viewport = single.then_some(au_size);
            }
            reused
        };
        for id in layers {
            let id = crate::takia_node_id(id);
            #[cfg(feature = "writing-mode")]
            {
                state.layout_wm = state.layout_wm_of(crate::dom_node_id(id));
            }
            #[cfg(feature = "writing-mode")]
            let layer_space = if state.layout_wm.is_vertical() {
                takia::Size {
                    width: AvailableSpace::Definite(size.height.to_f32_px()),
                    height: AvailableSpace::Definite(size.width.to_f32_px()),
                }
            } else {
                takia::Size {
                    width: AvailableSpace::Definite(size.width.to_f32_px()),
                    height: AvailableSpace::Definite(size.height.to_f32_px()),
                }
            };
            #[cfg(not(feature = "writing-mode"))]
            let layer_space = available_space;
            takia::compute_root_layout(&mut state, id, layer_space);
            #[cfg(feature = "writing-mode")]
            state.physicalise_and_round_layout(id);
            #[cfg(not(feature = "writing-mode"))]
            takia::round_layout(&mut state, id);
        }

        // println!("\n\n");
        // takia::print_tree(self, root_node_id)
        reused
    }
}
