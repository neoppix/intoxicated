#version 450
// As the engine's stone floors take their colour: the picture cut into four
// by four pieces, laid out by a second one.
layout(set = 0, binding = 2) uniform Material { float scale; } material;
layout(set = 1, binding = 9) uniform sampler2D pieces;
layout(set = 1, binding = 3) uniform sampler2D colour_map;
layout(location = 0) in vec2 uv;
layout(location = 1) in vec4 tint;
layout(location = 0) out vec4 o;
void main() {
    vec2 c = uv * material.scale * 4.0;
    vec2 at = texture(pieces, (floor(c) + 0.5) / 128.0).xy * 0.99609375 + fract(c) * 0.25;
    o = vec4(textureGrad(colour_map, at, dFdx(c * 0.25), dFdy(c * 0.25)).rgb * tint.rgb, 1.0);
}
