# Incremental native paint

Keep the existing Apace layout engine, AnyRender interface and Vello renderer.
Work from the CPU paint stage towards presentation. Each stage must still be
able to render a complete frame. Browser DOM and Wry are outside this plan.

Hosts that poll a view immediately before a synchronous redraw can use
`View::poll_for_redraw()` to update the document and accessibility tree
without scheduling a second frame for those changes. Use `View::poll()`
for asynchronous wakes that still need a redraw. Active animations continue
to schedule their next frame from `View::redraw()`.

For application ticks, `View::redraw_with_reuse` still resolves the document
and processes resource releases. Consecutive static ticks compare document
identity, node write epoch, focus, viewport, scroll and paint origin. On the
first repeat, the view checks the whole tree for ordinary HTML containers
and text without external image or mask inputs. The result is cached until
the stamp changes. Editors, custom widgets and embedded documents fall back
to recording. Selection, overlays, animations and blocked or hidden views
interrupt the sequence. Ordinary native redraws (`View::redraw()`) still
paint unconditionally and prime the paint stamp so the first subsequent
`View::redraw_with_reuse` tick can reuse a static frame without an extra
recording. The renderer must independently confirm that it can reuse its last
successful frame. Native redraw events always use `View::redraw()`.

An idle resolve can skip style traversal when there are no pending style
changes, snapshots, top layers or animations. Incremental layout can reuse
rounded boxes for the same root and viewport size in app units when
`writing-mode` is disabled. With no damage, pending transform reset or
focus, the document also skips transform, paint-tree and cleanup passes.
Hover refresh and child document resolution still run.

| Stage | Work | Acceptance |
| --- | --- | --- |
| 1. Geometry | Count paint visits, clipping and solid background path reuse. Eliminate unused paths. Keep a bounded window-local geometry cache. | Compare cached and uncached pixels across style, size and scale changes. Exercise eviction and verify warm hits. |
| 2. Baseline | Time resolve, paint, submit and present separately on static cards, hover, typing, scrolling and resize. Include cold frames and teardown. | Compare interleaved release runs with identical viewports, fonts and backends. Report frame percentiles and retained memory separately from CPU paint time. |
| 3. Retained fragments | Record simple, isolated paint fragments with stable generation-aware identity, paint order and conservative bounds. Invalidate on dependent style, geometry or resource changes. | Shadow the full path. Diff pixels after insertion, removal, reorder, transforms, scrolling, subdocuments and top layers. Reclaim retired resources. |
| 4. Damage | Compute old and new coverage including antialias margins, clips, overlap and effects. Merge regions and measure coverage without skipping any draws yet. | Every changed pixel must be covered. Unknown bounds, unsupported effects, surface loss, resize or scale changes force full damage. |
| 5. GPU | Prototype a retained intermediate texture in a window adapter. Clear each damaged area and replay all intersecting content in paint order. Account for the final copy. | Compare against full renders including transparency, masks and device recovery. Advance history only after successful presentation. Enable by default only with measured benefit. |

Only geometry is reusable in stage 1. A cache hit still issues the fill with
the current color, transform and surrounding layers. It says nothing about
whether a window can skip presentation. Dynamic custom widgets, images and
text continue through their normal paths.

## Stage 1 results · 2026-12-13

The shell uses `PaintCache::paint` on resume and redraw. Inspect
`view.paint_cache.stats()` after recording. Descendant documents share the
same counters. The existing `paint_scene` entry remains uncached. Both paths
omit unused clips and transparent background paths and reuse the overflow
path for culling and clipping. The next stage should reuse the engine's
existing paint order from `BaseDocument::build_paint_tree`.

The cache holds at most 16 local solid background paths. It checks the
resolved CSS box and clip kind. After 32 consecutive misses it stops looking
up paths until the next paint. Replacing the document or suspending a window
clears the cache. CPU raster comparisons cover changes to color, transform,
clip, size, radii, opacity and scale, including eviction and bypass.

Run from the Apace workspace.

```sh
cargo test --locked -p apace-paint -p apace-shell --features custom-widget
cargo test --locked --release -p apace-paint --features custom-widget --test paint_cache record_cards -- --ignored --nocapture
```

Windows, i7-14700KF, rustc 1.100.0, local changes on 05b59619e. Each
sample records 1,000 overlapping rounded boxes into a fresh AnyRender
Scene ten times. Alternate the order, warm up five pairs, measure 30 pairs.
Values are median / p95 of batch means in microseconds per recording.

| Geometry | Uncached | Cached | Last cached recording |
| --- | ---: | ---: | --- |
| One size | 2049.5 / 2123.4 | 1611.6 / 1656.9 | 1,000 hits |
| 50 cyclic widths | 1752.7 / 1966.4 | 1769.1 / 2031.9 | 0 hits, 968 bypasses |

