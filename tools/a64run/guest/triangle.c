// An arm64 Mach-O guest that renders through mtlgpu's host interface (svc #0x100, include/mtlgpu_guest.h): device,
// queue, vertex buffer, WGSL library, render pipeline, then per frame nextDrawable -> render pass (clear + one
// triangle) -> present -> commit -> wait, then it reads two pixels back and prints them. No libc, no FP arithmetic
// (floats are constants or bit patterns). Usage (guest argv): triangle [frames]
#define RT_NO_START
#include "rt.h"
#include "mtlgpu_guest.h"

static const char kWgsl[] =
    "struct VOut { @builtin(position) pos: vec4<f32>, @location(0) color: vec4<f32> };\n"
    "@vertex fn vs_main(@location(0) pos: vec2<f32>, @location(1) color: vec4<f32>) -> VOut {\n"
    "  var o: VOut; o.pos = vec4<f32>(pos, 0.0, 1.0); o.color = color; return o; }\n"
    "@fragment fn fs_main(in: VOut) -> @location(0) vec4<f32> { return in.color; }\n";

// float2 position, float4 color (all red), as IEEE-754 bit patterns: -0.8 = 0xbf4ccccd, 0.8 = 0x3f4ccccd, 1 = 0x3f800000
static const mtlgpu_u32 kVertices[3 * 6] = {
    0xbf4ccccd, 0xbf4ccccd, 0x3f800000, 0, 0, 0x3f800000,
    0x3f4ccccd, 0xbf4ccccd, 0x3f800000, 0, 0, 0x3f800000,
    0x00000000, 0x3f4ccccd, 0x3f800000, 0, 0, 0x3f800000,
};
// fragment textures 0, 1 buffer: stride 24, per vertex, 2 attributes {format, offset, location}
static const mtlgpu_u32 kLayout[] = {0, 1, 24, 0, 2, MTLGPU_VFMT_FLOAT2, 0, 0, MTLGPU_VFMT_FLOAT4, 8, 1};

static mtlgpu_s64 check(mtlgpu_s64 r, const char *what) {
    if (r < 0) {
        char msg[256];
        mtlgpu_s64 n = mtlgpu_last_error(msg, sizeof msg - 1);
        if (n > (mtlgpu_s64)sizeof msg - 1) n = sizeof msg - 1;
        msg[n < 0 ? 0 : n] = 0;
        puts_("triangle: "); puts_(what); puts_(" failed: "); put_dec(r); puts_(" "); puts_(msg); puts_("\n");
        sys_exit(1);
    }
    return r;
}

static long parse(const char *s) { long v = 0; while (*s >= '0' && *s <= '9') v = v * 10 + (*s++ - '0'); return v; }

