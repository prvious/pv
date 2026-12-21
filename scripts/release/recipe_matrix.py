"""Emit one Actions job per recipe, track and target. Requires Python 3.11+."""

import json
import sys
import tomllib
from pathlib import Path

RELEASE = Path(__file__).resolve().parents[2] / "release"


def builds(resource, track, platform):
    targets = json.loads((RELEASE / "targets.json").read_text())
    native = {target["platform"]: target["runner"] for target in targets}
    # Composer is portable. Build it once, including for a full Linux acceptance run.
    portable = {"any": native["darwin-arm64"]}
    for path in sorted(RELEASE.glob("artifacts/recipes/*/*.toml")):
        name = path.parent.name
        if resource not in ("all", name):
            continue
        recipe = tomllib.loads(path.read_text())
        runners = portable if name == "composer" else native
        for target, runner in runners.items():
            if platform == "all-linux":
                if not target.startswith("linux-") and target != "any":
                    continue
            elif platform not in ("all", target):
                continue
            for version in recipe["tracks"]:
                if track in ("all", version["name"]):
                    yield dict(resource=name, track=version["name"], platform=target,
                               runner=runner)


if __name__ == "__main__":
    resource, track, platform = sys.argv[1:]
    if resource == "all" and track != "all":
        sys.exit("Select one resource before choosing a track")
    jobs = list(builds(resource, track, platform))
    if not jobs:
        sys.exit(f"No recipe for {resource} {track} on {platform}")
    print(json.dumps({"include": jobs}))
