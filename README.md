# Litematic Preview

Windows x64 Explorer integration for Minecraft Java `.litematic` schematics. Large and Extra large folder icons show a static isometric rendering of the build. The Preview pane displays a quick image, then repaints with a detailed rendering of the selected file. Both paths work without an embedded screenshot or a Minecraft installation.

| 256 px Explorer thumbnail | Detailed preview |
| --- | --- |
| <img src="docs/castle-fast.png" width="192" alt="Isometric castle thumbnail with four teal towers"> | <img src="docs/castle-detailed.png" width="320" alt="Larger antialiased render of the same castle"> |

Both images show the generated medium castle fixture rendered with the embedded Minecraft Java Edition 1.21.1 block assets.

## Install on Windows x64

1. Download **litematic-preview-windows-x64** from a successful **Build and verify** Actions run for this branch. Extract the entire ZIP to a permanent folder that your account can read, such as `%LOCALAPPDATA%\Programs\LitematicPreview`. The DLL stays in this folder.
2. Open a normal 64-bit PowerShell window in the extracted folder and run the command below.
3. In Explorer, select **View → Large icons** or **Extra large icons**. Enable **Preview pane** with **Alt+P** and select a local schematic. Explorer's “Always show icons, never thumbnails” setting must be off for generated folder icons.

```powershell
.\scripts\install.ps1
```

Installation writes the current user's COM class registrations, thumbnail and preview associations, and PreviewHandlers entry. It leaves the file-open association intact. The extension uses the normal shell hosts and their integrity policies. There is no service, background daemon, or network dependency while browsing.

### Uninstall or roll back

```powershell
.\scripts\uninstall.ps1
```

The installer journals prior registry values before writing and rolls back on a failed registry update. Uninstall restores a value only while it still matches this installation, and removes empty keys it created. Run uninstall before moving the folder or installing a replacement. To roll back versions, uninstall the current build and install the earlier extracted package. Close Explorer preview windows before removing an old DLL. Assets and cached images may be removed separately.

## Minecraft textures

The packaged Explorer DLL and CLI each embed the vanilla Minecraft Java 1.21.1 block models, blockstates and texture atlas. Both rendering profiles work immediately, offline, without a Minecraft installation. To override the embedded pack, prepare a local client jar or resource-pack ZIP.

```powershell
.\litematic-preview.exe prepare-assets "$env:APPDATA\.minecraft\versions\1.21.1\1.21.1.jar"
```

Preparation writes a versioned, checksummed pack at `%LOCALAPPDATA%\LitematicPreview\assets.pack`. Imports are local and atomic. Preparing a different archive selects it. Remove the override file to return to the embedded textures. A standalone resource pack can reference missing base-game assets, which use fallback rendering. The importer accepts one archive at a time. Minecraft textures and models are by Mojang Studios.

## Build and diagnose

Use current stable Rust with the x64 MSVC toolchain and Visual Studio C++ Build Tools on Windows. To embed assets from an installed client jar in a source build, run these commands from the checkout. The private Windows packaging workflow downloads the pinned official 1.21.1 client, verifies its SHA-256 digest and performs the same two build stages. Plain source builds without an embedded pack use fallback materials.

```powershell
$jar = "$env:APPDATA\.minecraft\versions\1.21.1\1.21.1.jar"
$pack = Join-Path $PWD 'target\vanilla.pack'
cargo run --release --locked -p litematic-preview -- prepare-assets $jar --output $pack
$env:LITEMATIC_ASSET_PACK = $pack
cargo build --locked --release --workspace
.\scripts\install.ps1 -Dll .\target\release\litematic_shell.dll
.\target\release\litematic-preview.exe render .\example.litematic .\example.png --size 640 --quality detailed
```

The renderer and diagnostic CLI also build on Linux. `render` always generates the build image and prints its cache/backend timings. Windows uses the DX12 or Vulkan wgpu backends. Software GPU emulators (such as WARP or llvmpipe) are skipped by default in favor of the tiled CPU rasterizer; set `LITEMATIC_GPU=software` to force a software graphics adapter or `LITEMATIC_GPU=cpu` to force CPU rasterization. The renderer also falls back to CPU rasterization if graphics initialization or readback fails. The Windows OpenGL backend is excluded because its detached window thread could outlive the DLL. Requests support square output from 1 to 2048 pixels. See the [benchmark and fixture commands](docs/performance.md).

## Supported content

