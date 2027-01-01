# Releasing PV

One plain app version covers every [release target](release/targets.json). A Linux-only
app fix gets the next patch on all four targets. A resource fix can ship on its own,
even for one CPU. Each channel has an app file and a resource file.

## Before the first beta

- Use the `pv-main` R2 bucket at `https://blob.pv.prvious.dev`. Give its own object
  read/write credentials to GitHub Actions as `PV_MAIN_ACCESS_KEY_ID` and
  `PV_MAIN_SECRET_ACCESS_KEY` alongside `CLOUDFLARE_ACCOUNT_ID`. Keep the old
  staging credentials on the scratch bucket.
- Lock `pv/`, `resources/`, `records/` and `candidates/` against replacement and
  deletion. Leave `channels/` and `install` writable and bypass caching for them.
  Verify the public host serves fresh bytes after a change.
- Configure the GitHub `stable` environment for `main`, with the owner as a
  required reviewer and self-review allowed. The workflow alone cannot set
  this rule. The same bucket credential can write both channels, so review is
  a procedural control. Sign releases before distribution beyond the owner.

## Build beta

For the first release, publish the complete resource catalog, then the app.
After that, run only the part that changed. Each publish saves the exact
manifest under its SHA-256 digest and updates beta. Stable stays in place.

### Resources

Run **Artifact Recipes** on `main`. Choose `publish` with all three selectors on
`all` for the first build. This includes Composer once, all PHP pairs and MySQL
8.0 as an opt-in track. MySQL 8.4 stays the default. The default operation
`build` is a rehearsal that leaves R2 alone.

For a later patch, verify the upstream release URL and SHA-256, update the
[recipe](release/artifacts/README.md) and publish only the affected resource,
track and platforms. Bump `pv_build_revision` before
rebuilding the same upstream version. Existing archives and records are immutable.
Publish a new track on every supported platform before choosing it as the default.
A rerun builds the original recipe. Start a fresh run to pick up a recipe change.
Publication reads the current defaults and withdrawals from `main`, so a retry
can produce a different candidate manifest.

### App

1. Change `[workspace.package].version` in `Cargo.toml` and run
   `cargo update -p pv --precise <new-version>`. Check that only workspace
   versions changed in `Cargo.lock`. Review [release settings](release/app.json).
   Keep `drop_platforms` empty unless deliberately retiring a previously
   published target. Removing it from the target list alone stops publication.
2. The app and helper share the workspace version. If the helper changed,
   including a dependency fix or a change that keeps the same protocol, set
   `helper_changed_in` in [release/app.json](release/app.json) to the new app
   version. Otherwise leave it alone. Each new target gets a fresh helper.
   Existing targets reuse the previous beta's verified bytes and original
   build version if they already include that change.

   Keep the helper protocol number unchanged so a restored app can still use it.
   Add replacement requests first. Remove old requests in a later release and
   raise `minimum_pv_version` to the first app that no longer needs them.
   Publication rejects a protocol change or a lower minimum.
3. Merge the version PR and wait for checks on the chosen commit. Push the
   matching tag, for example `git tag v0.4.0 <tested-commit>` and
   `git push origin v0.4.0`. This publishes beta. Linux starts at this same
   version. A rejected beta consumes its version, so use a new patch for the fix.

## Test and promote

If `main` has an unpublished installer template change,
[publish an app beta](#app) with that change before testing, even if you plan
to promote only resources. **Artifact Recipes** leaves the installer unchanged.

1. Run **Test published beta** from `main`. It captures the installer and
   manifests once. Before any system runs the installer, the job checks that
   it matches the script generated from the checked-out code and the captured
   app manifests. Every [supported system](DESIGN.md#platform-scope)
   tests a clean install, optional tracks, resource connectivity, trusted
   HTTPS, restart and uninstall. Where stable exists, it also checks that a
   linked PHP project still serves after `pv update --channel beta`.
2. On the first rollout, start both laptops with an empty PV home. **Back
   up anything you want to keep first.** Run `pv uninstall --prune` with the
   old PV and confirm deletion. This removes PV data, including local databases.
   Plain uninstall keeps old resources that lack publication dates. Install
   [from the new host](docs/user/README.md#install) with `--channel beta`
   and recreate the local data. Release jobs never reset the laptops.
3. After every target passes, copy the command for the part that changed
   from the test summary. It selects that exact manifest for **Promote to
   stable**. Approve the job and check the public readback. On the first
   rollout, finish promoting resources before starting the app promotion.
   Each promotion validates the resulting stable app and catalog together.
4. On each laptop run `pv update --channel stable` and `pv doctor`.

## Recovery

- Retry a failed publishing job with its original artifacts. Different bytes
  at an existing key require a new version or resource revision.
- To roll back **stable**, rerun the promotion command from an earlier
  successful beta test for the affected kind. Review the digest and approve
  the promotion. This leaves beta unchanged.
- To replace a bad **beta**, publish the next app patch or a new resource
  revision. You can also withdraw a bad resource build. Machines that already
  installed a bad release on either channel need a newer fix.
- To withdraw a resource, add its identity and reason to
  [withdrawn.toml](release/artifacts/withdrawn.toml), merge, and run **Artifact
  Recipes** with `refresh`. To restore the build, merge the removal of that
  entry and run `refresh` again. In both cases, test beta and promote the new
  catalog. If the last usable default was withdrawn, publish a replacement
  before promoting. A saved candidate offering a withdrawn build cannot be
  promoted.
