# Extension API v3.4

ClipsX is the host. Extensions are packaged WebAssembly components and optional
sandboxed detail/dialog UI assets. The current contract is
`schemaVersion = 3`, `contractRevision = 3`, host API `3.4.0`, and
WIT package `clipsx:extension@3.2.0`. The additive API 3.3 decision capability and API 3.4 Copy as metadata do not change the WebAssembly interface. Existing `apiVersion = "^3.2"` extensions remain compatible. Decision-capable extensions must declare `apiVersion = "^3.3"`. The host rejects other contract revisions. The current local schema is 33. Supported v3 databases upgrade through forward migrations; unsupported legacy storage uses explicit recovery rather than silent conversion.

Custom detail/dialog views share the main native window. The system-wide
show/hide shortcut remains available while a custom view is open or focused;
native window control and main-webview focus are handled separately. Detail
previews offer host-owned expansion without creating a new custom-view session.
The host updates native bounds and visibility, forwards Escape to its preview
container and restores main-webview focus. Expansion requires no additional
extension permission or WIT method; packages continue to own their canvas
navigation and should respond to viewport resizing.

## Error reporting

When the user enables desktop error reports, the host attributes unexpected
extension failures to the validated package and contribution that executed.
Reports distinguish installed package version from contribution version and
include the failure stage, safe reason code, and extension/provider/host origin.
Report descriptions are reconstructed from known stages and typed failure codes;
raw error messages are never used as descriptions. The same safe failure metadata
is logged locally even when desktop error reports are disabled. Unknown reasons
retain a generic description.
Registry and developer-installed packages are covered; developer installs use
the telemetry source label `local`. Metadata is snapshotted before execution or
custom-view creation, so package changes cannot relabel an in-flight failure.

Durable job reports are emitted only on an authoritative terminal failure,
not on retries, waiting states, or cancellation. Custom-view error notifications
must pass the existing token, webview-label, and expiry checks; their arbitrary
message text is never sent to Sentry. Host-generated reports contain no clip
IDs, settings, operation inputs/outputs, or bridge tokens. Extensions do not
initialize Sentry, control reporting policy, or attach application metadata.
Repeated identical reports are rate limited without changing failure counters,
quarantine thresholds, job recovery, permissions, or the extension contract.

## One transformer path

On clip selection, ClipsX matches operations against the whole clip, preferring
the active representation and otherwise selecting a matching format deterministically.
Each setup gets an offline `assess` check: hidden, disabled with a reason, or ready.
The guest sees one matching representation and a format inventory (MIME, size,
storage kind), never every format's bytes or other history. Checks cannot use
network, models, package state or output effects. Tools and pins share decisions.

A run is one durable job. The pure `advance` export returns a next step or
completion. The host executes the step and calls `advance` with the saved
continuation and previous response. READ, MODEL_CALL and WRITE can occur in
whatever order the operation needs. Navigation and dialogs remain interactive.

Completion returns up to eight named typed outputs, 14 MiB combined, or no
output for an operation with a confirmed external write. Results belong to the
source clip and remain readable after restart or package removal. Only explicit
Save as new clip creates canonical history.

Optional completion `view-json` describes up to four tabs. Each has an ID, label,
layout (`single`, `split` or `stack`) and one or two panels referencing the exact
input or a named output:

```json
{
  "tabs": [
    {
      "id": "compare",
      "label": "Compare",
      "layout": "split",
      "panels": [{ "source": "input" }, { "source": "output", "outputId": "rewritten" }]
    }
  ]
}
```

ClipsX renders typed content and always retains an Output preview fallback.
Markdown output (`text/markdown`) uses the built-in Markdown preview. Explicit
`mermaid` fences render offline in an isolated frame, with the original source
available if a diagram fails to render.
The host owns result controls. Automatic work never copies or pastes. The job
snapshots its view, labels and controls, so they survive uninstall.

