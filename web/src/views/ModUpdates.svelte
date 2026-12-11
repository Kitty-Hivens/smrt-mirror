<script lang="ts">
  import { untrack } from 'svelte';
  import { Dialog } from 'bits-ui';
  import { api } from '../lib/api';
  import { t } from '../lib/i18n.svelte';
  import { detailOf } from '../lib/toasts.svelte';
  import { CHANNEL_LABEL, sideChip } from '../lib/modside';
  import type { CandidateCheck, DeclaredMod, ModCandidate, ModStatus } from '../lib/types';
  import ModIcon from './ModIcon.svelte';

  // Every update on offer for a pack, as a task of its own: pick the mods,
  // and each pick is fetched and judged against the pack before it is
  // applied. What fits is applied, what would break something is held with
  // the reason and can still be taken by hand.
  //
  // The list is the one the window opened on. An applied update leaves the
  // editor's list at once, but it stays here, marked, so what this window did
  // can be read in it until it is closed.
  type Offer = { m: DeclaredMod; s: ModStatus };
  type Pick = { version_id?: string; file_id?: number };
  let {
    packId,
    offers,
    canEdit,
    onApply,
    onClose,
  }: {
    packId: string;
    offers: Offer[];
    canEdit: boolean;
    onApply: (file: string, pick: Pick, to: ModCandidate) => void;
    onClose: () => void;
  } = $props();

  const all = untrack(() => offers.map((o) => ({ m: o.m, s: o.s, up: o.s.update! })));

  let side = $state<'all' | 'client' | 'shared'>('all');
  let releasesOnly = $state(false);
  let query = $state('');
  let chosen = $state<Record<string, boolean>>({});

  const nameOf = (o: (typeof all)[number]) => o.s.name ?? o.m.filename.replace(/\.jar$/i, '');
  const shown = $derived(
    all
      .filter(({ s }) => {
        // a mod whose side is not known is in neither half, only under all
        if (side === 'all') return true;
        if (side === 'client') return s.side === 'client' && !s.required;
        return s.side === 'both' || s.side === 'server' || !!s.required;
      })
      .filter(({ up }) => !releasesOnly || up.channel === 'release')
      .filter((o) => {
        const q = query.trim().toLowerCase();
        return !q || nameOf(o).toLowerCase().includes(q) || o.m.filename.toLowerCase().includes(q);
      }),
  );

  type Outcome = { state: 'checking' } | { state: 'applied' } | { state: 'held'; check: CandidateCheck } | { state: 'failed'; why: string };
  let outcomes = $state<Record<string, Outcome>>({});
  let running = $state(false);
  const pickable = (file: string) => outcomes[file]?.state !== 'applied' && outcomes[file]?.state !== 'checking';
  const chosenRows = $derived(shown.filter(({ m }) => chosen[m.filename] && pickable(m.filename)));
  const applied = $derived(Object.values(outcomes).filter((o) => o.state === 'applied').length);

  const pickOf = (up: ModCandidate): Pick => (up.version_id ? { version_id: up.version_id } : { file_id: up.file_id! });

  function apply(file: string, up: ModCandidate) {
    onApply(file, pickOf(up), up);
    outcomes[file] = { state: 'applied' };
    chosen[file] = false;
  }

  /// A few at a time: each check downloads a jar, and the mirror reads them
  /// one after another anyway.
  async function applyChosen() {
    if (running) return;
    running = true;
    const queue = [...chosenRows];
    for (const { m } of queue) outcomes[m.filename] = { state: 'checking' };
    const work = async () => {
      for (let next = queue.shift(); next; next = queue.shift()) {
        const { m, up } = next;
        try {
          const check = await api.checkModVersion(packId, m.filename, pickOf(up));
          if (check.issues.length) {
            // held, not queued again: the same check would give the same answer
            outcomes[m.filename] = { state: 'held', check };
            chosen[m.filename] = false;
          }
          else apply(m.filename, up);
        } catch (e) {
          outcomes[m.filename] = { state: 'failed', why: detailOf(e) };
        }
      }
    };
    await Promise.all([work(), work(), work()]);
    running = false;
  }

  const issueText = (i: CandidateCheck['issues'][number]) =>
    i.kind === 'outside_window'
      ? t('vp.outsideWindow', { who: i.other, range: i.range, v: i.present ?? '' })
      : i.kind === 'needs_version'
        ? t('vp.needsVersion', { what: i.other, range: i.range, v: i.present ?? '' })
        : t('vp.needsMissing', { what: i.other, range: i.range });

  function onOpenChange(open: boolean) {
    // closing while checks run would drop their answers on the floor
    if (!open && !running) onClose();
  }
</script>

