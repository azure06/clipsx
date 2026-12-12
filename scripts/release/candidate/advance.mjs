import { finalizationReady, fresh } from '../core/candidate.mjs'
import { summarize } from '../core/context.mjs'
import { assert } from '../core/contracts.mjs'
import { repoApi } from '../core/github.mjs'
import { latestRun, releaseStatusUrl } from '../core/runs.mjs'

export function signingInstructions(id) {
  const thumbprint = process.env.WINDOWS_SIGNING_CERT_THUMBPRINT
  assert(/^[a-f0-9]{40}$/i.test(thumbprint || ''), 'Configure WINDOWS_SIGNING_CERT_THUMBPRINT')
  return `## Sign Windows

Connect SimplySign and run from the repository:

\`\`\`powershell
./scripts/release/sign-windows.ps1 -CandidateId ${id} -CertificateThumbprint ${thumbprint} -WorkingDirectory (Join-Path $env:TEMP ('clipsx-sign-' + [guid]::NewGuid().ToString('N')))
\`\`\`

Finalization and publication start automatically when all submissions are ready.`
}

export function advanceTrunk(id) {
  const { candidate, release } = fresh(id, true)
  if (!release.draft || candidate.branch !== 'main') return
  if (!candidate.finalizedAt && !finalizationReady(candidate, release)) {
    if (candidate.windowsKitArtifact && !release.assets.some(item => item.name === 'windows-submission.json')) {
      summarize(signingInstructions(id))
    }
    return
  }
  const workflow = 'release-finalize.yml'
  const existing = latestRun(workflow, `Finalize candidate ${id}`)
  if (existing && (existing.status !== 'completed' || existing.conclusion === 'success')) return
  if (existing) {
    summarize(`[Release status and retry](${releaseStatusUrl}) for build ${candidate.build.origin.runId}.`)
    return
  }
  repoApi(`actions/workflows/${workflow}/dispatches`, 'POST', {
    ref: 'main',
    inputs: { candidate_id: id },
  })
}
