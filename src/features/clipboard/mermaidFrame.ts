import mermaid from 'mermaid'
import { attachMermaidViewport } from './mermaidViewport'

const viewport = document.querySelector<HTMLElement>('main')!
let navigate: ReturnType<typeof attachMermaidViewport> | undefined

async function render(source: string, theme: 'light' | 'dark', standalone: boolean) {
  try {
    if (source.length > 50_000) throw new Error('Diagram exceeds the text limit')
    mermaid.initialize({
      startOnLoad: false,
      securityLevel: 'strict',
      htmlLabels: false,
      suppressErrorRendering: true,
      maxTextSize: 50_000,
      maxEdges: 500,
      theme: theme === 'dark' ? 'dark' : 'default',
      secure: [
        'secure',
        'securityLevel',
        'startOnLoad',
        'htmlLabels',
        'maxTextSize',
        'maxEdges',
        'suppressErrorRendering',
        'theme',
        'themeCSS',
      ],
    })
    const { svg: markup } = await mermaid.render('diagram', source)
    const template = document.createElement('template')
    template.innerHTML = markup
    const svg = template.content.querySelector('svg')
    if (!svg) throw new Error('Expected diagram SVG')
    for (const link of svg.querySelectorAll('a')) {
      link.removeAttribute('href')
      link.removeAttributeNS('http://www.w3.org/1999/xlink', 'href')
    }
    const { width, height } = svg.viewBox.baseVal
    if (!Number.isFinite(width) || !Number.isFinite(height) || width <= 0 || height <= 0) {
      throw new Error('Expected diagram dimensions')
    }
    viewport.replaceChildren(svg)
    navigate = attachMermaidViewport(
      viewport,
      svg,
      { width, height },
      standalone,
      (scale, fitted) => {
        window.parent.postMessage({ type: 'mermaid-zoom', scale, fitted }, '*')
      }
    )
    window.parent.postMessage({ type: 'mermaid-ready', width, height }, '*')
  } catch {
    window.parent.postMessage({ type: 'mermaid-error' }, '*')
  }
}

let renderingStarted = false
window.addEventListener('message', (event: MessageEvent<unknown>) => {
  if (event.source !== window.parent) return
  const message = event.data
  if (!message || typeof message !== 'object' || !('type' in message)) return
  if (message.type === 'navigate' && 'action' in message) {
    navigate?.(message.action)
  } else if (
    message.type === 'render' &&
    !renderingStarted &&
    'source' in message &&
    typeof message.source === 'string'
  ) {
    renderingStarted = true
    void render(
      message.source,
      'theme' in message && message.theme === 'dark' ? 'dark' : 'light',
      'standalone' in message && message.standalone === true
    )
  }
})
