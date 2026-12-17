"""Exercise registration and fixture collisions without a Rust toolchain."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest


class Registration(unittest.TestCase):
    def test_consecutive_releases_and_collision(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            src = root / "release"
            (src / "klambda").mkdir(parents=True)
            (src / "tests").mkdir()
            fixture = root / "kernel/klambda/43.7/compiler.kl"
            fixture.parent.mkdir(parents=True)
            fixture.write_text("local compiler")
            pins = root / "kernel/VERSIONS"
            pins.write_text("43.7 default\n")
            profile = root / "bifrost-upgrade.json"
            previous = "43.7"
            for v in ("43.9", "44.0", "44.1"):
                profile.write_text(json.dumps({"baseline": previous}))
                (src / "VERSION").write_text(v)
                before = pins.read_bytes()
                collision = src / "klambda/compiler.kl"
                collision.write_text("upstream compiler")
                env = dict(os.environ, SHEN_KERNEL=v, BIFROST_KERNEL=str(src),
                           BIFROST_SHA256="a" * 64, SHEN_RELEASE_COMMIT="b" * 40)
                cmd = [sys.executable, str(Path(__file__).resolve().with_name("stage.py"))]
                result = subprocess.run(cmd, cwd=root, env=env, capture_output=True, timeout=10)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(b"collision", result.stderr)
                self.assertEqual(pins.read_bytes(), before)
                dest = root / "kernel/klambda" / v
                self.assertFalse(dest.exists())
                collision.unlink()
                subprocess.run(cmd, cwd=root, env=env, check=True, timeout=10)
                self.assertEqual((dest / "compiler.kl").read_bytes(), fixture.read_bytes())
                self.assertEqual(pins.read_text().splitlines()[-1], "43.7 default")
                previous = v


if __name__ == "__main__":
    unittest.main()
