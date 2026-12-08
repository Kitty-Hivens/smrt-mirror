<script lang="ts">
  import { t } from '../lib/i18n.svelte';
  import type { ResolveReport } from '../lib/types';

  let {
    report,
    onSuggest,
  }: { report: ResolveReport; onSuggest?: (selector: string) => void } = $props();

  // Read in the order a curator acts on it: what stops the game, then what is
  // worth a look, then what is only for reference, folded away. Each group
  // counts its findings, so the header says how bad it is before anyone reads
  // a row.
  const blocking = $derived(
    report.missing.length +
      report.mixin_gaps.length +
      report.loader_mismatch.length +
      report.loader_version_issues.length +
      report.version_issues.length +
      report.conflicts.length +
      report.forced_client_attempts.length,
  );
  const warnings = $derived(
    report.optional_version_issues.length +
      report.optional_conflicts.length +
      report.side_disagreements.length +
      report.overlaps.length,
  );
  const reference = $derived(
    report.suggestions.length +
      report.loader_bridged.length +
      report.not_on_loader.length +
      report.server_side.length +
      report.coremods.length +
      report.unclassified.length +
      report.unresolved.length,
  );
  const clean = $derived(blocking === 0 && warnings === 0 && report.unresolved.length === 0);

  /// A translated sentence with some of its values set as code: the version
  /// strings and windows are what the eye looks for, the words around them
  /// are not.
  type Part = { text: string; code: boolean };
  function rich(
    key: Parameters<typeof t>[0],
    words: Record<string, string>,
    code: Record<string, string>,
  ): Part[] {
    const marked: Record<string, string> = { ...words };
    for (const k of Object.keys(code)) marked[k] = `\u0001${k}\u0001`;
    return t(key, marked)
      .split('\u0001')
      .map((piece, i) => (i % 2 === 1 ? { text: code[piece] ?? piece, code: true } : { text: piece, code: false }))
      .filter((p) => p.text !== '');
  }
</script>

