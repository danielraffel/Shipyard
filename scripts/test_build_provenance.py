"""Exercise the actual build script against clean SHA-1 and SHA-256 repos."""
import os
import shutil
from pathlib import Path
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]


@unittest.skipUnless(shutil.which('rustc'), 'rustc is not on PATH')
class BuildProvenanceTests(unittest.TestCase):
    def test_clean_object_formats_and_dirty_refusal(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            binary = root / 'build-script'
            subprocess.run(['rustc', '--edition=2024', str(ROOT / 'build.rs'),
                            '-o', str(binary)], check=True)
            for object_format in ('sha1', 'sha256'):
                with self.subTest(object_format=object_format):
                    repo = root / object_format
                    repo.mkdir()
                    env = {k: v for k, v in os.environ.items() if not k.startswith('GIT_')}
                    env['CARGO_MANIFEST_DIR'] = str(repo)
                    def git(*args):
                        return subprocess.check_output(['git', *args], cwd=repo, env=env,
                                                       stderr=subprocess.DEVNULL, text=True).strip()
                    git('init', '--object-format=' + object_format)
                    (repo / 'tracked').write_text('clean\n')
                    git('add', 'tracked')
                    git('-c', 'user.name=Test', '-c', 'user.email=test@example.com',
                        '-c', 'commit.gpgsign=false', 'commit', '-m', 'initial')
                    head = git('rev-parse', 'HEAD')
                    output = subprocess.check_output([str(binary)], cwd=repo, env=env, text=True)
                    self.assertIn('cargo:rustc-env=SHIPYARD_SOURCE_HEAD=' + head, output)
                    (repo / 'tracked').write_text('dirty\n')
                    output = subprocess.check_output([str(binary)], cwd=repo, env=env, text=True)
                    self.assertIn('cargo:rustc-env=SHIPYARD_SOURCE_HEAD=unavailable', output)


if __name__ == '__main__':
    unittest.main()
