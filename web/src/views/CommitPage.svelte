<script lang="ts">
  // One checkpoint, in full: what it recorded, who declared it, what shipped
  // out of it, and the two things anyone wants from an old state -- build it,
  // or put it back.
  //
  // A place rather than a panel (ADR 0005): it has an address, back leaves it,
  // and the link is the answer to "which state is 0.1.31?".
  import { api } from '../lib/api';
  import { notifyFail, toasts } from '../lib/toasts.svelte';
  import { changeWords, i18n, t } from '../lib/i18n.svelte';
  import Skeleton from './ui/Skeleton.svelte';
  import { dialogs } from '../lib/dialogs.svelte';
  import { href, plainClick, route } from '../lib/route.svelte';
  import { tally } from '../lib/changes';
  import ChangeList from './ChangeList.svelte';
  import TabStrip from './ui/TabStrip.svelte';
  import type { CommitDiff, CommitLogEntry, ConfigChange } from '../lib/types';

  let {
    packId,
    commitId,
    building = false,
    onBuildCommit,
    onChanged,
  }: {
    packId: string;
    commitId: string;
    /// Whether a build of this pack is already running. Starting a second one
    /// from here would publish the same pack twice over.
    building?: boolean;
    onBuildCommit: (commitId: string) => void;
    onChanged: () => void;
  } = $props();

  let commit = $state<CommitLogEntry | null>(null);
  let diff = $state<CommitDiff | null>(null);
  let loading = $state(true);
  let failed = $state(false);
  let working = $state(false);
  // Which reading is on screen: what this commit recorded (against its parent),
  // or what separates it from the working state -- the question a restore asks.
  let against = $state<'parent' | 'live'>('parent');
  let labels = $state<Record<string, string>>({});

  // Which read is the current one. Switching the reading twice quickly issues
  // two requests, and the slower one is not always the older: without this the
  // rows of one reading end up under the other's heading.
  let generation = 0;

  $effect(() => {
    void load(packId, commitId, against);
  });

  async function load(pack: string, id: string, mode: 'parent' | 'live') {
    const mine = ++generation;
    loading = true;
    failed = false;
    try {
      const [meta, d] = await Promise.all([
        api.commitById(pack, id),
        api.commitDiff(pack, id, mode === 'live' ? 'live' : undefined),
      ]);
      if (mine !== generation) return;
      commit = meta;
      diff = d;
      void loadLabels(d.changes);
    } catch (e) {
      if (mine !== generation) return;
      // The diff on screen belongs to the reading that failed to replace it, so
      // it is dropped rather than left under the other heading.
      diff = null;
      failed = true;
      notifyFail(e);
    } finally {
      if (mine === generation) loading = false;
    }
  }

  async function loadLabels(rows: ConfigChange[]) {
    const projects = [...new Set(rows.map((r) => r.project).filter((p): p is string => !!p))];
    for (const project of projects) {
      try {
        const versions = await api.modrinthVersions(project);
        const found: Record<string, string> = {};
        for (const v of versions) found[v.id] = v.version_number;
        labels = { ...labels, ...found };
      } catch {
        // ids on screen still say the pin moved and to what
      }
    }
  }

  const subject = $derived(commit?.message.split('\n')[0] ?? '');
  const body = $derived((commit?.message.split('\n').slice(1).join('\n') ?? '').trim());
  const counts = $derived(tally(diff?.changes ?? []));

  async function restore() {
    if (!commit) return;
    working = true;
    try {
      let summary = '';
      try {
        const preview = await api.commitDiff(packId, commit.id, 'live');
        const c = tally(preview.changes);
        summary = preview.changes.length
          ? t('hist.restoreEffect', changeWords(c))
          : t('hist.restoreNoop');
      } catch {
        summary = t('hist.restoreUnknown');
      }
      const ok = await dialogs.confirm(
        `${t('hist.restoreAsk', { id: short(commit.id), message: subject })}\n\n${summary}`,
        { title: t('hist.restore'), danger: true },
      );
      if (!ok) return;
      await api.restoreCommit(packId, commit.id);
      toasts.push({ kind: 'ok', text: t('hist.restored', { id: short(commit.id) }) });
      onChanged();
      route.closeCommit();
    } catch (e) {
      notifyFail(e);
    } finally {
      working = false;
    }
  }

  async function copyId() {
    if (!commit) return;
    try {
      await navigator.clipboard.writeText(commit.id);
      toasts.push({ kind: 'ok', text: t('hist.idCopied') });
    } catch {
      // the full id is in the title attribute either way
    }
  }

  const short = (id: string) => id.slice(0, 8);

  /// Out of the commit the way back does, so the address and the control agree.
  /// It carries the history's own href, so a middle click opens the list in a
  /// tab rather than nothing.
  function back(e: MouseEvent) {
    if (!plainClick(e)) return;
    e.preventDefault();
    route.closeCommit();
  }

  function when(at: string): string {
    const d = new Date(at);
    // the panel's language, not the browser's: the two disagree here, and the
    // page around this line is written in the first
    return Number.isNaN(d.getTime()) ? at : d.toLocaleString(i18n.locale);
  }
</script>

