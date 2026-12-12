import test from 'node:test'
import assert from 'node:assert/strict'
import { services } from '../core/github.mjs'
import { githubFixture } from '../testing/github-fixture.mjs'
import { releaseStatus } from './status.mjs'

function statusFixture() {
  const f = githubFixture()
  const source = f.candidate.sourceRevision
  const api = services.api
  const command = services.command
  const run = (file, title, id, conclusion = 'failure') => ({
    id, display_title: title, path: `.github/workflows/${file}.yml`, head_branch: 'main',
    head_repository: { full_name: 'azure06/clipsx' },
    status: 'completed', conclusion,
  })
  const build = run('release', `Build release ${source}`, 100, 'success')
  build.head_sha = source
  const prepare = run('release-prepare', 'Prepare build 100', 200)
  const finalize = run('release-finalize', `Finalize candidate ${f.candidate.id}`, 300)
  const publish = run('release-publish', `Publish candidate ${f.candidate.id}`, 400)
  const runs = { prepare: [prepare], finalize: [], publish: [] }
  const artifacts = [{ name: 'build-ready-1', expired: false }]
  const writes = []
  const jobs = []
  services.api = (path, method, body) => {
    if (method === 'POST') return writes.push(path)
    if (path.endsWith('/actions/runs/100')) return build
    if (path.includes('/actions/runs/300/jobs?')) return { jobs }
    const phase = /release-(prepare|finalize|publish)\.yml\/runs\?/.exec(path)?.[1]
    if (phase) return { workflow_runs: runs[phase] }
    return api(path, method, body)
  }
  services.command = (program, args, options) => {
    if (program === 'git' && args[0] === 'show') return JSON.stringify({ version: f.candidate.version })
    if (program === 'gh' && args[1]?.includes('/actions/runs/100/artifacts'))
      return JSON.stringify([{ artifacts }])
    return command(program, args, options)
  }
  return { ...f, build, prepare, finalize, publish, runs, artifacts, writes, jobs }
}

test('release status reads once and retries only the failed packaging jobs for the saved build', () => {
  const f = statusFixture()
  try {
    f.runs.prepare.push({ ...f.prepare, id: 201, display_title: 'Prepare build 999' })
    releaseStatus('100')
    assert.deepEqual(f.writes, [])
    releaseStatus('100', 'retry-failed')
    assert.deepEqual(f.writes, ['repos/azure06/clipsx/actions/runs/200/rerun-failed-jobs'])
    f.artifacts[0].expired = true
    releaseStatus('100', 'retry-failed')
    assert.equal(f.writes.length, 1)
  } finally {
    f.restore()
  }
})

test('an active stage blocks retries and publication retries do not rerun finalization', () => {
  const f = statusFixture()
  try {
    f.runs.finalize.push({ ...f.finalize, status: 'in_progress' })
    releaseStatus('100', 'retry-failed')
    assert.deepEqual(f.writes, [])
    f.runs.finalize[0] = f.finalize
    releaseStatus('100', 'retry-failed')
    f.runs.publish.push(f.publish)
    releaseStatus('100', 'retry-failed')
    assert.deepEqual(f.writes, [
      'repos/azure06/clipsx/actions/runs/300/rerun-failed-jobs',
      'repos/azure06/clipsx/actions/runs/400/rerun-failed-jobs',
    ])
  } finally {
    f.restore()
  }
})

test('an already published release skips superseded failures and never retries the build', () => {
  const f = statusFixture()
  try {
    f.build.display_title = 'Build release app'
    f.build.conclusion = 'failure'
    f.runs.prepare.length = 0
    releaseStatus('100', 'retry-failed')
    Object.assign(f.release, { draft: false, tag_name: 'v0.1.2' })
    f.runs.finalize.push(f.finalize)
    f.jobs.push({ ...f.finalize, name: 'finalize' })
    releaseStatus('100', 'retry-failed')
    assert.deepEqual(f.writes, [])
    f.jobs.push({ ...f.finalize, name: 'publish / publish' })
    releaseStatus('100', 'retry-failed')
    assert.deepEqual(f.writes, ['repos/azure06/clipsx/actions/runs/300/rerun-failed-jobs'])
  } finally {
    f.restore()
  }
})
