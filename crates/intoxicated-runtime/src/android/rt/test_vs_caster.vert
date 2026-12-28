// A vertex shader of the shape the engine's shadow maps are drawn with, for
// the tests of `spirv.rs` only: the position from the three rows of its
// instance's matrix, its scale, and of the part's colour the opacity alone
// (or, with BARE, not even that).
//
//     glslc -O --target-env=vulkan1.0 -mfmt=num test_vs_caster.vert -o -
//         -> test_vs_caster.spv.rs
//     (and -DBARE -> test_vs_caster_bare.spv.rs)

#version 450

struct Plain {
    vec4 row0;
    vec4 row1;
    vec4 row2;
    vec4 size;
    vec4 colour;
};

layout(location = 0) in vec4 position;
layout(location = 4) in vec2 coordinates;
layout(set = 0, binding = 0) uniform Frame {
    mat4 light;
    vec4 camera;
    float relative;
} frame;
layout(set = 0, binding = 1) uniform Instances { Plain of[64]; } instances;
layout(location = 0) out vec3 passed;

void main() {
    vec4 p = vec4(position.xyz * instances.of[gl_InstanceIndex].size.xyz, position.w);
    vec3 world = vec3(dot(instances.of[gl_InstanceIndex].row0, p), dot(instances.of[gl_InstanceIndex].row1, p), dot(instances.of[gl_InstanceIndex].row2, p));
    vec3 from = mix(world, world - frame.camera.xyz, bvec3(frame.relative > 0.0));
    gl_Position = vec4(from, 1.0) * frame.light;
#ifdef BARE
    passed = vec3(coordinates, 1.0);
#else
    passed = vec3(coordinates, instances.of[gl_InstanceIndex].colour.w);
#endif
}
