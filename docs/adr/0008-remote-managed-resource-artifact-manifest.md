# Use a remote manifest for Managed Resource artifacts

PV will discover Managed Resource artifacts from a PV-owned remote manifest instead of hardcoding versions in the app binary or scraping GitHub release asset names at runtime. The manifest records resource versions, resource-specific update tracks, platforms, URLs, checksums, sizes, publication timestamps, defaults, schema version, and the minimum PV version for each artifact so artifact availability and update policy can change independently from PV application releases while compatibility failures remain explicit.
