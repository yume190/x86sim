;; a64helpers.wasm: the a64.vop/crc32/fp/fpv/vint imports of the translated batch modules. v128 values cannot cross
;; the JS boundary, so these are wasm functions: operands go through the translator's scratch (a, b, c, out at +0, +16,
;; +32, +48, fpsr at +64) to the C helpers of a64translate.wasm (web_glue.cpp), FPCR/FPSR live in guest memory
;; (abi::dyn::kState = 0x10000; kFPCR 276, kFPSR 280). Same semantics as the wasmtime imports (tools/a64sim/src/vm.rs).
(module
  (import "env" "guest" (memory $g i64 1))
  (import "t" "memory" (memory $t 1))
  (import "t" "a64_scratch" (global $s i32))
  (import "t" "a64_vop" (func $c_vop (param i32 i32 i32 i32)))
  (import "t" "a64_crc32" (func $c_crc32 (param i32 i32 i64) (result i32)))
  (import "t" "a64_fp" (func $c_fp (param i32 i64 i64 i64 i32 i32) (result i64)))
  (import "t" "a64_fpv" (func $c_fpv (param i32 i32 i32 i32 i32 i32 i32)))
  (import "t" "a64_vint" (func $c_vint (param i32 i32 i32 i32) (result i32)))

  (func (export "vop") (param $op i32) (param $a v128) (param $b v128) (result v128)
    (v128.store $t (global.get $s) (local.get $a))
    (v128.store $t offset=16 (global.get $s) (local.get $b))
    (call $c_vop (local.get $op) (global.get $s) (i32.add (global.get $s) (i32.const 16)) (i32.add (global.get $s) (i32.const 48)))
    (v128.load $t offset=48 (global.get $s)))

  (func (export "crc32") (param i32 i32 i64) (result i32)
    (call $c_crc32 (local.get 0) (local.get 1) (local.get 2)))

  (func (export "fp") (param $op i32) (param $a i64) (param $b i64) (param $c i64) (result i64)
    (local $r i64)
    (i32.store $t offset=64 (global.get $s) (i32.load $g (i64.const 0x10118)))
    (local.set $r (call $c_fp (local.get $op) (local.get $a) (local.get $b) (local.get $c)
      (i32.load $g (i64.const 0x10114)) (i32.add (global.get $s) (i32.const 64))))
    (i32.store $g (i64.const 0x10118) (i32.load $t offset=64 (global.get $s)))
    (local.get $r))

  (func (export "fpv") (param $op i32) (param $a v128) (param $b v128) (param $c v128) (result v128)
    (v128.store $t (global.get $s) (local.get $a))
    (v128.store $t offset=16 (global.get $s) (local.get $b))
    (v128.store $t offset=32 (global.get $s) (local.get $c))
    (i32.store $t offset=64 (global.get $s) (i32.load $g (i64.const 0x10118)))
    (call $c_fpv (local.get $op) (global.get $s) (i32.add (global.get $s) (i32.const 16)) (i32.add (global.get $s) (i32.const 32))
      (i32.add (global.get $s) (i32.const 48)) (i32.load $g (i64.const 0x10114)) (i32.add (global.get $s) (i32.const 64)))
    (i32.store $g (i64.const 0x10118) (i32.load $t offset=64 (global.get $s)))
    (v128.load $t offset=48 (global.get $s)))

  (func (export "vint") (param $op i32) (param $a v128) (param $b v128) (result v128)
    (v128.store $t (global.get $s) (local.get $a))
    (v128.store $t offset=16 (global.get $s) (local.get $b))
    (if (call $c_vint (local.get $op) (global.get $s) (i32.add (global.get $s) (i32.const 16)) (i32.add (global.get $s) (i32.const 48)))
      (then (i32.store $g (i64.const 0x10118) (i32.or (i32.load $g (i64.const 0x10118)) (i32.const 0x8000000)))))
    (v128.load $t offset=48 (global.get $s))))
