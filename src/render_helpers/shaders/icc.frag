precision highp float;
uniform sampler2D screen_tex;
uniform vec2 screen_size;
vec3 icc_lookup(vec3 rgb);

void main() {
    // Both the blit and the lookup use native framebuffer coordinates.
    gl_FragColor = vec4(icc_lookup(texture2D(screen_tex, gl_FragCoord.xy / screen_size).rgb), 1.0);
}
