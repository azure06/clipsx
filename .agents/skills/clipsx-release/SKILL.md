---
name: clipsx-release
description: Prepare desktop versions, start builds from main, and sign Windows packages for automated publication. Excludes ordinary app fixes and extension publication.
---

# Desktop release operator

Read the relevant [operations](references/operations.md) section for the action.

1. **Merge app changes:** once required PR checks pass, merge the approved
   change into `main`. Keep release preparation out of an already-green app PR.
   When auto-merge is unavailable, watch the required checks and merge the
   checked head as soon as the branch policy allows it.
2. **Prepare the release:** from current `main`, run
   `node scripts/release/pipeline.mjs prepare-version <version>` on a short-lived
   branch. Open a version-only PR with the generated metadata and reviewed notes.
   Once its targeted checks pass, merge it. The merge authorizes the release
   and starts one production CI build on `main`.
3. **Reuse the build:** identify the run for the exact merged SHA. The pipeline
   packages its saved frontend and native executables without recompiling.
   Dispatch **Build release app** only when the automatic build is missing and
   the maintainer requested a release. Use **Prepare release candidate** with the
   saved build run ID when packaging needs recovery.
4. **Sign Windows:** use the exact [signer](../../../scripts/release/sign-windows.ps1)
   command in the preparation run summary after its kit is registered. SimplySign
   signs locally, and the helper uploads the submission. The pipeline then
   finalizes and publishes the exact artifacts automatically.
5. **Recover:** retry the specific failed job when the rest of the build passed.
   Use the stage's dispatch with the existing build or candidate ID for later
   failures. App changes require a fresh pinned build.

## Recovery rules

- Reuse the selected build/candidate; retry only the failed or missing stage.
  Never rebuild the app to retry packaging, signing, upload or publication.
- Use the pipeline's identity, hash and signature checks. Do not duplicate them
  with manual file-by-file inspection after a successful verified stage.
- App/build-input or public configuration changes need a new build. Finalized
  assets and notes are immutable; never mix candidates or overwrite publications.
- For tooling fixes, preserve app inputs, updater keys and unrelated work. Run
  affected tooling checks and merge trusted tooling before using it on `main`.
  Use fixtures; do not create a production release just to test infrastructure.

Commands, credentials, recovery details and test requirements live in the
[operations reference](references/operations.md). Keys stay in their designated
signing/CI stores; private updater fixtures must never enter production artifacts.
