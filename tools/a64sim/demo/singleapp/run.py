#!/usr/bin/env python3
"""Launch one app through Apple's services under a64sim; no Home input is needed."""
import argparse
import json
import os
from pathlib import Path
import plistlib
import subprocess
import sys
import time
import uuid

REPO = Path(__file__).resolve().parents[4]
# Candidate subset, deliberately explicit so dependency probes can add/remove jobs.
SERVICES = (
    "com.apple.notifyd", "com.apple.cfprefsd.xpc.daemon", "com.apple.cfprefsd.xpc.daemon.system",
    "com.apple.configd_sim", "com.apple.runningboardd", "com.apple.lsd",
    "com.apple.containermanagerd", "com.apple.containermanagerd.system", "com.apple.mobilegestalt.xpc",
    "com.apple.backboardd", "com.apple.SpringBoard", "com.apple.fontservicesd", "com.apple.systemstatusd",
    "com.apple.mobile.installd", "com.apple.installcoordinationd", "com.apple.sleepd",
)


def read_text(path):
    return path.read_text(errors="replace") if path.exists() else ""


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("app", type=Path)
    parser.add_argument("--reinstall", action="store_true", help="install even when the bundle is already installed")
    parser.add_argument("--root", required=True, type=Path)
    parser.add_argument("--device", required=True, type=Path, help="dedicated, otherwise unused device directory")
    parser.add_argument("--runner", type=Path, default=REPO / "tools/a64sim/target/release/a64sim")
    parser.add_argument("--jobs", default=",".join(SERVICES), help="comma-separated runtime service labels")
    parser.add_argument("--mode", choices=("uikit", "swiftui"), default="uikit")
    parser.add_argument("--timeout", type=float, default=300, help="total startup deadline in seconds")
    parser.add_argument("--viewer", action="store_true", help="open a64view after the app's view appears")
    args = parser.parse_args()
    app, root, device = args.app.resolve(), args.root.resolve(), args.device.resolve()
    with (app / "Info.plist").open("rb") as stream:
        bundle = plistlib.load(stream)["CFBundleIdentifier"]
    helper = REPO / "host/openurl/arm64/openurl"
    shim = REPO / "host/simshim/arm64/compat/libsimshim.dylib"
    for path in (args.runner, helper, shim, root / "sbin/launchd_sim"):
        if not path.is_file():
            parser.error(f"missing {path}")
    home = device / "data"
    for directory in (home / "var/log", home / "tmp"):
        directory.mkdir(parents=True, exist_ok=True)
    log = home / "var/log/x86sim-openurl.log"
    output = home / "tmp/singleapp.stderr"
    request = home / "tmp/x86sim-openurl"
    token = uuid.uuid4().hex
    bootpath = device / f"boot-{token}.log"
    env = dict(os.environ)
    env["A64SIM_JOBS"] = args.jobs + f",com.x86sim.openurl={helper}"
    env.setdefault("A64SIM_DEVICE_ENV_DYLD_INSERT_LIBRARIES", str(shim))
    start, offset = time.monotonic(), len(read_text(log))
    process = viewer = None

    output.unlink(missing_ok=True)
    request.unlink(missing_ok=True)
    def wait_for(predicate, description):
        while not predicate():
            if process.poll() is not None:
                raise RuntimeError(f"runner exited with {process.returncode}; see {bootpath}")
            if time.monotonic() - start >= args.timeout:
                raise TimeoutError(f"{description}; see {log} and {bootpath}")
            time.sleep(0.1)
        print(f"{description}: {time.monotonic() - start:.3f} s since runner start", flush=True)

    def send(line):
        temporary = request.with_name(f"{request.name}.{token}")
        temporary.write_text(line + "\n")
        temporary.replace(request)

    try:
        with bootpath.open("w") as bootlog:
            process = subprocess.Popen([str(args.runner.resolve()), "--root", str(root), "--device", str(device),
                                        "--simhost", str(root / "sbin/launchd_sim")],
                                       env=env, stdout=bootlog, stderr=subprocess.STDOUT)
            print(f"runner PID {process.pid}; boot log: {bootpath}", flush=True)
            wait_for(lambda: "openurl: ready" in read_text(log)[offset:], "launch helper ready")
            # First-use LaunchServices/container setup can exceed the install helper's 120-second reply wait.
            send(f"req {token}-ls " + json.dumps({"cmd": "listapps"}))
            store_marker = f"result {token}-ls "
            wait_for(lambda: store_marker in read_text(log)[offset:], "LaunchServices store ready")
            store_reply = next(line.split(store_marker, 1)[1] for line in read_text(log)[offset:].splitlines()
                               if line.startswith(store_marker))
            listed = json.loads(store_reply)
            if not listed.get("ok"):
                raise RuntimeError(f"LaunchServices initialization failed: {store_reply}")
            # Installing over an already installed bundle waits on installd and gave no answer in 120 s here, so an
            # installed app is launched as it is (--reinstall installs again, e.g. after rebuilding the app).
            if bundle in listed.get("apps", {}) and not args.reinstall:
                print(f"{bundle} already installed: launching it as is", flush=True)
            else:
                send(f"install {app}")
                prefix = f"install {app} ({bundle}): "
                wait_for(lambda: prefix in read_text(log)[offset:], "installation answered")
                answer = next(line for line in read_text(log)[offset:].splitlines() if line.startswith(prefix))
                if not answer.startswith(prefix + "ok "):
                    raise RuntimeError(answer)
            payload = {"cmd": "launch", "bundle": bundle, "env": {"SINGLEAPP_MODE": args.mode},
                       "stdout": "tmp/singleapp.stdout", "stderr": "tmp/singleapp.stderr"}
            send(f"req {token} " + json.dumps(payload))
            marker = f"result {token} "
            wait_for(lambda: marker in read_text(log)[offset:], "launch answered")
            answer = next(line.split(marker, 1)[1] for line in read_text(log)[offset:].splitlines() if line.startswith(marker))
            result = json.loads(answer)
            reply_missing = str(result.get("error", "")).startswith("no reply in")
            if reply_missing:
                # The helper's own reply wait (30 s) ended before FrontBoard finished the open; the request was sent.
                print(f"launch reply not received: {result}", flush=True)
            elif not result.get("ok") or result.get("pid", -1) <= 0:
                raise RuntimeError(f"launch failed: {result}")
            if args.viewer:
                # FrontBoard's stdout/stderr redirect files stay empty here, so the app's own events are not
                # available; the viewer shows the frame ring, which is the evidence of a presented frame.
                print("opening the viewer", flush=True)
            else:
                wait_for(lambda: "event=view_appeared" in read_text(output), "app view appeared (not a framebuffer timestamp)")
                print(read_text(output), end="", flush=True)
            if args.viewer:
                viewer = subprocess.Popen([str(REPO / "tools/a64view/target/release/a64view"),
                                           "--device", str(device), "--scale", "0.27"])
                viewer.wait()
            else:
                print("Running; Ctrl-C stops this runner PID.", flush=True)
                process.wait()
    finally:
        for child in (viewer, process):
            if child is not None and child.poll() is None:
                child.terminate()
                try:
                    child.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    child.kill()
                    child.wait()


if __name__ == "__main__":
    try:
        main()
    except KeyboardInterrupt:
        pass
    except (OSError, RuntimeError, TimeoutError) as error:
        print(error, file=sys.stderr)
        sys.exit(1)
