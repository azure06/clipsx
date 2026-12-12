---
name: clipsx-release
description: Release ClipsX desktop from main using one production build, Windows signing, and automated publication. Excludes extension publication.
---

# Desktop release operator

1. **Merge.** When required CI passes, merge the checked app revision to `main`.
   For a release, run `node scripts/release/pipeline.mjs prepare-version <version>`
   on a short-lived branch from current `main`. Merge the version-only PR after
   its targeted checks pass. Keep version prep out of an already-green app PR.
2. **Build once.** A merged version change starts production CI for its exact
   commit. Save its run ID. Dispatch a build only if the requested release has
   no active or reusable build. PR checks validate changes; the production CI
   run supplies the shipping artifacts.
3. **Sign and publish.** Packaging uses the saved build. When the registered
   Windows kit is ready, run the [signer](../../../scripts/release/sign-windows.ps1)
   command from the preparation summary. Its upload starts final verification
   and publication. Verify the public tag, source SHA, and Latest status.

## Release monitoring

Check the current stage once when starting or resuming. Delegate waits to
GitHub's downstream triggers and, when Windows signing is needed, use one
bounded local watcher for the exact build and candidate. Have it report only
signing readiness, a failure, or publication. Stop conversational polling
while that watcher runs. Share the run link and state the last verified stage.

On failure, retry the failed job or stage using the recorded build or candidate
ID. Packaging, signing, and publication use the saved files. Rebuild only if
the build inputs changed or the required artifacts are missing or expired.
Keep signing keys in their existing stores. See [operations](references/operations.md)
for the commands and verification requirements.
