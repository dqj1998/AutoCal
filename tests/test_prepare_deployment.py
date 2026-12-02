import importlib.util
from pathlib import Path
import tempfile
import unittest

SPEC = importlib.util.spec_from_file_location(
    "prepare_deployment", Path(__file__).parents[1] / "scripts/prepare-deployment.py"
)
deployment = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(deployment)


class PreparationTests(unittest.TestCase):
    def test_token_accepts_single_assignment_but_rejects_ambiguous_content(self):
        token = "12345:synthetic_token_only"
        for value in (token, "BOT_TOKEN=" + token, 'export BOT_TOKEN="' + token + '"'):
            self.assertEqual(deployment.parse_token(value), token)
        for value in ("BOT_TOKEN=" + token + "\nOTHER=1", token + " trailing", "not-a-token"):
            with self.assertRaises(deployment.PreparationError):
                deployment.parse_token(value)

    def test_registry_distinguishes_duplicate_names_and_excludes_generated_clones(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            for name in ("first/repo", "second/repo", "target/generated", ".cached/library"):
                directory = root / name
                directory.mkdir(parents=True)
                deployment.git(directory, "init", "--quiet")
                deployment.git(directory, "-c", "user.name=Fixture", "-c",
                               "user.email=fixture@example.invalid", "commit",
                               "--allow-empty", "--quiet", "-m", "baseline")
            (root / "alias").symlink_to(root / "first/repo", target_is_directory=True)
            items = deployment.inventory(root)
            self.assertEqual(len(items), 2)
            self.assertNotEqual(items[0]["alias"], items[1]["alias"])
            self.assertEqual(items, deployment.inventory(root))


if __name__ == "__main__":
    unittest.main()
