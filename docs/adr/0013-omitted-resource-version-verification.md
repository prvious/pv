# ADR 0013: Omitted Resource Version Verification

## Status

Accepted

## Context

Project config Managed Resource blocks can omit `version`. PV needed focused
verification that omitted versions use the same contract as explicit `latest`:
they resolve to the artifact manifest default concrete track before desired
state is written, and existing Projects keep their stored concrete track when a
manifest default changes later.

Related reviewed PRs:

- Test/docs coverage: https://github.com/prvious/pv/pull/247
- Repair coverage: https://github.com/prvious/pv/pull/248

## Decision

PV treats an omitted Project config Managed Resource `version` as the `latest`
selector. `latest` resolves to the Managed Resource manifest `default_track`.
Reconciliation persists only the resolved concrete track. Project config is not
rewritten, and existing Project state does not float when manifest defaults
change.

The responsibility split remains:

- `config` parses omitted resource versions as `ResourceConfig.track: None`.
- `daemon` resolves omitted and explicit `latest` selectors before state writes.
- `resources` owns manifest default-track selection.
- `state` rejects reserved alias tracks such as `latest`.
