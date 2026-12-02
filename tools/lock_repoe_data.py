#!/usr/bin/env python3
"""Lock the RePoE mod-group data used by poe-crafter.

The PoB snapshot does not include the game's exclusive mod groups. RePoE's
mods.json does. This fetches the pinned export, records its SHA-256, and writes
data/repoe-lock.json. Data files are cached outside the repository and are never
committed.

Usage:
    python -m tools.lock_repoe_data [--commit SHA] [--out PATH] [--cache DIR]
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import sys
import tempfile
import urllib.error
import urllib.request
from datetime import datetime, timezone

REPO = "repoe-fork/repoe-fork.github.io"
COMMIT = "ec2ce829d57ce019bf0a8eb259df1c76909f7dc9"
COMMIT_DATE = "2026-12-01T03:28:57Z"
VERSION = "3.30.0.6"
PATH = "data/mods.json"
API = f"https://api.github.com/repos/{REPO}"
USER_AGENT = "poe-crafter-data-lock/1"


def get_text(url: str) -> str:
    request = urllib.request.Request(url, headers={"User-Agent": USER_AGENT})
    with urllib.request.urlopen(request, timeout=120) as response:
        return response.read().decode("utf-8").strip()


def get_json(url: str) -> object:
    return json.loads(get_text(url))


def resolve_commit(commit: str) -> str:
    data = get_json(f"{API}/commits/{commit}")
    return data["commit"]["committer"]["date"]


def resolve_version(commit: str) -> str:
    try:
        return get_text(
            f"https://raw.githubusercontent.com/{REPO}/{commit}/exported-version.txt"
        )
    except (urllib.error.URLError, OSError):
        return VERSION


def fetch_file(commit: str, path: str, cache: str) -> bytes:
    local = os.path.join(cache, commit, *path.split("/"))
    if os.path.exists(local):
        return open(local, "rb").read()
    url = f"https://raw.githubusercontent.com/{REPO}/{commit}/{path}"
    request = urllib.request.Request(url, headers={"User-Agent": USER_AGENT})
    with urllib.request.urlopen(request, timeout=300) as response:
        blob = response.read()
    os.makedirs(os.path.dirname(local) or cache, exist_ok=True)
    with open(local, "wb") as handle:
        handle.write(blob)
    return blob


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--commit", default=COMMIT)
    parser.add_argument("--out", default=os.path.join("data", "repoe-lock.json"))
    parser.add_argument(
        "--data-dir",
        default=os.path.join("data", "repoe"),
        help="write the pinned mods.json here for `poe data build --groups`",
    )
    parser.add_argument(
        "--cache",
        default=os.path.join(tempfile.gettempdir(), "poe-crafter-repoe-cache"),
    )
    args = parser.parse_args()

    if not re.fullmatch(r"[0-9a-fA-F]{40}", args.commit):
        parser.error("--commit must be a 40-character hexadecimal commit SHA")

    try:
        commit_date = resolve_commit(args.commit)
        version = resolve_version(args.commit)
        blob = fetch_file(args.commit, PATH, args.cache)
    except (urllib.error.URLError, OSError) as exc:
        print(f"{PATH}: {exc}", file=sys.stderr)
        return 1

    lock = {
        "schema": 1,
        "source": {
            "repo": f"https://github.com/{REPO}",
            "ref": "master",
            "commit": args.commit,
            "commit_date": commit_date,
            "game_version": version,
            "raw_base": f"https://raw.githubusercontent.com/{REPO}/{args.commit}",
            "license": "Game data (c) Grinding Gear Games; RePoE extraction tooling",
        },
        "policy": {
            "pinned": True,
            "update": "manual; re-run python -m tools.lock_repoe_data against a reviewed export",
            "note": "Only the mod 'groups' field is consumed. No data files are redistributed in this repository.",
        },
        "fetched_at": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "files": [
            {
                "path": PATH,
                "size": len(blob),
                "sha256": hashlib.sha256(blob).hexdigest(),
                "purpose": "exclusive mod groups",
            }
        ],
    }

    os.makedirs(os.path.dirname(args.out), exist_ok=True)
    with open(args.out, "w", encoding="utf-8", newline="\n") as handle:
        json.dump(lock, handle, indent=2)
        handle.write("\n")

    data_target = os.path.join(args.data_dir, *PATH.split("/"))
    os.makedirs(os.path.dirname(data_target), exist_ok=True)
    with open(data_target, "wb") as handle:
        handle.write(blob)

    print(f"commit {args.commit} ({commit_date}), game {version}")
    print(f"locked {PATH}, {len(blob)} bytes")
    print(f"sha256 {lock['files'][0]['sha256']}")
    print(f"wrote {data_target}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
