struct Out {
    @builtin(position) p:vec4f,
    @location(0) uv:vec2f,
    @location(1) color:vec4f,
}
@vertex fn vs(@location(0) p:vec3f,@location(1) uv:vec2f,@location(2) color:vec4f)->Out {
    return Out(vec4f(p,1.),uv,color);
}
@group(0) @binding(0) var atlas:texture_2d<f32>;
@group(0) @binding(1) var atlas_sampler:sampler;
@fragment fn fs(in:Out)->@location(0) vec4f {
    let value=textureSample(atlas,atlas_sampler,in.uv)*in.color;
    if value.a < 0.01 {discard;}
    return vec4f(value.rgb*value.a,value.a);
}
