# GPUI Base editor

The source comes from the Apache-2.0 crate `gpui-base` 0.9.1. This release uses GPUI Kit revision `39ab849a93b5f15507b969164d49891db8d5b470`. The registry archive has SHA-256 `f3e9ae5237737cfd110d0ff513fcd9c20f97d98ebabd0a73164068177f0aca4f`. [Upstream crate](https://crates.io/crates/gpui-base/0.9.1)

Turbobook enables `clip_layout_to_parent` on notebook source editors. During prepaint, the list supplies the visible bounds. The editor uses them to limit syntax highlighting, glyph shaping, and decoration layout to source lines near the viewport. This is viewport culling. The wrap map still gives the full height of the cell and the vertical location of each wrapped row.

A focused editor also lays out the caret line, its neighbors, and the first and last lines when they are outside the visible bounds. This preserves the measured columns for vertical caret movement and the position for input methods. During a drag, active composition, or inline completion, the editor uses its full viewport. A source line that wraps onto several display rows is shaped as one unit.

The editor exposes `laid_out_visual_rows` to report how many display rows it shaped, including the rows it retains for interaction. Notebook Find uses `display_row_bounds_for_range` to reveal a result outside the clip from the wrap map.

An input method can query text bounds after an edit and before prepaint. These queries use the previous layout only if its byte offset for the start of the requested row agrees with the current text.

## Table previews

The table sets the height of each row. The header controls horizontal scrolling. A row that shares this control can use its assigned height without measuring its first cell. The list writes the cells directly into the buffer for the current frame.

The list updates the scroll position even when the notebook hides an entire row. It skips cells in hidden rows and omits extra columns beyond the right edge. This is viewport culling. Where possible, the list keeps two columns because the table treats a request for one column as a size measurement. When assistive technology is active, the list keeps the full table viewport.

## Dense area charts

When a chart scrolls, GPUI copies, moves and scales the vertices of its cached fill and stroke. A line with more segments than horizontal device pixels can have many vertices in one pixel. For straight segments with increasing x, the plot keeps the first and last samples, all local extrema and both edges of flat sections. A segment can skip samples only if its vertical error at each sample is at most 0.1 physical pixel. This is bounded polyline simplification.

Only the drawing paths change. Tooltips, selection, zoom and the value range use every sample. The cache key includes the display scale so that moving a window to a different scale rebuilds the paths.

## Compare with upstream

To inspect the local changes, extract the pinned registry archive and compare the crate's `src` directory with this directory's `src`. The desktop Cargo manifest points to this checked-in copy.
