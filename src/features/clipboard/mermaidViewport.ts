import { attachTrackpadGestures } from './trackpadGestures'
import {
  boundTransform,
  canPan,
  fitTransform,
  resizeTransform,
  zoomTransform,
  type Size,
  type Transform,
} from './viewportGeometry'

export type MermaidNavigation = 'zoom-in' | 'zoom-out' | 'fit' | 'actual-size'
type Point = { x: number; y: number }

export function attachMermaidViewport(
  viewport: HTMLElement,
  diagram: SVGSVGElement,
  content: Size,
  standalone: boolean,
  onZoom: (scale: number, fitted: boolean) => void
) {
  let size = { width: viewport.clientWidth, height: viewport.clientHeight }
  let transform = fitTransform(content, size)
  const pointers = new Map<number, Point>()
  diagram.style.width = `${content.width}px`
  diagram.style.height = `${content.height}px`

  const pannable = () => canPan(content, size, transform.scale)
  const update = (next: Transform) => {
    const zoomChanged = next.scale !== transform.scale || next.fit !== transform.fit
    transform = next
    diagram.style.transform = `translate(${next.x}px, ${next.y}px) scale(${next.scale})`
    viewport.style.cursor = pannable() ? (pointers.size ? 'grabbing' : 'grab') : ''
    if (zoomChanged) onZoom(next.scale, next.fit)
  }
  const pan = (x: number, y: number) => {
    update(boundTransform({ ...transform, x: transform.x + x, y: transform.y + y }, content, size))
  }
  const zoom = (scale: number) => {
    update(
      zoomTransform(transform, scale, { x: size.width / 2, y: size.height / 2 }, content, size)
    )
  }
  const actions: Record<MermaidNavigation, () => void> = {
    'zoom-in': () => zoom(transform.scale * 1.25),
    'zoom-out': () => zoom(transform.scale / 1.25),
    fit: () => update(fitTransform(content, size)),
    'actual-size': () => zoom(1),
  }

  update(transform)
  onZoom(transform.scale, transform.fit)
  new ResizeObserver(() => {
    const previous = size
    size = { width: viewport.clientWidth, height: viewport.clientHeight }
    update(resizeTransform(transform, content, previous, size))
  }).observe(viewport)

  const trackpad = attachTrackpadGestures(
    viewport,
    () => transform,
    update,
    content,
    () => size,
    () => pointers.clear()
  )
  if (standalone) {
    viewport.addEventListener(
      'wheel',
      event => {
        if (event.defaultPrevented || !pannable()) return
        event.preventDefault()
        const unit = event.deltaMode === 1 ? 16 : event.deltaMode === 2 ? size.height : 1
        pan(-event.deltaX * unit, -event.deltaY * unit)
      },
      { passive: false }
    )
  }

  const keys: Record<string, () => void> = {
    '+': actions['zoom-in'],
    '=': actions['zoom-in'],
    '-': actions['zoom-out'],
    '0': actions.fit,
    '1': actions['actual-size'],
    ArrowLeft: () => pan(40, 0),
    ArrowRight: () => pan(-40, 0),
    ArrowUp: () => pan(0, 40),
    ArrowDown: () => pan(0, -40),
  }
  viewport.addEventListener('keydown', event => {
    if (event.ctrlKey || event.metaKey || event.altKey) return
    if (!Object.hasOwn(keys, event.key)) return
    event.preventDefault()
    keys[event.key]?.()
  })

  viewport.addEventListener('pointerdown', event => {
    if (trackpad.active() || event.button !== 0 || (!pannable() && event.pointerType !== 'touch'))
      return
    event.preventDefault()
    viewport.focus()
    pointers.set(event.pointerId, { x: event.clientX, y: event.clientY })
    viewport.setPointerCapture(event.pointerId)
    update(transform)
  })
  viewport.addEventListener('pointermove', event => {
    const previous = pointers.get(event.pointerId)
    if (!previous) return
    const next = { x: event.clientX, y: event.clientY }
    const other = [...pointers.entries()].find(([id]) => id !== event.pointerId)?.[1]
    pointers.set(event.pointerId, next)
    if (!other) {
      pan(next.x - previous.x, next.y - previous.y)
      return
    }
    const distance = Math.hypot(previous.x - other.x, previous.y - other.y)
    if (distance < 1) return
    const ratio = Math.hypot(next.x - other.x, next.y - other.y) / distance
    const rect = viewport.getBoundingClientRect()
    const zoomed = zoomTransform(
      transform,
      transform.scale * ratio,
      { x: (previous.x + other.x) / 2 - rect.left, y: (previous.y + other.y) / 2 - rect.top },
      content,
      size
    )
    update(
      boundTransform(
        {
          ...zoomed,
          x: zoomed.x + (next.x - previous.x) / 2,
          y: zoomed.y + (next.y - previous.y) / 2,
        },
        content,
        size
      )
    )
  })
  viewport.addEventListener('lostpointercapture', event => {
    pointers.delete(event.pointerId)
    update(transform)
  })

  return (action: unknown) => {
    if (typeof action === 'string' && Object.hasOwn(actions, action))
      actions[action as MermaidNavigation]()
  }
}
