import { fresh } from '../core/candidate.mjs'
import { summarize } from '../core/context.mjs'
import { assert, repository } from '../core/contracts.mjs'
import { repoApi } from '../core/github.mjs'
import { finalizationReady } from './controls.mjs'
import { phaseRuns } from './operator.mjs'

export function advanceTrunk(id) {
  const { candidate, release } = fresh(id, true)
  if (!release.draft || candidate.branch !== 'main') return
  if (!candidate.finalizedAt && !finalizationReady(candidate, release)) {
    const thumbprint = process.env.WINDOWS_SIGNING_CERT_THUMBPRINT
    if (candidate.windowsKitArtifact && !release.assets.some(item => item.name === 'windows-submission.json')) {
      assert(/^[a-f0-9]{40}$/i.test(thumbprint || ''), 'Configure WINDOWS_SIGNING_CERT_THUMBPRINT')
      summarize(`## Sign Windows for ${id}

Connect SimplySign and run from the repository:

\`\`\`powershell
./scripts/release/sign-windows.ps1 -CandidateId ${id} -CertificateThumbprint ${thumbprint} -WorkingDirectory (Join-Path $env:TEMP ('clipsx-sign-' + [guid]::NewGuid().ToString('N')))
\`\`\`

Finalization and publication start automatically when all submissions are ready.`)
    }
    return
  }
  const workflow = 'release-finalize.yml'
  const existing = phaseRuns(workflow, `Finalize candidate ${id}`)[0]
  if (existing && (existing.status !== 'completed' || existing.conclusion === 'success')) return
  if (existing) {
    summarize(`[Retry failed jobs for candidate ${id}](https://github.com/${repository}/actions/runs/${existing.id}).`)
    return
  }
  repoApi(`actions/workflows/${workflow}/dispatches`, 'POST', {
    ref: 'main',
    inputs: { candidate_id: id },
  })
}
