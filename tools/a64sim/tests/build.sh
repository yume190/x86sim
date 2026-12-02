#!/bin/sh
# Builds the a64sim test programs for the arm64 iOS simulator (links libSystem from the iPhoneSimulator SDK):
#   hello   printf + exit status
#   neonfp  generated NEON / floating-point cases (gen-neonfp.py), printed one per line
#   threads pthread threads, mutexes, condition variables, os_unfair_lock, libdispatch queues (thread.rs)
#   mach    Mach IPC in one task: messages, rights, descriptors, notifications, port sets, dispatch sources (mach.rs)
#   spawn   processes: posix_spawn with a bootstrap port, a message between processes, waitpid, kill (proc.rs)
#   portsreg mach_ports_register / mach_ports_lookup inherited by spawned and exec'd children, EVFILT_PROC (mach.rs, kq.rs)
#   io      pipes with poll/select timeouts, SCM_RIGHTS over socketpair, readv/writev, sigaction (io.rs, sys.rs)
#   launchops what launchd and its jobs use: thread names, scheduling, task_threads, task identity, mk_timer,
#           special reply ports, setsid (thread.rs, mach.rs, proc.rs)
#   cgdraw  CoreGraphics, CoreText and ImageIO drawing into a bitmap, written as a PNG
#   simfb   presents one IOSurface frame through x86Sim's SimFramebuffer.framework (host/simfb) into its ring
#   vmremap vm_remap copy / shared semantics, libobjc's imp_implementationWithBlock trampolines (sys.rs)
#   persona the kpersona calls as the kernel answers a simulator process (sys.rs)
#   procplatform PROC_PIDPLATFORMINFO for self and a spawned client, including size and missing-pid errors
#   csops   signing status, CodeDirectory identifiers, team and audit-token checks for simulator clients
#   procpath proc_pidpath / proc_pidpath_audittoken, stale tokens and libproc buffer-size limits
#   fcntlops POSIX / OFD locks (timeouts, conflicts across fds and a spawned child), pointer-argument fcntl commands
#   pathconfops pathconf / fpathconf selectors and their errors (sys.rs)
#   iokitops IOKit's kernel interface: platform / NVRAM properties, registry paths, matching iterators, notifications
#   portchurn port allocate / mod_refs / destruct and MIG reply ports in a loop, in-transit dead rights (mach.rs)
#   workchurn hundreds of workqueue timer callbacks: worker reuse keeps pthread TLS and MIG reply ports (thread.rs)
#   kqdefer EV_DISPATCH2 knotes: deferred delete, EINPROGRESS, the synthetic EV_DELETE event, MACH_RECV cancel (kq.rs)
#   dispatchsync nested dispatch_sync across serial queues on workqueue workers: queue ownership by thread identity
#   fileatomic faccessat modes and Foundation's atomic file writes (create, then replace)
#   tls     pthread keys: per-thread values, destructors and their rounds, worker reuse, QoS encode/decode (macho.rs)
#   ooldata OOL memory and large xpc_data between processes (memory entries, VM_PROT_IS_MASK, 8 MiB copy limit)
#   cputime per-thread CPU clocks (thread_selfusage, thread_selfcounts) against wall time, sleeping and busy threads
#   workhandoff 16 workloops: dispatch_async workers, async_and_wait across workloops, dispatch_sync handoffs (kq.rs)
#   wlstale workloop knote changes against a stale dq_state: ESTALE, IGNORE_ESTALE, the state copied out (kq.rs)
#   signalwait sigsuspend parks only its thread (dispatch_main's loop): siblings run, the child is killed (io.rs)
#   wlwaiters two sync waiters on one workloop, different knotes: a wake releases only its own waiter (kq.rs)
#   mementry memory entries across processes: USE_DATA_ADDR / 4K_DATA_ADDR offsets, MAP_MEM_ONLY, cache modes (sys.rs)
#   blockloops byte-scan loops and cooperative block-budget yields across threads (translator, block fusion on or off)
#   filemodes file creation modes: open / openat / guarded_open*, mkfifo, shm_open under umask 022 (sys.rs, io.rs)
#   sqlitemodes a SQLite WAL database's file modes (db, -wal, -shm) and a second connection reading it
#   selectfds select on low guest fds whose host fds are above FD_SETSIZE (shared host fd table; io.rs)
#   copyfileapp libcopyfile's extended stat / ACL calls: a recursive app-directory copy keeps contents, modes, xattrs (io.rs, sys.rs)
#   callbackwait guest callbacks that block on other threads: pthread_once / os_once / os_alloc_once, TSD destructors, atexit
#   vmregions VM region queries across malloc, tagged mappings, protection splits, holes, files and thread stacks
#   fp16ops FEAT_FP16 arithmetic, comparisons and conversions with FPCR modes, FPSR and the RenderBox instruction
#   hidevents digitizer/keyboard down-up state through the same private constructor declarations as simhid
# Linux: SDK_IOS from build/linux-env.sh (sdks/iPhoneSimulator.sdk); macOS: xcrun's SDK. No pointer authentication
# (the translator has no PAC instructions). usage: build.sh <out dir>
set -eu
HERE=$(cd "$(dirname "$0")" && pwd)
OUT=${1:?usage: build.sh <out dir>}
SDK=${SDK_IOS:-$(xcrun --sdk iphonesimulator --show-sdk-path)}
CC=${CC:-clang}
mkdir -p "$OUT"
CFLAGS="-isysroot $SDK -target arm64-apple-ios17.0-simulator -Xclang -target-feature -Xclang -pauth -fuse-ld=lld"
"$CC" $CFLAGS -O1 "$HERE/hello.c" -o "$OUT/hello"
python3 "$HERE/gen-neonfp.py" > "$OUT/neonfp_cases.S"
# +crypto +sha2 +crc +fp16 +lse: AES / SHA256 / PMULL / CRC32 / half-precision / CASP encodings (every arm64 Mac and
# iPhone has them)
"$CC" $CFLAGS -march=armv8-a+crypto+sha2+aes+crc+fp16+lse -c "$OUT/neonfp_cases.S" -o "$OUT/neonfp_cases.o"
"$CC" $CFLAGS -O1 "$HERE/neonfp.c" "$OUT/neonfp_cases.o" -o "$OUT/neonfp"
rm -f "$OUT/neonfp_cases.o"
"$CC" $CFLAGS -O1 -fblocks "$HERE/threads.c" -o "$OUT/threads"
"$CC" $CFLAGS -O1 -fblocks "$HERE/mach.c" -o "$OUT/mach"
"$CC" $CFLAGS -O1 "$HERE/spawn.c" -o "$OUT/spawn"
"$CC" $CFLAGS -O1 "$HERE/portsreg.c" -o "$OUT/portsreg"
"$CC" $CFLAGS -O1 "$HERE/io.c" -o "$OUT/io"
"$CC" $CFLAGS -O1 "$HERE/launchops.c" -o "$OUT/launchops"
"$CC" $CFLAGS -O1 "$HERE/cgdraw.c" -framework CoreGraphics -framework CoreText -framework ImageIO -framework CoreFoundation \
    -o "$OUT/cgdraw"
