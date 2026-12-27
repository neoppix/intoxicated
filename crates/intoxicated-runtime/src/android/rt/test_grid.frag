#version 450
// A lit fragment shader's light grid, for `spirv::reads_light_grid`.
layout(set = 1, binding = 6) uniform sampler3D lamps;
layout(set = 1, binding = 7) uniform sampler3D open;
layout(location = 0) in vec3 at;
layout(location = 0) out vec4 colour;
void main() {
    vec4 l = texture(lamps, at.yzx);
    colour = vec4(l.rgb * (l.a * 120.0), texture(open, at.yzx).x);
}
