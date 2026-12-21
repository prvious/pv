---
name: release-resource-artifacts
description: Build, revise, test or publish PV Managed Resources from their recipes.
---

# Release PV resources

Follow [Publishing resources](../../../release/artifacts/README.md#publishing-resources).
Choose `publish` in Artifact Recipes to build and publish to beta on `main`.
For a withdrawal or a change to defaults, choose `refresh` instead.

Choose the resource, track and platform from the [recipes](../../../release/artifacts/recipes).
Use `build` for a rehearsal. For a packaging change to an existing upstream
version, increase `pv_build_revision` before publishing the affected targets.
