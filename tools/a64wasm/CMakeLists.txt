# a64wasm: ARM64 Mach-O -> WebAssembly proof of concept (docs/WASM.md).
# Reuses dynarmic's A64 decoder, IR and IR passes unchanged; no dynarmic backend is built (no x86-64 or arm64 code
# generation). Our own IR -> WASM backend replaces it. Builds on Linux and macOS with any C++20 compiler.
cmake_minimum_required(VERSION 3.20)
project(a64wasm CXX)
set(CMAKE_CXX_STANDARD 20)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
if(NOT CMAKE_BUILD_TYPE)
	set(CMAKE_BUILD_TYPE Release)
endif()

set(DYNARMIC_SRC ${CMAKE_CURRENT_SOURCE_DIR}/../../external/dynarmic CACHE PATH "dynarmic source (x86sim fork)")
if(NOT EXISTS ${DYNARMIC_SRC}/src/dynarmic/ir/opcodes.inc)
	message(FATAL_ERROR "dynarmic not found at ${DYNARMIC_SRC}: git submodule update --init external/dynarmic, "
		"then (cd external/dynarmic && git submodule update --init externals/mcl externals/fmt)")
endif()
# dynarmic's IR terminals are a boost::variant (header-only use): libboost-dev on Linux, or -DBOOST_INCLUDE=<dir>
set(BOOST_INCLUDE "" CACHE PATH "directory holding boost/variant.hpp (empty: system include path)")

set(D ${DYNARMIC_SRC}/src/dynarmic)
# dynarmic: frontend (decoder + translator), IR, the backend-independent IR passes and the helpers they need.
file(GLOB A64_IMPL ${D}/frontend/A64/translate/impl/*.cpp)
add_library(dynarmic_frontend STATIC
	${A64_IMPL}
	${D}/frontend/A64/a64_ir_emitter.cpp
	${D}/frontend/A64/a64_location_descriptor.cpp
	${D}/frontend/A64/a64_types.cpp
	${D}/frontend/A64/translate/a64_translate.cpp
	${D}/frontend/imm.cpp
	${D}/ir/basic_block.cpp
	${D}/ir/ir_emitter.cpp
	${D}/ir/location_descriptor.cpp
	${D}/ir/microinstruction.cpp
	${D}/ir/opcodes.cpp
	${D}/ir/type.cpp
	${D}/ir/value.cpp
	${D}/ir/opt/a64_get_set_elimination_pass.cpp
	${D}/ir/opt/constant_propagation_pass.cpp
	${D}/ir/opt/dead_code_elimination_pass.cpp
	${D}/ir/opt/identity_removal_pass.cpp
	${D}/ir/opt/polyfill_pass.cpp
	${D}/ir/opt/verification_pass.cpp
	${D}/common/math_util.cpp
	${D}/common/memory_pool.cpp
	${D}/common/u128.cpp
	${D}/frontend/A32/a32_types.cpp
	${D}/common/crypto/aes.cpp
	${D}/common/crypto/crc32.cpp
	${D}/common/crypto/sm4.cpp
	# ARM soft-float reference (FMADD, FRECPE, FRINTA, half precision, ...): the cases WASM's own FP cannot express
	${D}/common/fp/fused.cpp
	${D}/common/fp/process_exception.cpp
	${D}/common/fp/process_nan.cpp
	${D}/common/fp/unpacked.cpp
	${D}/common/fp/op/FPCompare.cpp
	${D}/common/fp/op/FPConvert.cpp
	${D}/common/fp/op/FPMulAdd.cpp
	${D}/common/fp/op/FPRecipEstimate.cpp
	${D}/common/fp/op/FPRecipExponent.cpp
	${D}/common/fp/op/FPRecipStepFused.cpp
	${D}/common/fp/op/FPRoundInt.cpp
	${D}/common/fp/op/FPRSqrtEstimate.cpp
	${D}/common/fp/op/FPRSqrtStepFused.cpp
	${D}/common/fp/op/FPToFixed.cpp
	${DYNARMIC_SRC}/externals/mcl/src/assert.cpp)
target_include_directories(dynarmic_frontend PUBLIC ${DYNARMIC_SRC}/src ${DYNARMIC_SRC}/externals/mcl/include
	${DYNARMIC_SRC}/externals/fmt/include)
if(BOOST_INCLUDE)
	target_include_directories(dynarmic_frontend SYSTEM PUBLIC ${BOOST_INCLUDE})
endif()
target_compile_definitions(dynarmic_frontend PUBLIC FMT_HEADER_ONLY)
target_compile_options(dynarmic_frontend PRIVATE -w)

# the translator: the a64wasm tool (whole Mach-O ahead of time) and the dynamic C API (include/a64wasm_dyn.h) that
# tools/a64sim links
add_library(a64wasm_core STATIC src/macho.cpp src/translate.cpp src/wasm_backend.cpp src/dyn.cpp)
target_include_directories(a64wasm_core PUBLIC include src)
target_link_libraries(a64wasm_core PUBLIC dynarmic_frontend)
target_compile_options(a64wasm_core PRIVATE -Wall)

add_executable(a64wasm src/main.cpp)
target_link_libraries(a64wasm PRIVATE a64wasm_core)
target_compile_options(a64wasm PRIVATE -Wall)

# every A64 decoder pattern through the dynamic translator: IR opcodes the backend does not lower (tests/opcover.cpp)
add_executable(a64opcover tests/opcover.cpp)
target_link_libraries(a64opcover PRIVATE a64wasm_core)
target_compile_options(a64opcover PRIVATE -Wall)

# Read-only coverage census of all executable image sections in a dyld simulator shared cache.
add_executable(a64decode-sweep src/decoder_sweep.cpp)
target_link_libraries(a64decode-sweep PRIVATE a64wasm_core)

# x86Sim's cold-block A64 interpreter (dynarmic fork backend/x64/a64_interp.cpp, unchanged) run natively: the
# "existing emulation" baseline. The same file built for wasm32-wasi is interp/build-wasm.sh.
add_executable(a64interp interp/native_main.cpp interp/interp_glue.cpp src/macho.cpp
	${D}/backend/x64/a64_interp.cpp)
target_include_directories(a64interp PRIVATE src)
target_link_libraries(a64interp PRIVATE dynarmic_frontend)

# Native cold-block tier linked by a64sim; separate glue preserves the standalone/WASI interpreter ABI.
add_library(a64sim_interp STATIC interp/sim_glue.cpp ${D}/backend/x64/a64_interp.cpp)
target_include_directories(a64sim_interp PRIVATE src)
target_link_libraries(a64sim_interp PUBLIC dynarmic_frontend)
add_executable(a64sim-interp-test EXCLUDE_FROM_ALL interp/sim_test.cpp)
target_include_directories(a64sim-interp-test PRIVATE src)
target_link_libraries(a64sim-interp-test PRIVATE a64sim_interp)
