---
name: clipsx-release
description: Prepare desktop versions, start builds from main, and sign Windows packages for automated publication. Excludes ordinary app fixes and extension publication.
---

# Desktop release operator

Read the relevant [operations](references/operations.md) section for the action.

1. **Prepare:** on a short-lived branch, run
   `node scripts/release/pipeline.mjs prepare-version <version>`. Review the
   version files and notes and merge an ordinary PR into `main`.
2. **Start:** dispatch **Build release app** on `main` with the full source SHA.
   Starting this workflow authorizes publication after automated verification.
   Dispatch only when the maintainer requests a release.
3. **Sign Windows:** use the exact [signer](../../../scripts/release/sign-windows.ps1)
   command in the preparation run summary after its kit is registered. SimplySign
   signs locally, and the helper uploads the submission. The pipeline then
   finalizes and publishes the exact artifacts automatically.
4. **Recover:** use **Re-run failed jobs** or the stage's dispatch with the
   existing build or candidate ID. App changes require a fresh pinned build.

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
