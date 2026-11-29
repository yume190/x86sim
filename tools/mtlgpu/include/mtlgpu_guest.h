// mtlgpu guest ABI (freestanding, no libc). arm64 only.
// Calling convention: function id in x16, arguments in x0..x7, `svc #0x100`, result in x0
// (>= 0 value/handle, < 0 = -(error code)). Pointers are guest addresses paired with explicit lengths;
// handles are opaque u32 (0 = invalid). Floats are passed as their IEEE-754 binary32 bit pattern.
// The authoritative table lives in src/hostcall.rs (TABLE); a cargo test checks the ids below match.
#pragma once

typedef unsigned long long mtlgpu_u64;
typedef long long mtlgpu_s64;
typedef unsigned int mtlgpu_u32;
typedef mtlgpu_u32 mtlgpu_handle;

// ---- function ids ------------------------------------------------------------------------------
#define MTLGPU_FN_ABI_VERSION 0x0001
#define MTLGPU_FN_DEVICE_CREATE 0x0002
#define MTLGPU_FN_DEVICE_NEW_QUEUE 0x0003
#define MTLGPU_FN_DEVICE_NAME 0x0004
#define MTLGPU_FN_LAST_ERROR 0x0005
#define MTLGPU_FN_RELEASE 0x0006
#define MTLGPU_FN_SUPPORTS 0x0007
#define MTLGPU_FN_BUFFER_NEW 0x0010
#define MTLGPU_FN_BUFFER_WRITE 0x0011
#define MTLGPU_FN_BUFFER_READ 0x0012
#define MTLGPU_FN_BUFFER_LENGTH 0x0013
#define MTLGPU_FN_TEXTURE_NEW 0x0020
#define MTLGPU_FN_TEXTURE_REPLACE_REGION 0x0021
#define MTLGPU_FN_TEXTURE_GET_BYTES 0x0022
#define MTLGPU_FN_TEXTURE_INFO 0x0023
#define MTLGPU_FN_LIBRARY_NEW 0x0030
#define MTLGPU_FN_PIPELINE_NEW 0x0040
#define MTLGPU_FN_CMDBUF_NEW 0x0050
#define MTLGPU_FN_CMDBUF_COMMIT 0x0051
#define MTLGPU_FN_CMDBUF_WAIT 0x0052
#define MTLGPU_FN_CMDBUF_STATUS 0x0053
#define MTLGPU_FN_CMDBUF_PRESENT 0x0054
#define MTLGPU_FN_ENCODER_NEW 0x0060
#define MTLGPU_FN_ENCODER_SET_PIPELINE 0x0061
#define MTLGPU_FN_ENCODER_SET_VERTEX_BUFFER 0x0062
#define MTLGPU_FN_ENCODER_SET_FRAGMENT_TEXTURE 0x0063
#define MTLGPU_FN_ENCODER_DRAW 0x0064
#define MTLGPU_FN_ENCODER_END 0x0065
#define MTLGPU_FN_ENCODER_SET_VIEWPORT 0x0066
#define MTLGPU_FN_LAYER_SET_SIZE 0x0070
#define MTLGPU_FN_LAYER_INFO 0x0071
#define MTLGPU_FN_LAYER_NEXT_DRAWABLE 0x0072
#define MTLGPU_FN_DRAWABLE_TEXTURE 0x0073

// ---- error codes (result = -code) --------------------------------------------------------------
#define MTLGPU_E_INVALID_HANDLE 1
#define MTLGPU_E_INVALID_ARG 2
#define MTLGPU_E_UNSUPPORTED 3
#define MTLGPU_E_FAULT 4
#define MTLGPU_E_GPU 5
#define MTLGPU_E_STATE 6
#define MTLGPU_E_NO_FUNCTION 7

// ---- object kinds (for RELEASE) ----------------------------------------------------------------
#define MTLGPU_KIND_DEVICE 1
#define MTLGPU_KIND_QUEUE 2
#define MTLGPU_KIND_BUFFER 3
#define MTLGPU_KIND_TEXTURE 4
#define MTLGPU_KIND_LIBRARY 5
#define MTLGPU_KIND_PIPELINE 6
#define MTLGPU_KIND_COMMAND_BUFFER 7
#define MTLGPU_KIND_ENCODER 8
#define MTLGPU_KIND_DRAWABLE 9

