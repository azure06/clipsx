import { join } from 'node:path'
import { directory, output, summarize } from '../core/context.mjs'
import { assert } from '../core/contracts.mjs'
import { matchesPublicEnvironment } from '../core/environment.mjs'
import { command, repoApi, source } from '../core/github.mjs'
import { releaseStatusUrl, runUrl } from '../core/runs.mjs'
import { checkTrunkVersion } from '../publication/publish.mjs'
import { findRetainedBuild } from './builds.mjs'

const versionAt = revision =>
  JSON.parse(command('git', ['show', `${source(revision)}:package.json`])).version

export function reusableBuildId(runs, revision, currentRun, attempt, lookup = findRetainedBuild) {
  const retained = id => {
    const saved = lookup(id, join(directory, 'saved'))
    return saved?.sourceRevision === revision && matchesPublicEnvironment(saved)
  }
  // Re-running all jobs keeps the run ID. Only a successful prior attempt can qualify.
  if (Number(attempt) > 1 && retained(currentRun)) return currentRun
  for (const run of runs) {
    if (String(run.id) === String(currentRun) || run.display_title !== `Build release ${revision}`)
      continue
    if (run.status !== 'completed') {
      if (Number(run.id) < Number(currentRun)) return run.id
    } else if (retained(run.id)) return run.id
  }
}

export function selectTrunkBuild(revision, before) {
  if (process.env.GITHUB_EVENT_NAME === 'push') {
    assert(revision === process.env.GITHUB_SHA, 'Automatic builds must use the pushed commit')
    if (versionAt(revision) === versionAt(before)) {
      summarize('The pushed commit does not change the desktop version.')
      return
    }
  }

  const { workflow_runs: runs } = repoApi(
    'actions/workflows/release.yml/runs?branch=main&per_page=100'
  )
  const existing = reusableBuildId(
    runs,
    revision,
    process.env.GITHUB_RUN_ID,
    process.env.GITHUB_RUN_ATTEMPT
  )
  if (existing) {
    summarize(
      `Reusing [build ${existing}](${runUrl(existing)}) for ${revision}. No compilation requested. Use [Release status](${releaseStatusUrl}) with build ID \`${existing}\` for signing and retries.`
    )
    return
  }
  checkTrunkVersion(revision)
  output('sha', revision)
}
