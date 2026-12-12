import { output, summarize } from '../core/context.mjs'
import { assert } from '../core/contracts.mjs'
import { command, repoApi, source, workflowArtifacts } from '../core/github.mjs'
import { checkTrunkVersion } from '../publication/publish.mjs'

const versionAt = revision =>
  JSON.parse(command('git', ['show', `${source(revision)}:package.json`])).version

export function reusableBuild(runs, revision, currentRun, artifacts) {
  return runs.find(run =>
    String(run.id) !== currentRun &&
    run.display_title === `Build release ${revision}` &&
    ((run.status !== 'completed' && Number(run.id) < Number(currentRun)) ||
      (run.conclusion === 'success' &&
        artifacts(run.id).some(item => !item.expired && /^build-ready-\d+$/.test(item.name))))
  )
}

export function selectTrunkBuild(revision, before) {
  if (process.env.GITHUB_EVENT_NAME === 'push') {
    assert(revision === process.env.GITHUB_SHA, 'Automatic builds must use the pushed commit')
    if (versionAt(revision) === versionAt(before)) {
      summarize('The pushed commit does not change the desktop version.')
      return
    }
  }

  const { workflow_runs: runs } = repoApi('actions/workflows/release.yml/runs?branch=main&per_page=100')
  const existing = reusableBuild(runs, revision, process.env.GITHUB_RUN_ID, workflowArtifacts)
  if (existing) {
    summarize(`Reusing build ${existing.id} for ${revision}. No compilation requested.`)
    return
  }
  checkTrunkVersion(revision)
  output('sha', revision)
}