Operations inherit the package icon when they do not declare their own icon.
Specific operation icons take precedence; pinned buttons use current installed
icons rather than stale icon snapshots.

## Decision models

Capability-backed transformers may declare `providers = ["decision.text"]` separately from `generation.text`. Existing checksum-bound provider grants apply; model credentials and assignment selection remain host-owned. Offline `assess`, detection, rendering and local execution cannot call a decision model.

A durable `model-call` step can request a predicate instead of generation:

```json
{
  "decision": {
    "text": "The selected input to evaluate",
    "question": "Does this describe a software failure?"
  }
}
```

The response is `{ "probability": 0.82 }`, a finite number in [0, 1]. The host validates the response, uses the user's General decisions assignment, and applies the existing durable-step cancellation and stale-context checks. Text is limited to 64 KiB and questions to 2 KiB; empty, oversized, unsupported and malformed requests fail without truncation or chat fallback. Recognized credential inputs and secret/private source clips cannot use this general capability. A probability is model judgment, not correctness or permission to perform an external write. Extensions choose their own non-security workflow threshold and should test representative examples.

Capture privacy classification completes before automatic extensions receive input. Secret/private clips are excluded from automatic detectors, renderer selection, and capture automation. Manual operations continue to require their declared grants; decision calls recheck source restrictions before each dispatch, including sources classified private after a job starts. The privacy model assignment does not grant extensions access to a second provider.

## Manifest

```toml
schemaVersion = 3
contractRevision = 3
packageId = "example.rewriter"
version = "2.0.0"
apiVersion = "^3.2"
displayName = "Rewriter"

[permissions]
selectedInput = true
providers = ["generation.text"]

[[contributions]]
id = "rewrite"
kind = "transformer"
displayName = "Rewrite"
execution = "capability_backed"
parameterSchema = { type = "object", properties = { preset = { type = "string", enum = ["business", "casual"] } }, required = ["preset"], additionalProperties = false }
defaultView = "compare"
resultControls = ["copy", "paste", "save_as_clip", "regenerate"]

[[contributions.setups]]
id = "business"
displayName = "Business"
parameters = { preset = "business" }

[[contributions.matchers]]
mimeTypes = ["text/plain"]
```

Built-in setups are named fixed parameter fragments declared by the package.
ClipsX renders the remaining parameter fields from the bounded schema and
validates the complete value before a run. Users may also save their own named
setups locally. Saved setups store a label, parameters, and preferred view,
not generated output. Editing a setup never changes existing results.
Incompatible setups are shown as unavailable after an update; uninstall
removes saved setups, but retained results remain readable.

The manifest also supports detectors, source renderers, non-transform actions,
capture activations, package settings, and declared package state. A non-
transform action may open a declared HTTPS destination, notify, or open a
declared dialog. Transformer preset actions, action output dispositions,
`resultLifetime`, and `exposeInMenu` are not part of v3.2.

## Parameter presentation and Tools

The preview has two stable workspaces: Preview and Results. View selects a
presentation of a captured source; Inspect exposes stored formats and their
technical identity. All captured representations remain available, and switching
views never changes the ordinary original-copy policy. Results places its searchable newest-run-first picker and Copy on one row. Preview/Compare sits beside the workspace tabs: Preview shows the selected output; Compare adds the original. The options menu groups selected-output choices (output, formatted/source display, layout and Paste) separately from run actions (Run again, promotion, details and confirmed deletion). Choices appear only when applicable; extension-declared layouts remain available. Copy/Paste target the selected output.
Manual runs select their pending result only while the original navigation intent
is still current. Background jobs and late completions never select a tab or move
keyboard focus. Each run opens in its saved default view (`compare` or
`result_only`, falling back to Preview). Changing the view while reviewing a
run survives status updates and leaves the setup unchanged. Save as new clip
retains the run's outputs together using the existing promotion contract.

