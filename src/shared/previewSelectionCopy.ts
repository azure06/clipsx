import { copyLiteralText } from './clipboardOutput'

/** A range inside a bold run or table omits the surrounding formatting elements.
 * Restore their shells only, never their unselected siblings. Rust sanitizes the fragment. */
function selectedHtml(
  selection: Selection,
  visibleText: string,
  richFrame: boolean
): string | undefined {
  if (selection.rangeCount !== 1) return
  const range = selection.getRangeAt(0)
  const node = range.commonAncestorContainer
  const document = node.ownerDocument
  if (!document) return
  let parent = node.nodeType === Node.ELEMENT_NODE ? (node as Element) : node.parentElement
  const boundary = richFrame ? document.body : parent?.closest('[data-rich-preview]')
  if (!boundary || !boundary.contains(node)) return

  const fragment = range.cloneContents()
  fragment
    .querySelectorAll('script, style, iframe, button, [hidden], [aria-hidden="true"]')
    .forEach(element => element.remove())
  // Cloning a range can include CSS-hidden content between its endpoints.
  // Keep only visible text if the fragment would disclose extra content.
  const comparable = (value: string) => value.replace(/\s+/g, '').toLowerCase()
  if (comparable(fragment.textContent ?? '') !== comparable(visibleText)) return
  const template = document.createElement('template')
  template.content.append(fragment)
  while (parent && parent !== boundary) {
    const wrapper = parent.cloneNode(false)
    wrapper.appendChild(template.content)
    template.content.append(wrapper)
    parent = parent.parentElement
  }
  return template.innerHTML || undefined
}

/** Every host selection goes through the native clipboard output command. */
export function guardPreviewSelectionCopy(
  root: HTMLElement,
  clipId: string,
  onFailure: () => void
): () => void {
  const targets = new Set<Document | HTMLElement>()
  const richFrames = new WeakSet<Document>()
  const copy = (event: Event) => {
    if (event.defaultPrevented) return
    const target = event.target as HTMLElement | null
    const document = target?.ownerDocument
    if (!document) return
    let text = ''
    let html: string | undefined
    // Input selections do not necessarily appear in document.getSelection().
    if (target?.tagName === 'INPUT' || target?.tagName === 'TEXTAREA') {
      const input = target as HTMLInputElement | HTMLTextAreaElement
      if (input instanceof document.defaultView!.HTMLInputElement && input.type === 'password')
        return
      if (input.selectionStart !== null && input.selectionEnd !== null)
        text = input.value.slice(input.selectionStart, input.selectionEnd)
    } else {
      const selection = document.getSelection()
      if (
        document === root.ownerDocument &&
        selection?.anchorNode &&
        !root.contains(selection.anchorNode)
      )
        return
      text = selection?.toString() ?? ''
      if (selection && text) html = selectedHtml(selection, text, richFrames.has(document))
    }
    if (!text) return
    event.preventDefault()
    void copyLiteralText(text, clipId, html).catch(onFailure)
  }
  const attach = (target: Document | HTMLElement) => {
    if (targets.has(target)) return
    targets.add(target)
    target.addEventListener('copy', copy)
  }
  const frameLoaded = (event: Event) => {
    const frame = event.target as HTMLIFrameElement
    if (frame.tagName !== 'IFRAME') return
    try {
      if (!frame.contentDocument) return
      if (frame.hasAttribute('data-rich-preview')) richFrames.add(frame.contentDocument)
      attach(frame.contentDocument)
    } catch {
      // Keep opaque/cross-origin frames sandboxed.
    }
  }
  attach(root)
  root.addEventListener('load', frameLoaded, true)
  for (const frame of root.querySelectorAll('iframe'))
    frameLoaded({ target: frame } as unknown as Event)
  return () => {
    root.removeEventListener('load', frameLoaded, true)
    for (const target of targets) target.removeEventListener('copy', copy)
  }
}
