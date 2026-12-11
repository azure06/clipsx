import { describe, expect, it, vi } from 'vitest'
import { attachMermaidViewport } from './mermaidViewport'

function setup(standalone: boolean) {
  const viewport = document.createElement('main')
  Object.defineProperties(viewport, {
    clientWidth: { value: 400 },
    clientHeight: { value: 200 },
  })
  const svg = document.createElementNS('http://www.w3.org/2000/svg', 'svg')
  viewport.append(svg)
  const onZoom = vi.fn()
  const navigate = attachMermaidViewport(
    viewport,
    svg,
    { width: 800, height: 800 },
    standalone,
    onZoom
  )
  return { viewport, svg, navigate, onZoom }
}

function gesture(viewport: HTMLElement, type: string, scale: number) {
  const event = new Event(type, { cancelable: true })
  Object.defineProperty(event, 'scale', { value: scale })
  viewport.dispatchEvent(event)
  return event.defaultPrevented
}

function wheel(viewport: HTMLElement, ctrlKey = false) {
  const event = new WheelEvent('wheel', { deltaY: -100, cancelable: true })
  Object.defineProperty(event, 'ctrlKey', { value: ctrlKey })
  viewport.dispatchEvent(event)
  return event.defaultPrevented
}

describe('Mermaid viewport', () => {
  it('fits both dimensions and shares zoom between pinch, modifier wheel, and navigation', () => {
    const { viewport, onZoom, navigate } = setup(true)
    vi.spyOn(viewport, 'getBoundingClientRect').mockReturnValue({
      width: 400,
      height: 200,
      left: 0,
      top: 0,
    } as DOMRect)
    expect(onZoom).toHaveBeenLastCalledWith(0.25, true)
    expect(gesture(viewport, 'gesturestart', 1)).toBe(true)
    gesture(viewport, 'gesturechange', 2)
    expect(onZoom).toHaveBeenLastCalledWith(0.5, false)
    expect(wheel(viewport, true)).toBe(true)
    expect(onZoom).toHaveBeenCalledTimes(2)
    gesture(viewport, 'gestureend', 2)
    expect(wheel(viewport, true)).toBe(true)
    expect(onZoom).toHaveBeenLastCalledWith(0.5 * Math.exp(0.5), false)
    navigate('zoom-in')
    expect(onZoom).toHaveBeenLastCalledWith(0.5 * Math.exp(0.5) * 1.25, false)
    navigate('fit')
    expect(onZoom).toHaveBeenLastCalledWith(0.25, true)
  })

  it('pans a zoomed standalone diagram and leaves ordinary embedded scrolling available', () => {
    const standalone = setup(true)
    const embedded = setup(false)
    for (const view of [standalone, embedded]) view.navigate('actual-size')
    const before = standalone.svg.style.transform
    expect(wheel(standalone.viewport)).toBe(true)
    expect(standalone.svg.style.transform).not.toBe(before)
    expect(wheel(embedded.viewport)).toBe(false)
  })
})
