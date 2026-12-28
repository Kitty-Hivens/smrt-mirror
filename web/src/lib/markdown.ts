// Markdown with HTML in it -> safe HTML, for everything on the panel that
// somebody else wrote: a pack's description, its release notes, a publisher's
// changelog.
//
// A description is written once and read in two places, here and in the
// launcher, so both have to draw the same document. The launcher parses it as
// GitHub-flavoured Markdown, HTML included, and draws a known set of tags. This
// file does the same with the same set: `marked` parses, DOMPurify keeps what is
// on the lists below, and nothing else reaches the page. Markup off the lists
// leaves its text behind, as it does in the launcher. One thing is drawn there
// and not here, an embedded video: a frame would bring somebody else's page
// into this one.
//
// The lists are short on purpose. `class` and `id` are not on them, because
// they would let a description dress itself in the panel's own styles or pose as
// one of its elements, and neither is anything that fetches besides `img`.

import { Marked } from 'marked';
import DOMPurify, { type Config, type DOMPurify as Purifier } from 'dompurify';

const TAGS = [
  'h1', 'h2', 'h3', 'h4', 'h5', 'h6', 'p', 'div', 'center', 'blockquote', 'pre', 'hr', 'br',
  'ul', 'ol', 'li', 'details', 'summary',
  'table', 'thead', 'tbody', 'tr', 'th', 'td',
  'a', 'img', 'span', 'font',
  'b', 'strong', 'i', 'em', 'u', 'ins', 's', 'del', 'strike',
  'code', 'kbd', 'samp', 'tt', 'sup', 'sub', 'small', 'big', 'mark',
];
const ATTRS = [
  'href', 'src', 'alt', 'title', 'align', 'width', 'height', 'colspan', 'rowspan', 'start',
  'open', 'color', 'style',
];
/// What an inline style may still say. The rest of CSS could lift a block out
/// of the page or fetch a background.
const STYLES = ['text-align', 'width', 'color'];

const CONFIG = {
  ALLOWED_TAGS: TAGS,
  ALLOWED_ATTR: ATTRS,
  ALLOW_DATA_ATTR: false,
  ALLOW_ARIA_ATTR: false,
  RETURN_DOM_FRAGMENT: true,
} satisfies Config;

function escapeHtml(s: string): string {
  return s.replace(
    /[&<>"']/g,
    (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' })[c] ?? c,
  );
}

// Only allow benign URL shapes; anything else (javascript:, data:, etc.) -> '#'.
export function safeUrl(url: string): string {
  const u = url.trim();
  if (/^(https?:\/\/|mailto:|#|\/|\.{1,2}\/)/i.test(u)) return u;
  if (/^[\w.-]+(\/|$)/.test(u)) return u; // bare relative path
  return '#';
}

const marked = new Marked({
  gfm: true,
  renderer: {
    // a form control is not on the list, and a ticked box still has to read as one
    checkbox: ({ checked }) => (checked ? '[x] ' : '[ ] '),
  },
});

function settle(el: Element) {
  if (el.tagName === 'A') {
    const to = safeUrl(el.getAttribute('href') ?? '#');
    if (to === '#') {
      el.removeAttribute('href');
    } else {
      el.setAttribute('href', to);
      el.setAttribute('target', '_blank');
      el.setAttribute('rel', 'noopener noreferrer');
    }
  }
  if (el.tagName === 'IMG') {
    const src = el.getAttribute('src') ?? '';
    // a data: picture carries its own bytes and reaches nothing
    const from = /^\s*data:image\//i.test(src) ? src : safeUrl(src);
    if (from === '#') el.removeAttribute('src');
    else el.setAttribute('src', from);
    el.setAttribute('loading', 'lazy');
  }
  if (el.hasAttribute('style')) {
    const { style } = el as HTMLElement;
    const kept = STYLES.filter((p) => style.getPropertyValue(p))
      .map((p) => `${p}: ${style.getPropertyValue(p)}`)
      .join('; ');
    if (kept) el.setAttribute('style', kept);
    else el.removeAttribute('style');
  }
}

let purifier: Purifier | null = null;
/// An instance of its own, so the hook is not one every other user of the
/// library inherits.
function purify(html: string): DocumentFragment | null {
  if (!purifier) {
    purifier = DOMPurify(window);
    purifier.addHook('afterSanitizeAttributes', settle);
  }
  return purifier.sanitize(html, CONFIG);
}

/** Render GitHub-flavoured Markdown, with the HTML it may carry, to safe HTML. */
export function renderMarkdown(md: string): string {
  let html: string;
  try {
    html = marked.parse(md, { async: false });
  } catch {
    // Nested deeply enough, a text overflows the parser's stack. Its source is a
    // poor reading of it and still a reading, where a throw takes the page down.
    return `<pre>${escapeHtml(md)}</pre>`;
  }
  const out = document.createElement('div');
  out.append(purify(html) ?? '');
  // a table wider than the column scrolls in a box of its own
  for (const table of out.querySelectorAll('table')) {
    const box = document.createElement('div');
    box.className = 'tablewrap';
    table.replaceWith(box);
    box.append(table);
  }
  return out.innerHTML;
}
