# Render timings

Release Rust build, x86-64 Linux 7.2.15, Intel Core i5-1240P guest with 8 logical CPUs and 7.7 GiB RAM. The wgpu run used Mesa 26.2.5 llvmpipe on Vulkan (LLVM 23.1.3, 256 bits), a software Vulkan driver. The other run used the project's CPU rasterizer with no graphics adapter. Both used the embedded Minecraft Java 1.21.1 atlas and synthetic castles without saved images.

| Fixture | Region size | Total voxels | Occupied voxels | Gzip bytes |
| --- | --- | ---: | ---: | ---: |
| small | 23 × 13 × 23 | 6,877 | 2,155 | 917 |
| medium | 63 × 35 × 63 | 138,915 | 32,209 | 4,852 |
| large | 151 × 84 × 151 | 1,915,284 | 390,381 | 32,613 |

The table reports median milliseconds over five repetitions per fixture and profile through wgpu. Each cold measurement starts with a new engine, including new device and pipeline creation. File bytes are already in memory. The OS and graphics driver may retain their own caches. Each group then requests the identical size (image hit) and a size one pixel larger (mesh hit). Fast is 256 px and Detailed is 640 px. A mesh hit includes rasterization and readback. Disk caching is disabled in this benchmark.

| Fixture | Profile | Parse | Device/setup | Mesh | Render/readback | Cold total | Warm mesh total | Warm image total |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| small | Fast | 0.090 | 17.056 | 0.997 | 9.365 | 27.319 | 2.043 | 0.015 |
| small | Detailed | 0.085 | 16.781 | 0.950 | 19.540 | 38.183 | 14.641 | 0.021 |
| medium | Fast | 0.488 | 17.006 | 15.242 | 12.107 | 47.965 | 6.619 | 0.023 |
| medium | Detailed | 0.478 | 16.925 | 12.315 | 29.119 | 60.421 | 17.013 | 0.025 |
| large | Fast | 9.848 | 16.720 | 27.589 | 8.449 | 64.081 | 3.067 | 0.040 |
| large | Detailed | 7.021 | 16.459 | 48.890 | 31.181 | 108.676 | 20.046 | 0.031 |

Stage medians are computed independently. Total includes hashing, scheduling/cache lookup, and bookkeeping. The first small Fast Vulkan render took 169.508 ms, including 131.567 ms for setup. In a separate two-process CLI run with a fresh writable image cache, the medium Fast render took 77.805 ms and the second process read the disk image in 0.222 ms. The two exported PNGs had identical SHA-256 digests. Measurements exclude stream delivery, process startup, Explorer's thumbnail cache and PNG encoding. Windows desktop latency remains to be measured.

[Full Vulkan CSV](benchmark-vulkan.csv) · [Full CPU fallback CSV](benchmark-cpu.csv)

## Reproduce

Set LITEMATIC_ASSET_PACK to the prepared 1.21.1 pack as in the [source build instructions](../README.md#build-and-diagnose) and use a clean user asset configuration. The bench command exports each rendered PNG once and writes per-phase measurements to stdout.

```sh
cargo run --locked --release -p litematic-core --example fixtures -- fixtures
cargo run --locked --release -p litematic-preview -- bench fixtures/small.litematic fixtures/medium.litematic fixtures/large.litematic --repeats 5 --output bench-output > timings.csv
```
