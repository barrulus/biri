precision highp float;
uniform highp sampler2D screen_tex;
uniform vec2 screen_size;
uniform float output_mode;
uniform float output_peak;
uniform float levels;
vec3 icc_lookup(vec3 rgb);
vec3 niri_sdr(vec3 linear);
vec3 niri_pq_inv_eotf(vec3 linear);
float reference_scale();

void main() {
    vec3 c = texture2D(screen_tex, gl_FragCoord.xy / screen_size).rgb;
    if (output_mode == 0.0) c = icc_lookup(c);
    else if (output_mode == 1.0) c = niri_sdr(c);
    else if (output_mode == 2.0) c = icc_lookup(pow(max(c,0.0),vec3(1.0/2.2)));
    else {
        float white = reference_scale();
        // PQ is absolute. Only compress when a display peak is configured.
        // Scaling all channels together preserves hue and leaves SDR white alone.
        if (output_peak > white) {
            float limit = output_peak / white;
            float knee = max(1.0, 0.75 * limit);
            float peak = max(c.r, max(c.g, c.b));
            if (peak > knee) {
                float excess = peak - knee;
                c *= (knee + excess / (1.0 + excess / (limit - knee))) / peak;
            }
        }
        c = niri_pq_inv_eotf(c * white);
        if (output_mode == 4.0) c = icc_lookup(c);
    }
    // Stable interleaved gradient noise, one output code value peak-to-peak.
    float noise = fract(52.9829189 * fract(dot(gl_FragCoord.xy,vec2(0.06711056,0.00583715))));
    gl_FragColor = vec4(c + (noise - 0.5)/levels,1.0);
}
