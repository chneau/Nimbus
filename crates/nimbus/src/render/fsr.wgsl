// FidelityFX Super Resolution 1 spatial upscaler: EASU followed by RCAS.
//
// This is a WGSL port of AMD's public FidelityFX FSR 1 math
// (`ffx_fsr1.h`, v1.20210629, MIT). EASU is a 12-tap edge-adaptive
// Lanczos-2 approximation; RCAS is the robust contrast-adaptive sharpen
// that runs on the EASU result. The two stages share a workgroup tile so
// the whole upscale is one compute pass.

struct Params {
    src: vec2<f32>,
    dst: vec2<f32>,
    sharpness: f32,
    _pad0: f32,
    _pad1: f32,
    _pad2: f32,
};

@group(0) @binding(0) var<uniform> p: Params;
@group(0) @binding(1) var samp: sampler;
@group(0) @binding(2) var src: texture_2d<f32>;
@group(0) @binding(3) var dst: texture_storage_2d<rgba8unorm, write>;

const TILE: u32 = 10u;
const TILE_OUT: u32 = 8u;

var<workgroup> tile: array<vec4<f32>, 100>;

fn saturate(v: f32) -> f32 {
    return clamp(v, 0.0, 1.0);
}

fn gather_r(uv: vec2<f32>) -> vec4<f32> {
    return textureGather(0, src, samp, uv);
}
fn gather_g(uv: vec2<f32>) -> vec4<f32> {
    return textureGather(1, src, samp, uv);
}
fn gather_b(uv: vec2<f32>) -> vec4<f32> {
    return textureGather(2, src, samp, uv);
}

struct EasuSet {
    dir: vec2<f32>,
    len: f32,
};

fn add_set(
    s: EasuSet,
    pp: vec2<f32>,
    w: f32,
    la: f32,
    lb: f32,
    lc: f32,
    ld: f32,
    le: f32,
) -> EasuSet {
    var dir = s.dir;
    var len = s.len;

    let len_x = max(abs(ld - lc), abs(lc - lb));
    let dir_x = ld - lb;
    dir.x += dir_x * w;
    var lx = saturate(abs(dir_x) * (1.0 / max(len_x, 1e-6)));
    lx *= lx;
    len += lx * w;

    let len_y = max(abs(le - lc), abs(lc - la));
    let dir_y = le - la;
    dir.y += dir_y * w;
    var ly = saturate(abs(dir_y) * (1.0 / max(len_y, 1e-6)));
    ly *= ly;
    len += ly * w;

    return EasuSet(dir, len);
}

fn tap_w(off: vec2<f32>, dir: vec2<f32>, len: vec2<f32>, lob: f32, clp: f32) -> f32 {
    let v = vec2<f32>(dot(off, dir), dot(off, vec2<f32>(-dir.y, dir.x))) * len;
    let d2 = min(dot(v, v), clp);
    let wb = 2.0 / 5.0 * d2 - 1.0;
    let wa = lob * d2 - 1.0;
    return (25.0 / 16.0 * wb * wb - (25.0 / 16.0 - 1.0)) * wa * wa;
}

