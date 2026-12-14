---
name: clipsx-release
description: Release ClipsX desktop from main using one production build, Windows signing, and automated publication. Excludes extension publication.
---

# Desktop release operator

First check Latest, the version on main and recent **Build release app** runs.
If the requested version is already in progress, continue from its original
build ID. Retry only failed jobs on that run or the affected downstream stage.
If it is already public, verify it and stop.

1. **Merge.** When required CI passes, merge the checked app revision to `main`.
   For a release, run `node scripts/release/pipeline.mjs prepare-version <version>`
   on a short-lived branch from current `main`. Merge the version-only PR after
   its targeted checks pass. Keep version prep out of an already-green app PR.
2. **Build once.** A merged version change starts production CI for its exact
   commit. Save its run ID. Dispatch a build only if the requested release has
   no active or reusable build. Never rerun all jobs to recover a failed stage.
   PR checks validate changes; the production CI
   run supplies the shipping artifacts.
3. **Sign and publish.** Packaging uses the saved build. When the registered
   Windows kit is ready, run the [signer](../../../scripts/release/sign-windows.ps1)
   command shown in Release status. Its upload starts final verification
   and publication. Verify the public tag, source SHA, and Latest status.

## Release monitoring

Open [Release status](https://github.com/azure06/clipsx/actions/workflows/release-status.yml)
on main with the original build run ID. Use `show` for an on-demand summary
and `retry-failed` for failed post-build jobs. The summary links the stage runs
and shows the local signing command when ready. GitHub starts downstream stages
as inputs arrive.

Packaging, signing and publication use the saved files. Rebuild only if the
build inputs changed or the required artifacts are missing or expired. Keep
signing keys in their existing stores. See [operations](references/operations.md)
for recovery and verification requirements.
