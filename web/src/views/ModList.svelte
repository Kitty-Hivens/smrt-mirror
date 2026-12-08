<script lang="ts">
  import { api } from '../lib/api';
  import { settle } from '../lib/motion.svelte';
  import { t } from '../lib/i18n.svelte';
  import { filenameError, say } from '../lib/validate';
  import { detailOf } from '../lib/toasts.svelte';
  import type {
    CandidateCheck,
    DeclaredMod,
    ModStatus,
    PackModStatus,
    ResolveReport,
    SourceDecl,
  } from '../lib/types';
  import ModIcon from './ModIcon.svelte';
  import Select from './ui/Select.svelte';
  import VersionPicker from './VersionPicker.svelte';

  // The pack's mods as a curator reads them: what each one is, the version it
  // is on, whether a newer build is offered, and what the dependency check
  // says about it, on the row it is about, with the one action that settles
  // it. What the config stores (a file name, a source and its ids, a slug) is
  // still here, one click into the row, because it is still what gets edited
  // when a mod is moved between publishers.
  let {
    packId,
    mods = $bindable(),
    status,
    report,
    canEdit,
    onChooseSource,
    onChangeSourceType,
    onRemove,
    onRepinned,
  }: {
    packId: string;
    mods: DeclaredMod[];
    status: PackModStatus | null;
    report: ResolveReport | null;
    canEdit: boolean;
    onChooseSource: (i: number, src: 'cache' | 'modrinth') => void;
    onChangeSourceType: (i: number, type: SourceDecl['type']) => void;
    onRemove: (i: number) => void;
    /// A row's pin moved: the caller re-reads the status once the save lands.
    onRepinned: () => void;
  } = $props();

  const SOURCE_OPTIONS = [
    { value: 'smrt_cache', label: 'cache' },
    { value: 'modrinth', label: 'modrinth' },
    { value: 'curseforge', label: 'curseforge' },
    { value: 'github', label: 'github' },
    { value: 'smrt_static', label: 'static' },
  ];

  const byFile = $derived(new Map((status?.mods ?? []).map((s) => [s.filename, s])));
  // a pin moved here since the status was read: what it moved to, until the
  // status is read again
  let moved = $state<Record<string, { label: string; channel: string; published: string }>>({});
  const view = (m: DeclaredMod): ModStatus | undefined => {
    const s = byFile.get(m.filename);
    const mv = moved[m.filename];
    if (!s || !mv) return s;
    return { ...s, version: mv.label, channel: mv.channel, published: mv.published, update: undefined };
  };
  $effect(() => {
    void status;
    moved = {};
  });

  // ── what the dependency check says, per row ──
  type Finding = { tone: 'error' | 'warn'; text: string; versions: boolean };
  const findings = $derived.by(() => {
    const out = new Map<string, Finding[]>();
    const add = (file: string, f: Finding) => out.set(file, [...(out.get(file) ?? []), f]);
    if (!report) return out;
    for (const v of report.version_issues)
      add(v.filename, {
        tone: 'error',
        text: t('ml.outsideWindow', { who: v.needed_by.join(', '), range: v.required_range, v: v.present_version }),
        versions: true,
      });
    for (const v of report.optional_version_issues)
      add(v.filename, {
        tone: 'warn',
        text: t('ml.outsideWindowOff', { who: v.needed_by.join(', '), range: v.required_range, v: v.present_version }),
        versions: true,
      });
    for (const m of report.missing)
      for (const who of m.needed_by)
        add(who, { tone: 'error', text: t('ml.missing', { what: m.target, range: m.version_range ?? '' }), versions: false });
    for (const c of report.conflicts) {
      add(c.a, { tone: 'error', text: t('ml.conflict', { other: c.b }), versions: false });
      add(c.b, { tone: 'error', text: t('ml.conflict', { other: c.a }), versions: false });
    }
    for (const c of report.optional_conflicts) {
      add(c.a, { tone: 'warn', text: t('ml.conflictOff', { other: c.b }), versions: false });
      add(c.b, { tone: 'warn', text: t('ml.conflictOff', { other: c.a }), versions: false });
    }
    for (const l of report.loader_mismatch)
      add(l.filename, { tone: 'error', text: t('ml.wrongLoader', { loaders: l.artifact_loaders.join(', ') }), versions: true });
    for (const l of report.loader_version_issues)
      add(l.filename, { tone: 'error', text: t('ml.loaderWindow', { range: l.required_range, pinned: l.pack_version }), versions: true });
    for (const g of report.mixin_gaps)
      add(g.filename, { tone: 'error', text: t('ml.mixinGap', { owner: g.owner }), versions: false });
    return out;
  });
  const worst = (file: string): 'error' | 'warn' | null => {
    const f = findings.get(file);
    if (!f?.length) return null;
    return f.some((x) => x.tone === 'error') ? 'error' : 'warn';
  };

  // ── filters ──
  type Filter = 'all' | 'error' | 'warn' | 'updates' | 'client' | 'off';
  let filter = $state<Filter>('all');
  let query = $state('');
  const count = $derived({
    error: mods.filter((m) => worst(m.filename) === 'error').length,
    warn: mods.filter((m) => worst(m.filename) === 'warn').length,
    updates: mods.filter((m) => !!view(m)?.update).length,
    client: mods.filter((m) => view(m)?.side === 'client').length,
    off: mods.filter((m) => !m.default_enabled).length,
  });
  const nameOf = (m: DeclaredMod) => view(m)?.name ?? m.filename.replace(/\.jar$/i, '');
  const rows = $derived.by(() => {
    const q = query.trim().toLowerCase();
    const keep = (m: DeclaredMod) => {
      if (q && !nameOf(m).toLowerCase().includes(q) && !m.filename.toLowerCase().includes(q)) return false;
      switch (filter) {
        case 'error':
          return worst(m.filename) === 'error';
        case 'warn':
          return worst(m.filename) === 'warn';
        case 'updates':
          return !!view(m)?.update;
        case 'client':
          return view(m)?.side === 'client';
        case 'off':
          return !m.default_enabled;
        default:
          return true;
      }
    };
    const indexed = mods.map((m, i) => ({ m, i })).filter(({ m }) => keep(m));
    // what is wrong comes first, whatever the order: it is what gets acted on
    const rank = (file: string) => (worst(file) === 'error' ? 0 : worst(file) === 'warn' ? 1 : 2);
    return indexed.sort((a, b) => rank(a.m.filename) - rank(b.m.filename));
  });

  let open = $state<string | null>(null);

  function sideChip(s: ModStatus | undefined): { cls: string; text: string } | null {
    if (!s) return null;
    if (s.required) return { cls: 'lock', text: t('ml.required') };
    if (s.side === 'client') return { cls: 'client', text: t('ml.client') };
    if (s.side === 'server') return { cls: 'server', text: t('ml.server') };
    if (s.side === 'both') return { cls: 'both', text: t('ml.both') };
    return null;
  }
  const CHANNEL: Record<string, 'catalog.ch.beta' | 'catalog.ch.alpha'> = {
    beta: 'catalog.ch.beta',
    alpha: 'catalog.ch.alpha',
  };

  // ── moving a pin ──
  function repin(file: string, pick: { version_id?: string; file_id?: number }, to: { label: string; channel: string; published: string }) {
    const m = mods.find((x) => x.filename === file);
    if (!m) return;
    if (m.source.type === 'modrinth' && pick.version_id) {
      m.source = { type: 'modrinth', project_id: m.source.project_id, version_id: pick.version_id };
    } else if (m.source.type === 'curseforge' && pick.file_id != null) {
      m.source = { type: 'curseforge', project_id: m.source.project_id, file_id: pick.file_id };
    } else {
      return;
    }
    moved[file] = to;
    onRepinned();
  }

  let picking = $state<string | null>(null);
  const pickable = (m: DeclaredMod) => m.source.type === 'modrinth' || m.source.type === 'curseforge';

  // ── the updates on offer, as a list of their own ──
  let updatesOpen = $state(false);
  let side = $state<'all' | 'client' | 'shared'>('all');
  let releasesOnly = $state(false);
  let chosen = $state<Record<string, boolean>>({});
  const offers = $derived(
    mods
      .map((m) => ({ m, s: view(m) }))
      .filter(({ s }) => !!s?.update)
      .filter(({ s }) => {
        // a mod whose side is not known is in neither half, only under all
        if (side === 'all') return true;
        if (side === 'client') return s!.side === 'client' && !s!.required;
        return s!.side === 'both' || s!.side === 'server' || !!s!.required;
      })
      .filter(({ s }) => !releasesOnly || s!.update!.channel === 'release'),
  );
  const chosenOffers = $derived(offers.filter(({ m }) => chosen[m.filename]));
  type Outcome = { state: 'checking' } | { state: 'applied' } | { state: 'held'; check: CandidateCheck } | { state: 'failed'; why: string };
  let outcomes = $state<Record<string, Outcome>>({});
  let running = $state(false);

  /// Each chosen update is fetched and judged before it is applied, a few at a
  /// time. What fits is applied; what would break something is held, with the
  /// reason, and can still be taken by hand.
  async function applyChosen() {
    if (running) return;
    running = true;
    const queue = [...chosenOffers];
    for (const { m } of queue) outcomes[m.filename] = { state: 'checking' };
    const work = async () => {
      for (let next = queue.shift(); next; next = queue.shift()) {
        const { m, s } = next;
        const up = s!.update!;
        const pick = up.version_id ? { version_id: up.version_id } : { file_id: up.file_id! };
        try {
          const check = await api.checkModVersion(packId, m.filename, pick);
          if (check.issues.length) {
            outcomes[m.filename] = { state: 'held', check };
          } else {
            repin(m.filename, pick, { label: up.label, channel: up.channel, published: up.published });
            outcomes[m.filename] = { state: 'applied' };
            chosen[m.filename] = false;
          }
        } catch (e) {
          outcomes[m.filename] = { state: 'failed', why: detailOf(e) };
        }
      }
    };
    await Promise.all([work(), work(), work()]);
    running = false;
  }

  function takeAnyway(file: string) {
    const s = mods.find((m) => m.filename === file);
    const st = s && view(s);
    if (!st?.update) return;
    const up = st.update;
    repin(file, up.version_id ? { version_id: up.version_id } : { file_id: up.file_id! }, {
      label: up.label,
      channel: up.channel,
      published: up.published,
    });
    outcomes[file] = { state: 'applied' };
  }
  const issueText = (i: CandidateCheck['issues'][number]) =>
    i.kind === 'outside_window'
      ? t('vp.outsideWindow', { who: i.other, range: i.range, v: i.present ?? '' })
      : i.kind === 'needs_version'
        ? t('vp.needsVersion', { what: i.other, range: i.range, v: i.present ?? '' })
        : t('vp.needsMissing', { what: i.other, range: i.range });
