import { useEffect, useRef, useState } from 'react'
import { useTranslation } from 'react-i18next'
import { Button } from '../../shared/components/ui/Button'
import type { MermaidNavigation } from './mermaidViewport'
import { MAX_ZOOM, MIN_ZOOM, type Size } from './viewportGeometry'

const MAX_MARKDOWN_DIAGRAM_HEIGHT = 384

function frameDocument(theme: 'light' | 'dark') {
  const script = new URL(`${import.meta.env.BASE_URL}mermaid-frame.js`, document.baseURI).href
  // Only the bundled renderer can run. Diagram input arrives as a message.
  return `<!doctype html><html><head><meta charset="utf-8">
    <meta http-equiv="Content-Security-Policy" content="default-src 'none'; script-src ${script}; style-src 'unsafe-inline'; form-action 'none'; base-uri 'none'">
    <style>html{color-scheme:${theme}}html,body{margin:0;height:100%;overflow:hidden}main{position:relative;height:100%;overflow:clip;touch-action:none}main:focus-visible{outline:2px solid #8b5cf6;outline-offset:-2px}main>svg{position:absolute;inset:0 auto auto 0;max-width:none!important;transform-origin:0 0;user-select:none}</style>
    <script defer src="${script}"></script></head><body><main tabindex="0"></main></body></html>`
}

export function MermaidDiagram({
  source,
  theme,
  standalone = false,
}: {
  source: string
  theme: 'light' | 'dark'
  standalone?: boolean
}) {
  return (
    <MermaidFrame
      key={`${theme}:${source}`}
      source={source}
      theme={theme}
      standalone={standalone}
    />
  )
}

function MermaidFrame({
  source,
  theme,
  standalone,
}: {
  source: string
  theme: 'light' | 'dark'
  standalone: boolean
}) {
  const { t } = useTranslation()
  const frame = useRef<HTMLIFrameElement>(null)
  const sentSource = useRef(false)
  const [status, setStatus] = useState<'loading' | 'ready' | 'failed'>(
    source.length > 50_000 ? 'failed' : 'loading'
  )
  const [diagramSize, setDiagramSize] = useState<Size>()
  const [zoom, setZoom] = useState({ scale: 1, fitted: true })
  useEffect(() => {
    const onMessage = (event: MessageEvent<unknown>) => {
      if (event.source !== frame.current?.contentWindow || event.origin !== 'null') return
      const message = event.data
      if (!message || typeof message !== 'object' || !('type' in message)) return
      if (message.type === 'mermaid-ready') {
        if (!('width' in message) || !('height' in message)) return
        const { width, height } = message
        if (
          typeof width !== 'number' ||
          typeof height !== 'number' ||
          !Number.isFinite(width) ||
          !Number.isFinite(height) ||
          width <= 0 ||
          height <= 0
        ) {
          return
        }
        setDiagramSize({ width, height })
        setStatus('ready')
      }
      if (message.type === 'mermaid-error') setStatus('failed')
      if (
        message.type === 'mermaid-zoom' &&
        'scale' in message &&
        typeof message.scale === 'number' &&
        Number.isFinite(message.scale) &&
        message.scale > 0 &&
        message.scale <= MAX_ZOOM &&
        'fitted' in message &&
        typeof message.fitted === 'boolean'
      ) {
        setZoom({ scale: message.scale, fitted: message.fitted })
      }
    }
    window.addEventListener('message', onMessage)
    return () => window.removeEventListener('message', onMessage)
  }, [])
  useEffect(() => {
    if (status !== 'loading') return
    const timeout = window.setTimeout(() => setStatus('failed'), 15_000)
    return () => window.clearTimeout(timeout)
  }, [status])

  const navigate = (action: MermaidNavigation) => {
    frame.current?.contentWindow?.postMessage({ type: 'navigate', action }, '*')
  }
  const code = (
    <pre className="overflow-auto whitespace-pre-wrap p-3 text-xs">
      <code>{source}</code>
    </pre>
  )
  const label = t('preview.mermaid.diagram')
  const embeddedSize = standalone ? undefined : diagramSize
  return (
    <div
      className={`flex min-h-0 flex-col overflow-auto ${standalone ? 'h-full' : 'rounded-lg border border-slate-200/80 dark:border-white/10'}`}
    >
      {status === 'failed' ? (
        <>
          <p className="px-3 pt-3 text-xs text-slate-600 dark:text-slate-300">
            {t('preview.mermaid.failed')}
          </p>
          {code}
        </>
      ) : (
        <>
          <div className="flex shrink-0 items-center justify-end gap-1 p-1">
            <Button
              size="sm"
              variant="ghost"
              disabled={status !== 'ready' || zoom.scale <= MIN_ZOOM}
              aria-label={t('preview.navigation.zoomOut')}
              onClick={() => navigate('zoom-out')}
            >
              −
            </Button>
            <output
              aria-label={t('preview.navigation.zoom')}
              aria-live="off"
              className="min-w-12 text-center text-xs tabular-nums text-slate-600 dark:text-slate-300"
            >
              {status === 'ready' ? `${Math.round(zoom.scale * 1000) / 10}%` : '—'}
            </output>
            <Button
              size="sm"
              variant="ghost"
              disabled={status !== 'ready' || zoom.scale >= MAX_ZOOM}
              aria-label={t('preview.navigation.zoomIn')}
              onClick={() => navigate('zoom-in')}
            >
              +
            </Button>
            <Button
              size="sm"
              variant="ghost"
              disabled={status !== 'ready' || zoom.fitted}
              onClick={() => navigate('fit')}
            >
              {t('preview.navigation.fit')}
            </Button>
            <Button
              size="sm"
              variant="ghost"
              disabled={status !== 'ready' || zoom.scale === 1}
              aria-label={t('preview.navigation.actualSize')}
              onClick={() => navigate('actual-size')}
            >
              100%
            </Button>
          </div>
          <iframe
            ref={frame}
            title={label}
            sandbox="allow-scripts"
            srcDoc={frameDocument(theme)}
            className={`w-full border-0 ${standalone ? 'min-h-40 flex-1' : 'h-auto min-h-24 shrink-0'}`}
            style={
              embeddedSize
                ? {
                    aspectRatio: `${embeddedSize.width} / ${embeddedSize.height}`,
                    maxHeight: Math.min(embeddedSize.height, MAX_MARKDOWN_DIAGRAM_HEIGHT),
                  }
                : undefined
            }
            onLoad={() => {
              if (sentSource.current) return
              sentSource.current = true
              frame.current?.contentWindow?.postMessage(
                { type: 'render', source, theme, standalone },
                '*'
              )
            }}
          />
          <details className="shrink-0 px-2 text-xs">
            <summary className="cursor-pointer px-1 py-2">{t('preview.mermaid.source')}</summary>
            {code}
          </details>
        </>
      )}
    </div>
  )
}
