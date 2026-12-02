"""One-shot Google calendar setup using an explicitly supplied AgentCal OAuth client."""
from __future__ import annotations

import argparse
from datetime import datetime, timezone
import json
import os
from pathlib import Path
import secrets
import stat
import subprocess
import sys
import tomllib
from urllib.parse import parse_qs, urlencode, urlsplit, urlunsplit
from zoneinfo import ZoneInfo

SCOPES = (
    "https://www.googleapis.com/auth/calendar.app.created",
    "https://www.googleapis.com/auth/calendar.acls.readonly",
    "openid",
    "email",
)

class SetupError(RuntimeError):
    """A local diagnostic that contains no provider response or credential."""


def private_directory(path: Path) -> None:
    if not path.is_absolute():
        raise ValueError("absolute private directory required")
    path.mkdir(mode=0o700, parents=True, exist_ok=True)
    info = path.lstat()
    if not stat.S_ISDIR(info.st_mode) or info.st_uid != os.getuid() or info.st_mode & 0o077:
        raise ValueError("setup directory must be owned, private and not a symlink")
    if path.resolve() != path:
        raise ValueError("setup directory must use its canonical path")


def save_new(path: Path, value: dict) -> None:
    with path.open("x", encoding="utf-8") as file:
        os.chmod(path, 0o600)
        json.dump(value, file, ensure_ascii=False, indent=2)
        file.write("\n")
        file.flush()
        os.fsync(file.fileno())
    fd = os.open(path.parent, os.O_RDONLY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def safe_json(response, operation: str) -> dict:
    if not response.is_success:
        raise SetupError(f"{operation}: HTTP {response.status_code}; response withheld")
    if len(response.content) > 1024 * 1024:
        raise SetupError(f"{operation}: response too large")
    data = response.json()
    if not isinstance(data, dict):
        raise SetupError(f"{operation}: invalid response")
    return data


def create_calendar(http, token: str, directory: Path, name: str, zone: str,
                    expected_email: str) -> dict:
    headers = {"Authorization": f"Bearer {token}"}
    identity = safe_json(
        http.get("https://openidconnect.googleapis.com/v1/userinfo", headers=headers),
        "account verification",
    )
    if identity.get("email") != expected_email or identity.get("email_verified") is not True:
        raise SetupError("authorized Google account does not match the approved owner")
    intent = {
        "summary": name, "timeZone": zone,
        "description": "Dedicated long-term AutoCal task calendar.",
    }
    save_new(directory / "calendar-create-intent.json", {
        "requested_at": datetime.now(timezone.utc).isoformat(),
        "request": intent, "delivery": "unknown-until-receipt",
    })
    created = safe_json(http.post(
        "https://www.googleapis.com/calendar/v3/calendars",
        headers=headers, json=intent,
    ), "calendar creation (never automatically retry)")
    calendar_id = created.get("id")
    if not isinstance(calendar_id, str) or not calendar_id:
        raise SetupError("creation response has no calendar ID; inspect before retrying")
    # Preserve the ID before any later verification can fail.
    save_new(directory / "calendar-created.json", {
        "calendar_id": calendar_id, "summary": created.get("summary"),
        "time_zone": created.get("timeZone"),
        "created_at": datetime.now(timezone.utc).isoformat(),
    })
    return verify_calendar(http, token, directory, calendar_id, name, zone, expected_email)


def verify_calendar(http, token: str, directory: Path, calendar_id: str,
                    name: str, zone: str, expected_email: str) -> dict:
    headers = {"Authorization": f"Bearer {token}"}
    from urllib.parse import quote
    resource = "https://www.googleapis.com/calendar/v3/calendars/" + quote(calendar_id, safe="")
    verified = safe_json(http.get(resource, headers=headers), "calendar readback")
    if (verified.get("id"), verified.get("summary"), verified.get("timeZone")) != (
        calendar_id, name, zone,
    ):
        raise SetupError("created calendar readback mismatch; calendar retained")
    acl = safe_json(http.get(resource + "/acl", headers=headers), "calendar sharing readback")
    rules = acl.get("items")
    if acl.get("nextPageToken") or not isinstance(rules, list) or not rules:
        raise SetupError("new calendar sharing could not be fully verified")
    if not all(
        rule.get("role") == "owner"
        and rule.get("scope", {}).get("type") == "user"
        and rule["scope"].get("value") in (expected_email, calendar_id)
        for rule in rules
    ) or not any(rule["scope"].get("value") == expected_email for rule in rules):
        raise SetupError("new calendar has unexpected sharing; not changing ACL")
    result = {
        "status": "CREATED_AND_VERIFIED",
        "calendar_id": calendar_id, "summary": name, "time_zone": zone,
        "owner_verified": True, "private_acl_verified": True,
        "events_created": 0, "existing_calendars_modified": False,
    }
    save_new(directory / "calendar-verified.json", result)
    return result


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--agentcal-source", type=Path, required=True)
    parser.add_argument("--agentcal-config", type=Path, required=True)
    parser.add_argument("--private-directory", type=Path, required=True)
    parser.add_argument("--owner-email", required=True)
    parser.add_argument("--name", default="AutoCal")
    parser.add_argument("--timezone", default="Asia/Tokyo")
    parser.add_argument("--open-browser", action="store_true")
    parser.add_argument("--verify-existing", action="store_true")
    args = parser.parse_args()
    os.umask(0o077)
    if os.getuid() == 0 or os.getuid() != os.geteuid():
        raise SetupError("unprivileged unchanged identity required")
    ZoneInfo(args.timezone)
    private_directory(args.private_directory)
    if args.verify_existing:
        import httpx
        created = json.loads((args.private_directory / "calendar-created.json").read_text())
        token = json.loads((args.private_directory / "oauth-token.json").read_text())
        with httpx.Client(timeout=30, follow_redirects=False, trust_env=False) as http:
            result = verify_calendar(
                http, token["access_token"], args.private_directory,
                created["calendar_id"], args.name, args.timezone, args.owner_email,
            )
        print(json.dumps(result, ensure_ascii=False))
        return
    if (args.private_directory / "calendar-create-intent.json").exists():
        raise SetupError("creation was already attempted; inspect receipts, do not resubmit")
    save_new(args.private_directory / "bootstrap-started.json", {
        "started_at": datetime.now(timezone.utc).isoformat(),
        "name": args.name, "time_zone": args.timezone,
    })
    sys.path.insert(0, str(args.agentcal_source / "src"))
    from agentcal.auth import CallbackServer, OAuthClient, OAuthConfig, authorize_url, pkce_pair
    import httpx

    auth = tomllib.loads(args.agentcal_config.read_text())["auth"]
    callback = urlsplit(auth["redirect_uri"])
    if callback.scheme != "http" or callback.hostname != "127.0.0.1" or callback.query or callback.fragment:
        raise SetupError("existing OAuth callback must be literal loopback HTTP")
    cfg = OAuthConfig(
        client_id=auth["client_id"], client_secret=auth.get("client_secret", ""),
        redirect_uri=auth["redirect_uri"], scopes=SCOPES,
    )
    with httpx.Client(timeout=30, follow_redirects=False, trust_env=False) as http:
        with CallbackServer(cfg.redirect_uri) as callback_server:
            verifier, challenge = pkce_pair()
            state = secrets.token_urlsafe(32)
            # Set before opening the browser to avoid a fast callback race.
            callback_server._server.expected_state = state
            url = urlsplit(authorize_url(cfg, state, challenge))
            query = parse_qs(url.query)
            query["include_granted_scopes"] = ["false"]
            query["login_hint"] = [args.owner_email]
            authorization_url = urlunsplit(url._replace(query=urlencode(query, doseq=True)))
            if args.open_browser:
                subprocess.run(["/usr/bin/open", authorization_url], check=True,
                               capture_output=True, timeout=10)
            else:
                print(authorization_url, flush=True)
            print("WAITING_FOR_GOOGLE_CONSENT (10 minutes); no calendar created yet", flush=True)
            code = callback_server.wait_for_code(state, timeout_s=600)
        token = OAuthClient(http, cfg).exchange(code, verifier)
        required = set(SCOPES[:2])
        granted = set(token.scope.split())
        if not required.issubset(granted) or token.token_type.lower() != "bearer":
            raise SetupError("Google did not grant the required calendar permissions")
        save_new(args.private_directory / "oauth-token.json", json.loads(token.to_json()))
        save_new(args.private_directory / "oauth-client.json", {"installed": {
            "client_id": cfg.client_id, "client_secret": cfg.client_secret,
            "auth_uri": cfg.auth_uri, "token_uri": cfg.token_uri,
            "redirect_uris": [cfg.redirect_uri],
        }})
        print("Google authorization complete; account verification precedes calendar creation", flush=True)
        result = create_calendar(http, token.access_token, args.private_directory,
                                 args.name, args.timezone, args.owner_email)
        print(json.dumps(result, ensure_ascii=False), flush=True)


if __name__ == "__main__":
    try:
        main()
    except SetupError as error:
        print(f"Calendar setup stopped: {error}. Private receipts retained; no retry.",
              file=sys.stderr)
        sys.exit(1)
    except (Exception, KeyboardInterrupt) as error:
        # OAuth transport exceptions may contain credentials or server response bodies.
        print(f"Calendar setup stopped ({type(error).__name__}); no automatic retry. "
              "Private receipts retained; exception details withheld.", file=sys.stderr)
        sys.exit(1)
