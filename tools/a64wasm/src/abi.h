// a64wasm runtime ABI: the layout of the generated module's linear memory, shared by the IR -> WASM backend and the
// interpreter glue (interp/interp_glue.cpp) that runs in the same memory in hybrid mode.
//
//   rt_base + 0x000  CpuState (below)
//   rt_base + 0x400  scratch for WASI calls (iovec, result words, message text)
//   rt_base + 0x1000 lookup table: one u32 per instruction word of __TEXT (table index of the block starting there, 0 none)
//   guest_base       the guest window: guest address g lives at linear address g - window_lo + guest_base
//
// A guest address is first stripped of its top byte (top-byte-ignore, as Darwin arm64 code relies on), then must
// fall inside [window_lo, window_hi); anything else is a guest fault (checked mode).
#pragma once
#include <cstdint>

namespace a64wasm::abi {

// CpuState field offsets (bytes from rt_base)
constexpr uint32_t kX = 0;            // x0..x30, u64 each
constexpr uint32_t kSP = 31 * 8;      // 248
constexpr uint32_t kPC = 32 * 8;      // 256
constexpr uint32_t kNZCV = 264;       // u32, N Z C V in bits 31..28 (the A64 NZCV register layout)
constexpr uint32_t kHalt = 268;       // u32: kHaltNone, kHaltExit, kHaltFault, kHaltUnsupported
constexpr uint32_t kExitCode = 272;   // u32
constexpr uint32_t kFPCR = 276, kFPSR = 280;
constexpr uint32_t kTPIDR = 288, kTPIDRRO = 296;
constexpr uint32_t kFaultAddr = 304;  // u64: the guest address of the last fault
constexpr uint32_t kBlockCount = 312; // u64: blocks entered (with --count)
constexpr uint32_t kQ = 320;          // v0..v31, 16 bytes each
constexpr uint32_t kMonitor = kQ + 32 * 16;    // 832, u64: address marked by the last exclusive load (~0: none)
// dynamic mode: blocks the guest thread may still enter before it returns to the host (preemption between guest
// threads); every block entry decrements it, at <= 0 the block stores its own pc and returns
constexpr uint32_t kBudget = kMonitor + 8;     // 840, i32
constexpr uint32_t kStateSize = kBudget + 8;   // 848
constexpr uint32_t kScratch = 0x400;
constexpr uint32_t kLookup = 0x1000;

constexpr uint32_t kHaltNone = 0, kHaltExit = 1, kHaltFault = 2, kHaltUnsupported = 3;

// LR of the entry call: returning from main (LC_MAIN) to here is exit(x0)
constexpr uint64_t kExitPC = 0x00000000fffffff0ull;

constexpr uint64_t kTbiMask = 0x00ffffffffffffffull;

// ---- dynamic mode (wasm64, a64sim): one memory64 where guest address g IS linear address g (after the top-byte
// strip). Guest code never uses the low 4 GB (__PAGEZERO), so the runtime keeps its own state there.
namespace dyn {
constexpr uint64_t kState = 0x10000;            // CpuState
constexpr uint64_t kHash = 0x100000;            // pc -> table index: kHashSlots x {u64 pc (0 = empty), u32 index, u32 0}
// 4M slots (64 MB): every branch out of a batch probes this table, so SpringBoard's ~2M blocks must stay below the
// 3/4 load where the host stops inserting (a64sim vm.rs hash_insert)
constexpr uint32_t kHashBits = 22;
constexpr uint64_t kHashSlots = 1ull << kHashBits;
constexpr uint64_t kWindowLo = 0x100000000ull;  // guest accesses outside [kWindowLo, kWindowHi) fault
// 64 GB: the dyld cache window and the arm64 commpage (0xFFFFFC000). The browser build (tools/a64web) has a 16 GB
// memory and builds with -DA64WASM_WINDOW_HI=0x400000000ull.
#ifndef A64WASM_WINDOW_HI
#define A64WASM_WINDOW_HI 0x1000000000ull
#endif
constexpr uint64_t kWindowHi = A64WASM_WINDOW_HI;
constexpr uint64_t kHashMul = 0x9E3779B97F4A7C15ull;
// the arm64 commpage (_COMM_PAGE64_BASE_ADDRESS, read inline by libsystem): inside the native 64 GB window. The
// browser build's 16 GB memory cannot hold it there; it builds with -DA64WASM_COMMPAGE_AT=<address in its window> and
// checked accesses that leave the window but fall in the commpage are moved there (only on that slow path).
constexpr uint64_t kCommpage = 0xFFFFFC000ull, kCommpageSize = 0x4000;
#ifndef A64WASM_COMMPAGE_AT
#define A64WASM_COMMPAGE_AT 0xFFFFFC000ull
#endif
constexpr uint64_t kCommpageAt = A64WASM_COMMPAGE_AT;
inline uint64_t hash_slot(uint64_t pc) { return ((pc >> 2) * kHashMul) >> (64 - kHashBits); }
}  // namespace dyn

}  // namespace a64wasm::abi
