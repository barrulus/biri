uniform float niri_hdr_pq;
uniform float niri_ref_lum_scale;
uniform float niri_linear;
uniform float niri_linear_scale;
uniform float niri_linear_to_ref;
uniform float niri_hdr_to_sdr;

vec3 niri_pq_inv_eotf(vec3 lin) {
    const float pq_m1 = 0.1593017578125;
    const float pq_m2 = 78.84375;
    const float pq_c1 = 0.8359375;
    const float pq_c2 = 18.8515625;
    const float pq_c3 = 18.6875;
    vec3 y = pow(clamp(lin, 0.0, 1.0), vec3(pq_m1));
    return pow((pq_c1 + pq_c2 * y) / (1.0 + pq_c3 * y), vec3(pq_m2));
}

vec3 niri_pq_eotf(vec3 pq) {
    const float pq_m1 = 0.1593017578125;
    const float pq_m2 = 78.84375;
    const float pq_c1 = 0.8359375;
    const float pq_c2 = 18.8515625;
    const float pq_c3 = 18.6875;
    vec3 p = pow(clamp(pq, 0.0, 1.0), vec3(1.0 / pq_m2));
    vec3 n = max(p - vec3(pq_c1), vec3(0.0));
    vec3 d = max(vec3(pq_c2) - pq_c3 * p, vec3(0.000001));
    return pow(n / d, vec3(1.0 / pq_m1));
}

// Output modes 0 and 1 are encoded sRGB and PQ. Modes 2 and 3 use linear
// Rec.2020 with SDR or HDR headroom respectively.
// Only parametric inputs (modes 4..7) use this matrix.
uniform mat3 niri_gamut;
const mat3 niri_to_2020 = mat3(
    0.627404, 0.069097, 0.016391,
    0.329283, 0.919540, 0.088013,
    0.043313, 0.011362, 0.895595);
const mat3 niri_to_709 = mat3(
    1.660491,-0.124550,-0.018151,
   -0.587641, 1.132900,-0.100579,
   -0.072850,-0.008349, 1.118730);

vec3 niri_decode(vec3 c) {
    return mix(c / 12.92, pow(max((c + 0.055) / 1.055, 0.0), vec3(2.4)),
               step(vec3(0.04045), c));
}

vec3 niri_sdr(vec3 linear) {
    vec3 c = niri_to_709 * linear;
    // Shrink out-of-gamut chroma toward equal-luma gray.
    float y = dot(c, vec3(0.2126,0.7152,0.0722));
    if (y <= 0.0) return vec3(0.0);
    if (y > 1.0) c /= y;
    y = min(y, 1.0);
    vec3 delta = c - y;
    float low = max(-min(delta.r,min(delta.g,delta.b)), 0.000001);
    float high = max(max(delta.r,max(delta.g,delta.b)), 0.000001);
    c = clamp(y + delta * min(1.0,min(y/low,(1.0-y)/high)), 0.0, 1.0);
    return mix(12.92*c, 1.055*pow(c,vec3(1.0/2.4))-0.055, step(vec3(0.0031308),c));
}

vec3 niri_tone_map(vec3 c) {
    float y = dot(c, vec3(0.2627,0.6780,0.0593));
    if (y <= 0.75) return c;
    return c * ((1.0 - 0.0625 / (y - 0.5)) / y);
}

vec4 niri_blend(vec4 color) {
#ifdef NIRI_SRGB_INPUT
    if (niri_hdr_pq < 0.5) return color;
    if (color.a <= 0.0) return vec4(0.0);
    vec3 linear = niri_to_2020 * niri_decode(color.rgb / color.a);
    if (niri_hdr_pq == 1.0)
        linear = niri_pq_inv_eotf(linear * niri_ref_lum_scale);
    return vec4(linear * color.a, color.a);
#else
    if (niri_hdr_pq < 0.5 && niri_linear < 0.5 && niri_hdr_to_sdr < 0.5)
        return color;
    float a = color.a;
    if (a <= 0.0) return vec4(0.0);
    vec3 c = color.rgb / a;
    // The capture resolve samples the premultiplied linear scene directly.
    if (niri_linear == 9.0) return vec4(niri_pq_inv_eotf(c * niri_ref_lum_scale) * a, a);
    if (niri_linear == 8.0) return vec4(niri_sdr(c) * a, a);
    float ref = niri_ref_lum_scale > 0.0 ? niri_ref_lum_scale : 0.0203;
    bool pq = niri_hdr_to_sdr > 0.5 || niri_linear == 6.0;
    bool extended = niri_linear == 1.0 || niri_linear == 2.0 || niri_linear == 7.0;
    if (pq) c = niri_pq_eotf(c) / ref;
    else if (extended) c *= (niri_hdr_pq == 1.0 || niri_hdr_pq == 3.0) ? niri_linear_scale / ref : niri_linear_to_ref;
    else if (niri_linear == 3.0 || niri_linear == 5.0)
        c = pow(max(c,0.0),vec3(2.2));
    else c = niri_decode(c);

    if (niri_linear >= 4.0) c = niri_gamut * c;
    else if (niri_linear < 1.5 && !pq) c = niri_to_2020 * c;

    if (niri_hdr_pq == 1.0) c = niri_pq_inv_eotf(c * ref);
    else {
        if (niri_hdr_pq < 3.0 && (pq || extended)) c = niri_tone_map(c);
        if (niri_hdr_pq < 0.5) c = niri_sdr(c);
    }
    return vec4(c*a,a);
#endif
}
float reference_scale() { return niri_ref_lum_scale; }
