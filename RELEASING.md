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
After that, run only the part that changed. Keep each publishing run’s ID and
candidate SHA-256 from its summary.

### Resources

Run **Artifact Recipes** on `main`. Choose `publish` with all three selectors on
`all` for the first build. This includes Composer once, all PHP pairs and MySQL
8.0 as an opt-in track. MySQL 8.4 stays the default. The default operation
`build` is a rehearsal that leaves R2 alone.

For a later patch, verify the upstream release URL and SHA-256, update the
[recipe](release/artifacts/README.md) and publish only the affected resource,
track and platforms. Bump `pv_build_revision` before
rebuilding the same upstream version. Existing archives and records are immutable.

### App

1. Change `[workspace.package].version` in `Cargo.toml` and run
   `cargo update -p pv --precise <new-version>`. Check that only workspace
   versions changed in `Cargo.lock`. Review [release settings](release/app.json).
2. If the helper changed, bump its package version and `PRIVILEGED_HELPER_VERSION`
   together. Update the protocol when required. An unchanged helper reuses
   the verified bytes for that target.
3. Merge the version PR and wait for checks on the chosen commit. Push the
   matching tag, for example `git tag v0.4.0 <tested-commit>` and
   `git push origin v0.4.0`. This publishes beta. Linux starts at this same
   version. A rejected beta consumes its version, so use a new patch for the fix.

## Test and promote

1. Run **Test published beta** from `main`. Match both manifest digests in the
   summary to the publishing runs. It exercises the public installer, native
   app and helper, live resource downloads, DNS, HTTPS, restart and uninstall
   on both Macs and the [Linux matrix](DESIGN.md#platform-scope). Where a
   stable baseline exists it checks that an existing PHP project still serves
   over trusted HTTPS after `pv update --channel beta`.
2. On the first rollout reinstall the two existing copies using the new
   [installer](docs/user/README.md#install) with `--channel beta`. The old
   staging feed will not redirect. Save any data you need before recreating
   local Postgres or MySQL data. Release jobs never reset the laptops.
3. Run **Promote to stable** from `main`. Choose `resources` or `app`, enter the
   tested **publishing** run ID, and approve the job. On the first rollout
   promote resources before the app. Each promotion checks the resulting
   app and catalog together. Verify the summary’s digest and public readback.
   On each laptop run `pv update --channel stable` and `pv doctor`.

## Recovery

- Retry a failed publishing job with its original artifacts. Different bytes
  at an existing key require a new version or resource revision.
- To stop offering a bad release, promote an earlier valid candidate of that
  kind. Already updated machines keep newer binaries and need a forward fix.
- To withdraw a resource, add its identity and reason to
  [withdrawn.toml](release/artifacts/withdrawn.toml), merge, and run **Artifact
  Recipes** with `refresh`. Remove the entry to restore it. Test and promote
  the new catalog. If the last usable default was withdrawn, publish a
  replacement before promoting. A saved candidate offering a withdrawn build
  cannot be promoted.