// ---- Metal enum values -------------------------------------------------------------------------
#define MTLGPU_PIXEL_RGBA8_UNORM 70
#define MTLGPU_PIXEL_RGBA8_UNORM_SRGB 71
#define MTLGPU_PIXEL_BGRA8_UNORM 80
#define MTLGPU_PIXEL_BGRA8_UNORM_SRGB 81
#define MTLGPU_USAGE_SHADER_READ 1
#define MTLGPU_USAGE_RENDER_TARGET 4
#define MTLGPU_LOAD_DONT_CARE 0
#define MTLGPU_LOAD_LOAD 1
#define MTLGPU_LOAD_CLEAR 2
#define MTLGPU_PRIM_POINT 0
#define MTLGPU_PRIM_LINE 1
#define MTLGPU_PRIM_LINE_STRIP 2
#define MTLGPU_PRIM_TRIANGLE 3
#define MTLGPU_PRIM_TRIANGLE_STRIP 4
#define MTLGPU_VFMT_UCHAR4_NORMALIZED 9
#define MTLGPU_VFMT_FLOAT 28
#define MTLGPU_VFMT_FLOAT2 29
#define MTLGPU_VFMT_FLOAT3 30
#define MTLGPU_VFMT_FLOAT4 31
#define MTLGPU_VFMT_UINT 36
#define MTLGPU_LIB_WGSL 0
#define MTLGPU_LIB_MSL 1
#define MTLGPU_LIB_METALLIB 2

// ---- raw call ----------------------------------------------------------------------------------
static inline mtlgpu_s64 mtlgpu_call(mtlgpu_u64 fn, mtlgpu_u64 a0, mtlgpu_u64 a1, mtlgpu_u64 a2, mtlgpu_u64 a3,
                                     mtlgpu_u64 a4, mtlgpu_u64 a5, mtlgpu_u64 a6, mtlgpu_u64 a7) {
    register mtlgpu_u64 x16 __asm__("x16") = fn;
    register mtlgpu_u64 x0 __asm__("x0") = a0;
    register mtlgpu_u64 x1 __asm__("x1") = a1;
    register mtlgpu_u64 x2 __asm__("x2") = a2;
    register mtlgpu_u64 x3 __asm__("x3") = a3;
    register mtlgpu_u64 x4 __asm__("x4") = a4;
    register mtlgpu_u64 x5 __asm__("x5") = a5;
    register mtlgpu_u64 x6 __asm__("x6") = a6;
    register mtlgpu_u64 x7 __asm__("x7") = a7;
    __asm__ volatile("svc #0x100"
                     : "+r"(x0)
                     : "r"(x16), "r"(x1), "r"(x2), "r"(x3), "r"(x4), "r"(x5), "r"(x6), "r"(x7)
                     : "memory", "cc");
    return (mtlgpu_s64)x0;
}

#define MTLGPU_P(p) ((mtlgpu_u64)(unsigned long)(p))

static inline mtlgpu_u32 mtlgpu_f32_bits(float f) {
    union { float f; mtlgpu_u32 u; } x;
    x.f = f;
    return x.u;
}

// ---- wrappers (one per function id) ------------------------------------------------------------
static inline mtlgpu_s64 mtlgpu_abi_version(void) { return mtlgpu_call(MTLGPU_FN_ABI_VERSION, 0, 0, 0, 0, 0, 0, 0, 0); }
static inline mtlgpu_s64 mtlgpu_device_create(void) { return mtlgpu_call(MTLGPU_FN_DEVICE_CREATE, 0, 0, 0, 0, 0, 0, 0, 0); }
static inline mtlgpu_s64 mtlgpu_device_new_queue(mtlgpu_handle dev) { return mtlgpu_call(MTLGPU_FN_DEVICE_NEW_QUEUE, dev, 0, 0, 0, 0, 0, 0, 0); }
static inline mtlgpu_s64 mtlgpu_device_name(mtlgpu_handle dev, char *dst, mtlgpu_u64 cap) { return mtlgpu_call(MTLGPU_FN_DEVICE_NAME, dev, MTLGPU_P(dst), cap, 0, 0, 0, 0, 0); }
static inline mtlgpu_s64 mtlgpu_last_error(char *dst, mtlgpu_u64 cap) { return mtlgpu_call(MTLGPU_FN_LAST_ERROR, MTLGPU_P(dst), cap, 0, 0, 0, 0, 0, 0); }
static inline mtlgpu_s64 mtlgpu_release(mtlgpu_u32 kind, mtlgpu_handle h) { return mtlgpu_call(MTLGPU_FN_RELEASE, kind, h, 0, 0, 0, 0, 0, 0); }
static inline mtlgpu_s64 mtlgpu_supports(mtlgpu_u32 feature) { return mtlgpu_call(MTLGPU_FN_SUPPORTS, feature, 0, 0, 0, 0, 0, 0, 0); }

