# Origin and local patch

Source: crates.io `gpui-pre` 0.3.16, corresponding to Zed revision
`344bcda06a42124147911e689684d48a8853ef6b`. The original Apache-2.0 license is
preserved in `LICENSE-APACHE`. Examples, benches, test fonts and docs are
omitted; example and bench targets are removed from the normalized package
manifest.

This is the 0.3.9 local scroll patch ported onto 0.3.16's `ScrollAnchor`
model. The change is confined to `src/elements/list.rs`. It preserves logical
row anchors while scrolling across unmeasured variable-height rows. Pixel
movement is resolved during layout using only the rows on its path, rather
than seeking through unknown rows whose height is represented as zero.

`pending_wheel_scroll` carries pixel movement whose path reaches an unmeasured
row. `queue_pixel_scroll` resolves it immediately against measured heights and
falls back to the pending slot, and `resolve_pixel_scroll` finishes it at the
start of layout, rendering only the rows it crosses. Both direct wheel events
and `ScrollableMask`'s scrollbar-handle wheel route use this behavior. Actual
scrollbar thumb drags retain their absolute-position behavior. Previously
measured rows retain their existing remeasurement anchor semantics, and
bottom-aligned lists continue following appended content. The bounded leading
overdraw refreshes actual row heights on redraw, so asynchronous Markdown
completion cannot leave stale short heights in the upward scroll path.

`tests/list_scroll.rs` covers lazy measurement, both scroll directions, coalesced
wheel events, repeated handle offsets, resizing, remeasurement, explicit jumps,
bottom alignment, and asynchronous row growth inside leading overdraw. Run from
the repository root:

```sh
cargo test -p gpui-pre --test list_scroll
```

Upstream library unit tests reference font fixtures outside the published crate;
this regression suite uses public-API integration tests and needs no extra assets.
