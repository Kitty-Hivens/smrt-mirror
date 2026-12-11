<script lang="ts">
  import { Dialog } from 'bits-ui';
  import { api } from '../lib/api';
  import { t, i18n } from '../lib/i18n.svelte';
  import { renderMarkdown } from '../lib/markdown';
  import { detailOf } from '../lib/toasts.svelte';
  import type { CandidateCheck, DeclaredMod, ModStatus, ModVersion } from '../lib/types';
  import ModIcon from './ModIcon.svelte';

  // Which build of one mod the pack should pin: the list on the left answers
  // "which one", the pane on the right "why", and the one action at the bottom
  // says where the pick moves the pack: forward, back or sideways.
  //
  // What the mirror can add to that is whether the build fits the rest of the
  // pack: a build is fetched and read when it is selected, and what it would
  // break is said before it is chosen rather than found by the next check.
  let {
    packId,
    mod,
    status,
    canCheck,
    onPick,
    onClose,
  }: {
    packId: string;
    mod: DeclaredMod;
    status: ModStatus | null;
    /// Reading a build costs a download, so only an editor may ask for it.
    canCheck: boolean;
    onPick: (pick: { version_id?: string; file_id?: number }) => void;
    onClose: () => void;
  } = $props();

  let versions = $state<ModVersion[] | null>(null);
  let failed = $state('');
  let query = $state('');
  let showIncompatible = $state(false);
  let selectedKey = $state<string | null>(null);
  let checks = $state<Record<string, CandidateCheck | 'pending' | { error: string }>>({});

  const keyOf = (v: ModVersion) => v.version_id ?? String(v.file_id);
  const title = $derived(status?.name ?? mod.filename.replace(/\.jar$/i, ''));

  $effect(() => {
    const id = packId;
    const file = mod.filename;
    api
      .modVersions(id, file)
      .then((list) => {
        versions = list;
        // open on the build the pack is on, so the reader starts from where they stand
        const first = list.find((v) => v.current) ?? list.find((v) => v.compatible) ?? list[0];
        selectedKey = first ? keyOf(first) : null;
      })
      .catch((e) => (failed = detailOf(e)));
  });

  const hidden = $derived((versions ?? []).filter((v) => !v.compatible && !v.current).length);
  const shown = $derived(
    (versions ?? [])
      .filter((v) => showIncompatible || v.compatible || v.current)
      .filter((v) => !query.trim() || v.label.toLowerCase().includes(query.trim().toLowerCase())),
  );
  const newest = $derived((versions ?? []).find((v) => v.compatible));
  const current = $derived((versions ?? []).find((v) => v.current) ?? null);
  const selected = $derived((versions ?? []).find((v) => keyOf(v) === selectedKey) ?? null);

  // a query that hides the selection would leave the pane describing a row the
  // reader cannot see; follow the filter instead
  $effect(() => {
    if (shown.length && !shown.some((v) => keyOf(v) === selectedKey)) selectedKey = keyOf(shown[0]);
  });

  // Read the selected build, once per build, a moment after it is settled on:
  // arrowing through the list should not fetch every jar on the way.
  $effect(() => {
    const v = selected;
    if (!v || v.current || !canCheck) return;
    const key = keyOf(v);
    if (checks[key]) return;
    const timer = setTimeout(() => {
      checks[key] = 'pending';
      api
        .checkModVersion(packId, mod.filename, v.version_id ? { version_id: v.version_id } : { file_id: v.file_id! })
        .then((r) => (checks[key] = r))
        .catch((e) => (checks[key] = { error: detailOf(e) }));
    }, 450);
    return () => clearTimeout(timer);
  });
  const check = $derived(selected ? checks[keyOf(selected)] : undefined);

  function when(rfc: string): string {
    const d = new Date(rfc);
    if (Number.isNaN(d.getTime())) return rfc;
    return d.toLocaleString(i18n.locale, { dateStyle: 'medium', timeStyle: 'short' });
  }
  function size(n: number | undefined): string {
    if (!n) return '';
    return n >= 1e6 ? `${(n / 1e6).toFixed(1)} ${t('catalog.mb')}` : `${Math.max(1, Math.round(n / 1e3))} ${t('catalog.kb')}`;
  }
  const CHANNEL: Record<string, 'catalog.ch.release' | 'catalog.ch.beta' | 'catalog.ch.alpha'> = {
    release: 'catalog.ch.release',
    beta: 'catalog.ch.beta',
    alpha: 'catalog.ch.alpha',
  };
  const channelLabel = (c: string) => (CHANNEL[c] ? t(CHANNEL[c]) : c);

  /// Where the pick moves the pack, said on the one button that does it.
  const action = $derived.by(() => {
    if (!selected) return '';
    if (selected.current) return t('vp.current');
    const label = selected.label;
    if (!current) return t('vp.switch', { v: label });
    if (selected.published > current.published) return t('vp.upgrade', { v: label });
    if (selected.published < current.published) return t('vp.rollback', { v: label });
    return t('vp.switch', { v: label });
  });

  function confirm() {
    if (!selected || selected.current) return;
    onPick(selected.version_id ? { version_id: selected.version_id } : { file_id: selected.file_id! });
  }

  function onOpenChange(open: boolean) {
    if (!open) onClose();
  }
