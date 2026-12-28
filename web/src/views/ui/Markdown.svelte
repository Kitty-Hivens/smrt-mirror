<script lang="ts">
  import { renderMarkdown } from '../../lib/markdown';

  // Text somebody else wrote, drawn as a document: a pack's description, its
  // release notes, a publisher's changelog. The one place that puts authored
  // markup on a page, so what is let through and how it looks are each decided
  // once. A view that paints in its own colours sets the four --md-* below.
  let { source }: { source: string } = $props();
  const html = $derived(renderMarkdown(source));
</script>

<!-- renderMarkdown sanitizes: only the tags and attributes it lists get here -->
<div class="md">{@html html}</div>

<style>
  .md {
    --_fg: var(--md-fg, var(--fg));
    --_seam: var(--md-seam, var(--seam));
    --_well: var(--md-well, var(--panel-2));
    overflow-wrap: break-word;
  }
  /* whatever width a block declares, the column is as far as it goes */
  .md :global(*) {
    max-width: 100%;
  }
  .md > :global(:first-child),
  .md :global(:is(td, th, li, blockquote, center, div) > :first-child) {
    margin-top: 0;
  }
  .md > :global(:last-child),
  .md :global(:is(td, th, li, blockquote, center, div, details) > :last-child) {
    margin-bottom: 0;
  }
  .md :global(:is(h1, h2, h3, h4, h5, h6)) {
    color: var(--_fg);
    margin: 1em 0 0.4em;
    line-height: 1.3;
  }
  .md :global(:is(strong, b)) {
    color: var(--_fg);
  }
  .md :global(a) {
    color: var(--md-link, var(--fg));
  }
  .md :global(:is(ul, ol)) {
    padding-left: 1.5em;
    margin: 0.6em 0;
  }
  .md :global(blockquote) {
    margin: 0.7em 0;
    padding-left: 12px;
    border-left: 3px solid var(--_seam);
  }
  .md :global(hr) {
    border: 0;
    border-top: 1px solid var(--_seam);
    margin: 1.2em 0;
  }
  .md :global(:is(code, kbd, samp, tt)) {
    font-family: var(--mono);
    font-size: 0.9em;
    background: var(--_well);
    padding: 1px 5px;
    border-radius: 4px;
  }
  .md :global(pre) {
    background: var(--_well);
    padding: 10px 12px;
    border-radius: var(--radius-sm);
    overflow-x: auto;
  }
  .md :global(pre code) {
    background: none;
    padding: 0;
  }

  /* A declared width is a share of the column or a ceiling, and the picture
     keeps its own proportions under either. */
  .md :global(img) {
    border-radius: var(--radius-sm);
  }
  .md :global(img[width]) {
    height: auto;
  }

  /* A table is a spec sheet: rows a reader scans down, so the seams run
     horizontally and nothing boxes each cell in. The panel's own tables are
     lists of records, and their caps, stripes and hover are not wanted here. */
  .md :global(.tablewrap) {
    margin: 1em 0;
  }
  .md :global(table) {
    font-size: inherit;
  }
  .md :global(:is(td, th)) {
    padding: 6px 10px;
    border-bottom: 1px solid var(--_seam);
    background: none;
    vertical-align: top;
  }
  .md :global(th) {
    font: inherit;
    font-weight: 600;
    letter-spacing: normal;
    text-transform: none;
    color: var(--_fg);
  }
  .md :global(tr:last-child > td) {
    border-bottom: none;
  }
  /* A row of pictures with words under them is a layout rather than a sheet:
     no seams, and the words start where the picture does. */
  .md :global(td:has(> img[width$='%'])) {
    padding: 0 8px 20px;
    border-bottom: none;
  }
  .md :global(td:has(> img[width$='%']):first-child) {
    padding-left: 0;
  }
  .md :global(td:has(> img[width$='%']):last-child) {
    padding-right: 0;
  }
  .md :global(td > img[width$='%']) {
    display: block;
    margin-bottom: 10px;
  }

  .md :global(details) {
    border: 1px solid var(--_seam);
    border-radius: var(--radius-sm);
    padding: 8px 12px;
    margin: 0.7em 0;
  }
  .md :global(summary) {
    cursor: pointer;
    color: var(--_fg);
    font-weight: 600;
  }
  .md :global(details[open] > summary) {
    margin-bottom: 8px;
  }

  /* Two pictures abreast on a phone are two stamps with a word per line under
     each, so the layout stacks. */
  @container view (max-width: 520px) {
    .md :global(td:has(> img[width$='%'])) {
      display: block;
      width: 100%;
      padding-inline: 0;
    }
  }
</style>
