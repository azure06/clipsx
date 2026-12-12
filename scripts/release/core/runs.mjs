import { repository } from './contracts.mjs'
import { repoApi } from './github.mjs'

export const actionsUrl = `https://github.com/${repository}/actions`
export const releaseStatusUrl = `${actionsUrl}/workflows/release-status.yml`
export const runUrl = id => `${actionsUrl}/runs/${id}`

export function isMainRun(run, file) {
  return (
    run.path?.split('@')[0] === `.github/workflows/${file}` &&
    run.head_repository?.full_name === repository &&
    run.head_branch === 'main'
  )
}

export function latestRun(file, title) {
  const { workflow_runs: runs } = repoApi(
    `actions/workflows/${file}/runs?branch=main&per_page=100`
  )
  return runs
    .filter(run => isMainRun(run, file) && run.display_title === title)
    .sort((a, b) => b.id - a.id)[0]
}
