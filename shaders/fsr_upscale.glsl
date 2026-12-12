//!HOOK MAIN
//!BIND HOOKED
//!WHEN OUTPUT.w MAIN.w > OUTPUT.h MAIN.h > +
//!WIDTH OUTPUT.w
//!HEIGHT OUTPUT.h
//!DESC AMD FSR 1.0 EASU (Directional Spatial Upscaler)

float luma(vec3 c) {
    return dot(c, vec3(0.299, 0.587, 0.114));
}

void accumulate_dir(
    inout vec2 dir,
    inout float len_acc,
    float w,
    float lb,
    float ld,
    float le,
    float lf,
    float lh
) {
    float dc = lf - ld;
    float dir_x = lf - le;
    float dir_x2 = le - ld;
    float len_x = max(abs(dir_x), abs(dir_x2));
    len_x = len_x > 1e-5 ? clamp(abs(dc) / len_x, 0.0, 1.0) : 0.0;
    len_x *= len_x;

    float dy = lh - lb;
    float dir_y = lh - le;
    float dir_y2 = le - lb;
    float len_y = max(abs(dir_y), abs(dir_y2));
    len_y = len_y > 1e-5 ? clamp(abs(dy) / len_y, 0.0, 1.0) : 0.0;
    len_y *= len_y;

    dir += vec2(dc, dy) * w;
    len_acc += (len_x + len_y) * 0.5 * w;
}

void tap_weight(
    inout vec3 acc_color,
    inout float acc_weight,
    vec2 offset,
    vec2 dir,
    vec2 scale,
    float lob,
    float clp,
    vec3 color
) {
    // Rotaciona o offset para o eixo da borda local e aplica escala anisotropica
    vec2 v = vec2(
        offset.x * dir.x + offset.y * dir.y,
        offset.x * (-dir.y) + offset.y * dir.x
    );
    v *= scale;
    float d2 = min(dot(v, v), clp);

    // Aproximacao polinomial Lanczos2 usada no FSR EASU
    float w_b = 0.4 * d2 - 1.0;
    float w_a = lob * d2 - 1.0;
    w_b *= w_b;
    w_a *= w_a;
    w_b = 1.5625 * w_b - 0.5625;
    float w = w_b * w_a;

    acc_color += color * w;
    acc_weight += w;
}

vec4 hook() {
    // Coordenada do centro do quadrante 2x2 mais proximo na textura fonte
    vec2 pp = HOOKED_pos * HOOKED_size - vec2(0.5);
    vec2 fp = floor(pp);
    vec2 f = pp - fp;
    vec2 base = (fp + vec2(0.5)) * HOOKED_pt;

    // 12 taps em cruz expandida (padrao EASU):
    //      b c
    //    e f g h
    //    i j k l
    //      n o
    vec3 b = HOOKED_tex(base + vec2( 0.0, -1.0) * HOOKED_pt).rgb;
    vec3 c = HOOKED_tex(base + vec2( 1.0, -1.0) * HOOKED_pt).rgb;
    vec3 e = HOOKED_tex(base + vec2(-1.0,  0.0) * HOOKED_pt).rgb;
    vec4 f_rgba = HOOKED_tex(base + vec2( 0.0,  0.0) * HOOKED_pt);
    vec3 f_col = f_rgba.rgb;
    vec3 g = HOOKED_tex(base + vec2( 1.0,  0.0) * HOOKED_pt).rgb;
    vec3 h = HOOKED_tex(base + vec2( 2.0,  0.0) * HOOKED_pt).rgb;
    vec3 i = HOOKED_tex(base + vec2(-1.0,  1.0) * HOOKED_pt).rgb;
    vec3 j = HOOKED_tex(base + vec2( 0.0,  1.0) * HOOKED_pt).rgb;
    vec3 k = HOOKED_tex(base + vec2( 1.0,  1.0) * HOOKED_pt).rgb;
    vec3 l = HOOKED_tex(base + vec2( 2.0,  1.0) * HOOKED_pt).rgb;
    vec3 n = HOOKED_tex(base + vec2( 0.0,  2.0) * HOOKED_pt).rgb;
    vec3 o = HOOKED_tex(base + vec2( 1.0,  2.0) * HOOKED_pt).rgb;

    float lb = luma(b);
    float lc = luma(c);
    float le = luma(e);
    float lf = luma(f_col);
    float lg = luma(g);
    float lh = luma(h);
    float li = luma(i);
    float lj = luma(j);
    float lk = luma(k);
    float ll = luma(l);
    float ln = luma(n);
    float lo = luma(o);

    // Estimativa bilinear da direcao de borda e forca do gradiente
    vec2 dir = vec2(0.0);
    float len_acc = 0.0;
    accumulate_dir(dir, len_acc, (1.0 - f.x) * (1.0 - f.y), lb, le, lf, lg, lj);
    accumulate_dir(dir, len_acc, f.x * (1.0 - f.y),         lc, lf, lg, lh, lk);
    accumulate_dir(dir, len_acc, (1.0 - f.x) * f.y,         lf, li, lj, lk, ln);
    accumulate_dir(dir, len_acc, f.x * f.y,                 lg, lj, lk, ll, lo);

    float dir_len2 = dot(dir, dir);
    if (dir_len2 < 1e-6) {
        dir = vec2(1.0, 0.0);
    } else {
        dir *= inversesqrt(dir_len2);
    }

    float len = clamp(len_acc, 0.0, 1.0);
    len *= len;

    // Alongamento anisotropico ao longo da borda detectada
    float stretch = dot(dir, dir) / max(abs(dir.x), abs(dir.y));
    vec2 scale = vec2(
        1.0 + (stretch - 1.0) * len,
        1.0 - 0.5 * len
    );
    float lob = 0.5 + ((0.25 - 0.04) - 0.5) * len;
    float clp = 1.0 / lob;

    // Limites anti-ringing dos 4 texels centrais
    vec3 min4 = min(min(f_col, g), min(j, k));
    vec3 max4 = max(max(f_col, g), max(j, k));

    vec3 acc_color = vec3(0.0);
    float acc_weight = 0.0;
    tap_weight(acc_color, acc_weight, vec2( 0.0, -1.0) - f, dir, scale, lob, clp, b);
    tap_weight(acc_color, acc_weight, vec2( 1.0, -1.0) - f, dir, scale, lob, clp, c);
    tap_weight(acc_color, acc_weight, vec2(-1.0,  0.0) - f, dir, scale, lob, clp, e);
    tap_weight(acc_color, acc_weight, vec2( 0.0,  0.0) - f, dir, scale, lob, clp, f_col);
    tap_weight(acc_color, acc_weight, vec2( 1.0,  0.0) - f, dir, scale, lob, clp, g);
    tap_weight(acc_color, acc_weight, vec2( 2.0,  0.0) - f, dir, scale, lob, clp, h);
    tap_weight(acc_color, acc_weight, vec2(-1.0,  1.0) - f, dir, scale, lob, clp, i);
    tap_weight(acc_color, acc_weight, vec2( 0.0,  1.0) - f, dir, scale, lob, clp, j);
    tap_weight(acc_color, acc_weight, vec2( 1.0,  1.0) - f, dir, scale, lob, clp, k);
    tap_weight(acc_color, acc_weight, vec2( 2.0,  1.0) - f, dir, scale, lob, clp, l);
    tap_weight(acc_color, acc_weight, vec2( 0.0,  2.0) - f, dir, scale, lob, clp, n);
    tap_weight(acc_color, acc_weight, vec2( 1.0,  2.0) - f, dir, scale, lob, clp, o);

    vec3 out_rgb = clamp(acc_color / max(acc_weight, 1e-5), min4, max4);
    return vec4(clamp(out_rgb, 0.0, 1.0), f_rgba.a);
}