static int run(long frames) {
    check(mtlgpu_abi_version() == 1 ? 0 : -1, "abi version");
    mtlgpu_handle dev = (mtlgpu_handle)check(mtlgpu_device_create(), "device");
    mtlgpu_handle queue = (mtlgpu_handle)check(mtlgpu_device_new_queue(dev), "queue");
    char name[64];
    mtlgpu_s64 n = check(mtlgpu_device_name(dev, name, sizeof name - 1), "device name");
    name[n < (mtlgpu_s64)sizeof name - 1 ? n : (mtlgpu_s64)sizeof name - 1] = 0;
    puts_("device: "); puts_(name); puts_("\n");
    if (!mtlgpu_layer_info(3)) check(mtlgpu_layer_set_size(256, 256), "layer size");
    const mtlgpu_s64 pixel = mtlgpu_layer_info(2);
    mtlgpu_handle vbuf = (mtlgpu_handle)check(mtlgpu_buffer_new(dev, sizeof kVertices, kVertices, sizeof kVertices), "buffer");
    mtlgpu_handle lib = (mtlgpu_handle)check(mtlgpu_library_new(dev, MTLGPU_LIB_WGSL, kWgsl, sizeof kWgsl - 1), "library");
    mtlgpu_handle pipe = (mtlgpu_handle)check(
        mtlgpu_pipeline_new(lib, "vs_main", 7, "fs_main", 7, (mtlgpu_u32)pixel, kLayout, sizeof kLayout), "pipeline");
    long presented = 0;
    for (long f = 0; f < frames; f++) {
        mtlgpu_s64 d = mtlgpu_layer_next_drawable();
        if (d == -MTLGPU_E_STATE) continue;  // window occluded: skip the frame
        check(d, "next drawable");
        mtlgpu_handle tex = (mtlgpu_handle)check(mtlgpu_drawable_texture((mtlgpu_handle)d), "drawable texture");
        mtlgpu_handle cb = (mtlgpu_handle)check(mtlgpu_cmdbuf_new(queue), "command buffer");
        // clear to dark blue (0.0, 0.0, 0.5, 1.0) as bit patterns through the float wrapper's constants
        mtlgpu_handle enc = (mtlgpu_handle)check(mtlgpu_encoder_new(cb, tex, MTLGPU_LOAD_CLEAR, 0.0f, 0.0f, 0.5f, 1.0f), "encoder");
        check(mtlgpu_encoder_set_pipeline(enc, pipe), "set pipeline");
        check(mtlgpu_encoder_set_vertex_buffer(enc, vbuf, 0, 0), "set vertex buffer");
        check(mtlgpu_encoder_draw(enc, MTLGPU_PRIM_TRIANGLE, 0, 3, 1), "draw");
        check(mtlgpu_encoder_end(enc), "end encoding");
        check(mtlgpu_cmdbuf_present(cb, (mtlgpu_handle)d), "present");
        check(mtlgpu_cmdbuf_commit(cb), "commit");
        check(mtlgpu_cmdbuf_wait(cb), "wait");
        check(mtlgpu_cmdbuf_status(cb) == 4 ? 0 : -1, "completed status");
        if (f == frames - 1 && !mtlgpu_layer_info(3)) {  // offscreen: read the result back
            const mtlgpu_u32 w = (mtlgpu_u32)mtlgpu_layer_info(0), h = (mtlgpu_u32)mtlgpu_layer_info(1);
            mtlgpu_u32 center = 0, corner = 0;
            check(mtlgpu_texture_get_bytes(tex, &center, 4, w / 2, h / 2, 1, 1, 4), "read center");
            check(mtlgpu_texture_get_bytes(tex, &corner, 4, 0, 0, 1, 1, 4), "read corner");
            puts_("pixel format "); put_dec(pixel);
            puts_(", center "); put_hex(center); puts_(", corner "); put_hex(corner); puts_("\n");
        }
        // the encoder is gone after ENCODER_END (endEncoding); every other per-frame object is released here
        check(mtlgpu_release(MTLGPU_KIND_COMMAND_BUFFER, cb), "release command buffer");
        check(mtlgpu_release(MTLGPU_KIND_TEXTURE, tex), "release drawable texture");
        check(mtlgpu_release(MTLGPU_KIND_DRAWABLE, (mtlgpu_handle)d), "release drawable");
        presented++;
    }
    puts_("frames presented: "); put_dec(presented); puts_("\n");
    check(mtlgpu_release(MTLGPU_KIND_PIPELINE, pipe), "release pipeline");
    check(mtlgpu_release(MTLGPU_KIND_LIBRARY, lib), "release library");
    check(mtlgpu_release(MTLGPU_KIND_BUFFER, vbuf), "release buffer");
    check(mtlgpu_release(MTLGPU_KIND_QUEUE, queue), "release queue");
    check(mtlgpu_release(MTLGPU_KIND_DEVICE, dev), "release device");
    // a released handle must be refused, not reused
    check(mtlgpu_buffer_length(vbuf) == -MTLGPU_E_INVALID_HANDLE ? 0 : -1, "released handle refused");
    return 0;
}

__attribute__((used, noreturn)) void start(long argc, char **argv) { sys_exit(run(argc > 1 ? parse(argv[1]) : 3)); }
