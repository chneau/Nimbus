struct Params {
    texel: vec2<f32>,
    sharpness: f32,
    plane_layout: u32,
    full_range: u32,
    matrix: u32,
    _pad0: u32,
    _pad1: u32,
};

@group(0) @binding(0) var<uniform> p: Params;
@group(0) @binding(1) var samp: sampler;
@group(0) @binding(2) var tex_y: texture_2d<f32>;
@group(0) @binding(3) var tex_u: texture_2d<f32>;
@group(0) @binding(4) var tex_v: texture_2d<f32>;

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) i: u32) -> VsOut {
    let x = f32((i << 1u) & 2u);
    let y = f32(i & 2u);
    var out: VsOut;
    out.pos = vec4<f32>(x * 2.0 - 1.0, 1.0 - y * 2.0, 0.0, 1.0);
    out.uv = vec2<f32>(x, y);
    return out;
}

fn luma(uv: vec2<f32>) -> f32 {
    return textureSampleLevel(tex_y, samp, uv, 0.0).r;
}

fn chroma(uv: vec2<f32>) -> vec2<f32> {
    if (p.plane_layout == 0u) {
        return textureSampleLevel(tex_u, samp, uv, 0.0).rg;
    }
    return vec2<f32>(
        textureSampleLevel(tex_u, samp, uv, 0.0).r,
        textureSampleLevel(tex_v, samp, uv, 0.0).r,
    );
}

fn to_rgb(y: f32, cb: f32, cr: f32) -> vec3<f32> {
    var yy: f32;
    var u: f32;
    var v: f32;
    if (p.full_range == 1u) {
        yy = y;
        u = cb - 0.5;
        v = cr - 0.5;
    } else {
        yy = (y - 16.0 / 255.0) * (255.0 / 219.0);
        u = (cb - 128.0 / 255.0) * (255.0 / 224.0);
        v = (cr - 128.0 / 255.0) * (255.0 / 224.0);
    }

    var rgb: vec3<f32>;
    if (p.matrix == 1u) {
        rgb = vec3<f32>(
            yy + 1.5748 * v,
            yy - 0.18733 * u - 0.46813 * v,
            yy + 1.8556 * u,
        );
    } else {
        rgb = vec3<f32>(
            yy + 1.402 * v,
            yy - 0.344136 * u - 0.714136 * v,
            yy + 1.772 * u,
        );
    }
    return clamp(rgb, vec3<f32>(0.0), vec3<f32>(1.0));
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    var y = luma(in.uv);

    if (p.sharpness > 0.0) {
        let n = luma(in.uv + vec2<f32>(0.0, -p.texel.y));
        let s = luma(in.uv + vec2<f32>(0.0, p.texel.y));
        let e = luma(in.uv + vec2<f32>(p.texel.x, 0.0));
        let w = luma(in.uv + vec2<f32>(-p.texel.x, 0.0));
        let mn = min(y, min(min(n, s), min(e, w)));
        let mx = max(y, max(max(n, s), max(e, w)));
        let amp = sqrt(clamp(min(mn, 1.0 - mx) / max(mx, 0.0001), 0.0, 1.0));
        let peak = -1.0 / mix(8.0, 5.0, clamp(p.sharpness, 0.0, 1.0));
        let wgt = amp * peak;
        y = clamp((y + (n + s + e + w) * wgt) / (1.0 + 4.0 * wgt), 0.0, 1.0);
    }

    let c = chroma(in.uv);
    return vec4<f32>(to_rgb(y, c.x, c.y), 1.0);
}

// FSR source pass: YUV -> RGB at stream resolution, no CAS. RCAS runs after
// EASU in fsr.wgsl.
@fragment
fn fs_yuv(in: VsOut) -> @location(0) vec4<f32> {
    let c = chroma(in.uv);
    return vec4<f32>(to_rgb(luma(in.uv), c.x, c.y), 1.0);
}
