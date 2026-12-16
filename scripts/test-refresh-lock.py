#!/usr/bin/env python3
"""Verify the app releases its usage lock while the main thread is blocked.

    CLAUDOCK_BUILD_REFRESH_TEST=1 scripts/build-app.sh artifacts/refresh-test
    python3 scripts/test-refresh-lock.py artifacts/refresh-test/Claudock.app --out artifacts/lock-result
"""

import argparse
import fcntl
import json
from pathlib import Path
import subprocess
import sys
import time
import uuid


def make_profiles(home, registry):
    profiles = [{"command": "claude", "configDirectory": "", "discoveryNote": "Needs import",
                 "registryID": str(uuid.uuid4())}]
    commands = [f"claude-lock-test-{number}" for number in range(1, 6)]
    for command in commands:
        config = home / f".{command}"
        config.mkdir(mode=0o700)
        profiles.append({"command": command, "configDirectory": str(config), "managed": True,
                         "registryID": str(uuid.uuid4())})
    (registry / "profiles.json").write_text(json.dumps({"version": 1, "subscriptionOnlyMigration": 1, "profiles": profiles}))
    return commands


def lock_held(path):
    with path.open("r+b") as file:
        try:
            fcntl.flock(file, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            return True
        return False


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("bundle", type=Path, help="the release test build of Claudock.app")
    parser.add_argument("--out", required=True, type=Path, help="new directory for logs and the isolated home")
    args = parser.parse_args()
    if sys.platform != "darwin":
        parser.error("requires macOS")

    binaries = args.bundle.resolve() / "Contents/MacOS"
    out = args.out.resolve()
    out.mkdir(parents=True, mode=0o700)
    home = out / "home"
    home.mkdir(mode=0o700)
    registry = home / "Library/Application Support/Claudock"
    registry.mkdir(parents=True, mode=0o700)
    commands = make_profiles(home, registry)
    env = {"HOME": str(home), "CFFIXED_USER_HOME": str(home), "TMPDIR": str(home), "PATH": "/usr/bin:/bin",
           "CLAUDOCK_CREDENTIAL_STORE": f"file:{home / 'empty-credentials.json'}"}

    lock = registry / ".usage-cache-lock"
    app_log = out / "app.log"
    with app_log.open("w") as output:
        app = subprocess.Popen([str(binaries / "ClaudockApp"), "--test-block-refresh-main", "-onboardingComplete", "YES"],
                               cwd=home, env=env, stdout=output, stderr=subprocess.STDOUT)
        try:
            deadline = time.monotonic() + 10
            while "refresh-test: main thread blocked\n" not in app_log.read_text():
                if app.poll() is not None or time.monotonic() >= deadline:
                    sys.exit(f"FAIL: app did not block during a subscription refresh; see {app_log}")
                time.sleep(0.02)
            if not lock.exists() or not lock_held(lock):
                sys.exit("FAIL: did not observe the app holding the usage lock with the main thread blocked")
            print("Main thread blocked mid-refresh; usage lock held.", flush=True)

            start = time.monotonic()
            result = subprocess.run([str(binaries / "claudock"), "usage", "--fresh", "--json"], cwd=home, env=env,
                                    capture_output=True, text=True, timeout=36)
            elapsed = time.monotonic() - start
            (out / "usage.json").write_text(result.stdout)
            (out / "usage.stderr").write_text(result.stderr)
            rows = [row for row in json.loads(result.stdout)["profiles"] if row["command"] != "claude"]
            errors = [row["errorCode"] for row in rows]
            print(f"claudock usage --fresh --json: {elapsed:.2f}s, exit {result.returncode}, errors {errors}")
            if app.poll() is not None:
                sys.exit("FAIL: the app exited before the final lock check")
            if lock_held(lock):
                sys.exit("FAIL: usage lock still held while the main thread is blocked")
            print("Usage lock free with the app still blocked.")
            if elapsed >= 10 or result.returncode != 1 or [row["command"] for row in rows] != commands \
                    or errors != ["no_credentials"] * len(commands):
                sys.exit("FAIL: expected a prompt no_credentials result for each managed test profile")
            print("PASS: bundled CLI obtained the lock without the app's main thread.")
        finally:
            if app.poll() is None:
                app.kill()
                app.wait()


if __name__ == "__main__":
    main()
