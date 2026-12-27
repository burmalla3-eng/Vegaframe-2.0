// HLSL-шейдеры компилируются во время запуска через D3DCompile (d3dcompiler_47.dll).

pub const VERTEX: &str = r#"
struct VSOut {
    float4 pos : SV_Position;
    float2 uv  : TEXCOORD0;
};

VSOut main(uint id : SV_VertexID) {
    float2 uv = float2((id == 1) ? 2.0 : 0.0, (id == 2) ? 2.0 : 0.0);
    VSOut o;
    o.uv = uv;
    o.pos = float4(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0, 0.0, 1.0);
    return o;
}
"#;

pub const PIXEL: &str = r#"
cbuffer FrameCb : register(b0) {
    float texel_x;
    float texel_y;
    float blend_t;
    float motion;
    float frame_w;
    float frame_h;
    float pad0;
    float pad1;
};

Texture2D<float4> PrevTex : register(t0);
Texture2D<float4> CurTex  : register(t1);
Texture2D<float2> FlowTex : register(t2);
SamplerState LinearClamp : register(s0);

struct PSIn {
    float4 pos : SV_Position;
    float2 uv  : TEXCOORD0;
};

float4 main(PSIn i) : SV_Target {
    // motion == 0: обычный кадр, точная выборка из CurTex (при совпадении размеров — пиксель в пиксель).
    if (motion < 0.5) {
        return CurTex.SampleLevel(LinearClamp, i.uv, 0);
    }

    float2 f = FlowTex.SampleLevel(LinearClamp, i.uv, 0);
    f = clamp(f, float2(-96.0, -96.0), float2(96.0, 96.0));

    // f - движение из предыдущего кадра в текущий, в пикселях полного разрешения.
    float2 uv_prev = i.uv - f * (blend_t * float2(texel_x, texel_y));
    float2 uv_cur  = i.uv + f * ((1.0 - blend_t) * float2(texel_x, texel_y));

    float4 a = PrevTex.SampleLevel(LinearClamp, uv_prev, 0);
    float4 b = CurTex.SampleLevel(LinearClamp, uv_cur, 0);
    return lerp(a, b, blend_t);
}
"#;

pub const DOWNSAMPLE: &str = r#"
cbuffer FlowCb : register(b0) {
    uint dst_w;
    uint dst_h;
    uint src_w;
    uint src_h;
    uint radius;
    uint block;
    float penalty;
    float flow_pad;
};

Texture2D<float4> SrcTex : register(t0);
RWTexture2D<float> DstLuma : register(u0);

[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    if (id.x >= dst_w || id.y >= dst_h) return;

    uint2 base = id.xy * block;
    float sum = 0.0;
    float n = 0.0;

    for (uint y = 0; y < block; ++y) {
        for (uint x = 0; x < block; ++x) {
            uint2 p = base + uint2(x, y);
            if (p.x < src_w && p.y < src_h) {
                float3 c = SrcTex.Load(int3(p, 0)).rgb;
                sum += dot(c, float3(0.2126, 0.7152, 0.0722));
                n += 1.0;
            }
        }
    }

    DstLuma[id.xy] = (n > 0.0) ? (sum / n) : 0.0;
}
"#;

pub const FLOW: &str = r#"
cbuffer FlowCb : register(b0) {
    uint dst_w;
    uint dst_h;
    uint src_w;
    uint src_h;
    uint radius;
    uint block;
    float penalty;
    float flow_pad;
};

Texture2D<float> PrevLuma : register(t0);
Texture2D<float> CurLuma  : register(t1);
RWTexture2D<float2> FlowOut : register(u0);

// SAD блока 3x3 вокруг ячейки c при смещении off (в ячейках).
float sad_at(int2 c, int2 off) {
    int max_x = int(dst_w) - 1;
    int max_y = int(dst_h) - 1;
    float s = 0.0;

    for (int by = -1; by <= 1; ++by) {
        for (int bx = -1; bx <= 1; ++bx) {
            int2 qc = clamp(c + int2(bx, by), int2(0, 0), int2(max_x, max_y));
            int2 qp = clamp(qc - off, int2(0, 0), int2(max_x, max_y));
            float a = CurLuma.Load(int3(qc, 0));
            float b = PrevLuma.Load(int3(qp, 0));
            s += abs(a - b);
        }
    }

    return s / 9.0;
}

[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    int2 c = int2(id.xy);
    if (c.x >= int(dst_w) || c.y >= int(dst_h)) return;

    int R = int(radius);

    // Нулевой вектор проверяем первым: в однотонных/шумных областях выбираем покой.
    float best = sad_at(c, int2(0, 0));
    int2 best_off = int2(0, 0);

    for (int dy = -R; dy <= R; ++dy) {
        for (int dx = -R; dx <= R; ++dx) {
            if (dx == 0 && dy == 0) continue;
            if (dx * dx + dy * dy > R * R) continue;

            float cost = sad_at(c, int2(dx, dy)) + penalty * float(abs(dx) + abs(dy));
            if (cost + 1e-5 < best) {
                best = cost;
                best_off = int2(dx, dy);
            }
        }
    }

    // Вектор храним в пикселях полного разрешения: из prev в cur.
    FlowOut[c] = float2(best_off) * float(block);
}
"#;

pub const SMOOTH: &str = r#"
cbuffer FlowCb : register(b0) {
    uint dst_w;
    uint dst_h;
    uint src_w;
    uint src_h;
    uint radius;
    uint block;
    float penalty;
    float flow_pad;
};

Texture2D<float2> FlowIn : register(t0);
RWTexture2D<float2> FlowOut : register(u0);

[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    int2 c = int2(id.xy);
    if (c.x >= int(dst_w) || c.y >= int(dst_h)) return;

    int2 hi = int2(int(dst_w) - 1, int(dst_h) - 1);
    float2 center = FlowIn.Load(int3(c, 0));

    float2 sum = center;
    float wsum = 1.0;

    for (int dy = -1; dy <= 1; ++dy) {
        for (int dx = -1; dx <= 1; ++dx) {
            if (dx == 0 && dy == 0) continue;

            float2 f = FlowIn.Load(int3(clamp(c + int2(dx, dy), int2(0, 0), hi), 0));
            float2 d = f - center;
            float w = exp(-dot(d, d) / 128.0);
            sum += f * w;
            wsum += w;
        }
    }

    FlowOut[c] = sum / wsum;
}
"#;
