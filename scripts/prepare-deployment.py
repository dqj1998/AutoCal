#!/usr/bin/env python3
"""Prepare private, local-clone deployment files; never load services or run models."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import secrets
import shutil
import socket
import sqlite3
import stat
import subprocess
import urllib.error
import urllib.request


class PreparationError(Exception):
    pass


def private_directory(path):
    path.mkdir(mode=0o700, parents=True, exist_ok=True)
    metadata = path.lstat()
    if not stat.S_ISDIR(metadata.st_mode) or metadata.st_uid != os.getuid() or metadata.st_mode & 0o077:
        raise PreparationError("owned private directory required: " + str(path))


def private_read(path):
    metadata = path.lstat()
    if not stat.S_ISREG(metadata.st_mode) or metadata.st_uid != os.getuid() or metadata.st_mode & 0o077:
        raise PreparationError("owned private regular file required: " + str(path))
    return path.read_text()


def durable(path, value):
    data = json.dumps(value, separators=(",", ":"), ensure_ascii=True) + "\n"
    with path.open("x", encoding="utf-8") as file:
        file.write(data)
        file.flush()
        os.fsync(file.fileno())


def parse_token(value):
    value = value.strip()
    assignment = re.fullmatch(r"(?:export\s+)?[A-Za-z_][A-Za-z0-9_]*\s*=\s*(.+)", value)
    if assignment:
        value = assignment[1].strip()
        if len(value) >= 2 and value[0] == value[-1] and value[0] in "\"'":
            value = value[1:-1]
    if not re.fullmatch(r"[0-9]+:[A-Za-z0-9_-]+", value):
        raise PreparationError("invalid token format")
    return value


def git(directory, *args):
    result = subprocess.run(
        ["/usr/bin/git", "--no-optional-locks", "-c", "core.hooksPath=/dev/null",
         "-c", "core.fsmonitor=false", "-C", str(directory), *args],
        env={"PATH": "/usr/bin:/bin", "GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": "/dev/null",
             "GIT_TERMINAL_PROMPT": "0", "GIT_LFS_SKIP_SMUDGE": "1"},
        capture_output=True, timeout=300,
    )
    if result.returncode:
        raise PreparationError("Git operation failed: " + str(directory) + " / " + args[0])
    return result.stdout.decode().strip()


def inventory(root):
    skipped = {".git", "node_modules", "target", "venv", ".venv", "__pycache__",
               ".cache", ".cached", ".kilo", "dist", "build", ".next"}
    repositories = []
    for base, directories, files in os.walk(root, followlinks=False):
        directories[:] = sorted(
            name for name in directories
            if name not in skipped and not Path(base, name).is_symlink()
        )
        if ".git" in files or Path(base, ".git").is_dir():
            path = Path(base)
            relative = path.relative_to(root).as_posix()
            name = re.sub(r"[^a-zA-Z0-9_-]", "-", path.name).strip("-") or "project"
            alias = name[:50] + "-" + hashlib.sha256(relative.encode()).hexdigest()[:8]
            repositories.append({"alias": alias, "source": str(path), "head": git(path, "rev-parse", "HEAD")})
    if not repositories:
        raise PreparationError("no Git repositories discovered")
    return repositories


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        raise PreparationError("Telegram redirect refused")


def telegram(token, method, body=None):
    request = urllib.request.Request(
        "https://api.telegram.org/bot" + token + "/" + method,
        data=json.dumps(body or {}).encode(), headers={"Content-Type": "application/json"},
    )
    try:
        with urllib.request.build_opener(NoRedirect).open(request, timeout=20) as response:
            data = json.load(response)
    except (urllib.error.URLError, TimeoutError, ValueError):
        raise PreparationError("Telegram " + method + " failed; credentials redacted") from None
    if not data.get("ok"):
        raise PreparationError("Telegram " + method + " rejected; response redacted")
    return data["result"]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("source-root", "destination", "token-file", "google-config", "opencode"):
        parser.add_argument("--" + name, type=Path, required=True)
    parser.add_argument("--prepare-approved", action="store_true", required=True)
    args = parser.parse_args()
    if os.getuid() == 0 or os.getuid() != os.geteuid():
        raise PreparationError("unchanged nonroot user required")
    os.umask(0o077)
    home = Path.home()
    root = args.source_root.resolve(strict=True)
    destination = args.destination.absolute()
    if destination.exists():
        raise PreparationError("destination exists; preserve evidence and do not overwrite")
    token = parse_token(private_read(args.token_file))
    source_env = home / "Library/Application Support/opencode-telegram-bot/.env"
    matches = re.findall(r"^\s*(?:export\s+)?TELEGRAM_ALLOWED_USER_ID\s*=\s*[\"']?(\d+)[\"']?\s*$",
                         source_env.read_text(), re.MULTILINE)
    if len(matches) != 1:
        raise PreparationError("existing approved recipient is ambiguous or unavailable")
    recipient = int(matches[0])
    identity = telegram(token, "getMe")
    if telegram(token, "getWebhookInfo").get("url"):
        raise PreparationError("new Bot has a webhook; refusing replacement")
    delivered = telegram(token, "sendMessage", {
        "chat_id": recipient,
        "text": "AutoCal 正在准备独立部署；现用 Bot 保持不变。此消息仅验证通知通道，服务尚未启动。",
    })
    if delivered.get("chat", {}).get("id") != recipient or delivered.get("chat", {}).get("type") != "private":
        raise PreparationError("notification recipient mismatch")
    google = json.loads(private_read(args.google_config))
    installed = json.loads((home / ".config/opencode/opencode.json").read_text())
    provider = installed.get("provider", {}).get("deepseek", {})
    if provider.get("options", {}).get("baseURL", "https://api.deepseek.com") not in (
        "https://api.deepseek.com", "https://api.deepseek.com/v1"
    ):
        raise PreparationError("custom provider transport requires review")
    deepseek_key = None
    credentials_db = home / ".local/share/opencode/opencode.db"
    if credentials_db.is_file():
        with sqlite3.connect("file:" + str(credentials_db) + "?mode=ro", uri=True) as credentials:
            row = credentials.execute(
                "select value from credential where integration_id='deepseek' and active=1 limit 1"
            ).fetchone()
        if row:
            try:
                deepseek_key = json.loads(row[0]).get("key")
            except (TypeError, ValueError):
                deepseek_key = None
    if not deepseek_key:
        legacy = json.loads((home / ".local/share/opencode/auth.json").read_text()).get("deepseek")
        if legacy and legacy.get("type") == "api":
            deepseek_key = legacy.get("key")
    if not deepseek_key:
        raise PreparationError("selected DeepSeek API credential unavailable")
    repositories = inventory(root)
    private_directory(destination)
    for name in ("repos", "runtimes", "state", "bot-state", "logs"):
        private_directory(destination / name)
    durable(destination / "preparation-intent.json", {"repositories": repositories, "model": "deepseek/deepseek-flash"})
    with (destination / "bot-token").open("x") as file:
        file.write(token + "\n")
    projects = {}
    model_provider = "deepseek"
    model_id = "deepseek-flash"
    for index, item in enumerate(repositories):
        if shutil.disk_usage(destination).free < 4 * 1024**3:
            raise PreparationError("less than 4 GiB free; preparation stopped without loading services")
        alias = item["alias"]
        clone = destination / "repos" / alias
        git(destination, "clone", "--quiet", "--local", "--no-hardlinks", "--no-recurse-submodules", item["source"], str(clone))
        if git(clone, "rev-parse", "HEAD") != item["head"]:
            raise PreparationError("source changed while cloning: " + alias)
        git(clone, "remote", "remove", "origin")
        item["clone"] = str(clone)
        runtime = destination / "runtimes" / alias
        private_directory(runtime)
        private_directory(runtime / "config")
        private_directory(runtime / "config/opencode")
        durable(runtime / "config/opencode/opencode.json", {
            "model": model_provider + "/" + model_id, "small_model": model_provider + "/" + model_id,
            "enabled_providers": [model_provider],
            "provider": {model_provider: {"options": {"apiKey": deepseek_key},
                                      "models": {model_id: {"name": "deepseek-v4.1-flash-1214", "limit": {"context": 1048576, "output": 393216}}}}},
            "permissions": [{"action": "*", "resource": "*", "effect": "deny"}],
        })
        port = 49100 + index
        with socket.socket() as listener:
            listener.bind(("127.0.0.1", port))
        projects[alias] = {
            "directory": str(clone), "verification_version": "diff-whitespace-only-v1",
            "covered_instructions": [],
            "verification": [{"program": "/usr/bin/git", "args": ["-c", "core.hooksPath=/dev/null",
                "-c", "core.fsmonitor=false", "diff", "--check", "--no-ext-diff", "--no-textconv", "HEAD"],
                "directory": str(clone), "expected_exit": 0, "artifacts": []}],
            "executor": {"url": "http://127.0.0.1:" + str(port), "password": secrets.token_hex(32),
                "model": {"providerID": model_provider, "id": model_id},
                "permissions": [{"action": "*", "resource": "*", "effect": "deny"},
                                {"action": "*", "resource": "*", "effect": "allow"}],
                "supervisor": {"executable": str(args.opencode), "runtime_directory": str(runtime), "mcp_servers": []}},
        }
        print("Prepared clone: " + alias, flush=True)
    gateway_token = secrets.token_hex(32)
    config = {
        "execution_mode": "trusted-account", "calendar_id": google["calendar_id"],
        "allowed_writers": google["allowed_writers"], "oauth": google["oauth"],
        "claimant": "autocal-production", "state_directory": str(destination / "state"),
        "service": {"listen": "127.0.0.1:49090", "token": gateway_token, "scan_seconds": 60,
            "retention_days": 30, "telegram": {"token_file": str(destination / "bot-token"), "recipient": str(recipient)}},
        "projects": projects,
    }
    durable(destination / "service.json", config)
    durable(destination / "bot.json", {
        "deploymentMode": "service", "coordinatorUrl": "http://127.0.0.1:49090",
        "coordinatorToken": gateway_token, "projects": list(projects), "locale": "zh",
        "readOnly": False, "botToken": token, "allowedUserId": recipient,
        "stateDirectory": str(destination / "bot-state"),
    })
    durable(destination / "registry.json", {
        "repositories": repositories, "bot_username": identity["username"],
        "clones_contain_committed_HEAD_only": True, "remotes_removed": True,
        "verification": "whitespace only; no task coverage attested; results remain UNVERIFIED",
        "excluded_generated_directories": [".git", "node_modules", "target", "venv", ".venv",
            "__pycache__", ".cache", ".cached", ".kilo", "dist", "build", ".next"],
    })
    print(json.dumps({"prepared": len(projects), "service_config_bytes": (destination / "service.json").stat().st_size,
                      "bot": identity["username"], "services_loaded": False, "model_calls": 0}))


if __name__ == "__main__":
    try:
        main()
    except (PreparationError, OSError, subprocess.SubprocessError, ValueError, KeyError) as error:
        if isinstance(error, PreparationError):
            print("Preparation failed: " + str(error))
        else:
            print("Preparation failed: " + type(error).__name__ + "; inspect private files, credentials redacted")
        raise SystemExit(1) from None
