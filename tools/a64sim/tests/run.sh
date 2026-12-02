#!/bin/sh
# a64sim tests: iOS-simulator programs linked with libSystem, run through a64sim (Apple's dyld_sim + shared cache,
# translated to WebAssembly while they run), compared with what real arm64 hardware printed:
#   hello   stdout and exit status
#   neonfp  4000 generated NEON / floating-point cases (gen-neonfp.py), one result line each
#   threads pthread threads, locks, condition variables, libdispatch (workqueue, kevent, workloops, timers)
#   mach    Mach IPC: messages, rights, descriptors, notifications, port sets, a MACH_RECV dispatch source
#   spawn   processes: posix_spawn with a bootstrap port, a message between processes, waitpid, kill
#   portsreg mach_ports_register / mach_ports_lookup across posix_spawn and exec, EVFILT_PROC
#   io      pipes with poll/select timeouts, SCM_RIGHTS over socketpair, readv/writev, sigaction
#   launchops thread names, scheduling, task_threads, task identity, mk_timer, special reply ports, setsid
#   simfb   x86Sim's SimFramebuffer.framework presenting an IOSurface frame into its shared ring (the display path)
#   cgdraw  CoreGraphics + CoreText + ImageIO: a 400x300 drawing's pixel hash and samples; the PNG it writes must be
#           byte-identical to the one written natively
#   vmremap vm_remap copy / shared semantics; block IMPs (libobjc remaps its trampoline code pages)
#   persona the kpersona calls: no persona of its own (ESRCH), no right to read or change any (EPERM)
#   procplatform the Mach-O platform returned for self and another simulator task (containermanagerd clients)
#   csops   code signing identity/status for adhoc and Apple clients, checked audit tokens, suspended-task kill
#   procpath audited executable paths, stale tokens and native libproc error returns
#   fcntlops POSIX / OFD file locks (SQLite's), lock conflicts across fds and processes, pointer-argument commands
#   pathconfops pathconf / fpathconf: selectors, missing files, invalid selectors, bad descriptors
#   iokitops IOKit's registry as a simulator on an Apple-silicon Mac mini sees it (iokit.rs)
#   portchurn thousands of ports and reply ports created and destroyed, rights dying in transit
#   workchurn workqueue workers reused across hundreds of timer callbacks, per-thread state kept
#   kqdefer libdispatch's EV_DISPATCH2 knote contract: deferred delete, EINPROGRESS, synthetic delete events
#   dispatchsync nested serial-queue dispatch_sync on reused workers (libdispatch's owner = the thread's port name)
#   fileatomic faccessat and Foundation's atomic create / replace of a file (LaunchServices saves its store so)
#   tls     pthread keys and destructors across threads and reused workers; QoS encoding
#   ooldata OOL memory and large xpc_data between processes (LaunchServices hands its store to SpringBoard so)
#   cputime per-thread CPU time: monotonic, counts only the thread's own running time
#   workhandoff workloop thread requests, ownership handoffs and sync waits across 16 workloops
#   wlstale workloop changes with a stale dispatch queue state (ESTALE and NOTE_WL_IGNORE_ESTALE)
#   signalwait sigsuspend waits without spinning (dispatch_main): sibling threads run, kill ends the process
#   wlwaiters a workloop sync wake releases exactly the waiter of that knote
#   mementry memory entries shared across processes (CoreAnimation's display-state shmem is a 7-byte unaligned one)
#   blockloops byte scans and block-budget preemption between threads (the translator's loop / fusion paths)
#   filemodes modes of created files (guarded_open's variadic mode: SQLite's protected databases came out 000)
#   selectfds select on guest fds whose host fds are above FD_SETSIZE (warm boots: SpringBoard spun on CFReadStream)
#   copyfileapp recursive copyfile of an app directory (installd's staging): extended stat, modes, xattrs, symlinks
#   sqlitemodes SQLite WAL database files (db / -wal / -shm modes) and a second reader
#   callbackwait callbacks run from hosted functions (once, TSD destructors) can block until another thread posts
#   vmregions VM region boundaries, protections, tags, holes and stack/guard queries
#   fp16ops half-precision arithmetic, conversions and FPCR/FPSR semantics, including the RenderBox FCMGT encoding
#   hidevents HID contact/button state (Native needs a booted Apple simulator: A64SIM_NATIVE_DEVICE=<UDID>)
# Expected output: tests/expected/*, recorded by running the same binaries natively on an arm64 Mac; there this
# script re-runs them natively too and checks the recording (with the device variables Foundation needs natively).
# usage: run.sh <iOS simulator RuntimeRoot> [out dir (default target/tests)]
set -u
HERE=$(cd "$(dirname "$0")" && pwd)
ROOT=${1:?usage: run.sh <iOS simulator RuntimeRoot> [out dir]}
OUT=${2:-$HERE/../target/tests}
SIM=${A64SIM:-$HERE/../target/release/a64sim}
sh "$HERE/build.sh" "$OUT" || exit 1
pass=0 fail=0
check() {  # check <label> <expected file> <expected status> <actual file> <actual status>
    if [ "$5" = "$3" ] && cmp -s "$2" "$4"; then
        pass=$((pass + 1)); echo "ok   $1"
    else
        fail=$((fail + 1)); echo "FAIL $1 (status $5, expected $3)"
        python3 "$HERE/diff-cases.py" "$OUT/neonfp_cases.S" "$2" "$4" 2>/dev/null | tail -12 || diff "$2" "$4" | head
    fi
}
native=0
[ "$(uname -s)-$(uname -m)" = Darwin-arm64 ] && native=1
mkdir -p "$OUT/device"
# simfb loads x86Sim's arm64 SimFramebuffer.framework (bash build/mac-build-arm64-shims.sh simfb); skipped without it
FW=$(cd "$HERE/../../.." && pwd)/host/simfb/arm64/SimFramebuffer.framework/SimFramebuffer
tests="hello neonfp threads mach spawn portsreg io launchops cgdraw vmremap persona procplatform csops procpath fcntlops pathconfops iokitops portchurn workchurn kqdefer dispatchsync fileatomic tls ooldata cputime workhandoff wlstale signalwait wlwaiters mementry blockloops filemodes sqlitemodes callbackwait vmregions fp16ops hidevents selectfds copyfileapp"
[ -f "$FW" ] && tests="$tests simfb" || echo "skip simfb (no $FW)"
for t in $tests; do
    args=""; [ "$t" = hello ] && args="a b"
    if [ "$native" = 1 ] && { [ "$t" != hidevents ] || [ -n "${A64SIM_NATIVE_DEVICE:-}" ]; }; then
        [ "$t" = cgdraw ] && args="$OUT/cgdraw.native.png"
        # natively the framework writes its frame to a file ("-"): its ring wakes the reader with a Linux trap
        [ "$t" = simfb ] && args="$FW - $OUT/simfb.native.bgra"
        if [ "$t" = hidevents ]; then
            # Private HID constructors require the CoreSimulator launch context under macOS code-signing policy.
            SIMCTL_CHILD_DYLD_ROOT_PATH="$ROOT" xcrun simctl spawn "$A64SIM_NATIVE_DEVICE" "$(cd "$OUT" && pwd)/$t" \
                > "$OUT/$t.native"; rc=$?
        else
            DYLD_ROOT_PATH="$ROOT" SIMULATOR_ROOT="$ROOT" SIMULATOR_SHARED_RESOURCES_DIRECTORY="$OUT/device" CFFIXED_USER_HOME="$OUT/device" \
                "$OUT/$t" $args > "$OUT/$t.native"; rc=$?
        fi
        check "$t.native (recording)" "$HERE/expected/$t.out" "$(cat "$HERE/expected/$t.rc")" "$OUT/$t.native" "$rc"
    elif [ "$native" = 1 ] && [ "$t" = hidevents ]; then
        echo "skip hidevents.native (set A64SIM_NATIVE_DEVICE to a booted Apple simulator UDID)"
    fi
    [ "$t" = cgdraw ] && args="$OUT/cgdraw.a64sim.png"
    [ "$t" = simfb ] && args="$FW $OUT/simfb.ring $OUT/simfb.a64sim.bgra"
    "$SIM" --root "$ROOT" "$OUT/$t" $args > "$OUT/$t.a64sim" 2> "$OUT/$t.a64sim.err"; rc=$?
    check "$t.a64sim" "$HERE/expected/$t.out" "$(cat "$HERE/expected/$t.rc")" "$OUT/$t.a64sim" "$rc"
    if [ "$native" = 1 ]; then
        [ "$t" = cgdraw ] && check "cgdraw.png (a64sim = native)" "$OUT/cgdraw.native.png" 0 "$OUT/cgdraw.a64sim.png" 0
        [ "$t" = simfb ] && check "simfb frame (a64sim = native)" "$OUT/simfb.native.bgra" 0 "$OUT/simfb.a64sim.bgra" 0
    fi
done
echo "a64sim tests: $pass passed, $fail failed"
[ "$fail" = 0 ]