The contextual Transform menu uses ordinary setup availability, not special
quick-action metadata. Complete built-in and saved setups can run directly;
parameter entry or missing consent opens that exact setup in Tools. Capability-
backed execution still requires a native invocation token. Input source identity,
privacy and live permission checks remain host-owned. Hidden setups are omitted;
unavailable setups remain disabled. Explicit runs open Results only while their
navigation intent is current, and never copy automatically. Ordinary result copy
and paste continue to target the selected output. Actions are reached through
Tools or pinned shortcuts, without a separate Actions menu.

Optional API 3.4 `copyAs` metadata (`intent`, `label`, `mimeType`, `outputId`)
remains accepted for package compatibility; the Transform menu does not require or
use it. Packages declaring it must require `apiVersion = "^3.4"`. Existing setups
without it work in the Transform menu. The shared legacy registry currently
accepts only `^3.2` entries; do not publish 3.4 packages into that feed without an
API-aware rollout that preserves older-client access.

Tools opens inside the preview card and groups operations by package. A package
appears once; its operations and built-in/user setups are selected inside its
workspace. Pins refer to a specific action or setup, remain device-local, and
are removed when the package or saved setup disappears. Disabling a package
does not erase its pin preferences.

Transformers may declare `parameterUi` entries in form order. Each entry has a
`field`, `label`, optional `description`, compatible `control` (`text`,
`textarea`, `select`, `checkbox`, `number`), optional `when = { field, equals }`,
and `required` while visible. References must be declared schema properties;
conditions compare a primitive value, cannot refer to the same field or form a
conditional chain, and cannot hide a globally required property. At most 32
entries and 16 KiB of metadata are accepted; labels are limited to 80 UTF-8
bytes and help text to 256. Metadata controls presentation, never capabilities.
Undescribed fields use host controls and readable labels.

```toml
[[contributions.parameterUi]]
field = "custom_instruction"
label = "Custom instruction"
control = "textarea"
when = { field = "preset", equals = "custom" }
required = true
```

Tools and saved-setup editing use the same form. Changing a controlling field
removes inactive values; Rust independently applies the same visibility and
required rules before saving or enqueueing. A built-in setup is immutable;
saving edited values creates a user setup. Saved edits require the expected
revision. A setup with missing required values must be completed and saved
before automation can select it.

A transformer may declare `setupSelectorParameter = "preset"`. This explicitly
binds the setup selector to a declared primitive enum parameter. Every built-in
setup must supply a valid value, and together they must cover every enum choice.
The bound field cannot have a visibility condition. Other parameters remain
editable even when their values came from a setup; transformers without this
metadata keep their ordinary enum controls.

The shared configuration workspace uses themed Radix selectors for grouped
built-in and saved setups. The bound parameter remains in the complete validated
values but is omitted from the parameter form. Saved setups show their defining
choice as read-only help. Select a different built-in setup to change that
choice and save a new configuration. Switching setups replaces the draft after
confirmation when it has unsaved changes. The name field appears only when
creating a setup or saving another copy.

Condition evaluation and control selection live in dedicated form modules.
Unsupported metadata is rejected. Future bounded condition operators or controls
must extend those modules and host validation together. Remote option providers
would require an explicit host capability; a control hint never permits network
access. These capabilities are not currently implemented. Stored parameters
remain plain validated values without component names or form state.

## Capture automation

An activation targets one transformer and declares representation matchers for
`clip_created`. Users can create up to 64 device-local rules per extension,
including multiple rules for the same operation and application. Each rule selects
an exact application or All copied clips, a built-in or saved setup, and an
optional “Only run when…” question. The manifest filter and rule intersect.

Each enabled rule that applies to the capture is evaluated independently,
including All copied clips rules. Matching rules queue their own attempts even
when other rules match, skip, or fail. An unconditional rule needs no model.
Conditions use the user's General decisions model and match at a Yes probability
of at least 50%. Missing text skips a conditional attempt. Model and connection
errors produce a retryable outcome for that rule. Manual operations bypass
automation conditions.