These are within-run comparisons of the two current entry points. Both
include the lazy path changes. The first trial without bypass cost 3.7%
extra at 50 widths. With bypass the measured overhead was 0.9%, which
needs repeated runs to separate from noise. The benchmark excludes layout,
raster, upload and presentation. Neither case establishes a frame rate gain.

## Stage 2 results · 2026-12-13

Enable CPU timings on an Apace shell view with
`view.frame_profile.set_enabled(true)`. Read `view.frame_profile.latest()`
after a resume or redraw. The sample covers document resolution through
render return. The optional recording contains paint callback time, its
geometry counters and time from callback return through backend return.
A hidden, blocked or skipped draw has no recording. The latest attempt
replaces the previous sample. Suspend and document replacement clear it.
The clock is disabled by default. The window API does not confirm when the
compositor displayed the frame.

Run the separate offline Hybrid benchmark in PowerShell from this workspace.

```powershell
foreach ($i in 1..3) {
    cargo run --locked --release -p apace-examples --example paint_bench -- --incremental 200 > "run-$i.csv"
    if ($LASTEXITCODE) { throw "Benchmark failed" }
}
python scripts/paint_summary.py run-1.csv run-2.csv run-3.csv > summary.csv
```

Windows, i7-14700KF, rustc 1.100.0, GTX 1060 6GB, NVIDIA 561.17, Vulkan.
A fixed 960 × 540 target shows a text input and a wrapping grid of 160
rounded cards. Static forces a redraw. Hover moves into and out of a card.
Input toggles the value attribute between A and AB without OS keyboard
events. Scroll alternates offsets 0 and 32 px. Resize changes the document
viewport width between 960 and 840 without recreating the GPU surface.
Before timing, CPU raster checks compare cached and plain pixels and verify
that each dynamic transition changes the image.

For each mode the CSV keeps frame 0 (new document, shared renderer), omits
five warmups and records 200 frames per scenario per process. Frame 0
always runs plain first and is excluded from comparisons. The two documents
then alternate the leading mode every two steps. Each mode sees both
transition directions in both positions. Three processes give 600 measured
frames per cell. The table shows pooled P50 and nearest-rank P95 in µs.
The last column is the range of total median reductions across runs.

| Workload | Plain paint P50 | Cached paint P50 | Plain total P50 / P95 | Cached total P50 / P95 | Run range |
| --- | ---: | ---: | ---: | ---: | ---: |
| Static | 500.6 | 466.6 | 759.2 / 1227.2 | 734.8 / 1108.1 | 3.7–5.1% |
| Hover | 501.7 | 459.5 | 773.2 / 1043.0 | 734.0 / 958.3 | 3.2–6.0% |
| Input | 499.8 | 463.2 | 799.2 / 1019.0 | 758.7 / 947.0 | 2.8–7.0% |
| Scroll | 521.0 | 479.3 | 768.8 / 1126.0 | 716.6 / 1024.5 | 2.7–7.7% |
| Resize | 483.0 | 445.0 | 827.4 / 1062.6 | 787.8 / 1026.7 | 3.6–5.1% |

CSV times are wall-clock nanoseconds. Update applies the mutation, resolve
runs document resolution, paint includes encoder and painter setup plus
recording, encode finishes the GPU commands, submit calls the queue and
wait drains the device. Draw spans paint through wait. Total also includes
update, resolve, scene reset and harness overhead. The wait is not an
isolated GPU timestamp. Serial draining excludes normal frame overlap and
the target has no swapchain. Neither timings nor counts establish FPS.

Static and hover still visit 165 elements and cull 88, with 73 path hits
per warm frame. Two retained shapes contain 672 bytes of logical path
elements, excluding capacity, keys, other allocations and GPU resources.
The harness checks that clearing the cache releases the entries. The next
experiment should measure retained fragment replay versus regeneration
while keeping text, clips and paint order pixel-equivalent.

## Stage 3 · isolated decorations

Apace shell now reuses solid background and border fills on boxes with
unequal border widths. This targets expensive multi-edge geometry while
preserving backend fast paths for uniform strokes. The existing tree walk
still sets order, transforms and effect layers. Table roots, shadows,
background images, text clipping and dashed or dotted borders bypass this
cache. Only local solid fills without a brush transform survive admission.

Each window holds at most 1,024 entries. Identity includes the document and
generational node ID. Reuse also requires the same immutable computed style
allocation, local CSS box and scale. A missing entry rebuilds in place.
Traversal retires unseen entries at the end of every paint. Check
`fragment_hits`, `fragment_builds`, `fragment_retired` and `reused_commands`
on the paint stats. Use `fragment_storage()` for entry count and logical
path bytes. Bounds for damage are computed from the final transformed
commands at the window adapter, so a moved fragment never carries stale
screen coordinates.

