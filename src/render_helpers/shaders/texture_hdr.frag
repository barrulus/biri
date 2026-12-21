#version 100

//_DEFINES_

#if defined(EXTERNAL)
#extension GL_OES_EGL_image_external : require
#endif

precision highp float;
#if defined(EXTERNAL)
uniform highp samplerExternalOES tex;
#else
uniform highp sampler2D tex;
#endif

uniform float alpha;
varying vec2 v_coords;

#if defined(DEBUG_FLAGS)
uniform float tint;
#endif

vec4 niri_blend(vec4 color);
uniform float niri_icc;
vec3 icc_lookup(vec3 rgb);

// Same as the default texture shader, but encoding into the output blend space. Installed
// as the frame-wide default texture program on HDR outputs.
void main() {
    vec4 color = texture2D(tex, v_coords);

#if defined(NO_ALPHA)
    color = vec4(color.rgb, 1.0) * alpha;
#else
    color = color * alpha;
#endif

    if (niri_icc > 0.5 && color.a > 0.0)
        color.rgb = icc_lookup(color.rgb / color.a) * color.a;
    color = niri_blend(color);

#if defined(DEBUG_FLAGS)
    if (tint == 1.0)
        color = vec4(0.0, 0.2, 0.0, 0.2) + color * 0.8;
#endif

    gl_FragColor = color;
}