Every accepted external capture occurrence is considered, including repeated
copies of an existing clip. Capture commits one durable attempt per applicable
rule with its resolved setup parameters, label and view. A claimed coordinator
persists its decision and schedules the transformer idempotently. Equivalent
attempts may share an outstanding or completed job. Each attempt retains its
dispatch identity, and an outstanding shared job stays eligible while any of its
matching rules is enabled. Jobs waiting for external-write review participate in
deduplication. Explicit Regenerate creates another run.

Extension settings are the canonical editor, with add, edit, duplicate, delete,
keyboard-accessible ordering, and sample testing. Tests evaluate saved enabled
rules without saving the sample or generating output. Tools' Manage automation
opens the editor with the selected setup; unsaved setup choices must be saved first.
Enabling a new or changed condition requires renewed consent. The consent names
conditional processing and explains that configured local or hosted providers
receive text. Host-owned conditions require no guest decision capability or WIT
change; extension-requested model steps still require declared provider grants.

Setup edits update referencing rules atomically for future captures. Accepted
intents and existing jobs retain snapshots. Deleting a setup disables its rules
with `setup_deleted`; incompatible declarations leave rules inactive with
`setup_unavailable`. Privacy exclusions, source deletion, package identity and live
permission checks apply before model disclosure and scheduling. Disabled rules
cannot schedule an attempt. **Clip details → Automation** shows recent rule
outcomes and linked job status. History marks failures for attention without
interrupting routine skips. Completed results stay attached and readable;
automation never copies or pastes.

Source application IDs are normalized platform-specific keys, not publisher
proof and not the paste destination. Missing identity does not stop capture
or manual use; it prevents exact-app automation. Browser-hosted sites remain
the browser application. The same offline `assess` check evaluates the selected
input and validated parameters without effects. Facet-constrained activations wait for current detection
before disclosing input.

Background observation requires a separate checksum-bound grant and enabled
device rule. Source identity, generation, HTTP, and package state require
their own declared capabilities. A background run cannot navigate, show a
dialog, notify, write the clipboard, or paste. Package changes revoke grants.
Workers do not prompt for consent.

## Execution, storage, and recovery

Discovery reads package metadata without compiling components. Guest execution
prepares only an eligible package; installation validation and guest availability
checks remain required. Preparation uses the host's shared engine, in-memory cache,
and Wasmtime's persistent cache, with a successful fallback when disk caching is
unavailable. The pinned cache component uses a [documented compression dependency
backport](../src-tauri/vendor/wasmtime-internal-cache/CLIPSX-PATCH.md); its upstream
source and license are retained, without changing the guest contract.

Discover verifies the exact catalog bytes against the detached registry signature
before replacing the local snapshot. A failed refresh leaves the last verified
catalog available and records the failed stage in local diagnostics. Artwork
loads separately from the signed catalog and revocations. Verified cached icons
are reused, and missing or invalid artwork falls back to the default icon.

Detection recovery tracks detector/representation pairs and detector versions.
Completed results, including empty facet lists, and unsupported outcomes are
terminal. Selector mismatches, oversized inputs, and guest-reported unsupported
inputs clear old facets in the same transaction. Startup batches only unfinished
pairs; explicit redetection can force all pairs. Operational failures retain their
existing retry and quarantine behavior. No package contract or execution limits
change with this recovery policy.

SQLite owns job state and deduplication. The coordinator executes one extension
transformation at a time, favors manual jobs, and periodically admits background
jobs. It revalidates source fingerprints, package checksum, live grants, enabled app rules,
state, and provider assignment before execution and completion. Cancellation
fences out late results. Interrupted jobs are recovered with bounded attempts;
provider unavailability waits and transient failures retry with bounded backoff.
Computation can repeat after a crash, but a job commits at most one output set.

