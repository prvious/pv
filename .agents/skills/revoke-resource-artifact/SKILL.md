---
name: revoke-resource-artifact
description: Withdraw or restore a published PV resource build in the release catalog.
---

# Withdraw a PV resource

Follow [Publishing resources](../../../release/artifacts/README.md#publishing-resources).
Choose `publish` in Artifact Recipes to build and publish to beta on `main`.
For a withdrawal or a change to defaults, choose `refresh` instead.

Match the exact identity against the published catalog and edit
[withdrawn.toml](../../../release/artifacts/withdrawn.toml). Include the reason
users should see. Identify any default that needs a replacement before promotion.
Never delete an archive or edit a published record.
