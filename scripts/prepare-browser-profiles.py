#!/usr/bin/env python3
"""Copy the current Chrome profile into two new profiles for parallel browser runs.

Chrome must be fully quit first: copying a live profile can capture locked or
half-written SQLite/LevelDB files. This helper is intentionally dry-run unless
--execute is passed, and it registers the copies in Chrome's Local State so
they appear as normal profiles. The copies keep the original profile's login
cookies, so keep the User Data directory private.

After starting each copied profile, open the BrowserSkill extension popup,
give it a unique Browser name, and list those exact names in AutoCal's
`browser_slots` configuration.
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import subprocess
import sys
import time
from pathlib import Path

DEFAULT_USER_DATA = (
    Path.home() / "Library" / "Application Support" / "Google" / "Chrome"
)
DEFAULT_NAMES = ("AutoCal Profile 2", "AutoCal Profile 3")
# Large regenerable caches/files that are not needed for logins or extensions.
# Copying them can consume many gigabytes; excluding them keeps browser-slot
# profiles small enough for a nearly full Mac disk.
DEFAULT_EXCLUDES = (
    "Service Worker",
    "File System",
    "IndexedDB",
    "Shared Dictionary",
    "GPUCache",
    "DawnWebGPUCache",
    "DawnGraphiteCache",
    "Code Cache",
    "GrShaderCache",
    "ShaderCache",
    "GraphiteDawnCache",
    "History",
    "Favicons",
    "blob_storage",
    "Sessions",
    "Sessions_Encrypted",
    # Extension storage carries BrowserSkill's instance id/label; dropping it
    # gives each cloned profile a fresh instance id and avoids duplicate ids.
    "Local Extension Settings",
)


def chrome_running() -> bool:
    try:
        result = subprocess.run(
            ["/usr/bin/pgrep", "-f", "Google Chrome.app/Contents/MacOS/Google Chrome"],
            capture_output=True,
            text=True,
        )
    except OSError:
        return False
    return result.returncode == 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--user-data-dir",
        type=Path,
        default=DEFAULT_USER_DATA,
        help="Chrome User Data directory (default: %(default)s)",
    )
    parser.add_argument(
        "--source",
        default="Default",
        help="Existing profile directory name to copy (default: Default)",
    )
    parser.add_argument(
        "--dirs",
        nargs="+",
        default=["Profile AutoCal 2", "Profile AutoCal 3"],
        help="New profile directory names (default: two profiles)",
    )
    parser.add_argument(
        "--names",
        nargs="+",
        default=list(DEFAULT_NAMES),
        help="Human-readable Chrome profile names matching --dirs",
    )
    parser.add_argument(
        "--exclude",
        nargs="*",
        default=list(DEFAULT_EXCLUDES),
        help="Top-level profile entries to skip (default: large caches/regenerable files; pass empty to copy everything)",
    )
    parser.add_argument(
        "--execute",
        action="store_true",
        help="Actually copy profiles and update Local State (default: dry run)",
    )
    args = parser.parse_args()
    if len(args.dirs) != len(args.names):
        parser.error("--dirs and --names must have the same length")
    if len(set(args.dirs)) != len(args.dirs):
        parser.error("profile directory names must be unique")
    root: Path = args.user_data_dir.expanduser()
    source = root / args.source
    local_state_path = root / "Local State"
    if not source.is_dir() or not (source / "Preferences").is_file():
        print(f"existing Chrome profile not found: {source}", file=sys.stderr)
        return 1
    for directory in args.dirs:
        if directory in (".", "..") or "/" in directory or "\\" in directory:
            parser.error(f"invalid profile directory name: {directory}")
        if (root / directory).exists():
            print(f"refusing to overwrite existing profile: {root / directory}", file=sys.stderr)
            return 1
    if not args.execute:
        print("Dry run. Would copy:")
        for directory, name in zip(args.dirs, args.names):
            print(f"  {source} -> {root / directory}  ({name})")
        print("and register them in Local State. Re-run with --execute after quitting Chrome.")
        return 0
    if chrome_running():
        print("Chrome is still running. Quit every Chrome window and retry.", file=sys.stderr)
        return 1
    local_state = json.loads(local_state_path.read_text(encoding="utf-8"))
    cache = local_state.setdefault("profile", {}).setdefault("info_cache", {})
    source_meta = dict(cache.get(args.source, {}))
    excludes = set(args.exclude)
    for directory, name in zip(args.dirs, args.names):
        destination = root / directory
        root_resolved = root.resolve()
        def ignore(src, names):
            src_path = Path(src).resolve()
            if src_path == source.resolve():
                return {entry for entry in names if entry in excludes}
            return set()
        shutil.copytree(source, destination, symlinks=True, ignore=ignore)
        meta = dict(source_meta)
        meta["name"] = name
        meta["is_using_default_name"] = False
        meta["active_time"] = time.time()
        meta["profile_highlight_color"] = meta.get("profile_highlight_color", 0)
        cache[directory] = meta
        print(f"copied {source} -> {destination}")
    order = local_state.get("profile", {}).get("profiles_order")
    if isinstance(order, list):
        for directory in args.dirs:
            if directory not in order:
                order.append(directory)
    local_state_path.write_text(
        json.dumps(local_state, ensure_ascii=False, indent=1), encoding="utf-8"
    )
    print("Local State updated. Start each profile and give its BrowserSkill extension a unique Browser name.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