</script>

<div class="ml">
  <div class="bar">
    <div class="chips" role="group" aria-label={t('ml.filters')}>
      <button class="chip" class:on={filter === 'all'} onclick={() => (filter = 'all')}>{t('ml.all')} <b>{mods.length}</b></button>
      {#if count.error}<button class="chip err" class:on={filter === 'error'} onclick={() => (filter = 'error')}>error <b>{count.error}</b></button>{/if}
      {#if count.warn}<button class="chip wrn" class:on={filter === 'warn'} onclick={() => (filter = 'warn')}>warn <b>{count.warn}</b></button>{/if}
      {#if count.updates}<button class="chip" class:on={filter === 'updates'} onclick={() => (filter = 'updates')}>{t('ml.updates')} <b>{count.updates}</b></button>{/if}
      {#if count.client}<button class="chip" class:on={filter === 'client'} onclick={() => (filter = 'client')}>{t('ml.clientOnly')} <b>{count.client}</b></button>{/if}
      {#if count.off}<button class="chip" class:on={filter === 'off'} onclick={() => (filter = 'off')}>{t('ml.off')} <b>{count.off}</b></button>{/if}
    </div>
    <input class="search" bind:value={query} placeholder={t('ml.search')} aria-label={t('ml.search')} />
  </div>

  {#if status?.unanswered.length}
    <p class="note">{t('ml.unanswered', { who: status.unanswered.join(', ') })}</p>
  {/if}

  {#if count.updates}
    <div class="upd" class:open={updatesOpen}>
      <button class="upd-hd" onclick={() => (updatesOpen = !updatesOpen)} aria-expanded={updatesOpen}>
        <span class="chev" aria-hidden="true"></span>
        <span>{t('ml.available')} <b>{count.updates}</b></span>
        <span class="quiet">{t('ml.availableHint')}</span>
      </button>
      {#if updatesOpen}
        <div class="upd-body">
          <div class="upd-tools">
            <div class="seg" role="group" aria-label={t('ml.side')}>
              <button class:on={side === 'all'} onclick={() => (side = 'all')}>{t('ml.sideAll')}</button>
              <button class:on={side === 'client'} onclick={() => (side = 'client')}>{t('ml.sideClient')}</button>
              <button class:on={side === 'shared'} onclick={() => (side = 'shared')}>{t('ml.sideShared')}</button>
            </div>
            <label class="ck"><input type="checkbox" bind:checked={releasesOnly} /> {t('ml.releasesOnly')}</label>
            <span class="grow"></span>
            <button class="sm" onclick={() => offers.forEach(({ m }) => (chosen[m.filename] = true))}>{t('ml.pickAll')}</button>
            <button class="sm" onclick={() => (chosen = {})}>{t('ml.pickNone')}</button>
            <button class="sm primary" disabled={!canEdit || running || chosenOffers.length === 0} onclick={applyChosen}>
              {running ? t('ml.applying') : t('ml.apply', { n: chosenOffers.length })}
            </button>
          </div>
          <ul class="offers">
            {#each offers as { m, s } (m.filename)}
              {@const chip = sideChip(s)}
              {@const out = outcomes[m.filename]}
              <li>
                <label class="offer">
                  <input type="checkbox" bind:checked={chosen[m.filename]} disabled={running} />
                  <ModIcon name={nameOf(m)} iconUrl={m.display?.icon_url} source={m.source} size={22} mono />
                  <span class="who2">
                    <span class="on">{nameOf(m)}</span>
                    {#if chip}<span class="side {chip.cls}">{chip.text}</span>{/if}
                  </span>
                  <span class="mv">
                    <code class="from" title={s!.version}>{s!.version}</code>
                    <span class="arrow" aria-hidden="true">→</span>
                    <code class="to" title={s!.update!.label}>{s!.update!.label}</code>
                    <span class="ch {s!.update!.channel}">{CHANNEL[s!.update!.channel] ? t(CHANNEL[s!.update!.channel]) : ''}</span>
                  </span>
                </label>
                {#if out?.state === 'checking'}
                  <div class="out quiet">{t('vp.checking')}</div>
                {:else if out?.state === 'held'}
                  <div class="out held">
                    {#each out.check.issues as i}<span>{issueText(i)}</span>{/each}
                    <button class="sm" onclick={() => takeAnyway(m.filename)}>{t('ml.takeAnyway')}</button>
                  </div>
                {:else if out?.state === 'failed'}
                  <div class="out held">{t('vp.checkFailed', { why: out.why })}</div>
                {/if}
              </li>
            {/each}
            {#if offers.length === 0}<li class="quiet pad">{t('ml.noOffers')}</li>{/if}
          </ul>
        </div>
      {/if}
    </div>
  {/if}

  <div class="list">
    {#each rows as { m, i } (m)}
      {@const s = view(m)}
      {@const chip = sideChip(s)}
      {@const fs = findings.get(m.filename) ?? []}
      {@const w = worst(m.filename)}
      <div class="row" class:error={w === 'error'} class:warn={w === 'warn'} class:dim={!m.default_enabled} animate:settle>
        <ModIcon name={nameOf(m)} iconUrl={m.display?.icon_url} source={m.source} size={32} mono />
        <button class="who" onclick={() => (open = open === m.filename ? null : m.filename)} aria-expanded={open === m.filename}>
          <span class="name">{nameOf(m)}</span>
          <span class="file">
            <span class="fn">{m.filename}</span>
            {#if chip}<span class="side {chip.cls}">{chip.text}</span>{/if}
            {#if m.pulled}<span class="side">{t('ml.pulled')}</span>{/if}
          </span>
        </button>
        <span class="ver">
          {#if s?.version}
            <code title={s.version}>{s.version}</code>
            {#if s.channel && CHANNEL[s.channel]}<span class="ch {s.channel}">{t(CHANNEL[s.channel])}</span>{/if}
          {:else if !status}
            <span class="quiet">…</span>
          {/if}
        </span>
        <span class="next">
          {#if s?.update}
            <button class="nchip" disabled={!canEdit} title={t('vp.upgrade', { v: s.update.label })} onclick={() => (picking = m.filename)}>
              {t('ml.to')} <code>{s.update.label}</code>{#if CHANNEL[s.update.channel]}<span class="ch">{t(CHANNEL[s.update.channel])}</span>{/if}
            </button>
          {:else if s?.update_checked && s.version}
            <span class="quiet">{t('ml.newest')}</span>
          {/if}
        </span>
        {#if pickable(m)}
          <button class="iconbtn" title={t('vp.title')} aria-label={t('vp.title')} onclick={() => (picking = m.filename)}>
            <svg width="18" height="18" viewBox="0 0 18 18" aria-hidden="true"><path d="M3 6h11m0 0-3-3m3 3-3 3M15 12H4m0 0 3-3m-3 3 3 3" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" /></svg>
          </button>
        {:else}
          <span></span>
        {/if}
        <label class="sw" title={s?.required ? t('ml.requiredHint') : t('pe.defHint')}>
          <input type="checkbox" bind:checked={m.default_enabled} aria-label={t('pe.def')} />
          <span class="track" aria-hidden="true"></span>
        </label>

        {#each fs as f}
          <div class="why {f.tone}">
            <span class="lbl">{f.tone}</span>
            <span>{f.text}</span>
            {#if f.versions && pickable(m) && canEdit}
              <button class="sm fix" onclick={() => (picking = m.filename)}>{t('ml.pickVersion')}</button>
            {/if}
          </div>
        {/each}

        {#if open === m.filename}
          <div class="detail">
            <label class="f wide">
              <span>{t('pe.filename')}</span>
              <input
                class="mono"
                class:bad={!!filenameError(m.filename)}
                bind:value={m.filename}
                aria-invalid={!!filenameError(m.filename)}
                title={say(filenameError(m.filename)) ?? ''}
              />
            </label>
            <div class="f">
              <span>{t('pe.source')}</span>
              <Select compact full value={m.source.type} options={SOURCE_OPTIONS} ariaLabel={t('pe.source')} onChange={(v) => onChangeSourceType(i, v as SourceDecl['type'])} />
            </div>
            <label class="f">
              <span>{t('pe.slug')}</span>
              <input class="mono" bind:value={m.slug} placeholder={t('pe.unset')} title={t('pe.slugHint')} />
            </label>
            <div class="f ref">
              <span>{t('ml.ref')}</span>
              <div class="refrow">
                {#if m.source.type === 'smrt_cache'}
                  <button class="sm" onclick={() => onChooseSource(i, 'cache')}>{t('pe.choose')}</button>
                  <code class="faint">{m.source.sha1 ? m.source.sha1.slice(0, 12) : t('pe.unset')}</code>
                {:else if m.source.type === 'modrinth'}
                  <button class="sm" onclick={() => onChooseSource(i, 'modrinth')}>{t('pe.choose')}</button>
                  <code class="faint">{m.source.project_id || t('pe.unset')}</code>
                {:else if m.source.type === 'curseforge'}
                  <input class="mono" type="number" bind:value={m.source.project_id} placeholder="project_id" aria-label={t('pe.projectId')} />
                  <input class="mono" type="number" bind:value={m.source.file_id} placeholder="file_id" aria-label={t('pe.fileId')} />
                {:else if m.source.type === 'github'}
                  <input class="mono" bind:value={m.source.repo} placeholder="owner/name" aria-label={t('pe.repo')} />
                  <input class="mono" bind:value={m.source.tag} placeholder="tag" aria-label={t('pe.tag')} />
                  <input class="mono" bind:value={m.source.asset} placeholder="asset" aria-label={t('pe.asset')} />
                {:else}
                  <input class="mono" bind:value={m.source.rel_path} placeholder="rel_path" aria-label={t('pe.relPath')} />
                {/if}
              </div>
            </div>
            <div class="dactions">
              {#if pickable(m)}<button class="sm" onclick={() => (picking = m.filename)}>{t('ml.pickVersion')}</button>{/if}
              <button class="sm del" onclick={() => onRemove(i)}>{t('ml.remove')}</button>
            </div>
          </div>
        {/if}
      </div>
    {/each}
    {#if mods.length === 0}
      <div class="quiet pad">{t('pe.noMods')}</div>
    {:else if rows.length === 0}
      <div class="quiet pad">{t('ml.nothingMatches')}</div>
    {/if}
  </div>
</div>

{#if picking}
  {@const m = mods.find((x) => x.filename === picking)}
  {#if m}
    <VersionPicker
      {packId}
      mod={m}
      status={view(m) ?? null}
      canCheck={canEdit}
      onClose={() => (picking = null)}
      onPick={(pick) => {
        // the label of what was picked comes from the listing the picker read,
        // and the row shows it from there until the status is read again
        const file = m.filename;
        picking = null;
        api
          .modVersions(packId, file)
          .then((list) => {
            const v = list.find((x) => (pick.version_id ? x.version_id === pick.version_id : x.file_id === pick.file_id));
            repin(file, pick, { label: v?.label ?? '', channel: v?.channel ?? '', published: v?.published ?? '' });
          })
          .catch(() => repin(file, pick, { label: '', channel: '', published: '' }));
      }}
    />
  {/if}
{/if}

<style>
  .ml {
    margin-top: var(--space-3);
    display: flex;
    flex-direction: column;
    gap: var(--space-3);
  }
  .bar {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: var(--space-2) var(--space-3);
  }
  .chips {
    display: flex;
    flex-wrap: wrap;
    gap: 6px;
  }
  .chip {
    display: inline-flex;
    align-items: baseline;
    gap: 7px;
    padding: 4px 11px;
    min-height: 0;
    border-radius: 999px;
    border: 1px solid var(--seam);
    background: transparent;
    box-shadow: none;
    font: 400 var(--fs-sm) var(--sans);
    color: var(--fg-dim);
  }
  .chip b {
    font-weight: 600;
    color: var(--fg);
    font-variant-numeric: tabular-nums;
  }
  .chip.on {
    background: var(--panel-3);
    color: var(--fg);
    border-color: var(--seam-bright);
  }
  .chip.err,
  .chip.err b {
    color: var(--danger);
  }
  .chip.err {
    border-color: color-mix(in srgb, var(--danger) 40%, transparent);
  }
  .chip.wrn,
  .chip.wrn b {
    color: var(--warn);
  }
  .chip.wrn {
    border-color: color-mix(in srgb, var(--warn) 40%, transparent);
  }
  .search {
    flex: 0 1 260px;
    margin-left: auto;
    padding: 5px 10px;
    font-size: var(--fs-sm);
  }
  .note {
    margin: 0;
    font-size: var(--fs-sm);
    color: var(--warn);
  }

  /* the updates on offer: one line, opened into a list of its own */
  .upd {
    border-radius: var(--radius-md);
    background: var(--panel-2);
  }
  .upd-hd {
    width: 100%;
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: 8px var(--space-3);
    padding: 10px 14px;
    border: none;
    background: transparent;
    box-shadow: none;
    min-height: 0;
    text-align: left;
    font: 400 var(--fs-sm) var(--sans);
    color: var(--fg);
  }
  .upd-hd b {
    font-weight: 650;
  }
  .chev {
    width: 6px;
    height: 6px;
    border-right: 1.5px solid currentColor;
    border-bottom: 1.5px solid currentColor;
    transform: rotate(-45deg);
    transition: transform var(--dur-enter) var(--ease-out);
  }
  .upd.open .chev {
    transform: rotate(45deg);
  }
  .upd-body {
    padding: 0 14px 12px;
  }
  .upd-tools {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: var(--space-2) var(--space-3);
    padding: 4px 0 10px;
    border-bottom: 1px solid var(--seam);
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
  .grow {
    flex: 1;
  }
  .offers {
    list-style: none;
    margin: 0;
    padding: 0;
    max-height: 420px;
    overflow-y: auto;
    scrollbar-width: thin;
  }
  .offers li {
    border-bottom: 1px solid var(--seam);
  }
  /* versions in columns of their own, so a long list reads down them */
  .offer {
    display: grid;
    grid-template-columns: 18px 22px minmax(0, 1fr) minmax(0, 1.5fr);
    align-items: center;
    gap: 10px;
    padding: 7px 2px;
    font-size: var(--fs-sm);
    min-width: 0;
  }
  .who2 {
    display: flex;
    align-items: center;
    gap: 8px;
    min-width: 0;
  }
  .offer .on {
    font-weight: 600;
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
    min-width: 0;
  }
  .mv {
    display: grid;
    grid-template-columns: minmax(0, 1fr) 14px minmax(0, 1fr) 40px;
    align-items: baseline;
    gap: 8px;
    min-width: 0;
  }
  .offer code {
    font: var(--fs-xs) var(--mono);
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
    min-width: 0;
  }
  .offer .from {
    text-align: right;
    color: var(--fg-dim);
  }
  .offer .to {
    color: var(--ok);
  }
  .arrow {
    color: var(--fg-faint);
  }
  .out {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 6px 10px;
    padding: 0 2px 8px 34px;
    font-size: var(--fs-sm);
  }
  .out.held {
    color: var(--danger);
  }

  /* one mod */
  .list {
    border-top: 1px solid var(--seam);
  }
  .row {
    position: relative;
    display: grid;
    grid-template-columns: 32px minmax(0, 2.2fr) minmax(0, 1.3fr) minmax(0, 1.5fr) 30px 40px;
    align-items: center;
    gap: var(--space-3);
    padding: 9px 4px 9px 10px;
    border-bottom: 1px solid var(--seam);
  }
  .row.error::before,
  .row.warn::before {
    content: '';
    position: absolute;
    left: 0;
    top: 8px;
    bottom: 8px;
    width: 3px;
    border-radius: 3px;
    background: var(--danger);
  }
  .row.warn::before {
    background: var(--warn);
  }
  .row.dim .name {
    color: var(--fg-dim);
  }
  .who {
    display: flex;
    flex-direction: column;
    align-items: flex-start;
    min-width: 0;
    padding: 0;
    border: none;
    background: transparent;
    box-shadow: none;
    min-height: 0;
    text-align: left;
    color: inherit;
    cursor: pointer;
  }
  .name {
    max-width: 100%;
    font: 600 var(--fs-md) var(--sans);
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .file {
    display: flex;
    align-items: center;
    gap: 8px;
    max-width: 100%;
    margin-top: 1px;
    font: var(--fs-xs) var(--mono);
    color: var(--fg-faint);
  }
  .fn {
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
  .ver {
    display: flex;
    align-items: baseline;
    gap: 8px;
    min-width: 0;
  }
  .ver code {
    font: var(--fs-sm) var(--mono);
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
    min-width: 0;
  }
  .ch {
    flex: none;
    font-size: 11px;
    color: var(--fg-faint);
  }
  .ch.beta {
    color: var(--warn);
  }
  .ch.alpha {
    color: var(--danger);
  }
  .next {
    display: flex;
    align-items: center;
    min-width: 0;
  }
  .nchip {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    max-width: 100%;
    min-height: 0;
    padding: 3px 10px;
    border: none;
    border-radius: 999px;
    box-shadow: none;
    background: var(--ok-soft);
    color: var(--ok);
    font: 600 var(--fs-xs) var(--sans);
    white-space: nowrap;
    overflow: hidden;
  }
  .nchip code {
    font: var(--fs-xs) var(--mono);
    color: inherit;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .nchip .ch {
    color: inherit;
    opacity: 0.8;
  }
  .quiet {
    color: var(--fg-faint);
    font-size: var(--fs-xs);
  }
  .iconbtn {
    width: 30px;
    height: 30px;
    display: grid;
    place-items: center;
    padding: 0;
    min-height: 0;
    border: none;
    background: transparent;
    box-shadow: none;
    border-radius: var(--radius-sm);
    color: var(--fg-dim);
  }
  .iconbtn:hover {
    background: var(--panel-3);
    color: var(--fg);
  }
  /* the install default, as the switch a player sees */
  .sw {
    position: relative;
    width: 34px;
    height: 20px;
    cursor: pointer;
  }
  .sw input {
    position: absolute;
    opacity: 0;
    inset: 0;
    margin: 0;
    cursor: pointer;
  }
  .track {
    position: absolute;
    inset: 0;
    border-radius: 999px;
    background: var(--seam-bright);
    transition: background var(--dur-state) var(--ease-out);
  }
  .track::after {
    content: '';
    position: absolute;
    top: 3px;
    left: 3px;
    width: 14px;
    height: 14px;
    border-radius: 50%;
    background: var(--panel);
    transition: left var(--dur-state) var(--ease-out);
  }
  .sw input:checked + .track {
    background: var(--ok);
  }
  .sw input:checked + .track::after {
    left: 17px;
  }
  .sw input:focus-visible + .track {
    box-shadow: var(--ring);
  }

  .why {
    grid-column: 2 / -1;
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 6px var(--space-3);
    font-size: var(--fs-sm);
    color: var(--fg-dim);
  }
  .why .lbl {
    font-size: var(--fs-xs);
    font-weight: 650;
    color: var(--danger);
  }
  .why.warn .lbl {
    color: var(--warn);
  }
  button.sm {
    padding: 3px 10px;
    font-size: var(--fs-xs);
    min-height: 0;
  }
  button.fix {
    background: var(--danger-soft);
    color: var(--danger);
    border-color: color-mix(in srgb, var(--danger) 45%, transparent);
  }
  .why.warn button.fix {
    background: var(--warn-soft);
    color: var(--warn);
    border-color: color-mix(in srgb, var(--warn) 45%, transparent);
  }

  .detail {
    grid-column: 2 / -1;
    display: grid;
    grid-template-columns: repeat(4, minmax(0, 1fr));
    gap: var(--space-3);
    margin-top: 6px;
    padding: var(--space-3);
    border-radius: var(--radius-md);
    background: var(--panel-2);
  }
  .f {
    display: flex;
    flex-direction: column;
    gap: 4px;
    min-width: 0;
    font-size: var(--fs-xs);
    color: var(--fg-dim);
  }
  .f.wide {
    grid-column: span 2;
  }
  .f.ref {
    grid-column: span 2;
  }
  .f input {
    font-size: var(--fs-sm);
    padding: 5px 7px;
  }
  .refrow {
    display: flex;
    align-items: center;
    gap: var(--space-2);
    min-width: 0;
  }
  .refrow input {
    flex: 1 1 0;
    min-width: 0;
  }
  .refrow code {
    font-size: var(--fs-xs);
    overflow: hidden;
    text-overflow: ellipsis;
  }
  input.bad {
    border-color: var(--danger);
  }
  .dactions {
    grid-column: span 2;
    align-self: end;
    display: flex;
    justify-content: flex-end;
    gap: var(--space-2);
  }
  button.del {
    color: var(--danger);
    border-color: color-mix(in srgb, var(--danger) 35%, transparent);
    background: transparent;
  }
  .pad {
    padding: var(--space-3);
  }

  @container view (max-width: 760px) {
    .search {
      flex: 1 1 100%;
      margin-left: 0;
    }
    .row {
      grid-template-columns: 32px minmax(0, 1fr) auto 40px;
      row-gap: 6px;
    }
    .ver {
      grid-column: 2 / 3;
      grid-row: 2;
    }
    .next {
      grid-column: 2 / -1;
      grid-row: 3;
    }
    .next:empty {
      display: none;
    }
    .iconbtn {
      grid-column: 3;
      grid-row: 1;
    }
    .sw {
      grid-column: 4;
      grid-row: 1;
    }
    .why,
    .detail {
      grid-column: 1 / -1;
    }
    .detail {
      grid-template-columns: 1fr;
    }
    .f.wide,
    .f.ref,
    .dactions {
      grid-column: auto;
    }
    .offer {
      grid-template-columns: 18px 22px minmax(0, 1fr);
      row-gap: 4px;
    }
    .mv {
      grid-column: 3;
      display: flex;
      flex-wrap: wrap;
      gap: 2px 8px;
    }
    .offer .from {
      text-align: left;
    }
  }
</style>
