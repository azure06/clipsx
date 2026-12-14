import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react'
import { afterEach, describe, expect, it, vi } from 'vitest'
import type { ClipPresentation, RenderModel } from '../../shared/types/v2'
import { RenderModelView } from './RenderModelView'
import { guardPreviewSelectionCopy } from '../../shared/previewSelectionCopy'
import { renderModelText } from './presentationModel'
import { invoke } from '@tauri-apps/api/core'
import { artifactFileUrl, managedAssetUrl } from '../../shared/utils/assetUrl'

vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn() }))

const presentation = (
  model: RenderModel,
  presentationKind: string = model.kind
): ClipPresentation => ({
  id: 'clip-1',
  sourceAppName: 'Editor',
  sourceAppId: null,
  capturedAt: 1,
  updatedAt: 1,
  isPinned: false,
  isFavorite: false,
  note: null,
  tags: [],
  historyPreview: {
    leading: { kind: 'host_icon', name: 'text' },
    title: 'summary',
    subtitle: null,
    badge: null,
    accessibilityLabel: 'summary',
  },
  representationCount: 1,
  primaryPresentationKind: presentationKind,
  thumbnailAssetId: null,
  hasPlainText: true,
  shareable: true,
  activeView: {
    id: 'view-1',
    rendererId: `builtin.${model.kind}`,
    label: 'View',
    sourceId: 'rep-1',
    mimeType: null,
    capabilityId: 'test.text',
    facetId: null,
    isOriginal: false,
    presentationKind,
    purpose: 'faithful',
    matchSpecificity: 0,
    placement: 'primary',
    iconSvg: null,
    iconSvgDark: null,
    iconScale: 1,
  },
  model,
})

afterEach(() => {
  cleanup()
  vi.clearAllMocks()
})

