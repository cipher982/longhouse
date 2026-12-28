"""Submit a signed app archive or distribution file and staple accepted tickets."""

import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import time


def archive(app, output):
    output.parent.mkdir(parents=True, exist_ok=True)
    output.unlink(missing_ok=True)
    subprocess.run(["ditto", "-c", "-k", "--sequesterRsrc", "--keepParent", app, output], check=True)


def duration(timeout, app):
    match = re.fullmatch(r"(\d+)([smhd]?)", timeout.strip().lower())
    if not match or (app and not match[2]):
        raise SystemExit(f"Unsupported timeout format: {timeout!r}")
    return int(match[1]) * {"s": 1, "m": 60, "h": 3600, "d": 86400}[match[2] or "s"]


def wait_for_acceptance(submission, credentials, seconds):
    interval = float(os.environ.get("LONGHOUSE_NOTARY_POLL_INTERVAL_SECONDS") or "60")
    if interval < 0:
        raise SystemExit("Negative notary poll interval")
    deadline = time.monotonic() + seconds
    info = ["xcrun", "notarytool", "info", submission, *credentials, "--output-format", "json"]
    log = ["xcrun", "notarytool", "log", submission, "-", *credentials]
    print(f"Waiting up to {seconds}s for Apple notarization processing.", flush=True)
    previous = None
    while time.monotonic() < deadline:
        result = subprocess.run(info, stdout=subprocess.PIPE, text=True)
        if result.returncode:
            print(f"Notary status check failed for {submission}. Retrying in {interval:g}s.", file=sys.stderr)
            print(result.stdout, file=sys.stderr)
        else:
            payload = json.loads(result.stdout)
            status = (payload.get("status") or "").strip()
            if not status:
                raise SystemExit(f"Missing status from notarytool info output: {payload!r}")
            summary = (payload.get("statusSummary") or payload.get("message") or "").replace("\n", " ").strip()
            if (status, summary) != previous:
                print(f"Notary status: {status}" + (f" - {summary}" if summary else ""), flush=True)
                previous = status, summary
            if status == "Accepted":
                return
            if status != "In Progress":
                print(result.stdout, file=sys.stderr)
                error = f"Notarization failed for submission {submission} with status {status}."
                break
        time.sleep(max(0, min(interval, deadline - time.monotonic())))
    else:
        error = f"Notarization timed out for submission {submission} after {seconds}s."
        subprocess.run(info, stdout=sys.stderr)
    subprocess.run(log, stdout=sys.stderr)
    raise SystemExit(error)


def main(mode, argv):
    is_app = mode == "app"
    parser = argparse.ArgumentParser(prog=f"macos-notarize-{mode}.sh", description=__doc__, allow_abbrev=False)
    if is_app:
        parser.add_argument("--app", type=Path, required=True)
        parser.add_argument("--archive", type=Path, required=True)
    else:
        parser.add_argument("--file", type=Path, required=True)
        parser.add_argument("--staple", action="append", default=[])
    parser.add_argument("--keychain-profile", required=True)
    parser.add_argument("--keychain")
    submission = parser.add_mutually_exclusive_group()
    submission.add_argument("--submission-id", help="Resume an existing submission")
    submission.add_argument("--submit-only", action="store_true", help="Submit without waiting")
    parser.add_argument("--submission-id-file", type=Path)
    parser.add_argument("--timeout", default=os.environ.get("LONGHOUSE_NOTARY_WAIT_TIMEOUT") or "90m")
    if "" in argv or any(arg.startswith("--") and arg.partition("=")[1:] == ("=", "") for arg in argv):
        parser.error("Missing option value")
    args = parser.parse_args(argv)
    seconds = duration(args.timeout, is_app)
    if is_app:
        if not args.app.is_dir():
            parser.error(f"App bundle not found: {args.app}")
        target, staples = args.archive, [args.app]
    else:
        if not args.file.exists():
            parser.error(f"File not found: {args.file}")
        target, staples = args.file, args.staple

    credentials = ["--keychain-profile", args.keychain_profile]
    if args.keychain:
        credentials.extend(["--keychain", args.keychain])
    request = args.submission_id
    if not request:
        if is_app:
            archive(args.app, target)
        submit = ["xcrun", "notarytool", "submit", target, *credentials, "--no-wait", "--output-format", "json"]
        output = subprocess.check_output(submit, text=True)
        print(output.rstrip(), flush=True)
        request = json.loads(output).get("id")
        if not isinstance(request, str) or not request.strip():
            raise SystemExit("Missing submission id from notarytool submit output")

    if args.submission_id_file:
        args.submission_id_file.parent.mkdir(parents=True, exist_ok=True)
        args.submission_id_file.write_text(f"{request}\n")
    print(f"Notary submission ID: {request}", flush=True)
    if args.submit_only:
        print("Submitted without waiting for notarization.")
        return

    wait_for_acceptance(request, credentials, seconds)
    for path in staples:
        subprocess.run(["xcrun", "stapler", "staple", "-v", path], check=True)
        subprocess.run(["xcrun", "stapler", "validate", "-v", path], check=True)
    if is_app:
        archive(args.app, target)
    print(f"Notarized {'archive' if is_app else 'file'}: {target}")


if __name__ == "__main__":
    main(sys.argv[1], sys.argv[2:])
