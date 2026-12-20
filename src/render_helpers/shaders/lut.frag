uniform highp sampler2D icc_lut;

// The two halves contain the high and low bytes of the same 33³ lattice.
// Bilinear filtering interpolates red and green within each blue slice.
vec3 icc_slice(vec2 rg, float b) {
    vec2 uv = (rg + vec2(33.0 * b, 0.0) + 0.5) / vec2(1089.0, 66.0);
    vec3 hi = texture2D(icc_lut, uv).rgb;
    vec3 lo = texture2D(icc_lut, uv + vec2(0.0, 0.5)).rgb;
    return (hi * 256.0 + lo) / 257.0;
}

vec3 icc_lookup(vec3 rgb) {
    vec3 p = clamp(rgb, 0.0, 1.0) * 32.0;
    float b = min(floor(p.b), 31.0);
    return mix(icc_slice(p.rg,b), icc_slice(p.rg,b+1.0), p.b-b);
}
