struct Out {
    @builtin(position) p: vec4f,
    @location(0) uv: vec2f,
    @location(1) color: vec4f,
}

@group(0) @binding(2) var<uniform> camera: mat4x4f;

@vertex fn vs(@location(0) p: vec3f, @location(1) uv: vec2f, @location(2) color: vec4f) -> Out {
    return Out(camera * vec4f(p, 1.0), uv, color);
}

@group(0) @binding(0) var atlas: texture_2d<f32>;
@group(0) @binding(1) var atlas_sampler: sampler;

@fragment fn fs_solid(in: Out) -> @location(0) vec4f {
    let value = textureSample(atlas, atlas_sampler, in.uv) * in.color;
    return vec4f(value.rgb, 1.0);
}

@fragment fn fs_alpha(in: Out) -> @location(0) vec4f {
    let value = textureSample(atlas, atlas_sampler, in.uv) * in.color;
    if value.a < 0.01 { discard; }
    return vec4f(value.rgb * value.a, value.a);
}

@vertex fn vs_resolve(@builtin(vertex_index) idx: u32) -> @builtin(position) vec4f {
    let x = f32((idx & 1u) << 2u) - 1.0;
    let y = f32((idx & 2u) << 1u) - 1.0;
    return vec4f(x, y, 0.0, 1.0);
}

@group(0) @binding(0) var hi_tex: texture_2d<f32>;

@fragment fn fs_resolve_2x(@builtin(position) pos: vec4f) -> @location(0) vec4f {
    let base = vec2i(pos.xy) * 2;
    let p00 = textureLoad(hi_tex, base + vec2i(0, 0), 0);
    let p10 = textureLoad(hi_tex, base + vec2i(1, 0), 0);
    let p01 = textureLoad(hi_tex, base + vec2i(0, 1), 0);
    let p11 = textureLoad(hi_tex, base + vec2i(1, 1), 0);
    let sum = p00 + p10 + p01 + p11;
    if sum.a <= 0.0 {
        return vec4f(0.0, 0.0, 0.0, 0.0);
    }
    return vec4f(clamp(sum.rgb / sum.a, vec3f(0.0), vec3f(1.0)), sum.a * 0.25);
}
