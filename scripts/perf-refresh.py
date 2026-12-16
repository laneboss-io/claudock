#!/usr/bin/env python3
"""Stress the real release app's Accounts list with demo refreshes and a 10s watchdog."""

import argparse
import os
from pathlib import Path
import subprocess
import sys
import time


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", required=True, type=Path, help="path to the release ClaudockApp executable")
    parser.add_argument("--out", required=True, type=Path, help="new directory for the logs and isolated home")
    parser.add_argument("--seconds", default=60, type=int, help="seconds of demo refreshes and scrolling")
    args = parser.parse_args()
    if sys.platform != "darwin" or args.seconds < 1:
        parser.error("requires macOS and a positive duration")

    out = args.out.resolve()
    out.mkdir(parents=True)
    home = out / "home"
    home.mkdir(mode=0o700)
    perf_log = out / "perf.jsonl"
    app_log = out / "app.log"
    environment = {**os.environ, "HOME": str(home), "CFFIXED_USER_HOME": str(home),
                   "CLAUDOCK_CREDENTIAL_STORE": f"file:{home / 'empty-credentials.json'}",
                   "CLAUDOCK_PERF_REAL_ANALYTICS": "0", "CLAUDOCK_PERF_SECONDS": str(args.seconds)}
    command = [str(args.binary.resolve()), "--demo", "--demo-profiles", "20", "--perf-log", str(perf_log),
               "--perf-scenario", "refresh", "-appearance", "light", "-showEmails", "YES",
               "-compact", "NO", "-accountGrouping", "ungrouped", "-accountSort", "profile"]
    with app_log.open("w") as output:
        app = subprocess.Popen(command, cwd=out, env=environment, stdout=output, stderr=subprocess.STDOUT)
        print(f"Watching demo app PID {app.pid} for 10s without a main run-loop heartbeat.", flush=True)
        size = 0
        last_heartbeat = start = time.monotonic()
        try:
            while app.poll() is None:
                now = time.monotonic()
                new_size = perf_log.stat().st_size if perf_log.exists() else 0
                # The recorder's main-run-loop timer flushes the log every 0.5s.
                if new_size != size:
                    size, last_heartbeat = new_size, now
                if now - last_heartbeat >= 10:
                    print(f"FAIL: no main run-loop heartbeat for 10s (at {now - start:.1f}s).", flush=True)
                    try:
                        subprocess.run(["/usr/bin/sample", str(app.pid), "1", "1", "-file", str(out / "hang.sample.txt")],
                                       timeout=5, stdout=output, stderr=subprocess.STDOUT)
                    except subprocess.TimeoutExpired:
                        print(f"sample timed out; see {app_log}", file=sys.stderr)
                    return 1
                if now - start > args.seconds + 150:
                    print(f"FAIL: the scenario did not finish; see {app_log}", file=sys.stderr)
                    return 1
                time.sleep(0.1)
        finally:
            if app.poll() is None:
                app.kill()
                app.wait()

    summary = next((line for line in app_log.read_text().splitlines() if line.startswith("Refresh scenario completed ")), None)
    if app.returncode != 0 or summary is None:
        print(f"FAIL: scenario incomplete (exit {app.returncode}); see {app_log} and {perf_log}", file=sys.stderr)
        return 1
    print(summary)
    return 0


if __name__ == "__main__":
    sys.exit(main())
