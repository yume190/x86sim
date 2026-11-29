#include <metal_stdlib>
using namespace metal;

struct Vertex {
    float2 position;
    float2 pad;
    float4 color;
};

struct VOut {
    float4 position [[position]];
    float4 color;
};

vertex VOut tri_vertex(device const Vertex *verts [[buffer(0)]],
                       uint vid [[vertex_id]]) {
    VOut o;
    o.position = float4(verts[vid].position, 0.0, 1.0);
    o.color = verts[vid].color;
    return o;
}

fragment float4 tri_fragment(VOut in [[stage_in]]) {
    return in.color;
}
