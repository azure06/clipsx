import { assert, versionPattern } from '../core/contracts.mjs'
import { command, loadCandidate, releases, repoApi, workflowArtifacts } from '../core/github.mjs'
import { directory, summarize } from '../core/context.mjs'
import { isMainRun, latestRun, releaseStatusUrl, runUrl } from '../core/runs.mjs'
import { signingInstructions } from './advance.mjs'

function candidateForBuild(buildId, version, source) {
  const matching = []
  for (const release of releases()) {
    if (
      !(release.draft ? release.tag_name.startsWith(`candidate-${version}-`) : release.tag_name === `v${version}`) ||
      !release.assets.some(asset => asset.name === 'candidate.json')
    ) continue
    const { candidate } = loadCandidate(release, directory)
    if (
      candidate.branch === 'main' &&
      candidate.version === version &&
      candidate.sourceRevision === source &&
      /^\d+\.\d+\.\d+-\d+-\d+$/.test(candidate.id) &&
      String(candidate.build.origin.runId) === buildId
    ) matching.push({ candidate, release })
  }
  assert(matching.length <= 1, 'Multiple candidates use this build. Inspect their runs before retrying.')
  return matching[0] || {}
}

const running = run => Boolean(run && run.status !== 'completed')
const failed = run =>
  run?.status === 'completed' && ['failure', 'timed_out', 'cancelled'].includes(run.conclusion)

function runLabel(run) {
  if (!run) return 'Waiting'
  const state = (running(run) ? run.status : run.conclusion).replaceAll('_', ' ')
  return `[${state}](${runUrl(run.id)})`
}

export function releaseStatus(buildId, mode = 'show') {
  assert(/^\d+$/.test(buildId), 'Enter a numeric Build release app run ID')
  assert(['show', 'retry-failed'].includes(mode), 'Unknown release status action')
  const build = repoApi(`actions/runs/${buildId}`)
  assert(isMainRun(build, 'release.yml'), 'Select a Build release app run from main')
  const source = /^Build release ([a-f0-9]{40})$/.exec(build.display_title)?.[1] ??
    (build.display_title === 'Build release app' ? build.head_sha : '')
  assert(/^[a-f0-9]{40}$/.test(source), 'Release build has no exact source commit')
  const { version } = JSON.parse(command('git', ['show', `${source}:package.json`]))
  assert(versionPattern.test(version), 'Release build has no stable version')
  const { candidate, release } = candidateForBuild(buildId, version, source)
  const prepare = latestRun('release-prepare.yml', `Prepare build ${buildId}`)
  const finalize = candidate && latestRun('release-finalize.yml', `Finalize candidate ${candidate.id}`)
  const publish = candidate && latestRun('release-publish.yml', `Publish candidate ${candidate.id}`)
  const submitted = release?.assets.some(asset => asset.name === 'windows-submission.json')
  const complete = Boolean(release && !release.draft)
  const signing = submitted ? 'Uploaded' : candidate?.windowsKitArtifact ? 'Ready for SimplySign' : 'Waiting for kit'
  const active = [build, prepare, finalize, publish].some(running)
  const downstream = [finalize, publish].filter(Boolean).sort((a, b) => b.id - a.id)[0]
  const retry = active ? undefined : downstream || (!complete && !candidate?.finalizedAt ? prepare : undefined)
  const needsInventory = (build.conclusion === 'success' && !candidate) ||
    (retry === prepare && failed(retry))
  const retained = !needsInventory || workflowArtifacts(buildId).some(
    artifact => !artifact.expired && /^build-ready-\d+$/.test(artifact.name)
  )
  let retryRun = failed(retry) && (retry !== prepare || retained) ? retry : undefined
  if (retryRun && complete && retryRun === finalize) {
    const { jobs } = repoApi(`actions/runs/${finalize.id}/jobs?per_page=100`)
    // A separately published release supersedes an earlier failed finalization.
    if (!jobs.some(job => job.name.startsWith('publish / ') && failed(job))) retryRun = undefined
  }

  summarize([
    `## ClipsX ${version}`,
    `Build \`${buildId}\` · source \`${source}\`${candidate ? ` · candidate \`${candidate.id}\`` : ''}`,
    '',
    '| Stage | Status |',
    '| --- | --- |',
    `| Production build | ${runLabel(build)}${retained ? '' : ' · no retained build inventory'} |`,
    `| Prepare installers | ${runLabel(prepare)} |`,
    `| Windows signing | ${signing} |`,
    `| Verify installers and publish | ${!finalize && candidate?.finalizedAt ? 'Finalized' : runLabel(finalize)} |`,
    ...(publish ? [`| Publication retry | ${runLabel(publish)} |`] : []),
    ...(complete ? [`| Public release | [v${version}](${release.html_url}) |`] : []),
    '',
    ...(candidate?.windowsKitArtifact && !submitted ? [signingInstructions(candidate.id), ''] : []),
    retryRun
      ? `[Release status](${releaseStatusUrl}) → **Run workflow** → build \`${buildId}\` → **retry-failed**. This retries [run ${retryRun.id}](${runUrl(retryRun.id)}) using saved artifacts.`
      : active
        ? 'A release stage is active.'
        : 'No failed post-build stage is eligible for retry.',
  ].join('\n'))

  if (mode === 'retry-failed' && retryRun) {
    repoApi(`actions/runs/${retryRun.id}/rerun-failed-jobs`, 'POST')
    summarize(`Requested failed jobs only for [run ${retryRun.id}](${runUrl(retryRun.id)}).`)
  }
}