static inline mtlgpu_s64 mtlgpu_buffer_new(mtlgpu_handle dev, mtlgpu_u64 length, const void *init, mtlgpu_u64 init_len) { return mtlgpu_call(MTLGPU_FN_BUFFER_NEW, dev, length, MTLGPU_P(init), init_len, 0, 0, 0, 0); }
static inline mtlgpu_s64 mtlgpu_buffer_write(mtlgpu_handle buf, mtlgpu_u64 offset, const void *src, mtlgpu_u64 len) { return mtlgpu_call(MTLGPU_FN_BUFFER_WRITE, buf, offset, MTLGPU_P(src), len, 0, 0, 0, 0); }
static inline mtlgpu_s64 mtlgpu_buffer_read(mtlgpu_handle buf, mtlgpu_u64 offset, void *dst, mtlgpu_u64 len) { return mtlgpu_call(MTLGPU_FN_BUFFER_READ, buf, offset, MTLGPU_P(dst), len, 0, 0, 0, 0); }
static inline mtlgpu_s64 mtlgpu_buffer_length(mtlgpu_handle buf) { return mtlgpu_call(MTLGPU_FN_BUFFER_LENGTH, buf, 0, 0, 0, 0, 0, 0, 0); }

static inline mtlgpu_s64 mtlgpu_texture_new(mtlgpu_handle dev, mtlgpu_u32 pixel_format, mtlgpu_u32 w, mtlgpu_u32 h, mtlgpu_u32 usage) { return mtlgpu_call(MTLGPU_FN_TEXTURE_NEW, dev, pixel_format, w, h, usage, 0, 0, 0); }
static inline mtlgpu_s64 mtlgpu_texture_replace_region(mtlgpu_handle tex, const void *src, mtlgpu_u32 bytes_per_row, mtlgpu_u32 x, mtlgpu_u32 y, mtlgpu_u32 w, mtlgpu_u32 h, mtlgpu_u64 src_len) { return mtlgpu_call(MTLGPU_FN_TEXTURE_REPLACE_REGION, tex, MTLGPU_P(src), bytes_per_row, x, y, w, h, src_len); }
static inline mtlgpu_s64 mtlgpu_texture_get_bytes(mtlgpu_handle tex, void *dst, mtlgpu_u32 bytes_per_row, mtlgpu_u32 x, mtlgpu_u32 y, mtlgpu_u32 w, mtlgpu_u32 h, mtlgpu_u64 dst_len) { return mtlgpu_call(MTLGPU_FN_TEXTURE_GET_BYTES, tex, MTLGPU_P(dst), bytes_per_row, x, y, w, h, dst_len); }
static inline mtlgpu_s64 mtlgpu_texture_info(mtlgpu_handle tex, mtlgpu_u32 what) { return mtlgpu_call(MTLGPU_FN_TEXTURE_INFO, tex, what, 0, 0, 0, 0, 0, 0); }

static inline mtlgpu_s64 mtlgpu_library_new(mtlgpu_handle dev, mtlgpu_u32 kind, const void *src, mtlgpu_u64 len) { return mtlgpu_call(MTLGPU_FN_LIBRARY_NEW, dev, kind, MTLGPU_P(src), len, 0, 0, 0, 0); }
// layout blob: u32 words { frag_texture_count, buffer_count, { stride, step(0 vertex|1 instance), attr_count, { vertex_format, offset, shader_location }* }* }
static inline mtlgpu_s64 mtlgpu_pipeline_new(mtlgpu_handle lib, const char *vfn, mtlgpu_u64 vfn_len, const char *ffn, mtlgpu_u64 ffn_len, mtlgpu_u32 color_pixel_format, const mtlgpu_u32 *layout, mtlgpu_u64 layout_bytes) { return mtlgpu_call(MTLGPU_FN_PIPELINE_NEW, lib, MTLGPU_P(vfn), vfn_len, MTLGPU_P(ffn), ffn_len, color_pixel_format, MTLGPU_P(layout), layout_bytes); }