- Schematic versions 5–7 with flattened Java block states and Minecraft data version 1519 or later. The reader retains unknown identifiers and properties. It does not run Mojang data migrations. Coordinates and signed dimensions work across multiple regions. A lexicographically later region replaces an earlier one where they overlap, including with air.
- The renderer resolves JSON blockstate variants, multipart conditions, model parents, element/face geometry, rotations, texture references and common tints. Locally supplied models can represent slabs, stairs, fences and cutout plants. Missing assets use built-in shapes for common blocks and deterministic colors for unknown blocks.
- Prepared texture tiles are 16×16 with nearest sampling. Animated textures use their first frame. Weighted model choices use the first alternative. Biome tints are approximations. Block entities, articulated entities, fluid surfaces, emissive materials, custom mod renderers and layered resource packs have limited or no representation. Fallback stairs are straight. Highly complex, intersecting transparent geometry can show approximate depth ordering.
- Fast uses directional shading, face culling and batched geometry. Detailed adds a larger geometry budget, contact shading and supersampling through 1024 px. Both first attempt full voxel geometry. Sampling becomes coarser when occupied-cell or emitted-face budgets are exceeded. Sparse regions do not allocate a global bounding volume. Both profiles use the same isometric camera and center the projected model faces. The build fills about 97% of the limiting image dimension, with a small inset for tips and edges.
- Admission limits include 32 MiB compressed, 64 MiB expanded, about 16.8 million total region cells, 1,024 regions and 65,536 distinct states. NBT nesting, palette data, model complexity, overlap work and resource decoding also have limits. Oversized or unsupported files can show an unavailable preview.

## Preview and cache behavior

The thumbnail provider returns one premultiplied, top-down, 32-bit DIB at the requested size (capped at 2048). Explorer also maintains its own thumbnail cache, which can delay visible changes after replacing the asset pack. Try a fresh local copy of a schematic when diagnosing cached results.

The Preview handler retains the stream on initialization and creates a child HWND on request. A COM-marshaled reference lets a worker read the bounded input. The pane tries available generated icon sizes, then a validated saved square ARGB image if present, then generates Fast if needed. A Litematica saved image can be a user screenshot with different framing. The Detailed replacement always renders the build. The pane fits visible pixels to its rectangle, so tall towers and wide builds can use the available height or width. Resizes and selection changes cancel superseded generations. Pending stream reads or GPU submissions may finish before cancellation takes effect. Their old results cannot repaint a new selection.

Each host reuses its device, atlas, pipelines and model data. Scene, mesh and image caches have respective budgets of 48, 64 and 24 MiB, exclusive of transient working memory. One expensive render runs per engine. Queued preview work has priority, and the shell permits up to two active preview callbacks per process. The disk cache holds up to 256 images or 128 MiB per directory. Keys include schematic content, renderer revision, prepared-asset identity, quality and size.

Normal user processes cache under the Windows LocalAppData known folder. Low-integrity processes use LocalAppDataLow and can read medium-integrity images when allowed. The image subdirectory is `LitematicPreview\images-v1`. Elevated or unrecognized tokens skip disk caching. Unavailable cache paths fall back to memory.

## Verification

```powershell
cargo fmt --all --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
cargo run --release --locked -p litematic-core --example fixtures -- fixtures
cargo run --release --locked -p litematic-shell --example shell-smoke -- target/release/litematic_shell.dll fixtures/small.litematic
```

The Windows workflow builds the x64 DLL, checks its PE exports, and exercises COM activation, DIB pixels/ownership, progressive paints, keyboard forwarding, resizing, selection changes and unload through the native harness. It also tests per-user installation and rollback. The registered smoke example requests a thumbnail via the Shell and a preview via the out-of-process class. Run it after installation with `cargo run --release --locked -p litematic-shell --example registered-smoke -- fixtures/small.litematic`. The registered CI check runs with its own ordinary user profile. See the [branch build runs](https://github.com/karilaa-dev/litematic-preview/actions/workflows/build.yml?query=branch%3Afeature%2Fexplorer-preview) for native results and the package.

Development checks passed 26 portable tests on Linux (including Vulkan texture readback), 5 shell unit tests and 3 full COM/DLL load/render/unload cycles under headless Wine on the optimized x64 GNU build (3.95 MB `litematic_shell.dll`, 4.25 MB `litematic-preview.exe` with embedded 1.21.1 assets). Wine used the CPU fallback in that run.

On the hosted Windows Server 2022 runner, the registered standard-user test returned a 192 × 192 thumbnail with 730 distinct non-gray colors for the small fixture. It activated the preview in `System32\prevhost.exe`, resized the child window, observed detailed-render completion and unloaded the preview. This runner reported medium process integrity (RID `0x2000`) for Prevhost. Low-integrity host behavior still needs confirmation in a Windows desktop session. [Native activation log](https://github.com/karilaa-dev/litematic-preview/actions/runs/48048933852/job/147417301915)

**Desktop acceptance still requires an interactive Windows Explorer session.** Inspect Large and Extra large icons for several files, including one without a saved image. Open the Preview pane, resize it and navigate rapidly between distinct builds. Check that the final image follows selection, the shell remains responsive, and cached icons survive reopening the folder. Confirm file opening and uninstall on that machine. Windows ARM64 is untested.
