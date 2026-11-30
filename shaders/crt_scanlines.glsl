//!HOOK MAIN
//!BIND HOOKED
//!WIDTH OUTPUT.w
//!HEIGHT OUTPUT.h
//!DESC Soft Retro CRT Scanlines with Subtle Curvature and Vignette

#define CRT_CURVATURE 0.032
#define CRT_SCANLINE_STRENGTH 0.24
#define CRT_VIGNETTE_STRENGTH 0.18
#define CRT_BRIGHTNESS_BOOST 1.09

vec4 hook() {
    vec2 uv = HOOKED_pos;
    vec2 centered = uv - vec2(0.5);
    float dist2 = dot(centered, centered);

    // Curvatura de tubo sutil
    vec2 warped = uv + centered * dist2 * CRT_CURVATURE;

    // Borda suave fora da area util apos a curvatura
    if (warped.x < 0.0 || warped.x > 1.0 || warped.y < 0.0 || warped.y > 1.0) {
        return vec4(0.0, 0.0, 0.0, 1.0);
    }

    vec4 src = HOOKED_tex(warped);
    vec3 color = src.rgb;

    // Mantem scanlines nitidas mesmo quando consoles retro entram via HDMI em 720p/1080p
    float line_count = HOOKED_size.y > 540.0 ? (HOOKED_size.y * 0.5) : HOOKED_size.y;
    float scan_wave = 0.5 + 0.5 * cos(warped.y * line_count * 6.2831853);

    // Pixels claros expandem levemente o feixe (bloom de fosforo) para nao escurecer a imagem
    float lum = dot(color, vec3(0.299, 0.587, 0.114));
    float adaptive_depth = CRT_SCANLINE_STRENGTH * mix(1.0, 0.55, lum);
    float scan_mask = mix(1.0 - adaptive_depth, 1.0, scan_wave);

    // Grade de abertura horizontal bem discreta no espaco de pixels da saida
    float grille_phase = sin(gl_FragCoord.x * 3.14159265);
    vec3 grille = mix(vec3(0.98, 1.01, 0.98), vec3(1.01, 0.98, 1.01), 0.5 + 0.5 * grille_phase);

    // Vinheta leve nas bordas + suavizacao do canto do tubo
    float vignette = clamp(1.0 - dist2 * CRT_VIGNETTE_STRENGTH, 0.78, 1.0);
    vec2 edge = smoothstep(vec2(0.0), vec2(0.012), warped)
        * smoothstep(vec2(0.0), vec2(0.012), vec2(1.0) - warped);
    float border_mask = edge.x * edge.y;

    vec3 out_rgb = color * scan_mask * grille * vignette * CRT_BRIGHTNESS_BOOST * border_mask;
    return vec4(clamp(out_rgb, 0.0, 1.0), src.a);
}
