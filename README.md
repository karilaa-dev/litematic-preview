# Litematic Preview

Windows x64 Explorer integration for Minecraft Java `.litematic` (Litematica v5–7) and `.schem` (Sponge v1–3, as saved by WorldEdit) schematics. Large and Extra large folder icons show a static isometric rendering of the build. The Preview pane shows a quick image while it loads a textured, interactive 3D view. Both paths work without an embedded screenshot or a Minecraft installation.

| 256 px Explorer thumbnail | Detailed isometric render |
| --- | --- |
| <img src="docs/airship-fast.png" width="192" alt="Isometric thumbnail of a wooden airship with purple and pink sails"> | <img src="docs/airship-detailed.png" width="320" alt="Larger antialiased render of the same airship"> |

Both images show [*CFK pirate purple elf ship*](docs/examples/cfk-pirate-purple-elf-ship.litematic) by maryLeenn, turned 180° to face its sails and rendered with the embedded Minecraft Java Edition 26.4 block assets.

## Install on Windows x64

1. Install the [Microsoft Visual C++ Redistributable (x64)](https://aka.ms/vc14/vc_redist.x64.exe) if it is not already present on your PC. If it is missing, the MSI installer adds a setup step with a download link and continues once it is installed; `scripts\install.ps1` stops with the same link.
2. Download the MSI from [Releases](https://github.com/karilaa-dev/litematic-preview/releases) and open it. Release files are named after their version, such as **`LitematicPreview-v1.0.2-x64.msi`**. Nightly builds add a build number and date to `LitematicPreview-x64.msi`, and **Build and verify** Actions runs on other branches use that plain name. Full `v*` release builds are signed and timestamped with Azure Artifact Signing. It installs for your account only, without administrator rights, into `%LOCALAPPDATA%\Programs\Litematic Preview`. Setup is in Russian when Windows is set to Russian and in English otherwise; run `msiexec /i LitematicPreview-v1.0.2-x64.msi LITEMATIC_LANG=en` (or `ru`, with the name of the file you downloaded) to choose.
3. In Explorer, select **View → Large icons** or **Extra large icons**. Enable **Preview pane** with **Alt+P** and select a `.litematic` or `.schem` file. Explorer's “Always show icons, never thumbnails” setting must be off for generated folder icons.

| Setup | Installed apps |
| --- | --- |
| <img src="docs/screenshots/msi-welcome.png" width="360" alt="Litematic Preview Setup notice page"> | <img src="docs/screenshots/msi-installed-apps.png" width="360" alt="Litematic Preview 0.1.0 in Settings, Installed apps"> |

To uninstall, open **Settings → Apps → Installed apps**, find **Litematic Preview** and choose **Uninstall**. Running the MSI again also offers **Remove**. A newer MSI upgrades an installed one in place. Silent equivalents are `msiexec /i LitematicPreview-v1.0.2-x64.msi /qn` and, from the same file, `msiexec /x LitematicPreview-v1.0.2-x64.msi /qn`.

The MSI takes over an earlier ZIP installation for the same account. The portable ZIP package (such as `LitematicPreview-v1.0.2-x64.zip`) is also published on Releases: extract it to a permanent folder, then run `.\scripts\install.ps1` and later `.\scripts\uninstall.ps1` from a normal 64-bit PowerShell window.

The Preview pane draws the build over a neutral medium-gray (`#606060`) background with a compact overlay in the bottom-left corner showing the block count and `W × H × L` dimensions (for example, `32,209 blocks · 63 × 35 × 63`). Click the build to use the camera.

| Action | Mouse | Keyboard |
| --- | --- | --- |
| Orbit | Left-drag | Arrow keys |
| Pan | Right-drag or middle-drag | |
| Zoom | Mouse wheel | Plus or minus |
| Slice from the top | Drag the right-edge slider | Page Up/Down or Shift+Up/Down |
| Slice from the side | Drag the bottom-edge slider | Shift+Left/Right |
| Show every layer again | Double-click a slider | |
| Reset camera and slices | Double-click the build | R or 0 |

The right-edge slider keeps layers from the bottom up. The bottom-edge slider keeps layers from the left of the screen along the horizontal axis (X or Z) that runs most nearly left to right in the current view, so the cut follows the camera as you orbit. Exposed faces at a cut are drawn solid, and the build stays where it sits in the full view. A label shows the axis and layer count while you drag.

Installation writes the current user's COM class registrations, thumbnail and preview associations, and PreviewHandlers entry. It leaves the file-open association intact. The extension uses the normal shell hosts and their integrity policies. There is no service, background daemon, or network dependency while browsing.

### What uninstall restores

The MSI performs registration natively inside Windows Installer (without spawning PowerShell), displays live step progress during installation, and offers a **View log...** dialog on completion. The portable ZIP uses `scripts\registration.ps1`. Both share `%LOCALAPPDATA%\LitematicPreview\registration-v1.json`, journaling prior registry values before writing and rolling back on a failed registry update. Uninstall restores a value only while it still matches this installation, and removes empty keys it created. With the ZIP package, run uninstall before moving the folder or installing a replacement; `uninstall.ps1` removes only the registration that points at its own folder unless you pass `-Force`. To roll back versions, uninstall the current build and install the earlier package. Close Explorer preview windows before removing an old DLL. Assets and cached images may be removed separately.

## Minecraft textures

The packaged Explorer DLL and CLI each embed the vanilla Minecraft Java 26.4 block models, blockstates and texture atlas. Both rendering profiles work immediately, offline, without a Minecraft installation. To override the embedded pack, prepare a local client jar or resource-pack ZIP.

```powershell
.\litematic-preview.exe prepare-assets "$env:APPDATA\.minecraft\versions\26.4\26.4.jar"
```

Preparation writes a versioned, checksummed pack at `%LOCALAPPDATA%\LitematicPreview\assets.pack`. Imports are local and atomic. Preparing a different archive selects it. Remove the override file to return to the embedded textures. A standalone resource pack can reference missing base-game assets, which use fallback rendering. The importer accepts one archive at a time. Minecraft textures and models are by Mojang Studios.

## Build and diagnose

Use current stable Rust with the x64 MSVC toolchain and Visual Studio C++ Build Tools on Windows. To embed assets from an installed client jar in a source build, run these commands from the checkout. The private Windows packaging workflow downloads the pinned official 26.4 client, verifies its SHA-256 digest and performs the same two build stages. Plain source builds without an embedded pack use fallback materials.

```powershell
$jar = "$env:APPDATA\.minecraft\versions\26.4\26.4.jar"
$pack = Join-Path $PWD 'target\vanilla.pack'
cargo run --release --locked -p litematic-preview -- prepare-assets $jar --output $pack
$env:LITEMATIC_ASSET_PACK = $pack
cargo build --locked --release --workspace
.\scripts\install.ps1 -Dll .\target\release\litematic_shell.dll
.\target\release\litematic-preview.exe render .\example.litematic .\example.png --size 640 --quality detailed
```

To build the MSI from a staged package folder (containing `litematic_shell.dll`, `litematic-preview.exe`, `README.md`, and `installer/litematic_msi.dll`), run `installer/build-msi.sh STAGE_DIR LitematicPreview-x64.msi [VERSION]` on Linux with `wixl` from msitools. Raise the version for each release so that Windows Installer upgrades in place.

The renderer and diagnostic CLI also build on Linux. `render` always generates the build image and prints its cache/backend timings. Windows uses the DX12 or Vulkan wgpu backends. Software GPU emulators (such as WARP or llvmpipe) are skipped by default in favor of the tiled CPU rasterizer; set `LITEMATIC_GPU=software` to force a software graphics adapter or `LITEMATIC_GPU=cpu` to force CPU rasterization. The renderer also falls back to CPU rasterization if graphics initialization or readback fails. The Windows OpenGL backend is excluded because its detached window thread could outlive the DLL. CLI requests support square output from 1 to 2048 pixels; Explorer thumbnails are capped at 256. The 3D pane renders at the viewport aspect ratio, up to 2048 pixels on its longer side. See the [benchmark and fixture commands](docs/performance.md).

## Supported content

- **Litematica (`.litematic`):** schematic versions 5–7 with flattened Java block states and Minecraft data version 1519 or later. Coordinates and signed dimensions work across multiple regions; a lexicographically later region replaces an earlier one where they overlap, including with air.
- **Sponge (`.schem`):** schematic versions 1–3 (as saved by WorldEdit, FastAsyncWorldEdit, and Amulet) with Minecraft data version 1519 or later. Format is detected from NBT contents rather than filename. Pre-1.13 MCEdit `.schematic` files are unsupported.
- Readers retain unknown block identifiers and properties without running Mojang data migrations.
- The renderer resolves JSON blockstate variants, multipart conditions, model parents, element/face geometry, rotations (including 26.4 blockstate `z` rotations), texture references (including sprite objects) and common tints. Locally supplied models can represent slabs, stairs, fences and cutout plants. Missing assets use built-in shapes for common blocks and deterministic colors for unknown blocks.
- Prepared texture tiles are 16×16 with nearest sampling. Animated textures use their first frame. Weighted model choices use the first alternative. Biome tints are approximations. Block entities, articulated entities, fluid surfaces, emissive materials, custom mod renderers and layered resource packs have limited or no representation. Fallback stairs are straight. Highly complex, intersecting transparent geometry can show approximate depth ordering.
- Fast uses directional shading, face culling and batched geometry. Detailed adds a larger geometry budget, contact shading and 2× supersampling for images up to 1.5 million pixels (about 1224 px square, or a 700 × 1400 pane). Both first attempt full voxel geometry. Sampling becomes coarser when occupied-cell or emitted-face budgets are exceeded. Sparse regions do not allocate a global bounding volume. Static renders and the Preview pane's starting view share one camera: turned 45° and looking down about 25°, 10° lower than true isometric, to show more of a build's sides. Static renders center the projected model faces. The build fills about 97% of the limiting image dimension, with a small inset for tips and edges.
- Admission limits include 32 MiB compressed, 512 MiB expanded, 1 billion total region cells, 1,024 regions and 65,536 distinct states. Files over 32 MiB expanded are streamed rather than buffered, and scenes over about 16.8 million cells are downsampled by powers of two while loading. NBT nesting, palette data, model complexity, overlap work and resource decoding also have limits. Oversized or unsupported files can show an unavailable preview.

## Preview and cache behavior

The thumbnail provider returns one straight-alpha (`WTSAT_ARGB`), top-down, 32-bit DIB at the requested size (capped at 256, Explorer's largest icon tier). Fully transparent pixels are white, so a cache tier that drops alpha shows white instead of black. Explorer also maintains its own thumbnail cache, which can delay visible changes after replacing the asset pack. Try a fresh local copy of a schematic when diagnosing cached results.

The preview handler creates a child HWND and gives a background worker a COM-marshaled reference to the selected stream. The first paint can reuse a cached icon, a saved Litematica screenshot, or a Fast render. The worker then builds a textured mesh of the exposed faces on every side. The initial orthographic view fits the build to the pane. Dragging, zooming and resizing reuse that mesh and its atlas. The GPU keeps the geometry uploaded between frames, and the software renderer supports the same camera controls.

Each pane renders on demand and coalesces input received during a frame into the next camera update. Releasing a drag requests a Detailed frame. Camera frames stay out of the thumbnail cache. Unloading the pane cancels its work, and a new selection opens with its own camera and result mailbox.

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

The Windows workflow builds the x64 DLL, checks its PE exports, and exercises COM activation, DIB pixels/ownership, progressive paints, orbit, pan, zoom, slicing, reset, keyboard forwarding, resizing, selection changes and unload through the native harness for both `.litematic` and `.schem` fixtures. It also tests per-user script registration/rollback, standard-user Shell and `prevhost.exe` activation via `registered-smoke`, and MSI install/uninstall. The Windows job hands its staged files to a Linux packaging job, which builds the ZIP and MSI. On full `v*` release tags (excluding prereleases and `main` nightlies), that job also signs and timestamps the DLLs, CLI, PowerShell scripts and MSI through Azure Artifact Signing, using [jsign](https://github.com/ebourg/jsign) via [`installer/sign.sh`](installer/sign.sh) (GitHub OIDC in the `windows` environment, using `installer/windows-signing-credential.json`). Other builds skip the signing steps and the environment. A clean Windows runner then verifies the Authenticode signatures and timestamps, and the workflow publishes the signed MSI, ZIP and `SHA256SUMS.txt` to GitHub Releases. Nightly builds on `main` publish unsigned packages. See the [Build and verify workflow](https://github.com/karilaa-dev/litematic-preview/actions/workflows/build.yml) for CI runs and artifacts.

The orbit renderer tests check formerly hidden faces, rectangular viewports, pan, zoom and reset on CPU, and compare Vulkan readback with the CPU image. The Windows smoke harness sends input to the native preview child and checks the resulting pixels across three DLL load and unload cycles.

Verified on Windows 11 x64 (build 26200) in a local VM with the packaged 26.3 DLL and MSI:
- Explorer displayed generated thumbnails and the interactive medium-gray 3D preview pane with the bottom-left block-count/dimension badge for `.litematic` and Sponge v3 `.schem` files, including orbiting and switching selections.
- The direct COM smoke harness passed across load, interaction, and unload cycles, and `registered-smoke` obtained a 192 × 192 Shell thumbnail and activated `System32\prevhost.exe` under a standard-user token (medium integrity, RID `0x2000`).
- The MSI took over an existing ZIP registration, upgraded 0.1.0 → 0.1.1 in place, listed cleanly under **Installed apps**, and removed its files, folder, COM classes, and associations on uninstall.
- Low-integrity `prevhost.exe` hosting and Windows ARM64 remain unverified.

[Explorer preview](docs/screenshots/castle-in-explorer.png) · [After orbiting](docs/screenshots/castle-rotated.png) · [Minecraft 26.3 blocks](docs/screenshots/minecraft-26-3.png) · [Sponge `.schem`](docs/screenshots/sponge-schem.png)
