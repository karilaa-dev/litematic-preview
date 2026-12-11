# Litematic Preview implementation contract

## Explorer experience

Ship both native handlers for Windows x64. Large and Extra large icons show a fast static isometric image of the actual build, including for schematics without a saved image. The Preview pane promptly paints an available quick image and asynchronously replaces it with a detailed interactive 3D scene over a medium-gray backdrop with a bottom-left block-count and dimension overlay. Open in a deterministic, centered isometric view. Support orbit, pan, zoom and reset in the preview pane, preserving camera state across resizes. Right-edge and bottom-edge sliders slice the build by layer from the top and from the screen-right side, re-meshing the remaining blocks so cut faces render solid while keeping the full build's framing. Cancel superseded work on selection change and unload. Explorer controls its own thumbnail cache and need only request one bitmap. Progressive updates occur inside the preview window.

## Decoding and resources

Build a reusable Rust workspace core using flate2, fastnbt and serde. Support Litematica v5–7 (`.litematic`) and Sponge v1–3 (`.schem`), dispatching on NBT contents and accounting for Minecraft data versions. Document compatibility and reject unsupported layouts explicitly. Resolve multiple regions in world space with signed positions and dimensions, preserve coordinate orientation, decode the actual palette bit width and indices spanning long boundaries. Handle air variants, empty scenes, unknown names and invalid indices predictably. Validate dimensions, arithmetic, palette/storage lengths and coordinates before expensive allocations. Limit compressed input, expanded NBT, scene and mesh complexity, resource archives and concurrent work. Fail gracefully on truncation or malformed input.

Optional Metadata.PreviewImageData may hold a user screenshot or custom image, including a 140×140 image in the referenced Litematica version. Validate pixel count and channel order before display. Its age, contents and resolution may differ from generated renders. A missing or invalid saved image must allow the normal generated path.

Embed the prepared vanilla Minecraft Java 26.4 block textures and models in the private Windows binaries at build time. Allow a per-user resource pack or client jar to override the embedded defaults. Resolve blockstates, model parents, textures and common variants/multipart models where practical, including slabs, stairs, fences and plants. Provide recognizable fallback colors/models for missing resources and unknown blocks. Keep raw game files out of the source tree. All shell requests must work offline. Document special-model and resource-pack limitations.

## Rendering and caching

Implement wgpu offscreen rendering with shared Fast and Detailed profiles and a diagnostic CLI that writes PNG. Reuse device, pipelines, texture atlas, model data, decoded scenes and useful meshes across requests. Cull hidden faces, batch geometry and use bounded levels of detail for enormous builds. Fast retains silhouette, common models, colors and cheap directional light. Detailed improves geometry, textures, transparency, edge quality and shading while preserving generated framing. Avoid per-file external render applications or ray-tracing requirements.

Bound worker concurrency, disk and memory caches, in-flight data and cancellation latency. Include source revision, renderer version, asset configuration/revision, quality and size in cache identity. Write cache entries safely under interruption or concurrent access. Keep shell integration thin. If using a helper, design bounded IPC and resource access for standard low-integrity hosts without a permanent service. Verify fallback when cache or assets are inaccessible.

## Windows ABI and lifecycle

Use windows/windows-core. Implement IInitializeWithStream and IThumbnailProvider. Handle partial stream reads, limits and failures. GetThumbnail honors cx, returns a correctly oriented 32bpp DIB HBITMAP, reports matching alpha semantics and transfers ownership correctly. Never send an apartment-bound stream to another thread without marshaling.

Implement IPreviewHandler, IObjectWithSite and IOleWindow. Support SetWindow, SetRect, DoPreview, Unload, focus, keyboard handling and site forwarding. Present quick and detailed images without blocking the UI on rendering. Transfer owned bounded inputs/results across threads. Use cancellation plus generation checks, dispose of stale results, and guard against destroyed or reused HWNDs. Release windows, buffers, workers and callbacks safely.

Implement COM class factories, QueryInterface, reference counts, DllGetClassObject, DllCanUnloadNow and server locks. Account for factories, instances, live windows, pending work and callbacks in module lifetime. Register both shell extension categories (for `.litematic` and `.schem`), PreviewHandlers list, AppID and appropriate threading model. Preserve file-open association, default dllhost/Prevhost isolation and low integrity. Deliver reversible per-user install/uninstall (both MSI and script-based ZIP) with rollback and avoid deleting another handler's registration. Do not install into a live Explorer session remotely. Advertise ARM64 only if built and tested.

## Verification and handoff

Use independent synthetic fixtures for multiregion negative dimensions, boundary-crossing packed indices, missing previews, invalid or truncated data, known pixel/channel order and selection changes during rendering. Exercise both rendering profiles through normal entry points. Render and visually inspect representative images. Measure cold and warm parse, mesh and render stages on documented small/medium/large fixtures. Record sizes, hardware/backend, repetitions and cache state. Sub-second ordinary thumbnails are a target requiring measurement.

Run Cargo fmt, tests and meaningful clippy checks. Configure portable CI and Windows x64 CI that compiles the actual COM implementation and produces a usable build artifact where possible. Exercise factory activation, stream reads, DIB output and preview lifecycle on Windows where feasible. Separately record manual Windows Explorer checks for icon sizes, Preview pane refinement, rapid navigation, unload, low-integrity access and clean uninstall. Mark unperformed checks explicitly.

Update README with exact build/install/uninstall, rollback, local asset preparation, diagnostics, compatibility, performance/caching behavior and concrete limitations. Submit actual working source, tests, scripts and validation evidence on a reviewable branch. Leave merge and release to the owner.

## Primary references

- [Building thumbnail providers](https://learn.microsoft.com/en-us/windows/win32/shell/building-thumbnail-providers), [GetThumbnail](https://learn.microsoft.com/en-us/windows/win32/api/thumbcache/nf-thumbcache-ithumbnailprovider-getthumbnail), [thumbnail providers](https://learn.microsoft.com/en-us/windows/win32/shell/thumbnail-providers)
- [Preview handlers](https://learn.microsoft.com/en-us/windows/win32/shell/preview-handlers), [DoPreview](https://learn.microsoft.com/en-us/windows/win32/api/shobjidl_core/nf-shobjidl_core-ipreviewhandler-dopreview), [Unload](https://learn.microsoft.com/en-us/windows/win32/api/shobjidl_core/nf-shobjidl_core-ipreviewhandler-unload), [PowerToys preview pane](https://github.com/microsoft/PowerToys/blob/main/src/modules/previewpane/README.md)
- [windows-rs](https://github.com/microsoft/windows-rs), [wgpu](https://github.com/gfx-rs/wgpu), [fastnbt](https://github.com/owengage/fastnbt), [flate2](https://github.com/rust-lang/flate2-rs)
- [Litematica schematic reader](https://github.com/maruohon/litematica/blob/pre-rewrite/fabric/1.21.1-masa/src/main/java/fi/dy/masa/litematica/schematic/LitematicaSchematic.java), [metadata](https://github.com/maruohon/litematica/blob/pre-rewrite/fabric/1.21.1-masa/src/main/java/fi/dy/masa/litematica/schematic/SchematicMetadata.java), [packed block indices](https://github.com/maruohon/litematica/blob/pre-rewrite/fabric/1.21.1-masa/src/main/java/fi/dy/masa/litematica/schematic/container/LitematicaBitArray.java)