The Stage 1 release command now includes 1,000 overlapping rounded boxes
with a 3 px solid border and a 6 px double left edge. The same Windows
machine recorded the following within-run results on 2026-12-13. Machine
load varied between stages. Compare columns within each row.

| Case | Uncached median / p95 µs | Cached median / p95 µs |
| --- | ---: | ---: |
| Uniform cards | 3669.6 / 3994.4 | 2753.7 / 3045.9 |
| 50 widths | 3636.2 / 4640.6 | 3678.2 / 4816.0 |
| Multi-edge borders | 10280.5 / 10656.9 | 4550.6 / 5407.9 |

The last case replayed 3,000 commands across 1,000 entries. Path elements
occupied 2,688,000 bytes, excluding commands, keys, capacity, retained
styles and allocator overhead. Tests compare CPU pixels after insertion,
removal, reorder, scrolling, transform, opacity, image changes, nested
documents and top-layer promotion. Separate checks exercise capacity,
scale invalidation and explicit teardown.

## Stages 4 and 5 · Glory integration

The optional `glory-apace/shell-incremental` adapter implements damage
tracking, shadow mode, retained GPU replay and full-surface presentation.
The normal Apace renderer contract stays unchanged. In the sibling Glory
checkout see `crates/apace/README.md` and `docs/incremental-paint.md`
for the feature matrix, validation commands, GPU results and limitations.

## Retained subtree display lists · 2026-12-13

Apace shell views use `PaintCache::with_display_lists()`. Callers using
`PaintCache::default()` retain the geometry and decoration caches only.
The plain `paint_scene` entry is still an independent reference.

The painter groups runs of 4–32 regular div or span siblings in paint order.
Each group may include up to 64 nodes over at most eight descendant
levels below the group roots. The window keeps up to 64 entries with
at most 4,096 path elements each. The key includes document, parent and
first sibling identity. A preorder dependency list checks generational
IDs, child counts, immutable styles, layout, overflow, transforms and
scroll offsets. An unchanged owner version skips this walk.
A hit replays solid fills, clips and eligible glyph runs into the backend.
Replayed clips consume the normal per-frame layer budget. A group spanning
the limit draws live, preserving the original clipping behavior.

Changes to scale, viewport, clip or origin invalidate affected groups.
Flat groups may translate by integer pixels if every node passes the
same culling decision at both positions. Reuse always refers to the
original recording to avoid accumulated shifts. Unsupported output gets
a negative entry. Complex text, nontrivial stacking, image and mask resources,
custom widgets, subdocuments and active scrollbar candidates bypass
group capture. Unseen groups retire at frame end. Replacing the document
or suspending the surface clears all entries. Inspect `list_storage()`
and the `list_hits`, `list_builds`, `skipped_elements` and `list_retired`
counters. The skipped count measures omitted element painting, not the
number of nodes omitted from dependency validation.

Run this command three times from the Apace workspace.

```sh
cargo test --locked --release -p apace-paint --features custom-widget --test paint_cache record_lists -- --ignored --nocapture
```

Same CPU as Stage 1. Each case records 1,000 overlapping cards into a fresh
AnyRender Scene. Alternate the two modes with ten warmups and 100 samples
per mode. Below are the medians across three runs of each statistic in
microseconds. Mode 0 uses the previous geometry and decoration caches.
Mode 1 also uses display lists. Excludes mutations, resolve, rasterization,
GPU work and display. Absolute timings vary with machine load.

| Case | Previous median / p95 µs | Lists median / p95 µs | Median reduction |
| --- | ---: | ---: | ---: |
| Static | 2647.8 / 3747.2 | 1190.1 / 2418.4 | 55.1% |
| 50 widths | 4001.7 / 5261.3 | 1345.3 / 2273 | 66.4% |
| Multi-edge borders | 4879.2 / 6781.7 | 3085.9 / 4580.3 | 36.8% |
| One style change | 2366.1 / 3147.7 | 1116.8 / 1505.1 | 52.8% |
| Viewport translation | 2289.5 / 3839.7 | 923.9 / 1515.1 | 59.6% |

On static frames 32 groups retained 3,000 commands, or 5,000 with multi-edge
borders. A single style change rebuilt one group and replayed 31. Integer
viewport movement kept all 32 when visibility stayed stable. Workloads with
few eligible groups or continuous invalidation can pay extra validation
and recording costs. These results do not predict text-heavy document
performance or combine multiplicatively with the separate GPU timings.

## Subtree versions and plain text · 2026-12-13

Check clean resolves with the workspace writing-mode layout path enabled.

```sh
cargo test --locked -p apace-paint --features custom-widget,scrollbars,apace-dom/writing-mode --test paint_cache
```

