use std::cell::{Cell, RefCell};
use std::collections::VecDeque;

use anyrender::PaintScene;
use apace_dom::BaseDocument;
use kurbo::BezPath;

use super::background::BoxModelBox;
use super::display_list::Lists;
use super::fragment::Fragments;
use crate::kurbo_css::CssBox;

/// CPU paint work on the last call, including any nested documents.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PaintStats {
    /// Element traversal entries, including early returns.
    pub visited: usize,
    /// Elements rejected by the viewport or ancestor scrollport.
    pub culled_by_clip: usize,
    /// Reused local solid-background paths, including within this frame.
    pub path_hits: usize,
    /// Newly built solid-background paths.
    pub path_builds: usize,
    /// Subset of builds that bypassed lookup after sustained misses.
    pub path_bypasses: usize,
    /// Decorations reused without constructing background and border commands.
    pub fragment_hits: usize,
    pub fragment_builds: usize,
    pub fragment_retired: usize,
    pub reused_commands: usize,
    /// Validated groups replayed from a previous paint.
    pub list_hits: usize,
    /// Groups recorded during this paint.
    pub list_builds: usize,
    /// Paint nodes validated without invoking the element painter.
    pub skipped_elements: usize,
    pub list_retired: usize,
    /// Groups whose dependency walk was skipped using a DOM paint version.
    pub version_hits: usize,
    /// Glyphs replayed from retained runs, excluding live text painting.
    pub reused_glyphs: usize,
}

struct Entry {
    frame: CssBox,
    clip: BoxModelBox,
    path: BezPath,
}

// Keep a small working set of common card/button shapes, independent of DOM size.
const MAX_PATHS: usize = 16;
const MISS_LIMIT: usize = MAX_PATHS * 2;

/// Per-window local geometry and selected resource-free decorations.
/// The current traversal determines compositing order and transforms.
#[derive(Default)]
pub struct PaintCache {
    paths: RefCell<VecDeque<Entry>>,
    pub(super) stats: Cell<PaintStats>,
    pub(super) fragments: RefCell<Fragments>,
    misses: Cell<usize>,
    list_misses: Cell<usize>,
    pub(super) lists: Option<RefCell<Lists>>,
}

impl PaintCache {
    pub fn stats(&self) -> PaintStats {
        self.stats.get()
    }

    /// Number of cached shapes and their logical path element bytes.
    /// Excludes spare capacity, keys, allocator overhead and GPU resources.
    pub fn path_storage(&self) -> (usize, usize) {
        let paths = self.paths.borrow();
        let bytes = paths.iter().map(|p| size_of_val(p.path.elements())).sum();
        (paths.len(), bytes)
    }

    /// Retained decorations and their logical path element bytes. As with
    /// path_storage, this excludes allocation overhead, styles and keys.
    pub fn fragment_storage(&self) -> (usize, usize) {
        self.fragments.borrow().storage()
    }

    /// Retain command lists for bounded groups of resource-free box subtrees.
    pub fn with_display_lists() -> Self {
        Self {
            lists: Some(Default::default()),
            ..Self::default()
        }
    }

    /// Number of groups and retained drawing commands, including clips.
    pub fn list_storage(&self) -> (usize, usize) {
        self.lists.as_ref().map_or((0, 0), |l| l.borrow().storage())
    }

    pub fn clear(&mut self) {
        *self = if self.lists.is_some() {
            Self::with_display_lists()
        } else {
            Self::default()
        };
    }

    /// Like [`crate::paint_scene`], retaining reusable geometry across frames.
    #[allow(clippy::too_many_arguments)]
    pub fn paint(
        &mut self,
        scene: &mut impl PaintScene,
        doc: &mut BaseDocument,
        scale: f64,
        width: u32,
        height: u32,
        x_offset: u32,
        y_offset: u32,
    ) {
        self.paint_with_groups(scene, doc, scale, width, height, x_offset, y_offset, None);
    }