Host failures preserve a safe reason separately from recovery policy. Input-size
and reported model-context limits fail without retry; missing configuration or
models wait; connection failures, provider timeouts, rate limits and server
errors use bounded retries. Guest execution deadlines are terminal. Retry
exhaustion retains the cause in `reason_code` as `retry_exhausted:<code>`.
Result tabs restore explanations from SQLite and link to generation settings or
permissions where appropriate. Action and scheduling IPC reject with structured
`{ code, recovery }` host failures, never raw provider or guest error messages.

The host resolves the independent extension-generation preset from Intelligence → Models. Ollama, OpenAI, Anthropic, Gemini, and OpenRouter are supported without mounting Recall. Hosted connections require a locally protected credential and receive the extension's generation input. Endpoints, credentials, and model configuration remain inaccessible to the extension. Generation enforces a 256 KiB prompt bound and clamps output tokens to the preset limit. Ollama streams; hosted extension adapters currently deliver completed, buffered text through the same host contract. Both paths support cancellation. Invalid, blocked, and unterminated responses cannot produce successful partial results. Reported Ollama context errors remain distinct from host size limits; ClipsX does not infer them from clip length. Output-token-limit
completion still reaches the extension as `completionReason: "length"`; it may
accept or reject that output. A rejection can explain that the preceding model
response reached its output limit. None of these errors authorize replay of a
confirmed or uncertain external write.

Outputs reuse artifact text and managed-file storage. Results Copy and Paste use
the selected output regardless of the preview mode. At write time the host
offers Markdown source as both Markdown and plain text alongside sanitized
HTML. HTML results offer sanitized HTML and visible text. The receiving app
chooses among supported formats. These extra formats are transient and leave
stored outputs intact. Binary previews use opaque host URLs. Promotion
creates a separate canonical clip with provenance in one transaction and
accepts an idempotency key. Source deletion cascades through unfinished work
and attached artifacts; completed bytes survive package removal.

A job freezes validated settings values, parameters, source, application and
package version. Editing settings changes future runs. Revocation remains live.

Before a write, the host journals its stable step ID and exact request. It saves
the response before continuing. Reliable idempotent destinations reuse the same
key on recovery. Interrupted non-idempotent delivery pauses as
`waiting_write_review`, never automatically resends, and displays partial outcomes.
Reads/model calls may repeat. Runs have a 125-second deadline, up to sixteen
steps and bounded request, response and continuation sizes.

Operations request host steps for model calls and HTTPS; direct mutating HTTPS
is rejected. Interactive actions retain the read broker. Package state writes
are validated and committed with successful jobs. The host owns provider assignment, credentials,
admission, and cancellation. Guests have no ambient history, filesystem, SQL,
clipboard, shell, or threads. Package state is device-local, schema validated,
quota bound, and committed with successful jobs. Rich settings and automation
rules remain device-local; only reviewed primitive settings are portable.

## Build and publication

Build the development-only tool with
`cargo build --manifest-path src-tauri/Cargo.toml --bin clipsx-extension-tool --features extension-tools`;
`npm run extension:pack` and `npm run extension:validate` enable that feature.
It is excluded from desktop installers. CI consumers must enable the feature
when updating their pinned host revision to this tool contract.

Keep the package's WIT copy equal to the host WIT. Use
`clipsx-extension-tool pack`, `validate`, `inspect`, and `test` on the exact
archive. `registry-entry <archive> <release-url>` exports technical catalog
metadata, including string origin lists and reviewed portable-setting
declarations. `validate-registry <index.json>` uses Discover's actual catalog
parser and rejects an empty publication catalog; signature and archive verification
remain separate registry gates. First-party packages live in
[`clipsx-extensions`](https://github.com/azure06/clipsx-extensions).
Release archives are immutable. Registry metadata must match the archive's
identity, SHA-256 digest, and permission fingerprint; a protected signer
publishes the catalog index and signature together. The desktop app installs
only releases compatible with this contract.

All copied clips rules also cover unknown application identity, subject to the
same manifest filters and background consent. Enabling automation processes future
capture occurrences, not existing history. See [Capture automation](#capture-automation)
for ordering, conditions and recovery.