<Dialog.Root open {onOpenChange}>
  <Dialog.Overlay class="dlg-scrim" />
  <Dialog.Content class="mu-dlg">
    <div class="mu-hd">
      <div class="who">
        <Dialog.Title class="mu-title">{t('ml.available')} <b>{all.length}</b></Dialog.Title>
        <div class="sub">{t('ml.availableHint')}</div>
      </div>
      <button class="x" onclick={onClose} disabled={running} aria-label={t('common.close')}>
        <svg width="14" height="14" viewBox="0 0 14 14" aria-hidden="true"><path d="M2 2l10 10M12 2 2 12" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" /></svg>
      </button>
    </div>

    <div class="tools">
      <div class="seg" role="group" aria-label={t('ml.side')}>
        <button class:on={side === 'all'} onclick={() => (side = 'all')}>{t('ml.sideAll')}</button>
        <button class:on={side === 'client'} onclick={() => (side = 'client')}>{t('ml.sideClient')}</button>
        <button class:on={side === 'shared'} onclick={() => (side = 'shared')}>{t('ml.sideShared')}</button>
      </div>
      <label class="ck"><input type="checkbox" bind:checked={releasesOnly} /> {t('ml.releasesOnly')}</label>
      <input class="q" bind:value={query} placeholder={t('ml.search')} aria-label={t('ml.search')} />
      <span class="grow"></span>
      <button class="sm" disabled={running} onclick={() => shown.forEach(({ m }) => pickable(m.filename) && (chosen[m.filename] = true))}>{t('ml.pickAll')}</button>
      <button class="sm" disabled={running} onclick={() => (chosen = {})}>{t('ml.pickNone')}</button>
    </div>

    <ul class="list">
      {#each shown as o (o.m.filename)}
        {@const chip = sideChip(o.s)}
        {@const out = outcomes[o.m.filename]}
        <li class:done={out?.state === 'applied'}>
          <label class="row">
            <input
              type="checkbox"
              bind:checked={chosen[o.m.filename]}
              disabled={running || !pickable(o.m.filename) || !canEdit}
            />
            <ModIcon name={nameOf(o)} iconUrl={o.m.display?.icon_url} source={o.m.source} size={24} mono />
            <span class="nm">
              <span class="on">{nameOf(o)}</span>
              {#if chip}<span class="side {chip.cls}">{chip.text}</span>{/if}
            </span>
            <span class="mv">
              <code class="from" title={o.s.version}>{o.s.version}</code>
              <span class="arrow" aria-hidden="true">→</span>
              <code class="to" title={o.up.label}>{o.up.label}</code>
              <span class="ch {o.up.channel}">{CHANNEL_LABEL[o.up.channel] ? t(CHANNEL_LABEL[o.up.channel]) : ''}</span>
            </span>
            <span class="st">
              {#if out?.state === 'applied'}<span class="ok">{t('ml.appliedTag')}</span>
              {:else if out?.state === 'checking'}<span class="quiet">{t('vp.checking')}</span>{/if}
            </span>
          </label>
          {#if out?.state === 'held'}
            <div class="held">
              {#each out.check.issues as i}<span>{issueText(i)}</span>{/each}
              <button class="sm" onclick={() => apply(o.m.filename, o.up)}>{t('ml.takeAnyway')}</button>
            </div>
          {:else if out?.state === 'failed'}
            <div class="held">{t('vp.checkFailed', { why: out.why })}</div>
          {/if}
        </li>
      {/each}
      {#if shown.length === 0}<li class="quiet pad">{t('ml.noOffers')}</li>{/if}
    </ul>

    <div class="mu-ft">
      <span class="hint">
        {#if applied}<span class="ok">{t('ml.appliedN', { n: applied })}</span>{/if}
        {t('ml.updFoot')}
      </span>
      <button class="ghost" onclick={onClose} disabled={running}>{t('common.close')}</button>
      <button class="primary" disabled={!canEdit || running || chosenRows.length === 0} onclick={applyChosen}>
        {running ? t('ml.applying') : t('ml.apply', { n: chosenRows.length })}
      </button>
    </div>
  </Dialog.Content>
</Dialog.Root>

<style>
  :global(.mu-dlg) {
    position: fixed;
    top: 50%;
    left: 50%;
    transform: translate(-50%, -50%);
    z-index: 61;
    width: min(928px, calc(100vw - 96px));
    height: min(720px, calc(100dvh - 96px));
    display: flex;
    flex-direction: column;
    background: var(--panel);
    border: 1px solid var(--seam-bright);
    border-radius: var(--radius-lg);
    box-shadow: var(--shadow-pop);
    overflow: hidden;
  }
  .mu-hd {
    display: flex;
    align-items: center;
    gap: 12px;
    padding: 12px 12px 12px 18px;
    border-bottom: 1px solid var(--seam);
  }
  .who {
    flex: 1;
    min-width: 0;
  }
  :global(.mu-title) {
    font-size: var(--fs-md);
    font-weight: 700;
    margin: 0;
  }
  .sub {
    font-size: var(--fs-xs);
    color: var(--fg-dim);
  }
  .x {
    width: 32px;
    height: 32px;
    display: grid;
    place-items: center;
    background: transparent;
    border: none;
    box-shadow: none;
    color: var(--fg-dim);
    min-height: 0;
    padding: 0;
  }
  .x:hover {
    background: var(--panel-3);
    color: var(--fg);
  }
  .tools {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: var(--space-2) var(--space-3);
    padding: 10px 18px;
    border-bottom: 1px solid var(--seam);
    background: var(--panel-2);
  }
  .seg {
    display: inline-flex;
    border: 1px solid var(--seam-bright);
    border-radius: var(--radius-sm);
    overflow: hidden;
  }
  .seg button {
    border: none;
    border-radius: 0;
    box-shadow: none;
    min-height: 0;
    padding: 4px 10px;
    font: 400 var(--fs-sm) var(--sans);
    background: transparent;
    color: var(--fg-dim);
  }
  .seg button.on {
    background: var(--panel-3);
    color: var(--fg);
  }
  .ck {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    font-size: var(--fs-sm);
    color: var(--fg-dim);
  }
  .q {
    flex: 0 1 220px;
    padding: 5px 10px;
    font-size: var(--fs-sm);
  }
  .grow {
    flex: 1;
  }
  .list {
    flex: 1;
    min-height: 0;
    overflow-y: auto;
    scrollbar-width: thin;
    list-style: none;
    margin: 0;
    padding: 0 18px;
  }
  .list li {
    border-bottom: 1px solid var(--seam);
  }
  /* versions in columns of their own, so a long list reads down them */
  .row {
    display: grid;
    grid-template-columns: 18px 24px minmax(0, 1fr) minmax(0, 1.5fr) 84px;
    align-items: center;
    gap: 10px;
    padding: 8px 0;
    font-size: var(--fs-sm);
    min-width: 0;
  }
  .nm {
    display: flex;
    align-items: center;
    gap: 8px;
    min-width: 0;
  }
  .on {
    font-weight: 600;
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
    min-width: 0;
  }
  .side {
    flex: none;
    font: 500 11px var(--sans);
    line-height: 18px;
    padding: 0 7px;
    border-radius: 999px;
    border: 1px solid var(--seam);
    color: var(--fg-dim);
    white-space: nowrap;
  }
  .side.client {
    color: var(--info);
    border-color: color-mix(in srgb, var(--info) 40%, transparent);
  }
  .mv {
    display: grid;
    grid-template-columns: minmax(0, 1fr) 14px minmax(0, 1fr) 40px;
    align-items: baseline;
    gap: 8px;
    min-width: 0;
  }
  code {
    font: var(--fs-xs) var(--mono);
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
    min-width: 0;
  }
  .from {
    text-align: right;
    color: var(--fg-dim);
  }
  .to {
    color: var(--ok);
  }
  .arrow {
    color: var(--fg-faint);
  }
  .ch {
    font-size: 11px;
    color: var(--fg-faint);
  }
  .ch.beta {
    color: var(--warn);
  }
  .ch.alpha {
    color: var(--danger);
  }
  .st {
    text-align: right;
    font-size: var(--fs-xs);
  }
  li.done .on,
  li.done .from {
    color: var(--fg-dim);
  }
  .held {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 6px 10px;
    padding: 0 0 10px 52px;
    font-size: var(--fs-sm);
    color: var(--danger);
  }
  .ok {
    color: var(--ok);
  }
  .quiet {
    color: var(--fg-faint);
  }
  .pad {
    padding: 18px 0;
  }
  .mu-ft {
    display: flex;
    align-items: center;
    gap: 12px;
    padding: 10px 14px 10px 18px;
    border-top: 1px solid var(--seam);
  }
  .hint {
    flex: 1;
    display: flex;
    flex-wrap: wrap;
    gap: 4px 10px;
    font-size: var(--fs-xs);
    color: var(--fg-dim);
  }
  button.ghost {
    background: transparent;
    border-color: transparent;
    box-shadow: none;
  }
  button.sm {
    font-size: var(--fs-xs);
    padding: 3px 10px;
    min-height: 0;
  }
  @media (max-width: 760px) {
    :global(.mu-dlg) {
      width: calc(100vw - 24px);
      height: calc(100dvh - 24px);
    }
    .tools,
    .list {
      padding-left: 12px;
      padding-right: 12px;
    }
    .q {
      flex: 1 1 100%;
    }
    .row {
      grid-template-columns: 18px 24px minmax(0, 1fr);
      row-gap: 4px;
    }
    .mv {
      grid-column: 3;
      display: flex;
      flex-wrap: wrap;
      gap: 2px 8px;
    }
    .from {
      text-align: left;
    }
    .st {
      grid-column: 3;
      text-align: left;
    }
    .st:empty {
      display: none;
    }
    .held {
      padding-left: 0;
    }
    .mu-ft {
      flex-wrap: wrap;
    }
    .hint {
      flex-basis: 100%;
    }
    button.primary {
      flex: 1;
    }
  }
</style>