//!HOOK MAIN
//!BIND HOOKED
//!DESC AMD FSR 1.0 RCAS (Robust Contrast Adaptive Sharpening)

// 0.0 = nitidez maxima do RCAS, 2.0 = mais suave (0.20 = padrao nitido do FSR 1.0)
#define RCAS_SHARPNESS 0.20
#define FSR_RCAS_LIMIT 0.1875

float rcas_luma(vec3 c) {
    return c.g + 0.5 * (c.r + c.b);
}

vec4 hook() {
    vec4 e_rgba = HOOKED_texOff(vec2( 0.0,  0.0));
    vec3 b = HOOKED_texOff(vec2( 0.0, -1.0)).rgb;
    vec3 d = HOOKED_texOff(vec2(-1.0,  0.0)).rgb;
    vec3 e = e_rgba.rgb;
    vec3 f = HOOKED_texOff(vec2( 1.0,  0.0)).rgb;
    vec3 h = HOOKED_texOff(vec2( 0.0,  1.0)).rgb;

    float bL = rcas_luma(b);
    float dL = rcas_luma(d);
    float eL = rcas_luma(e);
    float fL = rcas_luma(f);
    float hL = rcas_luma(h);

    // Deteccao de ruido local para evitar amplificar artefatos de compressao (MJPEG)
    float nz = 0.25 * (bL + dL + fL + hL) - eL;
    float max_range = max(max(max(bL, dL), max(fL, hL)), eL)
                    - min(min(min(bL, dL), min(fL, hL)), eL);
    nz = clamp(abs(nz) / max(max_range, 1e-5), 0.0, 1.0);
    nz = -0.5 * nz + 1.0;

    // Envelope anti-ringing por canal (formula oficial FidelityFX FSR 1.0 RCAS)
    vec3 mn4 = min(min(b, d), min(f, h));
    vec3 mx4 = max(max(b, d), max(f, h));

    vec3 hit_min = min(mn4, e) / max(4.0 * mx4, vec3(1e-5));
    vec3 hit_max = (1.0 - max(mx4, e)) / min(4.0 * mn4 - 4.0, vec3(-1e-5));
    vec3 lobe_rgb = max(-hit_min, hit_max);

    float lobe = max(
        -FSR_RCAS_LIMIT,
        min(max(lobe_rgb.r, max(lobe_rgb.g, lobe_rgb.b)), 0.0)
    ) * exp2(-RCAS_SHARPNESS);
    lobe *= nz;

    vec3 out_rgb = (lobe * (b + d + f + h) + e) / (1.0 + 4.0 * lobe);
    return vec4(clamp(out_rgb, 0.0, 1.0), e_rgba.a);
}
