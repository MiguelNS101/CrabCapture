//!HOOK MAIN
//!BIND HOOKED
//!DESC AMD CAS-inspired Contrast Adaptive Sharpening

// Intensidade de nitidez adaptativa (0.0 = neutro, 1.0 = maximo)
#define CAS_SHARPNESS 0.55

vec4 hook() {
    vec4 center = HOOKED_texOff(vec2(0.0, 0.0));
    vec3 b = HOOKED_texOff(vec2( 0.0, -1.0)).rgb;
    vec3 d = HOOKED_texOff(vec2(-1.0,  0.0)).rgb;
    vec3 e = center.rgb;
    vec3 f = HOOKED_texOff(vec2( 1.0,  0.0)).rgb;
    vec3 h = HOOKED_texOff(vec2( 0.0,  1.0)).rgb;

    // Extremos locais da cruz de 5 taps para adaptacao de contraste sem halos fortes
    vec3 mn = min(min(min(d, e), min(f, b)), h);
    vec3 mx = max(max(max(d, e), max(f, b)), h);

    // Amostragem diagonal para suavizar o envelope de contraste em bordas obliquas
    vec3 a = HOOKED_texOff(vec2(-1.0, -1.0)).rgb;
    vec3 c = HOOKED_texOff(vec2( 1.0, -1.0)).rgb;
    vec3 g = HOOKED_texOff(vec2(-1.0,  1.0)).rgb;
    vec3 i = HOOKED_texOff(vec2( 1.0,  1.0)).rgb;

    vec3 mn2 = min(mn, min(min(a, c), min(g, i)));
    vec3 mx2 = max(mx, max(max(a, c), max(g, i)));
    mn += mn2;
    mx += mx2;

    // Fator de amplificacao adaptativa (menor em areas de altissimo contraste para evitar serrilhado)
    vec3 rcp_mx = 1.0 / max(mx, vec3(1e-5));
    vec3 amp = clamp(min(mn, 2.0 - mx) * rcp_mx, 0.0, 1.0);
    amp = sqrt(amp);

    float peak = -1.0 / mix(8.0, 5.0, clamp(CAS_SHARPNESS, 0.0, 1.0));
    vec3 w = amp * peak;
    vec3 rcp_weight = 1.0 / (1.0 + 4.0 * w);

    vec3 out_rgb = ((b + d + f + h) * w + e) * rcp_weight;
    return vec4(clamp(out_rgb, 0.0, 1.0), center.a);
}