fn easu(ip: vec2<f32>) -> vec3<f32> {
    // At 1:1 there is no spatial work for EASU. Returning the source texel
    // keeps FSR from softening a stream that exactly fills the video rect.
    if (all(p.src == p.dst)) {
        return textureLoad(src, vec2<i32>(floor(ip)), 0).rgb;
    }
    // FsrEasuCon: output pixel centre -> input pixel coordinate.
    let scale = p.src / p.dst;
    let pp = ip * scale + 0.5 * scale - 0.5;
    let fp = floor(pp);
    let f = pp - fp;

    // Gather centres, in source texels. Same layout as FSR1:
    //    b c
    //  e f g h
    //  i j k l
    //    n o
    let p0 = (fp + vec2<f32>(1.0, -1.0)) / p.src;
    let p1 = p0 + vec2<f32>(-1.0, 2.0) / p.src;
    let p2 = p0 + vec2<f32>(1.0, 2.0) / p.src;
    let p3 = p0 + vec2<f32>(0.0, 4.0) / p.src;

    let bczz_r = gather_r(p0);
    let bczz_g = gather_g(p0);
    let bczz_b = gather_b(p0);
    let ijfe_r = gather_r(p1);
    let ijfe_g = gather_g(p1);
    let ijfe_b = gather_b(p1);
    let klhg_r = gather_r(p2);
    let klhg_g = gather_g(p2);
    let klhg_b = gather_b(p2);
    let zzon_r = gather_r(p3);
    let zzon_g = gather_g(p3);
    let zzon_b = gather_b(p3);

    let bczz_l = bczz_b * 0.5 + (bczz_r * 0.5 + bczz_g);
    let ijfe_l = ijfe_b * 0.5 + (ijfe_r * 0.5 + ijfe_g);
    let klhg_l = klhg_b * 0.5 + (klhg_r * 0.5 + klhg_g);
    let zzon_l = zzon_b * 0.5 + (zzon_r * 0.5 + zzon_g);

    let bl = bczz_l.x;
    let cll = bczz_l.y;
    let il = ijfe_l.x;
    let jl = ijfe_l.y;
    let fl = ijfe_l.z;
    let el = ijfe_l.w;
    let kl = klhg_l.x;
    let ll = klhg_l.y;
    let hl = klhg_l.z;
    let gl = klhg_l.w;
    let ol = zzon_l.z;
    let nl = zzon_l.w;

    var s = EasuSet(vec2<f32>(0.0), 0.0);
    s = add_set(s, f, (1.0 - f.x) * (1.0 - f.y), bl, el, fl, gl, jl);
    s = add_set(s, f, f.x * (1.0 - f.y), cll, fl, gl, hl, kl);
    s = add_set(s, f, (1.0 - f.x) * f.y, fl, il, jl, kl, nl);
    s = add_set(s, f, f.x * f.y, gl, jl, kl, ll, ol);

    var dir = s.dir;
    var len = s.len;
    var dir_r = dot(dir, dir);
    let zro = dir_r < (1.0 / 32768.0);
    dir_r = inverseSqrt(dir_r);
    dir_r = select(dir_r, 1.0, zro);
    dir.x = select(dir.x, 1.0, zro);
    dir *= dir_r;

    len *= 0.5;
    len *= len;
    let stretch = dot(dir, dir) / max(abs(dir.x), abs(dir.y));
    let len2 = vec2<f32>(1.0 + (stretch - 1.0) * len, 1.0 - 0.5 * len);
    let lob = 0.5 + ((1.0 / 4.0 - 0.04) - 0.5) * len;
    let clp = 1.0 / lob;

    let min4 = min(min(vec3<f32>(ijfe_r.z, ijfe_g.z, ijfe_b.z),
                      vec3<f32>(klhg_r.w, klhg_g.w, klhg_b.w)),
                   min(vec3<f32>(ijfe_r.y, ijfe_g.y, ijfe_b.y),
                       vec3<f32>(klhg_r.x, klhg_g.x, klhg_b.x)));
    let max4 = max(max(vec3<f32>(ijfe_r.z, ijfe_g.z, ijfe_b.z),
                      vec3<f32>(klhg_r.w, klhg_g.w, klhg_b.w)),
                   max(vec3<f32>(ijfe_r.y, ijfe_g.y, ijfe_b.y),
                       vec3<f32>(klhg_r.x, klhg_g.x, klhg_b.x)));

    let cb = vec3<f32>(bczz_r.x, bczz_g.x, bczz_b.x);
    let cc = vec3<f32>(bczz_r.y, bczz_g.y, bczz_b.y);
    let ci = vec3<f32>(ijfe_r.x, ijfe_g.x, ijfe_b.x);
    let cj = vec3<f32>(ijfe_r.y, ijfe_g.y, ijfe_b.y);
    let cf = vec3<f32>(ijfe_r.z, ijfe_g.z, ijfe_b.z);
    let ce = vec3<f32>(ijfe_r.w, ijfe_g.w, ijfe_b.w);
    let ck = vec3<f32>(klhg_r.x, klhg_g.x, klhg_b.x);
    let cl = vec3<f32>(klhg_r.y, klhg_g.y, klhg_b.y);
    let ch = vec3<f32>(klhg_r.z, klhg_g.z, klhg_b.z);
    let cg = vec3<f32>(klhg_r.w, klhg_g.w, klhg_b.w);
    let co = vec3<f32>(zzon_r.z, zzon_g.z, zzon_b.z);
    let cn = vec3<f32>(zzon_r.w, zzon_g.w, zzon_b.w);

    var a_c = vec3<f32>(0.0);
    var a_w = 0.0;
    var w = tap_w(vec2<f32>(0.0, -1.0) - f, dir, len2, lob, clp);
    a_c += cb * w;
    a_w += w;
    w = tap_w(vec2<f32>(1.0, -1.0) - f, dir, len2, lob, clp);
    a_c += cc * w;
    a_w += w;
    w = tap_w(vec2<f32>(-1.0, 1.0) - f, dir, len2, lob, clp);
    a_c += ci * w;
    a_w += w;
    w = tap_w(vec2<f32>(0.0, 1.0) - f, dir, len2, lob, clp);
    a_c += cj * w;
    a_w += w;
    w = tap_w(vec2<f32>(0.0, 0.0) - f, dir, len2, lob, clp);
    a_c += cf * w;
    a_w += w;
    w = tap_w(vec2<f32>(-1.0, 0.0) - f, dir, len2, lob, clp);
    a_c += ce * w;
    a_w += w;
    w = tap_w(vec2<f32>(1.0, 1.0) - f, dir, len2, lob, clp);
    a_c += ck * w;
    a_w += w;
    w = tap_w(vec2<f32>(2.0, 1.0) - f, dir, len2, lob, clp);
    a_c += cl * w;
    a_w += w;
    w = tap_w(vec2<f32>(2.0, 0.0) - f, dir, len2, lob, clp);
    a_c += ch * w;
    a_w += w;
    w = tap_w(vec2<f32>(1.0, 0.0) - f, dir, len2, lob, clp);
    a_c += cg * w;
    a_w += w;
    w = tap_w(vec2<f32>(1.0, 2.0) - f, dir, len2, lob, clp);
    a_c += co * w;
    a_w += w;
    w = tap_w(vec2<f32>(0.0, 2.0) - f, dir, len2, lob, clp);
    a_c += cn * w;
    a_w += w;

    return min(max4, max(min4, a_c / max(a_w, 1e-6)));
}

