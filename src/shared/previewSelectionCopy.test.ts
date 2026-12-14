import { afterEach, beforeEach, expect, it, vi } from 'vitest'
import { guardPreviewSelectionCopy } from './previewSelectionCopy'
import { invoke } from '@tauri-apps/api/core'
vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn(() => Promise.resolve()) }))
let dispose = () => {}
beforeEach(() => vi.clearAllMocks())
afterEach(() => {
  dispose()
  document.body.innerHTML = ''
  vi.restoreAllMocks()
})
function setup() {
  const root = document.createElement('div')
  root.innerHTML = '<strong>Selected text</strong>'
  document.body.append(root)
  const failure = vi.fn()
  dispose = guardPreviewSelectionCopy(root, 'clip', failure)
  return { root, failure }
}
function selection(document: Document, node: Node, text = 'Selected text') {
  vi.spyOn(document, 'getSelection').mockReturnValue({
    anchorNode: node,
    toString: () => text,
  } as Selection)
}
function copy(target: EventTarget) {
  const event = new Event('copy', { bubbles: true, cancelable: true })
  target.dispatchEvent(event)
  return event
}
function expectCopy(text: string, html?: string) {
  expect(invoke).toHaveBeenCalledExactlyOnceWith('execute_clipboard_output', {
    request: {
      disposition: 'copy',
      source: { kind: 'literal_text', text, sourceClipId: 'clip', ...(html ? { html } : {}) },
    },
  })
}
function selectRange(element: Element, start = 0, end = element.textContent.length) {
  const document = element.ownerDocument
  const range = document.createRange()
  range.setStart(element.firstChild!, start)
  range.setEnd(element.firstChild!, end)
  const selection = document.getSelection()!
  selection.removeAllRanges()
  selection.addRange(range)
}
it('keeps unmarked source views plain even with styling', () => {
  const { root } = setup()
  selectRange(root.firstElementChild!)
  expect(copy(root.firstChild!).defaultPrevented).toBe(true)
  expectCopy('Selected text')
})
it('preserves bold formatting for a partial selection without copying the surrounding words', () => {
  const { root } = setup()
  root.setAttribute('data-rich-preview', '')
  selectRange(root.firstElementChild!, 1, 6)
  expect(copy(root.firstChild!).defaultPrevented).toBe(true)
  expectCopy('elect', '<strong>elect</strong>')
})
it('keeps the table structure around selected cells and omits unselected rows', () => {
  const { root } = setup()
  root.innerHTML =
    '<div data-rich-preview><table><tbody><tr><td>A</td><td>B</td></tr><tr><td>C</td></tr></tbody></table></div>'
  const range = document.createRange()
  range.selectNodeContents(root.querySelector('tr')!)
  document.getSelection()!.removeAllRanges()
  document.getSelection()!.addRange(range)
  copy(root)
  expectCopy('AB', '<table><tbody><tr><td>A</td><td>B</td></tr></tbody></table>')
})
it('falls back to visible text if a cloned range includes hidden content', () => {
  const { root } = setup()
  root.setAttribute('data-rich-preview', '')
  root.innerHTML = '<b>A</b><span style="display:none">extra</span><b>B</b>'
  const range = document.createRange()
  range.selectNodeContents(root)
  const selected = document.getSelection()!
  selected.removeAllRanges()
  selected.addRange(range)
  vi.spyOn(selected, 'toString').mockReturnValue('AB')
  copy(root)
  expectCopy('AB')
})
it('leaves empty selections and selections outside the preview alone', () => {
  const { root } = setup()
  selection(document, root, '')
  expect(copy(root).defaultPrevented).toBe(false)
  selection(document, document.body)
  expect(copy(root).defaultPrevented).toBe(false)
  expect(invoke).not.toHaveBeenCalled()
})
it('uses the selected substring in an editable field', () => {
  const { root } = setup()
  const input = document.createElement('textarea')
  input.value = 'before selected after'
  root.append(input)
  input.setSelectionRange(7, 15)
  expect(copy(input).defaultPrevented).toBe(true)
  expectCopy('selected')
})
it('handles same-origin HTML frames and removes listeners on cleanup', () => {
  const { root } = setup()
  const frame = document.createElement('iframe')
  frame.setAttribute('data-rich-preview', '')
  root.append(frame)
  frame.dispatchEvent(new Event('load'))
  const body = frame.contentDocument!.body
  body.innerHTML = '<em>HTML selection</em>'
  selectRange(body.firstElementChild!)
  expect(copy(body).defaultPrevented).toBe(true)
  expectCopy('HTML selection', '<em>HTML selection</em>')
  dispose()
  expect(copy(body).defaultPrevented).toBe(false)
})
it('reports a failed native copy', async () => {
  const { root, failure } = setup()
  selection(document, root)
  vi.mocked(invoke).mockRejectedValueOnce(new Error('clipboard unavailable'))
  copy(root)
  await vi.waitFor(() => expect(failure).toHaveBeenCalledOnce())
})
