import importlib.util
import json
from pathlib import Path
import tempfile
import unittest

SPEC = importlib.util.spec_from_file_location(
    "bootstrap", Path(__file__).parents[1] / "scripts/google-calendar-bootstrap.py"
)
bootstrap = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(bootstrap)


class Response:
    is_success = True
    content = b"{}"

    def __init__(self, value):
        self.value = value

    def json(self):
        return self.value


class Transport:
    def __init__(self, *, owner="owner@example.com", lost=False, acl_failure=False):
        self.owner = owner
        self.lost = lost
        self.acl_failure = acl_failure
        self.creates = 0

    def get(self, url, **kwargs):
        if url.endswith("/userinfo"):
            return Response({"email": self.owner, "email_verified": True})
        if url.endswith("/acl"):
            if self.acl_failure:
                raise TimeoutError("synthetic readback timeout")
            return Response({"items": [{
                "role": "owner", "scope": {"type": "user", "value": "synthetic-id"},
            }, {
                "role": "owner", "scope": {"type": "user", "value": self.owner},
            }]})
        return Response({"id": "synthetic-id", "summary": "AutoCal", "timeZone": "Asia/Tokyo"})

    def post(self, url, **kwargs):
        self.creates += 1
        if self.lost:
            raise TimeoutError("synthetic delivered-but-lost response")
        return Response({"id": "synthetic-id", "summary": "AutoCal", "timeZone": "Asia/Tokyo"})


class BootstrapTest(unittest.TestCase):
    def run_create(self, http, root):
        return bootstrap.create_calendar(
            http, "synthetic-token", Path(root), "AutoCal", "Asia/Tokyo", "owner@example.com"
        )

    def test_wrong_owner_never_creates(self):
        with tempfile.TemporaryDirectory() as root:
            http = Transport(owner="wrong@example.com")
            with self.assertRaisesRegex(RuntimeError, "approved owner"):
                self.run_create(http, root)
            self.assertEqual(http.creates, 0)
            self.assertFalse((Path(root) / "calendar-create-intent.json").exists())

    def test_lost_creation_cannot_be_submitted_again(self):
        with tempfile.TemporaryDirectory() as root:
            http = Transport(lost=True)
            with self.assertRaises(TimeoutError):
                self.run_create(http, root)
            with self.assertRaises(FileExistsError):
                self.run_create(http, root)
            self.assertEqual(http.creates, 1)

    def test_created_id_survives_failed_acl_and_verified_calendar_is_persistent(self):
        for fail in [False, True]:
            with self.subTest(fail=fail), tempfile.TemporaryDirectory() as root:
                http = Transport(acl_failure=fail)
                if fail:
                    with self.assertRaises(TimeoutError):
                        self.run_create(http, root)
                else:
                    result = self.run_create(http, root)
                    self.assertTrue(result["private_acl_verified"])
                    self.assertEqual(result["events_created"], 0)
                receipt = json.loads((Path(root) / "calendar-created.json").read_text())
                self.assertEqual(receipt["calendar_id"], "synthetic-id")
                self.assertEqual(http.creates, 1)
                self.assertNotIn("synthetic-token", json.dumps(receipt))

    def test_self_owner_does_not_replace_verified_human_owner(self):
        with tempfile.TemporaryDirectory() as root:
            http = Transport(owner="synthetic-id")
            with self.assertRaisesRegex(RuntimeError, "unexpected sharing"):
                bootstrap.verify_calendar(
                    http, "synthetic-token", Path(root), "synthetic-id",
                    "AutoCal", "Asia/Tokyo", "owner@example.com",
                )
            self.assertEqual(http.creates, 0)


if __name__ == "__main__":
    unittest.main()