describe('RenderModelView', () => {
  it('copies a rendered Markdown table as a selection through the shared output command', () => {
    const markdown = '| Name | Status |\n| --- | --- |\n| Ada | **Ready** |'
    const { container } = render(
      <RenderModelView presentation={presentation({ kind: 'markdown', markdown })} />
    )
    const dispose = guardPreviewSelectionCopy(container, 'clip-1', vi.fn())
    const table = screen.getByRole('table')
    const range = document.createRange()
    range.selectNodeContents(table)
    const selection = document.getSelection()!
    try {
      selection.removeAllRanges()
      selection.addRange(range)
      fireEvent.copy(table)
      expect(invoke).toHaveBeenCalledWith('execute_clipboard_output', {
        request: {
          disposition: 'copy',
          source: {
            kind: 'literal_text',
            sourceClipId: 'clip-1',
            text: selection.toString(),
            html: expect.stringMatching(/<table\b.*<strong>Ready<\/strong>.*<\/table>/s) as unknown,
          },
        },
      })
    } finally {
      selection.removeAllRanges()
      dispose()
    }
  })

  it('uses the isolated renderer for explicit Mermaid fences and keeps other code blocks', () => {
    const markdown = '# Plan\n\n```mermaid\nflowchart LR\nA --> B\n```\n\n```txt\nexample\n```'
    render(<RenderModelView presentation={presentation({ kind: 'markdown', markdown })} />)

    expect(screen.getByRole('heading', { name: 'Plan' })).toBeInTheDocument()
    const frame = screen.getByTitle('Mermaid diagram')
    expect(frame).toHaveAttribute('sandbox', 'allow-scripts')
    expect(frame.getAttribute('srcdoc')).toContain('mermaid-frame.js')
    expect(frame.getAttribute('srcdoc')).not.toContain('flowchart')
    expect(screen.getByText('example')).toBeInTheDocument()
  })

  it.each([
    { kind: 'mermaid', source: 'flowchart LR\nA --> B' },
    { kind: 'markdown', markdown: '```mermaid\nflowchart LR\nA --> B\n```' },
  ] as const)('themes and controls the shared $kind frame', model => {
    const clip = presentation(model)
    const { rerender } = render(<RenderModelView presentation={clip} appliedTheme="light" />)
    const lightFrame = screen.getByTitle<HTMLIFrameElement>('Mermaid diagram')
    expect(lightFrame.getAttribute('srcdoc')).toContain('color-scheme:light')
    rerender(<RenderModelView presentation={clip} appliedTheme="dark" />)
    const frame = screen.getByTitle<HTMLIFrameElement>('Mermaid diagram')
    expect(frame.getAttribute('srcdoc')).toContain('color-scheme:dark')
    const frameWindow = frame.contentWindow!
    const send = (data: object, source = frameWindow) =>
      fireEvent(window, new MessageEvent('message', { data, source, origin: 'null' }))
    send({ type: 'mermaid-zoom', scale: 0.5, fitted: true })
    send({ type: 'mermaid-ready', width: 200, height: 120 })
    if (model.kind === 'markdown') {
      expect(frame.parentElement).toHaveClass('border')
      expect(frame.style.aspectRatio).toBe('200 / 120')
      expect(frame.style.maxHeight).toBe('120px')
      send({ type: 'mermaid-ready', width: 200, height: 800 })
      expect(frame.style.aspectRatio).toBe('200 / 800')
      expect(frame.style.maxHeight).toBe('384px')
    } else {
      expect(frame.parentElement).not.toHaveClass('border')
      expect(frame.style.aspectRatio).toBe('')
      expect(frame.style.maxHeight).toBe('')
    }
    expect(screen.getByLabelText('Zoom level')).toHaveTextContent('50%')
    expect(screen.getByRole('button', { name: 'Fit' })).toBeDisabled()
    send({ type: 'mermaid-zoom', scale: 1.5, fitted: false })
    expect(screen.getByLabelText('Zoom level')).toHaveTextContent('150%')
    send({ type: 'mermaid-zoom', scale: 4, fitted: false }, window)
    expect(screen.getByLabelText('Zoom level')).toHaveTextContent('150%')
    const postMessage = vi.spyOn(frameWindow, 'postMessage')
    fireEvent.click(screen.getByRole('button', { name: 'Fit' }))
    expect(postMessage).toHaveBeenCalledWith({ type: 'navigate', action: 'fit' }, '*')
  })

  it('keeps standalone Mermaid source available when the renderer fails', () => {
    const source = 'flowchart LR\nA --> B'
    const model = { kind: 'mermaid', source } as const
    render(<RenderModelView presentation={presentation(model)} />)
    const frame = screen.getByTitle<HTMLIFrameElement>('Mermaid diagram')
    fireEvent(
      window,
      new MessageEvent('message', {
        data: { type: 'mermaid-error' },
        source: frame.contentWindow,
        origin: 'null',
      })
    )
    expect(screen.getByText('Could not render this diagram.')).toBeInTheDocument()
    expect(renderModelText(model)).toBe(source)
    expect(screen.queryByTitle('Mermaid diagram')).not.toBeInTheDocument()
  })

  it('does not serialize an unchanged JSON preview again on parent updates', () => {
    const serialize = vi.fn(() => ({ text: 'large preview'.repeat(10_000) }))
    const value = { toJSON: serialize }
    const clip = presentation({ kind: 'tree', value }, 'json')
    const { rerender } = render(<RenderModelView presentation={clip} />)
    expect(serialize).toHaveBeenCalledTimes(1)
    rerender(<RenderModelView presentation={clip} />)
    rerender(<RenderModelView presentation={{ ...clip, isPinned: true }} />)
    expect(serialize).toHaveBeenCalledTimes(1)
    rerender(
      <RenderModelView
        presentation={presentation({ kind: 'tree', value: { updated: true } }, 'json')}
      />
    )
    expect(screen.getByText(/"updated": true/)).toBeInTheDocument()
  })

  it('updates a memoized HTML preview when the applied theme changes', () => {
    const clip = presentation({ kind: 'html', sanitizedHtml: '<p>Hello</p>' })
    const { rerender } = render(<RenderModelView presentation={clip} appliedTheme="light" />)
    expect(screen.getByTitle('HTML preview')).toHaveAttribute(
      'srcdoc',
      expect.stringContaining('color-scheme:light')
    )
    rerender(<RenderModelView presentation={clip} appliedTheme="dark" />)
    expect(screen.getByTitle('HTML preview')).toHaveAttribute(
      'srcdoc',
      expect.stringContaining('color-scheme:dark')
    )
  })

  const fixtures: Array<[RenderModel, string]> = [
    [{ kind: 'text', text: 'plain text' }, 'plain text'],
    [{ kind: 'code', language: 'rust', text: 'fn main() {}' }, 'fn main() {}'],
    [{ kind: 'markdown', markdown: '# Heading' }, 'Heading'],
    [{ kind: 'table', columns: ['Name'], rows: [['Ada']] }, 'Ada'],
    [{ kind: 'tree', value: { answer: 42 } }, 'answer:'],
    [{ kind: 'key_value', entries: [['Host', 'example.com']] }, 'example.com'],
    [{ kind: 'files', entries: [{ path: 'C:\\missing\\a.txt', name: 'a.txt' }] }, 'a.txt'],
    [
      { kind: 'document', assetId: 'document-1', mimeType: 'application/pdf' },
      'Document preview unavailable.',
    ],
    [
      {
        kind: 'semantic',
        facetId: 'core.link.url',
        text: 'https://example.com',
        payload: { host: 'example.com' },
      },
      'example.com',
    ],
    [
      {
        kind: 'unsupported',
        formatKey: 'native:x',
        mimeType: null,
        nativeType: 'x',
        byteLength: 3,
      },
      'Unsupported preview',
    ],
    [{ kind: 'error', message: 'render failed' }, 'render failed'],
  ]

  it.each(fixtures)('renders the %s model without a legacy Content adapter', (model, expected) => {
    render(<RenderModelView presentation={presentation(model)} />)
    expect(screen.getAllByText(expected, { exact: false })[0]).toBeInTheDocument()
  })

  it('offers a compact copy control for each key/value entry', () => {
    render(
      <RenderModelView
        presentation={presentation({
          kind: 'key_value',
          entries: [
            ['Encoded', 'aGVsbG8='],
            ['Decoded', 'hello'],
          ],
        })}
      />
    )

    expect(screen.getAllByTitle('Copy')).toHaveLength(2)
  })

  it('keeps table cells structured instead of flattening them to tab text', () => {
    render(
      <RenderModelView
        presentation={presentation({ kind: 'table', columns: ['A', 'B'], rows: [['one', 'two']] })}
      />
    )
    expect(screen.getByRole('table')).toBeInTheDocument()
    expect(screen.getAllByRole('cell')).toHaveLength(2)
    expect(screen.queryByText('one\ttwo')).not.toBeInTheDocument()
  })

  it('renders HTML and rich text only through sandboxed iframe documents', () => {
    const { rerender } = render(
      <RenderModelView
        presentation={presentation({ kind: 'html', sanitizedHtml: '<p>safe</p>' })}
      />
    )
    const html = screen.getByTitle('HTML preview')
    expect(html).toHaveAttribute('data-rich-preview')
    expect(html).toHaveAttribute('sandbox', 'allow-same-origin')
    expect(html.getAttribute('srcdoc')).toContain('data-clipsx-preview-theme')
    expect(html.getAttribute('srcdoc')).toContain('<p>safe</p>')
    rerender(
      <RenderModelView
        presentation={presentation({
          kind: 'rich_text',
          sanitizedHtml: '<p><strong>safe</strong></p>',
          plainText: 'safe',
        })}
      />
    )
    expect(screen.getByTitle('Rich text preview')).toHaveAttribute('sandbox', 'allow-same-origin')
    expect(screen.getByTitle('Rich text preview')).toHaveAttribute('data-rich-preview')
  })

  it('uses the shared themed scroll owner for semantic previews', () => {
    const { container } = render(
      <RenderModelView
        presentation={presentation(
          {
            kind: 'semantic',
            facetId: 'core.link.url',
            text: 'https://example.com',
            payload: { host: 'example.com' },
          },
          'url'
        )}
      />
    )
    expect(container.firstElementChild).toHaveClass('custom-scrollbar', 'overscroll-contain')
  })

  it('renders Unix seconds as the default date preview', () => {
    render(
      <RenderModelView
        presentation={presentation(
          {
            kind: 'semantic',
            facetId: 'core.time.date',
            text: '1700000000',
            payload: {
              schemaVersion: 1,
              value: '1700000000',
              interpretation: 'unix_seconds',
            },
          },
          'timestamp'
        )}
      />
    )

    expect(screen.getByText('2023-11-14T22:13:20.000Z')).toBeInTheDocument()
    expect(screen.getAllByText('1700000000')).toHaveLength(2)
  })

  it('routes every color renderer format through source-linked literal output', async () => {
    render(
      <RenderModelView
        presentation={presentation(
          {
            kind: 'semantic',
            facetId: 'core.value.color',
            text: '#ff0040',
            payload: { hex: '#ff0040' },
          },
          'color'
        )}
      />
    )

    for (const value of ['#FF0040', 'rgb(255, 0, 64)', 'hsl(345°, 100%, 50%)']) {
      fireEvent.click(screen.getByText(value))
      await waitFor(() =>
        expect(invoke).toHaveBeenCalledWith('execute_clipboard_output', {
          request: {
            disposition: 'copy',
            source: { kind: 'literal_text', text: value, sourceClipId: 'clip-1' },
          },
        })
      )
    }
  })

  it.each(['privacy_check', 'unreviewed'])(
    'explains private clips without exposing raw classification fields (%s)',
    kind => {
      const model: RenderModel = {
        kind: 'semantic',
        facetId: 'core.security.private',
        text: 'Customer contract content',
        payload: { schemaVersion: 2, kind },
      }
      const { container } = render(
        <RenderModelView presentation={presentation(model, 'private')} />
      )
      expect(screen.getByText('Private clip')).toBeVisible()
      expect(screen.getByText(/Use Original/)).toBeVisible()
      expect(container).not.toHaveTextContent('Customer contract content')
      expect(container).not.toHaveTextContent('schemaVersion')
      if (kind === 'unreviewed') expect(screen.getByText(/could not complete/)).toBeVisible()
    }
  )

  it('explains a secret without rendering or offering to reveal its value', () => {
    const secret = 'sk_test_0123456789abcdefghijklmnop'
    const secretModel: RenderModel = {
      kind: 'semantic',
      facetId: 'core.security.secret',
      text: secret,
      payload: { kind: 'stripe_key' },
    }
    const { container } = render(
      <RenderModelView presentation={presentation(secretModel, 'secret')} />
    )
    expect(screen.getByText('Secret detected')).toBeInTheDocument()
    expect(screen.getByText('Stripe key')).toBeInTheDocument()
    expect(screen.queryByRole('button')).not.toBeInTheDocument()
    expect(container).not.toHaveTextContent(secret)
  })

  it('restores URL video and domain-search actions', () => {
    render(
      <RenderModelView
        presentation={presentation(
          {
            kind: 'semantic',
            facetId: 'core.link.url',
            text: 'https://media.example.com/demo.mp4',
            payload: { host: 'media.example.com' },
          },
          'url'
        )}
      />
    )
    expect(document.querySelector('video')).toHaveAttribute(
      'src',
      'https://media.example.com/demo.mp4'
    )
    fireEvent.click(screen.getByRole('button', { name: /search media\.example\.com/i }))
    expect(invoke).toHaveBeenCalledWith('open_external_url', {
      url: 'https://www.google.com/search?q=media.example.com',
    })
  })

  it('renders the image element for image clips', () => {
    render(
      <RenderModelView
        presentation={presentation({
          kind: 'image',
          source: { kind: 'managed', assetId: 'image-1' },
          ocr: { state: 'ready', text: 'hello' },
        })}
      />
    )
    const image = screen.getByRole('img', { name: /clipboard image/i })
    expect(image).toHaveAttribute('src', managedAssetUrl('image-1'))
    fireEvent.error(image)
    expect(screen.getByText('No image source found')).toBeInTheDocument()
  })

  it('renders durable extension images from artifact storage', () => {
    render(
      <RenderModelView
        presentation={presentation({
          kind: 'image',
          source: { kind: 'artifact_file', fileId: 'file-1' },
          ocr: { state: 'disabled' },
        })}
      />
    )
    expect(screen.getByRole('img', { name: /clipboard image/i })).toHaveAttribute(
      'src',
      artifactFileUrl('file-1')
    )
  })

  it('derives text statistics only from models that actually contain text', () => {
    expect(renderModelText({ kind: 'table', columns: ['A'], rows: [['one']] })).toBeNull()
    expect(renderModelText({ kind: 'text', text: 'one' })).toBe('one')
  })
})
