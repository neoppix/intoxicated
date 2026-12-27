#version 450
// As the engine's lit shaders take metal and roughness from one picture.
layout(set = 1, binding = 3) uniform sampler2D colour_map;
layout(set = 1, binding = 5) uniform sampler2D metal_rough;
layout(location = 0) in vec2 uv;
layout(location = 1) in vec4 tint;
layout(location = 0) out vec4 o;
void main() {
    vec4 m = texture(metal_rough, uv);
    float rough = 0.089 + m.y * 0.911;
    o = texture(colour_map, uv) * tint * rough * (1.0 - m.x);
}
