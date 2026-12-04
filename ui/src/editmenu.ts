/**
 * The text fields' own right-click menu.
 *
 * WebView2's default menu is switched off at startup (`crates/mio-app/src/lib.rs`)
 * because every other right-click in this window is a hand-drawn panel that
 * follows the theme and the language. A text field still needs Cut / Copy /
 * Paste, so this module finds the field the click landed in and does the four
 * edits itself.
 *
 * The hard part is not the menu, it is the element. iX wraps a native `<input>`
 * inside a shadow root, so `event.target` is the host (`IX-INPUT`) and the field
 * with a selection is one level down. `composedPath()` crosses that boundary;
 * `target` does not.
 *
 * Paste goes through `clipboard_read` rather than `navigator.clipboard`: Chromium
 * refuses a clipboard read in a webview without a permission prompt, and
 * `execCommand('paste')` is disabled outright.
 */

/** The field a right-click landed in, if any. */
export interface EditableField {
  /** The element that actually holds the text and the selection. */
  element: HTMLInputElement | HTMLTextAreaElement | HTMLElement
  /** False when the field is read-only or disabled: Cut and Paste must not show. */
  writable: boolean
}

/**
 * The text field under the pointer.
 *
 * `composedPath` is what makes this work on iX controls: the first entry is the
 * shadow `<input>`, the later ones are the host and the page. `target` alone
 * would only ever report `IX-INPUT`.
 */
export function editableAt(event: Event): EditableField | null {
  const path = typeof event.composedPath === 'function' ? event.composedPath() : []
  for (const node of path) {
    if (!(node instanceof HTMLElement)) continue
    const tag = node.tagName.toUpperCase()
    if (tag === 'INPUT') {
      const input = node as HTMLInputElement
      if (input.type === 'checkbox' || input.type === 'radio' || input.type === 'range') return null
      return { element: input, writable: !input.readOnly && !input.disabled }
    }
    if (tag === 'TEXTAREA') {
      const area = node as HTMLTextAreaElement
      return { element: area, writable: !area.readOnly && !area.disabled }
    }
    if (node.isContentEditable) {
      return { element: node, writable: true }
    }
  }
  return null
}

/** The selected text, or `''` when nothing is selected. */
export function selectedText(field: EditableField): string {
  const element = field.element
  if (element instanceof HTMLInputElement || element instanceof HTMLTextAreaElement) {
    const start = element.selectionStart ?? 0
    const end = element.selectionEnd ?? 0
    return start === end ? '' : element.value.slice(start, end)
  }
  return element.ownerDocument.getSelection()?.toString() ?? ''
}

/**
 * Replace the selection with `text`, then tell the host the value changed.
 *
 * `setRangeText` keeps the caret after the inserted text and, for a native
 * input, fires `select`. iX listens for `input` on the inner field and emits
 * `valueChange`, so the event is what makes the host's `value` follow — setting
 * `.value` alone would leave the component and the DOM disagreeing.
 */
export function insertText(field: EditableField, text: string): void {
  const element = field.element
  if (element instanceof HTMLInputElement || element instanceof HTMLTextAreaElement) {
    const start = element.selectionStart ?? element.value.length
    const end = element.selectionEnd ?? start
    element.setRangeText(text, start, end, 'end')
    element.dispatchEvent(new Event('input', { bubbles: true, composed: true }))
    return
  }
  // contenteditable: no `setRangeText`, so the range is replaced by hand.
  const selection = element.ownerDocument.getSelection()
  if (!selection) return
  selection.deleteFromDocument()
  selection.getRangeAt(0).insertNode(element.ownerDocument.createTextNode(text))
  selection.collapseToEnd()
  element.dispatchEvent(new Event('input', { bubbles: true, composed: true }))
}

/** Delete the selection, for Cut. Returns what was removed. */
export function cutSelection(field: EditableField): string {
  const text = selectedText(field)
  if (text) insertText(field, '')
  return text
}

/** Select everything in the field. */
export function selectAll(field: EditableField): void {
  const element = field.element
  if (element instanceof HTMLInputElement || element instanceof HTMLTextAreaElement) {
    element.focus()
    element.select()
    return
  }
  const range = element.ownerDocument.createRange()
  range.selectNodeContents(element)
  const selection = element.ownerDocument.getSelection()
  selection?.removeAllRanges()
  selection?.addRange(range)
}
