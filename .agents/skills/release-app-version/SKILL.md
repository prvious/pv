---
name: release-app-version
description: Prepare a PV app version or publish and verify the macOS and Linux beta and stable releases.
---

# Release a PV app version

Follow [RELEASING.md](../../../RELEASING.md) for the requested steps.

Review the workspace version, lockfile and `release/app.json`. Set
`helper_changed_in` to the new app version only when the helper changes,
including same-protocol fixes. One app tag publishes both binaries to beta
for all targets. Keep version preparation, publishing and stable approval
distinct in the requested scope.