{#snippet section(tone: 'danger' | 'warn' | 'info', title: string, hint: string, n: number)}
  <div class="sec-head">
    <span class="dot {tone}" aria-hidden="true"></span>
    <span class="sec-title">{title}</span>
    <span class="sec-n mono">{n}</span>
  </div>
  <p class="sec-hint">{hint}</p>
{/snippet}

{#snippet line(parts: Part[])}
  <span class="detail">{#each parts as p}{#if p.code}<code>{p.text}</code>{:else}{p.text}{/if}{/each}</span>
{/snippet}

<div class="resrep">
  <div class="rhead">
    <span class="graph">{t('resolve.resolved', { n: report.resolved_mods, total: report.declared_mods })}</span>
    {#if clean}
      <span class="badge ok">{t('resolve.clean')}</span>
    {:else}
      {#if blocking}<span class="badge danger">{t('resolve.groupBlock')} <b>{blocking}</b></span>{/if}
      {#if warnings}<span class="badge warn">{t('resolve.groupWarn')} <b>{warnings}</b></span>{/if}
    {/if}
  </div>

  {#if blocking}
    <section class="group danger">
      {#if report.missing.length}
        <div class="sec">
          {@render section('danger', t('resolve.missingH'), t('resolve.missingHint'), report.missing.length)}
          <ul class="rows">
            {#each report.missing as m}
              <li>
                <span class="name">{m.target}</span>
                <span class="detail"
                  >{t('resolve.missingRow', { who: m.needed_by.join(', ') })}{#if m.version_range}, {#each rich('resolve.missingRange', {}, { range: m.version_range }) as p}{#if p.code}<code>{p.text}</code>{:else}{p.text}{/if}{/each}{/if}{#if m.reason === 'external'}<span
                      class="tag">{t('resolve.external')}</span
                    >{/if}</span
                >
              </li>
            {/each}
          </ul>
        </div>
      {/if}

      {#if report.version_issues.length}
        <div class="sec">
          {@render section('danger', t('resolve.versionIssuesH'), t('resolve.versionIssuesHint'), report.version_issues.length)}
          <ul class="rows">
            {#each report.version_issues as v}
              <li>
                <span class="name">{v.filename}</span>
                {@render line(rich('resolve.versionRow', { who: v.needed_by.join(', ') }, { v: v.present_version, range: v.required_range }))}
              </li>
            {/each}
          </ul>
        </div>
      {/if}

      {#if report.mixin_gaps.length}
        <div class="sec">
          {@render section('danger', t('resolve.mixinGapsH'), t('resolve.mixinGapsHint'), report.mixin_gaps.length)}
          <ul class="rows">
            {#each report.mixin_gaps as g}
              <li>
                <span class="name">{g.filename}</span>
                <span class="detail">{t('resolve.patches')} <code>{g.needed}</code>, {t('resolve.absentFrom', { owner: g.owner })}</span>
                <span class="src">{g.config}</span>
              </li>
            {/each}
          </ul>
        </div>
      {/if}

      {#if report.loader_mismatch.length}
        <div class="sec">
          {@render section('danger', t('resolve.loaderMismatchH'), t('resolve.loaderMismatchHint'), report.loader_mismatch.length)}
          <ul class="rows">
            {#each report.loader_mismatch as l}
              <li>
                <span class="name">{l.filename}</span>
                <span class="detail">{t('resolve.builtFor', { loaders: l.artifact_loaders.join(', '), pack: l.pack_loader })}</span>
              </li>
            {/each}
          </ul>
        </div>
      {/if}

      {#if report.loader_version_issues.length}
        <div class="sec">
          {@render section('danger', t('resolve.loaderWindowH'), t('resolve.loaderWindowHint'), report.loader_version_issues.length)}
          <ul class="rows">
            {#each report.loader_version_issues as l}
              <li>
                <span class="name">{l.filename}</span>
                {@render line(rich('resolve.loaderNeeds', { loader: l.loader }, { range: l.required_range, pinned: l.pack_version }))}
              </li>
            {/each}
          </ul>
        </div>
      {/if}

      {#if report.conflicts.length}
        <div class="sec">
          {@render section('danger', t('resolve.conflictsH'), t('resolve.conflictsHint'), report.conflicts.length)}
          <ul class="rows">
            {#each report.conflicts as c}
              <li>
                <span class="name">{c.a}</span>
                <span class="detail">{c.hard ? t('resolve.incompatible') : t('resolve.discouraged')} <b>{c.b}</b></span>
                <span class="src">{c.source}</span>
              </li>
            {/each}
          </ul>
        </div>
      {/if}

      {#if report.forced_client_attempts.length}
        <div class="sec">
          {@render section('danger', t('resolve.forcedClientH'), t('resolve.forcedClientHint'), report.forced_client_attempts.length)}
          <ul class="rows">
            {#each report.forced_client_attempts as f}
              <li>
                <span class="name">{f.filename}</span>
                <span class="detail">{t('resolve.neededBy', { who: f.needed_by.join(', ') })}</span>
                <span class="src">{f.source}</span>
              </li>
            {/each}
          </ul>
        </div>
      {/if}
    </section>
  {/if}

  {#if warnings}
    <section class="group warn">
      {#if report.optional_version_issues.length}
        <div class="sec">
          {@render section('warn', t('resolve.optVersionIssuesH'), t('resolve.optVersionIssuesHint'), report.optional_version_issues.length)}
          <ul class="rows">
            {#each report.optional_version_issues as v}
              <li>
                <span class="name">{v.filename}</span>
                {@render line(rich('resolve.versionRow', { who: v.needed_by.join(', ') }, { v: v.present_version, range: v.required_range }))}
              </li>
            {/each}
          </ul>
        </div>
      {/if}

      {#if report.optional_conflicts.length}
        <div class="sec">
          {@render section('warn', t('resolve.optConflictsH'), t('resolve.optConflictsHint'), report.optional_conflicts.length)}
          <ul class="rows">
            {#each report.optional_conflicts as c}
              <li>
                <span class="name">{c.a}</span>
                <span class="detail">{c.hard ? t('resolve.incompatible') : t('resolve.discouraged')} <b>{c.b}</b></span>
                <span class="src">{c.source}</span>
              </li>
            {/each}
          </ul>
        </div>
      {/if}

      {#if report.side_disagreements.length}
        <div class="sec">
          {@render section('warn', t('resolve.sideDisH'), t('resolve.sideDisHint'), report.side_disagreements.length)}
          <ul class="rows">
            {#each report.side_disagreements as d}
              <li>
                <span class="name">{d.filename}</span>
                <span class="detail">{t('resolve.sideDisRow', { mr: d.modrinth_side, bc: d.bytecode_side })}</span>
              </li>
            {/each}
          </ul>
        </div>
      {/if}

      {#if report.overlaps.length}
        <div class="sec">
          {@render section('warn', t('resolve.overlapsH'), t('resolve.overlapsHint'), report.overlaps.length)}
          <ul class="rows">
            {#each report.overlaps as o}
              <li>
                <span class="name">{o.capability}</span>
                <span class="detail">{o.mods.join(', ')}</span>
              </li>
            {/each}
          </ul>
        </div>
      {/if}
    </section>
  {/if}

  {#if reference}
    <details class="group info">
      <summary>{t('resolve.groupInfo')} <span class="sec-n mono">{reference}</span></summary>
      <!-- the open body of a <details> is not laid out by its flex box, so the
           sections are spaced by a box of their own -->
      <div class="body">

      {#if report.suggestions.length}
        <div class="sec">
          {@render section('info', t('resolve.suggestionsH'), t('resolve.suggestionsHint'), report.suggestions.length)}
          <ul class="rows">
            {#each report.suggestions as sel}
              <li class="with-action">
                <span class="name">{sel}</span>
                {#if onSuggest}
                  <button class="add" onclick={() => onSuggest(sel)}>{t('resolve.addSuggested')}</button>
                {/if}
              </li>
            {/each}
          </ul>
        </div>
      {/if}

      {#if report.loader_bridged.length}
        <div class="sec">
          {@render section('info', t('resolve.loaderBridgedH'), t('resolve.loaderBridgedHint'), report.loader_bridged.length)}
          <ul class="rows">
            {#each report.loader_bridged as l}
              <li>
                <span class="name">{l.filename}</span>
                <span class="detail">{t('resolve.bridgedBy', { loaders: l.artifact_loaders.join(', '), by: l.bridged_by ?? '' })}</span>
              </li>
            {/each}
          </ul>
        </div>
      {/if}

      {#if report.not_on_loader.length}
        <div class="sec">
          {@render section('info', t('resolve.notOnLoaderH'), t('resolve.notOnLoaderHint'), report.not_on_loader.length)}
          <ul class="rows">
            {#each report.not_on_loader as m}
              <li>
                <span class="name">{m.target}</span>
                <span class="detail">{t('resolve.neededBy', { who: m.needed_by.join(', ') })}</span>
              </li>
            {/each}
          </ul>
        </div>
      {/if}

      {#each [
        { list: report.server_side, title: t('resolve.serverSideH'), hint: t('resolve.serverSideHint') },
        { list: report.coremods, title: t('resolve.coremodsH'), hint: t('resolve.coremodsHint') },
        { list: report.unclassified, title: t('resolve.unclassifiedH'), hint: t('resolve.unclassifiedHint') },
        { list: report.unresolved, title: t('resolve.unresolvedH'), hint: t('resolve.unresolvedHint') },
      ] as plain}
        {#if plain.list.length}
          <div class="sec">
            {@render section('info', plain.title, plain.hint, plain.list.length)}
            <ul class="rows names">
              {#each plain.list as f}<li><span class="name">{f}</span></li>{/each}
            </ul>
          </div>
        {/if}
      {/each}

      {#if report.version_windows_unchecked}
        <p class="foot">{t('resolve.unchecked', { n: report.version_windows_unchecked })}</p>
      {/if}
      </div>
    </details>
  {:else if report.version_windows_unchecked}
    <p class="foot">{t('resolve.unchecked', { n: report.version_windows_unchecked })}</p>
  {/if}
</div>

<style>
  .resrep {
    display: flex;
    flex-direction: column;
    gap: var(--space-3);
    font-size: var(--fs-sm);
    line-height: 1.5;
    color: var(--fg);
  }

  /* one line that says how bad it is before any row is read */
  .rhead {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: var(--space-2);
  }
  .graph {
    color: var(--fg-dim);
    margin-right: auto;
  }
  .badge {
    display: inline-flex;
    align-items: baseline;
    gap: 6px;
    padding: 2px 10px;
    border-radius: 999px;
    font-size: var(--fs-xs);
    white-space: nowrap;
  }
  .badge b {
    font-weight: 650;
    font-variant-numeric: tabular-nums;
  }
  .badge.danger {
    color: var(--danger);
    background: var(--danger-soft);
  }
  .badge.warn {
    color: var(--warn);
    background: var(--warn-soft);
  }
  .badge.ok {
    color: var(--ok);
    background: var(--ok-soft);
  }

  /* A group is a quiet block with its tone on the left edge only: the colour
     says how serious, the text itself stays the panel's own. The edge is a bar
     of its own rather than a border: a one-sided border on a rounded box bends
     into the corners and thins out into a hook at the bottom. */
  .group {
    position: relative;
    display: flex;
    flex-direction: column;
    gap: var(--space-4);
    padding: var(--space-3) var(--space-3) var(--space-3) var(--space-4);
    border-radius: var(--radius-md);
    background: var(--panel-2);
  }
  .group::before {
    content: '';
    position: absolute;
    left: 0;
    top: var(--space-2);
    bottom: var(--space-2);
    width: 3px;
    border-radius: 3px;
    background: var(--seam-bright);
  }
  .group.danger::before {
    background: var(--danger);
  }
  .group.warn::before {
    background: var(--warn);
  }

  .sec-head {
    display: flex;
    align-items: center;
    gap: var(--space-2);
  }
  .dot {
    width: 7px;
    height: 7px;
    flex: none;
    border-radius: 50%;
    background: var(--fg-faint);
  }
  .dot.danger {
    background: var(--danger);
  }
  .dot.warn {
    background: var(--warn);
  }
  .sec-title {
    font-weight: 600;
  }
  .sec-n {
    font-size: var(--fs-xs);
    color: var(--fg-faint);
  }
  .sec-hint {
    margin: 2px 0 0 15px;
    font-size: var(--fs-xs);
    color: var(--fg-dim);
  }

  .rows {
    list-style: none;
    margin: var(--space-2) 0 0 15px;
    padding: 0;
    display: flex;
    flex-direction: column;
    gap: var(--space-2);
  }
  .rows li {
    display: flex;
    flex-direction: column;
    min-width: 0;
  }
  /* reference lists are names and nothing else: let them flow */
  .rows.names {
    flex-direction: row;
    flex-wrap: wrap;
    gap: 4px var(--space-3);
  }
  .rows li.with-action {
    flex-direction: row;
    align-items: center;
    gap: var(--space-3);
  }
  .name {
    font-family: var(--mono);
    font-size: var(--fs-sm);
    overflow-wrap: anywhere;
  }
  .detail {
    color: var(--fg-dim);
    overflow-wrap: anywhere;
  }
  .detail b {
    color: var(--fg);
    font-weight: 600;
  }
  code {
    font-family: var(--mono);
    font-size: 0.95em;
    color: var(--fg);
    background: var(--panel-3);
    padding: 0 3px;
    border-radius: 4px;
    white-space: nowrap;
  }
  .src {
    font-family: var(--mono);
    font-size: var(--fs-xs);
    color: var(--fg-faint);
  }
  .tag {
    margin-left: 6px;
    font-size: var(--fs-xs);
    color: var(--warn);
  }

  details.group > summary {
    cursor: pointer;
    color: var(--fg-dim);
    font-weight: 600;
    list-style: none;
    display: flex;
    align-items: center;
    gap: var(--space-2);
  }
  details.group > summary::-webkit-details-marker {
    display: none;
  }
  details.group > summary::before {
    content: '';
    width: 6px;
    height: 6px;
    border-right: 1.5px solid currentColor;
    border-bottom: 1.5px solid currentColor;
    transform: rotate(-45deg);
    transition: transform var(--dur-enter) var(--ease-out);
  }
  details.group[open] > summary::before {
    transform: rotate(45deg);
  }
  details.group .body {
    display: flex;
    flex-direction: column;
    gap: var(--space-4);
    margin-top: var(--space-3);
  }
  details.group > summary:focus-visible {
    outline: none;
    box-shadow: var(--ring);
    border-radius: var(--radius-sm);
  }

  .foot {
    margin: 0;
    font-size: var(--fs-xs);
    color: var(--fg-faint);
  }

  .add {
    background: transparent;
    border: 1px solid var(--seam);
    color: var(--fg-dim);
    font-size: var(--fs-xs);
    padding: 1px 10px;
    border-radius: 999px;
    cursor: pointer;
    min-height: 0;
  }
  .add:hover {
    border-color: var(--seam-bright);
    color: var(--fg);
  }
</style>