</script>

<Dialog.Root open {onOpenChange}>
  <Dialog.Overlay class="dlg-scrim" />
  <Dialog.Content class="vp-dlg">
    <div class="vp-hd">
      <ModIcon name={title} source={mod.source} size={40} mono />
      <div class="who">
        <Dialog.Title class="vp-title">{t('vp.title')}</Dialog.Title>
        <div class="sub">{title}</div>
      </div>
      <button class="x" onclick={onClose} aria-label={t('common.close')}>
        <svg width="14" height="14" viewBox="0 0 14 14" aria-hidden="true"><path d="M2 2l10 10M12 2 2 12" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" /></svg>
      </button>
    </div>

    <div class="vp-body">
      <div class="rail">
        {#if (versions?.length ?? 0) > 8}
          <input class="q" bind:value={query} placeholder={t('vp.search')} aria-label={t('vp.search')} />
        {/if}
        <div class="vlist" role="listbox" aria-label={t('vp.title')}>
          {#if !versions && !failed}
            <div class="quiet pad">{t('vp.loading')}</div>
          {/if}
          {#each shown as v (keyOf(v))}
            <button
              class="vrow"
              class:on={keyOf(v) === selectedKey}
              class:off={!v.compatible}
              role="option"
              aria-selected={keyOf(v) === selectedKey}
              onclick={() => (selectedKey = keyOf(v))}
            >
              <span class="sq {v.channel}" aria-hidden="true"></span>
              <span class="l" title={v.label}>{v.label}</span>
              {#if v.current}<span class="tag cur">{t('vp.currentTag')}</span>
              {:else if newest && keyOf(v) === keyOf(newest)}<span class="tag">{t('vp.latestTag')}</span>{/if}
              {#if !v.compatible}<span class="no" title={t('vp.incompatible')}>!</span>{/if}
            </button>
          {/each}
        </div>
        {#if hidden > 0}
          <div class="fold">
            <button class="ghost sm" onclick={() => (showIncompatible = !showIncompatible)}>
              {showIncompatible ? t('vp.hideIncompatible') : t('vp.showIncompatible', { n: hidden })}
            </button>
          </div>
        {/if}
      </div>

      <div class="det">
        {#if failed}
          <div class="pad err">{failed}</div>
        {:else if selected}
          <div class="det-hd">
            <div class="top">
              <span class="big" title={selected.label}>{selected.label}</span>
              <span class="chan {selected.channel}">{channelLabel(selected.channel)}</span>
              <span class="date">{when(selected.published)}</span>
            </div>
            <div class="facts">
              {[selected.game_versions.slice(0, 6).join(', '), selected.loaders.join(', '), size(selected.size_bytes)]
                .filter(Boolean)
                .join('  ·  ')}
            </div>
            {#if !selected.compatible}
              <div class="warnline">{t('vp.incompatible')}</div>
            {/if}
            {#if !selected.current && canCheck}
              <div class="check" aria-live="polite">
                {#if !check || check === 'pending'}
                  <span class="quiet">{t('vp.checking')}</span>
                {:else if 'error' in check}
                  <span class="quiet">{t('vp.checkFailed', { why: check.error })}</span>
                {:else if check.issues.length === 0}
                  <span class="ok">{t('vp.fits')}</span>
                {:else}
                  <ul class="issues">
                    {#each check.issues as i}
                      <li>
                        {#if i.kind === 'outside_window'}
                          {t('vp.outsideWindow', { who: i.other, range: i.range, v: i.present ?? '' })}
                        {:else if i.kind === 'needs_version'}
                          {t('vp.needsVersion', { what: i.other, range: i.range, v: i.present ?? '' })}
                        {:else}
                          {t('vp.needsMissing', { what: i.other, range: i.range })}
                        {/if}
                      </li>
                    {/each}
                  </ul>
                {/if}
              </div>
            {/if}
          </div>
          <div class="notes">
            {#if selected.changelog}
              <!-- renderMarkdown escapes the author's markup -->
              {@html renderMarkdown(selected.changelog)}
            {:else}
              <div class="quiet center">{t('vp.noNotes')}</div>
            {/if}
          </div>
        {/if}
      </div>
    </div>

    <div class="vp-ft">
      <span class="hint">{t('vp.hint')}</span>
      <button class="ghost" onclick={onClose}>{t('vp.cancel')}</button>
      <button class="primary" disabled={!selected || selected.current} onclick={confirm}>{action}</button>
    </div>
  </Dialog.Content>
</Dialog.Root>

<style>
  :global(.vp-dlg) {
    position: fixed;
    top: 50%;
    left: 50%;
    transform: translate(-50%, -50%);
    z-index: 61;
    width: min(928px, calc(100vw - 96px));
    height: min(560px, calc(100dvh - 96px));
    display: flex;
    flex-direction: column;
    background: var(--panel);
    border: 1px solid var(--seam-bright);
    border-radius: var(--radius-lg);
    box-shadow: var(--shadow-pop);
    overflow: hidden;
  }
  .vp-hd {
    display: flex;
    align-items: center;
    gap: 12px;
    padding: 12px 12px 12px 16px;
    border-bottom: 1px solid var(--seam);
  }
  .who {
    flex: 1;
    min-width: 0;
  }
  :global(.vp-title) {
    font-size: var(--fs-md);
    font-weight: 700;
    margin: 0;
  }
  .sub {
    font-size: var(--fs-xs);
    color: var(--fg-dim);
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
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
  .vp-body {
    flex: 1;
    min-height: 0;
    display: grid;
    grid-template-columns: 300px minmax(0, 1fr);
  }
  .rail {
    position: relative;
    display: flex;
    flex-direction: column;
    min-height: 0;
    background: var(--panel-2);
  }
  .q {
    width: auto;
    margin: 12px 12px 6px;
    font-size: var(--fs-sm);
  }
  .vlist {
    flex: 1;
    min-height: 0;
    overflow-y: auto;
    scrollbar-width: thin;
    padding: 4px 10px 60px;
    display: flex;
    flex-direction: column;
    gap: 2px;
  }
  .vrow {
    flex: none;
    height: 38px;
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 0 10px;
    border: none;
    border-radius: var(--radius-sm);
    background: transparent;
    box-shadow: none;
    min-height: 0;
    font: var(--fs-sm) var(--sans);
    color: var(--fg);
    text-align: left;
  }
  .vrow:hover {
    background: var(--panel-3);
  }
  .vrow.on {
    background: color-mix(in srgb, var(--accent) 18%, transparent);
    font-weight: 600;
  }
  .vrow.off .l {
    color: var(--fg-faint);
  }
  .sq {
    width: 8px;
    height: 8px;
    flex: none;
    border-radius: 2px;
    background: var(--ok);
  }
  .sq.beta {
    background: var(--warn);
  }
  .sq.alpha {
    background: var(--danger);
  }
  .l {
    flex: 1;
    min-width: 0;
    font-family: var(--mono);
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .tag {
    flex: none;
    font-size: 11px;
    font-weight: 500;
    line-height: 18px;
    padding: 0 7px;
    border-radius: 999px;
    background: var(--panel-3);
    color: var(--fg-dim);
  }
  .tag.cur {
    background: var(--ok-soft);
    color: var(--ok);
  }
  .no {
    flex: none;
    color: var(--warn);
    font-weight: 700;
  }
  .fold {
    position: absolute;
    left: 0;
    right: 0;
    bottom: 0;
    height: 64px;
    display: flex;
    align-items: flex-end;
    justify-content: center;
    padding-bottom: 10px;
    background: linear-gradient(transparent, var(--panel-2) 70%);
  }
  .det {
    display: flex;
    flex-direction: column;
    min-height: 0;
    border-left: 1px solid var(--seam);
  }
  .det-hd {
    display: flex;
    flex-direction: column;
    gap: 6px;
    padding: 14px 18px;
    border-bottom: 1px solid var(--seam);
  }
  .top {
    display: flex;
    align-items: center;
    gap: 10px;
    min-width: 0;
  }
  .big {
    flex: 1;
    min-width: 0;
    font: 700 var(--fs-lg) var(--mono);
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .chan {
    flex: none;
    font-size: 11px;
    line-height: 20px;
    padding: 0 8px;
    border-radius: 999px;
    background: var(--panel-3);
    color: var(--fg-dim);
  }
  .chan.beta {
    background: var(--warn-soft);
    color: var(--warn);
  }
  .chan.alpha {
    background: var(--danger-soft);
    color: var(--danger);
  }
  .date {
    flex: none;
    font-size: var(--fs-sm);
  }
  .facts {
    font-size: var(--fs-sm);
    color: var(--fg-dim);
  }
  .warnline {
    font-size: var(--fs-sm);
    color: var(--warn);
  }
  .check {
    font-size: var(--fs-sm);
  }
  .ok {
    color: var(--ok);
  }
  .issues {
    margin: 0;
    padding-left: 18px;
    color: var(--danger);
  }
  .notes {
    flex: 1;
    min-height: 0;
    overflow-y: auto;
    scrollbar-width: thin;
    padding: 14px 18px;
    font-size: var(--fs-sm);
    line-height: 1.6;
  }
  .notes :global(ul) {
    padding-left: 18px;
    margin: 0.4em 0;
  }
  .notes :global(:first-child) {
    margin-top: 0;
  }
  .quiet {
    color: var(--fg-faint);
  }
  .pad {
    padding: 14px;
  }
  .center {
    height: 100%;
    display: grid;
    place-items: center;
  }
  .err {
    color: var(--danger);
    font-size: var(--fs-sm);
  }
  .vp-ft {
    display: flex;
    align-items: center;
    gap: 12px;
    padding: 10px 14px;
    border-top: 1px solid var(--seam);
  }
  .hint {
    flex: 1;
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
  button.primary {
    max-width: 50%;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  @media (max-width: 760px) {
    :global(.vp-dlg) {
      width: calc(100vw - 24px);
      height: calc(100dvh - 24px);
    }
    .vp-body {
      grid-template-columns: 1fr;
      grid-template-rows: minmax(0, 1fr) minmax(0, 1fr);
    }
    .det {
      border-left: none;
      border-top: 1px solid var(--seam);
    }
    .vp-ft {
      flex-wrap: wrap;
    }
    .hint {
      flex-basis: 100%;
    }
    button.primary {
      flex: 1;
      max-width: none;
    }
  }
</style>