    /// Offer validated, balanced groups to a renderer before ordinary replay.
    #[allow(clippy::too_many_arguments)]
    pub fn paint_with_groups<S: PaintScene>(
        &mut self,
        scene: &mut S,
        doc: &mut BaseDocument,
        scale: f64,
        width: u32,
        height: u32,
        x_offset: u32,
        y_offset: u32,
        sink: Option<crate::GroupSink<S>>,
    ) {
        self.stats.set(PaintStats::default());
        self.misses.set(0);
        self.list_misses.set(0);
        self.fragments.get_mut().begin();
        if let Some(lists) = &mut self.lists {
            lists.get_mut().begin();
        }
        crate::paint_inner(
            scene,
            doc,
            scale,
            width,
            height,
            x_offset,
            y_offset,
            Some(self),
            sink,
        );
        self.stats.get_mut().fragment_retired = self.fragments.get_mut().finish();
        if let Some(lists) = &mut self.lists {
            self.stats.get_mut().list_retired = lists.get_mut().finish();
        }
    }

    pub(super) fn visited(&self) {
        self.stats.update(|s| PaintStats {
            visited: s.visited + 1,
            ..s
        });
    }

    pub(super) fn culled(&self) {
        self.stats.update(|s| PaintStats {
            culled_by_clip: s.culled_by_clip + 1,
            ..s
        });
    }

    pub(super) fn fill_path(
        &self,
        frame: &CssBox,
        clip: BoxModelBox,
        build: impl FnOnce() -> BezPath,
        fill: impl FnOnce(&BezPath),
    ) {
        self.fill_cached(frame, clip, build, fill, false);
    }

    /// Reuse cached local geometry during isolated display-list recording
    /// without perturbing top-level traversal statistics.
    pub(super) fn fill_path_quiet(
        &self,
        frame: &CssBox,
        clip: BoxModelBox,
        build: impl FnOnce() -> BezPath,
        fill: impl FnOnce(&BezPath),
    ) {
        self.fill_cached(frame, clip, build, fill, true);
    }

    fn fill_cached(
        &self,
        frame: &CssBox,
        clip: BoxModelBox,
        build: impl FnOnce() -> BezPath,
        fill: impl FnOnce(&BezPath),
        quiet: bool,
    ) {
        let misses = if quiet {
            &self.list_misses
        } else {
            &self.misses
        };
        // Don't keep scanning and replacing the entire working set for
        // heterogeneous content. Retry on the next paint.
        if misses.get() >= MISS_LIMIT {
            if !quiet {
                self.stats.update(|s| PaintStats {
                    path_builds: s.path_builds + 1,
                    path_bypasses: s.path_bypasses + 1,
                    ..s
                });
            }
            fill(&build());
            return;
        }
        let mut paths = self.paths.borrow_mut();
        if let Some(index) = paths
            .iter()
            .position(|p| p.clip == clip && &p.frame == frame)
        {
            misses.set(0);
            if !quiet {
                self.stats.update(|s| PaintStats {
                    path_hits: s.path_hits + 1,
                    ..s
                });
            }
            if index != 0 {
                paths.swap(0, index);
            }
        } else {
            misses.set(misses.get() + 1);
            if !quiet {
                self.stats.update(|s| PaintStats {
                    path_builds: s.path_builds + 1,
                    ..s
                });
            }
            if paths.len() == MAX_PATHS {
                paths.pop_back();
            }
            paths.push_front(Entry {
                frame: frame.clone(),
                clip,
                path: build(),
            });
        }
        fill(&paths[0].path);
    }
}

#[cfg(test)]
mod tests {
    use kurbo::{Insets, Rect};

    use super::*;

    #[test]
    fn list_recording_stops_eviction_without_affecting_traversal_stats() {
        let cache = PaintCache::with_display_lists();
        let frame = |width: usize| {
            CssBox::new(
                Rect::new(0., 0., width as f64, 10.),
                Insets::ZERO,
                Insets::ZERO,
                0.,
                Default::default(),
            )
        };
        for width in 1..=MISS_LIMIT + MAX_PATHS {
            cache.fill_path_quiet(&frame(width), BoxModelBox::BorderBox, BezPath::new, |_| {});
        }
        assert_eq!(cache.stats(), PaintStats::default());
        cache.fill_path(
            &frame(MISS_LIMIT),
            BoxModelBox::BorderBox,
            || panic!("list recording evicted the last admitted path"),
            |_| {},
        );
        assert_eq!(cache.stats().path_hits, 1);
    }
}