static inline mtlgpu_s64 mtlgpu_cmdbuf_new(mtlgpu_handle queue) { return mtlgpu_call(MTLGPU_FN_CMDBUF_NEW, queue, 0, 0, 0, 0, 0, 0, 0); }
static inline mtlgpu_s64 mtlgpu_cmdbuf_commit(mtlgpu_handle cb) { return mtlgpu_call(MTLGPU_FN_CMDBUF_COMMIT, cb, 0, 0, 0, 0, 0, 0, 0); }
static inline mtlgpu_s64 mtlgpu_cmdbuf_wait(mtlgpu_handle cb) { return mtlgpu_call(MTLGPU_FN_CMDBUF_WAIT, cb, 0, 0, 0, 0, 0, 0, 0); }
static inline mtlgpu_s64 mtlgpu_cmdbuf_status(mtlgpu_handle cb) { return mtlgpu_call(MTLGPU_FN_CMDBUF_STATUS, cb, 0, 0, 0, 0, 0, 0, 0); }
static inline mtlgpu_s64 mtlgpu_cmdbuf_present(mtlgpu_handle cb, mtlgpu_handle drawable) { return mtlgpu_call(MTLGPU_FN_CMDBUF_PRESENT, cb, drawable, 0, 0, 0, 0, 0, 0); }

static inline mtlgpu_s64 mtlgpu_encoder_new(mtlgpu_handle cb, mtlgpu_handle color_tex, mtlgpu_u32 load_action, float r, float g, float b, float a) { return mtlgpu_call(MTLGPU_FN_ENCODER_NEW, cb, color_tex, load_action, mtlgpu_f32_bits(r), mtlgpu_f32_bits(g), mtlgpu_f32_bits(b), mtlgpu_f32_bits(a), 0); }
static inline mtlgpu_s64 mtlgpu_encoder_set_pipeline(mtlgpu_handle enc, mtlgpu_handle pipe) { return mtlgpu_call(MTLGPU_FN_ENCODER_SET_PIPELINE, enc, pipe, 0, 0, 0, 0, 0, 0); }
static inline mtlgpu_s64 mtlgpu_encoder_set_vertex_buffer(mtlgpu_handle enc, mtlgpu_handle buf, mtlgpu_u64 offset, mtlgpu_u32 index) { return mtlgpu_call(MTLGPU_FN_ENCODER_SET_VERTEX_BUFFER, enc, buf, offset, index, 0, 0, 0, 0); }
static inline mtlgpu_s64 mtlgpu_encoder_set_fragment_texture(mtlgpu_handle enc, mtlgpu_handle tex, mtlgpu_u32 index) { return mtlgpu_call(MTLGPU_FN_ENCODER_SET_FRAGMENT_TEXTURE, enc, tex, index, 0, 0, 0, 0, 0); }
static inline mtlgpu_s64 mtlgpu_encoder_draw(mtlgpu_handle enc, mtlgpu_u32 prim, mtlgpu_u32 start, mtlgpu_u32 count, mtlgpu_u32 instances) { return mtlgpu_call(MTLGPU_FN_ENCODER_DRAW, enc, prim, start, count, instances, 0, 0, 0); }
static inline mtlgpu_s64 mtlgpu_encoder_end(mtlgpu_handle enc) { return mtlgpu_call(MTLGPU_FN_ENCODER_END, enc, 0, 0, 0, 0, 0, 0, 0); }
static inline mtlgpu_s64 mtlgpu_encoder_set_viewport(mtlgpu_handle enc, float x, float y, float w, float h, float znear, float zfar) { return mtlgpu_call(MTLGPU_FN_ENCODER_SET_VIEWPORT, enc, mtlgpu_f32_bits(x), mtlgpu_f32_bits(y), mtlgpu_f32_bits(w), mtlgpu_f32_bits(h), mtlgpu_f32_bits(znear), mtlgpu_f32_bits(zfar), 0); }

static inline mtlgpu_s64 mtlgpu_layer_set_size(mtlgpu_u32 w, mtlgpu_u32 h) { return mtlgpu_call(MTLGPU_FN_LAYER_SET_SIZE, w, h, 0, 0, 0, 0, 0, 0); }
static inline mtlgpu_s64 mtlgpu_layer_info(mtlgpu_u32 what) { return mtlgpu_call(MTLGPU_FN_LAYER_INFO, what, 0, 0, 0, 0, 0, 0, 0); }
static inline mtlgpu_s64 mtlgpu_layer_next_drawable(void) { return mtlgpu_call(MTLGPU_FN_LAYER_NEXT_DRAWABLE, 0, 0, 0, 0, 0, 0, 0, 0); }
static inline mtlgpu_s64 mtlgpu_drawable_texture(mtlgpu_handle drawable) { return mtlgpu_call(MTLGPU_FN_DRAWABLE_TEXTURE, drawable, 0, 0, 0, 0, 0, 0, 0); }
