---
name: update-resource-checksums
description: Verify upstream source bytes and update PV recipe checksums.
---

# Verify resource checksums

Follow [RELEASING.md](../../../RELEASING.md) for the requested steps.

Verify why the source changed before editing its [recipe](../../../release/artifacts/recipes).
Compare the downloaded bytes with the upstream release and published checksum
where available. A mismatch alone is insufficient evidence. If published
inputs changed at the same version, increase the PV build revision.
