// Every pass draws one triangle covering its target.
Texture2D source : register(t0);
Texture2D ink : register(t1);
SamplerState linear_clamp : register(s0);

cbuffer Blur : register(b0) {
    float2 origin;      // source pixel matching destination pixel (0, 0)
    float2 source_size; // of the source texture
    float2 low;         // only source pixels inside low..high may be read
    float2 high;
    float2 axis;        // blur direction
    float scale;        // source pixels per destination pixel
    float sigma;
};

cbuffer Material : register(b1) {
    float2 window_size;
    float2 card_origin;   // of the card inside the window
    float2 card_size;
    float2 sample_origin; // card origin inside the blurred area, in screen pixels
    float2 blur_size;     // screen pixels covered by the blurred texture
    float radius;
    float opacity;        // of the tint
    float4 tint;
    float4 text;
    float noise;
    float shadow;
    float dark;
    float unit;           // screen pixels per logical pixel
};

float4 vs(uint id : SV_VertexID) : SV_Position {
    float2 uv = float2((id << 1) & 2, id & 2);
    return float4(uv * float2(2, -2) + float2(-1, 1), 0, 1);
}

// Reading never leaves the permitted rectangle, so nothing outside it can bleed in.
float3 fetch(float2 pixel) {
    return source.SampleLevel(linear_clamp, clamp(pixel, low + 0.5, high - 0.5) / source_size, 0).rgb;
}

// Halves the picture (scale 2), or copies it (scale 1).
float4 down(float4 pos : SV_Position) : SV_Target {
    float2 centre = origin + pos.xy * scale;
    float o = scale - 1;
    float3 c = fetch(centre + float2(-o, -o)) + fetch(centre + float2(o, -o))
             + fetch(centre + float2(-o, o)) + fetch(centre + float2(o, o));
    return float4(c / 4, 1);
}

// One direction of a Gaussian; neighbouring texels are merged into one bilinear read.
float4 blur(float4 pos : SV_Position) : SV_Target {
    float3 sum = fetch(pos.xy);
    float total = 1;
    int reach = (int)ceil(sigma * 3);
    [loop] for (int i = 1; i <= reach; i += 2) {
        float a = exp(-0.5 * i * i / (sigma * sigma));
        float b = exp(-0.5 * (i + 1) * (i + 1) / (sigma * sigma));
        float w = a + b;
        float2 offset = axis * (i + b / w);
        sum += (fetch(pos.xy + offset) + fetch(pos.xy - offset)) * w;
        total += 2 * w;
    }
    return float4(sum / total, 1);
}

float rounded_box(float2 p, float2 half_size, float r) {
    float2 q = abs(p) - (half_size - r);
    return length(max(q, 0)) + min(max(q.x, q.y), 0) - r;
}

float hash(float2 p) {
    float3 q = frac(p.xyx * 0.1031);
    q += dot(q, q.yzx + 33.33);
    return frac((q.x + q.y) * q.z);
}

float4 material(float4 pos : SV_Position) : SV_Target {
    float2 p = pos.xy - card_origin;
    float2 half_size = card_size / 2;
    float d = rounded_box(p - half_size, half_size, radius);
    float coverage = saturate(0.5 - d);

    // Soft shadow: the same outline, dropped a little and faded over a wide distance.
    float sd = rounded_box(p - half_size - float2(0, 8 * unit), half_size, radius);
    float fade = saturate(1 - (sd + 6 * unit) / (30 * unit));
    float shade = shadow * fade * fade * (1 - coverage);

    float3 behind = source.SampleLevel(linear_clamp, (sample_origin + p) / blur_size, 0).rgb;
    // Acrylic keeps the hue behind but pulls its brightness toward the tint, so text stays readable.
    float3 luma = float3(0.299, 0.587, 0.114);
    float l = dot(behind, luma);
    behind = lerp(l.xxx, behind, 1.25);
    behind += (dot(tint.rgb, luma) - l) * opacity * 0.6;
    float3 color = lerp(saturate(behind), tint.rgb, opacity);
    color += (hash(p) - 0.5) * noise;

    // Hairline highlight inside the edge, brightest at the top.
    float rim = saturate(1 - abs(d + 0.75 * unit) / (0.75 * unit));
    float light = lerp(0.30, 0.08, saturate(p.y / card_size.y)) * lerp(1.8, 1.0, dark);
    color = lerp(color, 1.0.xxx, rim * light);

    // Text and controls sit on top of the glass at full strength.
    float2 at = p / card_size;
    float mask = all(at >= 0) && all(at < 1) ? ink.SampleLevel(linear_clamp, at, 0).r : 0;
    color = lerp(color, text.rgb, mask);

    return float4(saturate(color) * coverage, coverage + shade);
}