<div class="page">
  <div class="top">
    <a class="link" href={href.commits(packId)} onclick={back}>&larr; {t('commit.back')}</a>
  </div>

  {#if loading && !commit}
    <Skeleton rows={1} height={96} />
    <Skeleton rows={5} height={30} gap={4} />
  {:else if failed && !commit}
    <p class="muted">{t('commit.unreadable')}</p>
  {:else if commit}
    <header class="panel head">
      <div class="said">
        <h2>{subject}</h2>
        {#if body}
          <p class="body">{body}</p>
        {/if}
      </div>
      <div class="meta">
        <span class="author">{commit.author}</span>
        <span class="muted">{when(commit.at)}</span>
        {#if commit.contributors.length > 1}
          <span class="muted">{t('hist.with', { who: commit.contributors.slice(1).join(', ') })}</span>
        {/if}
        <span class="spacer"></span>
        {#if commit.builds.length}
          <span class="built" title={t('hist.builtFrom')}>
            {t('commit.builtAs', { versions: commit.builds.join(', ') })}
          </span>
        {:else}
          <span class="muted">{t('hist.neverBuilt')}</span>
        {/if}
        <button class="sha mono" title={commit.id} onclick={copyId}>{short(commit.id)}</button>
      </div>
    </header>

    <section class="panel diff">
      <div class="dhead">
        <TabStrip
          value={against}
          variant="pill"
          tabs={[
            { value: 'parent', label: t('commit.recorded') },
            { value: 'live', label: t('commit.againstLive') },
          ]}
          ariaLabel={t('commit.recorded')}
          onChange={(v) => (against = v as 'parent' | 'live')}
        />
        {#if diff && diff.changes.length}
          <span class="lead muted">
            {against === 'live'
              ? t('commit.leadLive', changeWords(counts))
              : diff.from
                ? t('commit.leadParent', { parent: short(diff.from) })
                : t('commit.leadRoot')}
          </span>
        {/if}
      </div>
      <div class="dbody">
        {#if loading}
          <Skeleton rows={5} height={26} gap={4} />
        {:else if failed}
          <p class="muted">{t('commit.diffUnreadable')}</p>
        {:else if diff && diff.changes.length}
          <ChangeList rows={diff.changes} {labels} />
        {:else if diff}
          <p class="muted nothing">
            {against === 'live' ? t('commit.sameAsLive') : t('commit.recordedNothing')}
          </p>
        {/if}
      </div>
    </section>

    <div class="acts">
      <button class="primary" onclick={() => onBuildCommit(commitId)} disabled={working || building}>
        {building ? t('bld.building') : t('commit.build')}
      </button>
      <span class="spacer"></span>
      <button class="danger" onclick={restore} disabled={working || building}>
        {t('commit.restore')}
      </button>
    </div>
  {/if}
</div>

<style>
  .page {
    padding: 4px 0 20px;
    max-width: 1600px;
    margin-inline: auto;
  }
  .top {
    margin-bottom: var(--space-3);
  }
  /* what was said, set apart from what it did */
  .head {
    padding: var(--space-4);
  }
  .said h2 {
    margin: 0;
    font-size: var(--fs-lg);
    overflow-wrap: anywhere;
  }
  .body {
    margin: var(--space-2) 0 0;
    white-space: pre-wrap;
    overflow-wrap: anywhere;
    color: var(--fg-dim);
    font-size: var(--fs-md);
  }
  .meta {
    display: flex;
    flex-wrap: wrap;
    gap: var(--space-2) var(--space-3);
    align-items: center;
    margin-top: var(--space-3);
    padding-top: var(--space-3);
    border-top: 1px solid var(--seam);
    font-size: var(--fs-sm);
  }
  .meta .spacer {
    flex: 1;
  }
  .author {
    color: var(--fg);
  }
  .built {
    color: var(--ok);
    font-variant-numeric: tabular-nums;
  }
  .sha {
    background: var(--panel-2);
    border: 1px solid var(--seam);
    border-radius: var(--radius-sm);
    box-shadow: none;
    padding: 3px 9px;
    min-height: 0;
    font-size: var(--fs-xs);
    color: var(--fg-dim);
  }
  .sha:hover {
    color: var(--fg);
    border-color: var(--seam-bright);
  }
  .diff {
    margin-top: var(--space-4);
    overflow: hidden;
  }
  .dhead {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: var(--space-2) var(--space-4);
    padding: var(--space-3) var(--space-4);
    border-bottom: 1px solid var(--seam);
    background: var(--panel-2);
  }
  .lead {
    font-size: var(--fs-sm);
  }
  .dbody {
    padding: var(--space-3) var(--space-4) var(--space-4);
  }
  .nothing {
    margin: 0;
    font-size: var(--fs-md);
  }
  /* the two acts are not the same weight, so they do not sit side by side:
     building from a checkpoint is the ordinary one, putting it back is not */
  .acts {
    display: flex;
    align-items: center;
    gap: var(--space-3);
    margin-top: var(--space-4);
  }
  .acts .spacer {
    flex: 1;
  }
  .danger {
    color: var(--danger);
    border-color: color-mix(in srgb, var(--danger) 35%, transparent);
    background: transparent;
  }
  .link {
    font: inherit;
    font-size: var(--fs-sm);
    color: var(--fg-dim);
    text-decoration: none;
  }
  .link:hover {
    color: var(--fg);
  }
</style>
