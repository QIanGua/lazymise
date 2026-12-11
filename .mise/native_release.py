import subprocess
from pathlib import Path


ROOT = Path(__file__).resolve().parents[1]
TARGET_DIR = ROOT / "target"


def host_target():
    return subprocess.check_output(["rustc", "--print", "host-tuple"], text=True).strip()


def release_binary(target):
    return TARGET_DIR / target / "release" / "lazymise"


if __name__ == "__main__":
    subprocess.run(
        ["cargo", "build", "--release", "--locked", "--bin", "lazymise",
         "--target", host_target(), "--target-dir", TARGET_DIR],
        cwd=ROOT, check=True,
    )
