# Render timings

Release Rust build (`lto = "fat"`, `codegen-units = 1`, `strip = "symbols"`, `opt-level = "z"` for third-party crates with `opt-level = 3` for decode/hash/render), x86-64 Linux 7.2.15, Intel Core i5-1240P guest with 8 logical CPUs and 7.7 GiB RAM. Both runs used the compressed `LITEMAT2` embedded Minecraft Java 1.21.1 atlas (318 KiB) and synthetic castles without saved images.

| Fixture | Region size | Total voxels | Occupied voxels | Gzip bytes |
| --- | --- | ---: | ---: | ---: |
| small | 23 × 13 × 23 | 6,877 | 2,155 | 917 |
| medium | 63 × 35 × 63 | 138,915 | 32,209 | 4,852 |
| large | 151 × 84 × 151 | 1,915,284 | 390,381 | 32,613 |

Each table reports median milliseconds over five repetitions per fixture and profile. Each cold measurement starts with a new engine, including device/renderer setup and lazy asset chunk/band decoding. File bytes are already in memory. Each group then requests the identical size (image hit) and a size one pixel larger (mesh hit). Fast is 256 px and Detailed is 640 px. A mesh hit includes rasterization and readback. Disk caching is disabled in this benchmark.

## CPU rasterizer (default when no hardware GPU is present)

Software GPU adapters (such as Mesa llvmpipe or WARP) are skipped by default in favor of the tiled AVX2 CPU rasterizer.

| Fixture | Profile | Parse | Device/setup | Mesh | Render/readback | Cold total | Warm mesh total | Warm image total |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| small | Fast | 0.042 | 0.426 | 0.766 | 0.628 | 1.897 | 0.312 | 0.008 |
| small | Detailed | 0.039 | 0.587 | 0.671 | 1.399 | 2.678 | 1.254 | 0.010 |
| medium | Fast | 0.140 | 0.446 | 1.346 | 1.164 | 3.128 | 0.817 | 0.014 |
| medium | Detailed | 0.143 | 0.448 | 1.351 | 2.468 | 4.510 | 2.326 | 0.017 |
| large | Fast | 1.461 | 0.492 | 2.290 | 0.673 | 5.006 | 0.543 | 0.022 |
| large | Detailed | 1.420 | 0.458 | 3.288 | 2.969 | 8.179 | 2.689 | 0.029 |

## wgpu software Vulkan (`LITEMATIC_GPU=software`, Mesa llvmpipe)

| Fixture | Profile | Parse | Device/setup | Mesh | Render/readback | Cold total | Warm mesh total | Warm image total |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| small | Fast | 0.080 | 15.090 | 0.528 | 10.896 | 26.559 | 1.244 | 0.015 |
| small | Detailed | 0.071 | 15.522 | 0.453 | 19.723 | 37.429 | 12.051 | 0.020 |
| medium | Fast | 0.171 | 13.883 | 0.847 | 12.636 | 28.091 | 2.400 | 0.019 |
| medium | Detailed | 0.161 | 13.742 | 0.884 | 23.211 | 38.022 | 12.412 | 0.023 |
| large | Fast | 1.246 | 13.984 | 1.957 | 11.612 | 28.900 | 1.457 | 0.041 |
| large | Detailed | 1.023 | 13.914 | 2.702 | 25.349 | 42.959 | 13.068 | 0.032 |

Stage medians are computed independently. Total includes hashing, scheduling/cache lookup, and bookkeeping. Measurements exclude stream delivery, process startup, Explorer's thumbnail cache and PNG encoding. Windows desktop latency remains to be measured.

[Full CPU CSV](benchmark-cpu.csv) · [Full Vulkan CSV](benchmark-vulkan.csv)

## Reproduce

Set `LITEMATIC_ASSET_PACK` to the prepared 1.21.1 pack as in the [source build instructions](../README.md#build-and-diagnose) and use a clean user asset configuration. The bench command exports each rendered PNG once and writes per-phase measurements to stdout.

```sh
cargo run --locked --release -p litematic-core --example fixtures -- fixtures
cargo run --locked --release -p litematic-preview -- bench fixtures/small.litematic fixtures/medium.litematic fixtures/large.litematic --repeats 5 --output bench-output > timings.csv
```