Once a painter observes a version, mutable node access marks the node
and its paint ancestors, falling back to DOM ancestry where necessary.
Writes between observations share an epoch. Mutable iteration invalidates
the whole tree. Each node stores a version and an optional paint parent.
Intermediate layout coordinates do not affect paint. Equal final layouts,
empty list markers and unchanged damage flags avoid redundant writes.

A matching owner version allows groups to skip the dependency walk.
Changes to the drawing context still require checking reuse and visibility.
When the owner changes, groups check dependencies individually. Plain
inline roots with direct text children include their own version in that
check. Each group may retain up to 4,096 solid-brush glyphs. Active text
selection disables group reuse. Inspect `version_hits` for groups replayed
without walking dependencies and `reused_glyphs` for replayed glyphs.

Run three times in the Apace workspace.

```sh
cargo test --locked --release -p apace-paint --features custom-widget --test paint_cache record_versions -- --ignored --nocapture
```

The box control keeps display lists and requests mutable access to the owner
without changing output to force dependency checks. Text controls use the
geometry and decoration caches alone. These are same-build comparisons.
Each mode has its own document with 1,000 overlapping items. Execution
order alternates for 10 warmups and 100 timed iterations per mode.
Timing includes AnyRender Scene creation, painting and drop after resolve.
It excludes mutation, invalidation during resolve, rasterization, GPU
copies and presentation. Each column reports the median of three runs.

| Case | Control median / p95 µs | Versions and lists median / p95 µs | Median reduction |
| --- | ---: | ---: | ---: |
| Static boxes | 855.9 / 1311.3 | 829.1 / 1172.4 | 3.1% |
| Static labels | 2241.7 / 3309.2 | 950.7 / 1260.6 | 57.6% |
| Edit one label | 1966.5 / 2404.7 | 888.3 / 1110.2 | 54.8% |
| Scroll labels (0–9 px) | 2151.0 / 2775.0 | 998.7 / 1270.7 | 53.6% |

Static and scroll frames hit all 32 versions. Text replay reused 5,000
glyphs. Alternating one label between Glory and World changed the owner
version and triggered dependency checks for all groups. Only one group
needed recording. The other 31 replayed 4,840 glyphs. The small box gain
is sensitive to machine load. Measure end-to-end costs separately.

## Optional group submission

`PaintCache::paint_with_groups` accepts a typed sink for validated groups.
`View::set_group_sink` installs it on a window across initial paint,
redraw and resume. Normal callers of `paint` need no changes.

The sink receives the current painter, an immutable `Arc<Scene>` and a
translation relative to the original recording. The layer budget is
already reserved. Return true only after consuming the complete group
in paint order. Return false without emitting any commands to request
the built-in replay. The cache owns the scene. A weak reference lets a
renderer track identity without keeping retired paths or glyphs alive.
Any replacement creates a fresh allocation. Validate destination offset
and translation separately before skipping emission.

Complex inline roots split sibling runs. Their live drawing stays between
eligible groups on either side. Flattened styled text, custom content
and active selections remain subject to the existing admission rules.

## Reusing layout and visibility on scroll

Incremental layout can retain the rounded boxes of a single root without
top layers when writing mode support is disabled. Scrolling still updates
paint and geometry invalidation. General mutable node access, insertion,
removal, rebuilding layout children and changed Takia boxes invalidate
reuse. A clean document and root can skip reconstructing layout children.
Takia still runs to check the current constraints. Rewriting an identical
root box preserves the previous rounding result.

Class and inline style edits can also retain previously rounded boxes.
The cascade still runs, including selector invalidation on other elements.
Damage propagation checks each visited node before consuming its local
flags. Only empty damage and repaint are eligible. Even local reconstruction
that never reaches the root (such as an SVG snapshot) cancels reuse.
Paint versions are invalidated as usual. A later style edit cannot restore
a layout already invalidated by a structural or explicit geometry write.

For a flat group of visible leaves with integral vertical geometry and
translation only, record the largest top and smallest bottom in screen
coordinates. A vertical integer translation keeps the entire group
visible if those two edges remain within their respective clip limits.
The normal context and version checks still apply. Other groups retain
per-node validation or re-record when a translation cannot be proven.

## Host background paint

`BaseDocument::set_paint_background` sets a regular element box's solid
background paint to unpremultiplied sRGB bytes. It is separate from computed
style and never propagates to the canvas or inline text runs. Pass `None` to
show the current CSS color. The value belongs to the node, so a new node in
a recycled slot starts without it. Changes invalidate the paint chain and
request a redraw. Equal writes leave the paint version untouched. Both
decoration and display list caches compare the color, and outset shadows
use the same effective alpha as the fill.
