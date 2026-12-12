//!HOOK MAIN
//!BIND HOOKED
//!DESC FXAA 3.11 Quality Anti-Aliasing (GPU)

// Limiares calibrados para jogos de console em 720p/1080p:
// suaviza serrilhados diagonais/curvos preservando texto e detalhes finos.
#define FXAA_EDGE_THRESHOLD_MIN 0.0312
#define FXAA_EDGE_THRESHOLD_MAX 0.125
#define FXAA_SUBPIX_QUALITY     0.75
#define FXAA_ITERATIONS         12

float fxaa_luma(vec3 rgb) {
    return dot(rgb, vec3(0.299, 0.587, 0.114));
}

float fxaa_step_size(int i) {
    if (i < 5) return 1.0;
    if (i == 5) return 1.5;
    if (i < 10) return 2.0;
    if (i == 10) return 4.0;
    return 8.0;
}

vec4 hook() {
    vec4 center_rgba = HOOKED_texOff(vec2(0.0, 0.0));
    float lumaM = fxaa_luma(center_rgba.rgb);

    float lumaN = fxaa_luma(HOOKED_texOff(vec2( 0.0, -1.0)).rgb);
    float lumaS = fxaa_luma(HOOKED_texOff(vec2( 0.0,  1.0)).rgb);
    float lumaW = fxaa_luma(HOOKED_texOff(vec2(-1.0,  0.0)).rgb);
    float lumaE = fxaa_luma(HOOKED_texOff(vec2( 1.0,  0.0)).rgb);

    float lumaMin = min(lumaM, min(min(lumaN, lumaS), min(lumaW, lumaE)));
    float lumaMax = max(lumaM, max(max(lumaN, lumaS), max(lumaW, lumaE)));
    float lumaRange = lumaMax - lumaMin;

    // Areas planas ou de baixissimo contraste saem imediatamente sem borrar
    if (lumaRange < max(FXAA_EDGE_THRESHOLD_MIN, lumaMax * FXAA_EDGE_THRESHOLD_MAX)) {
        return center_rgba;
    }

    float lumaNW = fxaa_luma(HOOKED_texOff(vec2(-1.0, -1.0)).rgb);
    float lumaNE = fxaa_luma(HOOKED_texOff(vec2( 1.0, -1.0)).rgb);
    float lumaSW = fxaa_luma(HOOKED_texOff(vec2(-1.0,  1.0)).rgb);
    float lumaSE = fxaa_luma(HOOKED_texOff(vec2( 1.0,  1.0)).rgb);

    float lumaNS = lumaN + lumaS;
    float lumaWE = lumaW + lumaE;
    float lumaLeftCorners = lumaNW + lumaSW;
    float lumaRightCorners = lumaNE + lumaSE;
    float lumaTopCorners = lumaNW + lumaNE;
    float lumaBottomCorners = lumaSW + lumaSE;

    // Detecta orientacao predominante da borda serrilhada (horizontal vs vertical)
    float edgeHorizontal = abs(-2.0 * lumaW + lumaLeftCorners)
                         + abs(-2.0 * lumaM + lumaNS) * 2.0
                         + abs(-2.0 * lumaE + lumaRightCorners);
    float edgeVertical = abs(-2.0 * lumaN + lumaTopCorners)
                       + abs(-2.0 * lumaM + lumaWE) * 2.0
                       + abs(-2.0 * lumaS + lumaBottomCorners);
    bool isHorizontal = edgeHorizontal >= edgeVertical;

    float luma1 = isHorizontal ? lumaN : lumaW;
    float luma2 = isHorizontal ? lumaS : lumaE;
    float gradient1 = luma1 - lumaM;
    float gradient2 = luma2 - lumaM;

    bool is1Steepest = abs(gradient1) >= abs(gradient2);
    float gradientScaled = 0.25 * max(abs(gradient1), abs(gradient2));

    float stepLength = isHorizontal ? HOOKED_pt.y : HOOKED_pt.x;
    float lumaLocalAverage = 0.0;
    if (is1Steepest) {
        stepLength = -stepLength;
        lumaLocalAverage = 0.5 * (luma1 + lumaM);
    } else {
        lumaLocalAverage = 0.5 * (luma2 + lumaM);
    }

    vec2 currentUv = HOOKED_pos;
    if (isHorizontal) {
        currentUv.y += stepLength * 0.5;
    } else {
        currentUv.x += stepLength * 0.5;
    }

    vec2 offset = isHorizontal ? vec2(HOOKED_pt.x, 0.0) : vec2(0.0, HOOKED_pt.y);
    vec2 uv1 = currentUv - offset;
    vec2 uv2 = currentUv + offset;

    float lumaEnd1 = fxaa_luma(HOOKED_tex(uv1).rgb) - lumaLocalAverage;
    float lumaEnd2 = fxaa_luma(HOOKED_tex(uv2).rgb) - lumaLocalAverage;

    bool reached1 = abs(lumaEnd1) >= gradientScaled;
    bool reached2 = abs(lumaEnd2) >= gradientScaled;
    bool reachedBoth = reached1 && reached2;

    if (!reached1) {
        uv1 -= offset;
    }
    if (!reached2) {
        uv2 += offset;
    }

    // Busca progressiva pelas extremidades da borda (suaviza degraus longos)
    if (!reachedBoth) {
        for (int i = 2; i < FXAA_ITERATIONS; i++) {
            float q = fxaa_step_size(i);
            if (!reached1) {
                lumaEnd1 = fxaa_luma(HOOKED_tex(uv1).rgb) - lumaLocalAverage;
            }
            if (!reached2) {
                lumaEnd2 = fxaa_luma(HOOKED_tex(uv2).rgb) - lumaLocalAverage;
            }
            reached1 = abs(lumaEnd1) >= gradientScaled;
            reached2 = abs(lumaEnd2) >= gradientScaled;
            reachedBoth = reached1 && reached2;

            if (!reached1) {
                uv1 -= offset * q;
            }
            if (!reached2) {
                uv2 += offset * q;
            }
            if (reachedBoth) {
                break;
            }
        }
    }

    float distance1 = isHorizontal ? (HOOKED_pos.x - uv1.x) : (HOOKED_pos.y - uv1.y);
    float distance2 = isHorizontal ? (uv2.x - HOOKED_pos.x) : (uv2.y - HOOKED_pos.y);

    bool isDirection1 = distance1 < distance2;
    float distanceFinal = min(distance1, distance2);
    float edgeThickness = max(distance1 + distance2, 1e-5);
    float pixelOffset = -distanceFinal / edgeThickness + 0.5;

    bool isLumaCenterSmaller = lumaM < lumaLocalAverage;
    bool correctVariation = ((isDirection1 ? lumaEnd1 : lumaEnd2) < 0.0) != isLumaCenterSmaller;
    float finalOffset = correctVariation ? pixelOffset : 0.0;

    // Anti-serrilhado subpixel para linhas finas e detalhes de 1 px
    float lumaAverage = (1.0 / 12.0) * (2.0 * (lumaNS + lumaWE) + lumaLeftCorners + lumaRightCorners);
    float subPixelOffset1 = clamp(abs(lumaAverage - lumaM) / max(lumaRange, 1e-5), 0.0, 1.0);
    float subPixelOffset2 = (-2.0 * subPixelOffset1 + 3.0) * subPixelOffset1 * subPixelOffset1;
    float subPixelOffsetFinal = subPixelOffset2 * subPixelOffset2 * FXAA_SUBPIX_QUALITY;

    finalOffset = max(finalOffset, subPixelOffsetFinal);

    vec2 finalUv = HOOKED_pos;
    if (isHorizontal) {
        finalUv.y += finalOffset * stepLength;
    } else {
        finalUv.x += finalOffset * stepLength;
    }

    vec3 finalColor = HOOKED_tex(finalUv).rgb;
    return vec4(clamp(finalColor, 0.0, 1.0), center_rgba.a);
}