"$CC" $CFLAGS -O1 -fblocks "$HERE/simfb.c" -framework CoreGraphics -framework CoreFoundation -framework IOSurface \
    -o "$OUT/simfb"
"$CC" $CFLAGS -O1 -fblocks "$HERE/vmremap.c" -lobjc -o "$OUT/vmremap"
"$CC" $CFLAGS -O1 "$HERE/persona.c" -o "$OUT/persona"
"$CC" $CFLAGS -O1 "$HERE/procplatform.c" -o "$OUT/procplatform"
"$CC" $CFLAGS -O1 "$HERE/csops.c" -o "$OUT/csops"
"$CC" $CFLAGS -O1 "$HERE/procpath.c" -o "$OUT/procpath"
"$CC" $CFLAGS -O1 "$HERE/fcntlops.c" -o "$OUT/fcntlops"
"$CC" $CFLAGS -O1 "$HERE/pathconfops.c" -o "$OUT/pathconfops"
"$CC" $CFLAGS -O1 "$HERE/iokitops.c" -framework IOKit -framework CoreFoundation -o "$OUT/iokitops"
"$CC" $CFLAGS -O1 "$HERE/portchurn.c" -o "$OUT/portchurn"
"$CC" $CFLAGS -O1 -fblocks "$HERE/workchurn.c" -o "$OUT/workchurn"
"$CC" $CFLAGS -O1 -fblocks "$HERE/kqdefer.c" -o "$OUT/kqdefer"
"$CC" $CFLAGS -O1 -fblocks "$HERE/dispatchsync.c" -o "$OUT/dispatchsync"
"$CC" $CFLAGS -O1 "$HERE/fileatomic.c" -framework Foundation -o "$OUT/fileatomic"
"$CC" $CFLAGS -O1 -fblocks "$HERE/tls.c" -o "$OUT/tls"
"$CC" $CFLAGS -O1 "$HERE/ooldata.c" -o "$OUT/ooldata"
"$CC" $CFLAGS -O1 "$HERE/cputime.c" -o "$OUT/cputime"
"$CC" $CFLAGS -O1 -fblocks "$HERE/workhandoff.c" -framework CoreFoundation -o "$OUT/workhandoff"
"$CC" $CFLAGS -O1 "$HERE/wlstale.c" -o "$OUT/wlstale"
"$CC" $CFLAGS -O1 "$HERE/signalwait.c" -o "$OUT/signalwait"
"$CC" $CFLAGS -O1 -fblocks "$HERE/wlwaiters.c" -o "$OUT/wlwaiters"
"$CC" $CFLAGS -O1 "$HERE/mementry.c" -o "$OUT/mementry"
"$CC" $CFLAGS -O1 "$HERE/blockloops.c" -o "$OUT/blockloops"
"$CC" $CFLAGS -O1 "$HERE/filemodes.c" -o "$OUT/filemodes"
"$CC" $CFLAGS -O1 "$HERE/sqlitemodes.c" -lsqlite3 -o "$OUT/sqlitemodes"
"$CC" $CFLAGS -O1 "$HERE/callbackwait.c" -o "$OUT/callbackwait"
"$CC" $CFLAGS -O1 "$HERE/vmregions.c" -o "$OUT/vmregions"
"$CC" $CFLAGS -O1 -march=armv8.2-a+fp16 "$HERE/fp16ops.c" -o "$OUT/fp16ops"
"$CC" $CFLAGS -O1 "$HERE/hidevents.c" -framework CoreFoundation -framework IOKit -o "$OUT/hidevents"
"$CC" $CFLAGS -O1 "$HERE/selectfds.c" -o "$OUT/selectfds"
"$CC" $CFLAGS -O1 "$HERE/copyfileapp.c" -o "$OUT/copyfileapp"
for t in hello neonfp threads mach spawn portsreg io launchops cgdraw simfb vmremap persona procplatform csops procpath fcntlops pathconfops iokitops portchurn workchurn kqdefer dispatchsync fileatomic tls ooldata cputime workhandoff wlstale signalwait wlwaiters mementry blockloops filemodes sqlitemodes callbackwait vmregions fp16ops hidevents selectfds copyfileapp; do
    codesign -s - -f "$OUT/$t" 2>/dev/null || true  # ad-hoc signature: only needed to run it natively on a Mac
done
