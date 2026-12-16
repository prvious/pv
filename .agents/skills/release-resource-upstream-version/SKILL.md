---
name: release-resource-upstream-version
description: Move a PV resource track to a new upstream version and prepare its release.
---

# Update an upstream release

Follow [RELEASING.md](../../../RELEASING.md) for the requested steps.

Verify the release at the upstream source and update the affected versions,
URLs and SHA-256 values in the [recipe](../../../release/artifacts/recipes).
Include all affected platforms. Keep PHP and FrankenPHP on the same PHP patch.
Use `pv1` for a new upstream only when the revision is not shared by unchanged
tracks. Keep existing revisions for unchanged tracks.