fn luma(c: vec3<f32>) -> f32 {
    return c.b * 0.5 + (c.r * 0.5 + c.g);
}

fn rcas(b: vec3<f32>, d: vec3<f32>, e: vec3<f32>, f: vec3<f32>, h: vec3<f32>) -> vec3<f32> {
    let bl = luma(b);
    let dl = luma(d);
    let el = luma(e);
    let fl = luma(f);
    let hl = luma(h);

    let nz0 = 0.25 * bl + 0.25 * dl + 0.25 * fl + 0.25 * hl - el;
    let lo = min(min(min(bl, dl), min(el, fl)), hl);
    let hi = max(max(max(bl, dl), max(el, fl)), hl);
    let range = hi - lo;
    var nz = select(0.0, saturate(abs(nz0) / max(range, 1e-6)), range > 1e-6);
    nz = -0.5 * nz + 1.0;

    let mn4 = min(min(b, d), min(f, h));
    let mx4 = max(max(b, d), max(f, h));
    let hit_min = min(mn4, e) / max(4.0 * mx4, vec3<f32>(1e-6));
    let max_den = 4.0 * mn4 - vec3<f32>(4.0);
    let safe_max_den = select(max_den, vec3<f32>(1e-6), abs(max_den) < vec3<f32>(1e-6));
    let hit_max = (vec3<f32>(1.0) - max(mx4, e)) / safe_max_den;
    let lobe3 = max(-hit_min, hit_max);
    let lobe = max(-0.1875, min(max(lobe3.r, max(lobe3.g, lobe3.b)), 0.0)) * p.sharpness * nz;
    let rcp = 1.0 / (4.0 * lobe + 1.0);
    return (lobe * (b + d + f + h) + e) * rcp;
}

@compute @workgroup_size(10, 10, 1)
fn main(
    @builtin(workgroup_id) wg: vec3<u32>,
    @builtin(local_invocation_id) lid: vec3<u32>,
) {
    let origin = vec2<i32>(wg.xy * TILE_OUT) - vec2<i32>(1, 1);
    let out = origin + vec2<i32>(lid.xy);
    let dims = vec2<i32>(p.dst);
    let clamped = clamp(out, vec2<i32>(0), max(dims - vec2<i32>(1), vec2<i32>(0)));
    let c = easu(vec2<f32>(clamped) + vec2<f32>(0.5));
    let idx = lid.y * TILE + lid.x;
    tile[idx] = vec4<f32>(c, 1.0);
    workgroupBarrier();

    if (lid.x >= 1u && lid.x <= TILE_OUT && lid.y >= 1u && lid.y <= TILE_OUT) {
        if (out.x >= 0 && out.y >= 0 && out.x < dims.x && out.y < dims.y) {
            let b = tile[idx - TILE].rgb;
            let d = tile[idx - 1u].rgb;
            let e = tile[idx].rgb;
            let f = tile[idx + 1u].rgb;
            let h = tile[idx + TILE].rgb;
            textureStore(dst, out, vec4<f32>(rcas(b, d, e, f, h), 1.0));
        }
    }
}
