# Render timings

Release Rust build, x86-64 Linux 7.2.15, Intel Core i5-1240P guest with 8 logical CPUs and 7.7 GiB RAM. The wgpu run used Mesa 26.2.5 llvmpipe on Vulkan (LLVM 23.1.3, 256 bits), a software Vulkan driver. The other run used the project's CPU rasterizer with no graphics adapter. Both used built-in fallback materials and synthetic castles without saved images.

| Fixture | Region size | Total voxels | Occupied voxels | Gzip bytes |
| --- | --- | ---: | ---: | ---: |
| small | 23 × 13 × 23 | 6,877 | 2,155 | 917 |
| medium | 63 × 35 × 63 | 138,915 | 32,209 | 4,852 |
| large | 151 × 84 × 151 | 1,915,284 | 390,381 | 32,613 |

The table reports median milliseconds over five repetitions per fixture and profile through wgpu. Each cold measurement starts with a new engine, including new device and pipeline creation. File bytes are already in memory. The OS and graphics driver may retain their own caches. Each group then requests the identical size (image hit) and a size one pixel larger (mesh hit). Fast is 256 px and Detailed is 640 px. A mesh hit includes rasterization and readback. Disk caching is disabled in this benchmark.

| Fixture | Profile | Parse | Device/setup | Mesh | Render/readback | Cold total | Warm mesh total | Warm image total |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| small | Fast | 0.095 | 12.804 | 0.783 | 8.473 | 21.917 | 2.036 | 0.016 |
| small | Detailed | 0.080 | 11.726 | 0.750 | 20.696 | 32.760 | 15.595 | 0.018 |
| medium | Fast | 0.447 | 12.525 | 14.748 | 14.108 | 42.193 | 6.147 | 0.021 |
| medium | Detailed | 0.514 | 11.460 | 13.026 | 27.212 | 55.336 | 19.225 | 0.022 |
| large | Fast | 5.818 | 11.093 | 31.938 | 9.333 | 60.276 | 3.843 | 0.035 |
| large | Detailed | 5.469 | 11.350 | 51.400 | 39.464 | 106.886 | 20.220 | 0.035 |

Stage medians are computed independently. Total includes hashing, scheduling/cache lookup, and bookkeeping. The first small Fast Vulkan render took 129.878 ms, including 78.083 ms for setup. In a separate two-process CLI run with a fresh writable image cache, the medium Fast render took 237.173 ms and the second process read the disk image in 0.233 ms. The two exported PNGs had identical SHA-256 digests. Measurements exclude stream delivery, process startup, Explorer's thumbnail cache and PNG encoding. Windows desktop latency remains to be measured.

[Full Vulkan CSV](benchmark-vulkan.csv) · [Full CPU fallback CSV](benchmark-cpu.csv)

## Reproduce

Use a release build and a clean user asset configuration to reproduce the fixture-only scenario. The bench command exports each rendered PNG once and writes per-phase measurements to stdout.

```sh
cargo run --locked --release -p litematic-core --example fixtures -- fixtures
cargo run --locked --release -p litematic-preview -- bench fixtures/small.litematic fixtures/medium.litematic fixtures/large.litematic --repeats 5 --output bench-output > timings.csv
```
