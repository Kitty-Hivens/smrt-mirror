<script lang="ts">
  // The pack's history, as a page.
  //
  // It was a floating dock, which is what a tool is (ADR 0005), and it did not
  // behave like one: it covered the commit page it led to, it could not be
  // linked to, and the one surface that answers "what happened to this pack"
  // was a panel you had to keep out of the way. It is a place now, with an
  // address of its own, and it reads the way a history reads anywhere else:
  // commits under the day they were declared, newest first, each line naming
  // what was said, who said it, and what shipped out of it.
  import { api } from '../lib/api';
  import { notifyFail, toasts } from '../lib/toasts.svelte';
  import { changeWords, i18n, t } from '../lib/i18n.svelte';
  import { dialogs } from '../lib/dialogs.svelte';
  import { href, plainClick, route } from '../lib/route.svelte';
  import { tally } from '../lib/changes';
  import Skeleton from './ui/Skeleton.svelte';
  import type { CommitLogEntry } from '../lib/types';

  let {
    packId,
    log,
    loading = false,
    onChanged,
    onBuildCommit,
    hasMore = false,
    failed = false,
    loadingMore = false,
    onMore = () => {},
    busy = false,
    canEdit = true,
    working = $bindable(false),
  }: {
    packId: string;
    log: CommitLogEntry[];
    /// The first page has not arrived yet. A page with nothing on it and a page
    /// that is still being read look the same, and only one of them is empty.
    loading?: boolean;
    onChanged: () => void;
    onBuildCommit: (commitId: string) => void;
    hasMore?: boolean;
    /// The read failed, which is not the same as a pack with no history.
    failed?: boolean;
    loadingMore?: boolean;
    onMore?: () => void;
    /// A build is in flight; restoring under one would be a race.
    busy?: boolean;
    /// Whether this viewer may build or restore. A reader still reads.
    canEdit?: boolean;
    working?: boolean;
  } = $props();

  const short = (id: string) => id.slice(0, 8);

  /// The commits under the day they were declared, newest first. The day is
  /// the reader's own: a checkpoint belongs to the afternoon somebody made it,
  /// not to a UTC date nobody is in.
  ///
  /// Written in the language the panel is being read in rather than the one the
  /// browser is set to. Those are not the same thing here -- the panel has a
  /// switch of its own -- and a Russian page headed "December 13, 2026" is the
  /// kind of seam that says nobody looked.
  const days = $derived.by(() => {
    const locale = i18n.locale;
    const out: { key: string; label: string; rows: CommitLogEntry[] }[] = [];
    for (const c of log) {
      const at = new Date(c.at);
      const key = Number.isNaN(at.getTime()) ? c.at : at.toDateString();
      const last = out[out.length - 1];
      if (last?.key === key) last.rows.push(c);
      else
        out.push({
          key,
          label: Number.isNaN(at.getTime())
            ? c.at
            : at.toLocaleDateString(locale, {
                year: 'numeric',
                month: 'long',
                day: 'numeric',
              }),
          rows: [c],
        });
    }
    return out;
  });

  /// The time of day, which is what distinguishes two checkpoints under one
  /// date heading.
  function at(value: string): string {
    const d = new Date(value);
    return Number.isNaN(d.getTime())
      ? value
      : d.toLocaleTimeString(i18n.locale, { hour: '2-digit', minute: '2-digit' });
  }

  const subject = (message: string) => message.split('\n')[0];
  const body = (message: string) => message.split('\n').slice(1).join('\n').trim();

  async function copyId(id: string) {
    try {
      await navigator.clipboard.writeText(id);
      toasts.push({ kind: 'ok', text: t('hist.idCopied') });
    } catch {
      // a browser that refuses the clipboard still shows the id in the title
    }
  }

  async function restore(entry: CommitLogEntry) {
    working = true;
    try {
      // What a restore would do, before it does it: the commit read against the
      // working state. It used to be a single click with no statement of
      // consequences anywhere on the way.
      let summary = '';
      try {
        const diff = await api.commitDiff(packId, entry.id, 'live');
        const c = tally(diff.changes);
        summary = diff.changes.length
          ? t('hist.restoreEffect', changeWords(c))
          : t('hist.restoreNoop');
      } catch {
        summary = t('hist.restoreUnknown');
      }
      const ok = await dialogs.confirm(
        `${t('hist.restoreAsk', { id: short(entry.id), message: subject(entry.message) })}\n\n${summary}`,
        { title: t('hist.restore'), danger: true },
      );
      if (!ok) return;
      await api.restoreCommit(packId, entry.id);
      toasts.push({ kind: 'ok', text: t('hist.restored', { id: short(entry.id) }) });
      onChanged();
    } catch (e) {
      notifyFail(e);
    } finally {
      working = false;
    }
  }

  function open(e: MouseEvent, id: string) {
    if (!plainClick(e)) return;
    e.preventDefault();
    route.openCommit(packId, id);
  }
</script>

<div class="commits">
  {#if loading && !log.length}
    <Skeleton rows={6} height={58} gap={0} shape="row" lead={0} />
  {:else if failed && !log.length}
    <p class="empty muted">{t('hist.logUnread')}</p>
  {:else if !log.length}
    <p class="empty muted">{t('hist.none')}</p>
  {:else}
    {#each days as day (day.key)}
      <section class="day">
        <h3 class="date">{t('hist.commitsOn', { date: day.label })}</h3>
        <ol class="list panel">
          {#each day.rows as c (c.id)}
            <li>
              <div class="said">
                <a class="subject" href={href.commit(packId, c.id)} onclick={(e) => open(e, c.id)}>
                  {subject(c.message)}
                </a>
                {#if body(c.message)}
                  <p class="body">{body(c.message)}</p>
                {/if}
                <div class="who muted">
                  <span class="author">{c.author}</span>
                  <span>{t('hist.declaredAt', { time: at(c.at) })}</span>
                  {#if c.contributors.length > 1}
                    <span>{t('hist.with', { who: c.contributors.slice(1).join(', ') })}</span>
                  {/if}
                </div>
              </div>

              <div class="shipped">
                {#if c.builds.length}
                  <span class="built" title={t('hist.builtFrom')}>{c.builds.join(', ')}</span>
                {:else}
                  <span class="unbuilt muted">{t('hist.neverBuilt')}</span>
                {/if}
              </div>

              <div class="acts">
                <button class="sha mono" title={c.id} onclick={() => copyId(c.id)}>
                  {short(c.id)}
                </button>
                {#if canEdit}
                  <button class="sm" onclick={() => onBuildCommit(c.id)} disabled={busy || working}>
                    {t('hist.buildThis')}
                  </button>
                  <button class="sm quiet" onclick={() => restore(c)} disabled={busy || working}>
                    {t('hist.restore')}
                  </button>
                {/if}
              </div>
            </li>
          {/each}
        </ol>
      </section>
    {/each}

    {#if hasMore}
      <button class="more" onclick={onMore} disabled={busy || working || loadingMore}>
        {loadingMore ? t('common.loading') : t('hist.more')}
      </button>
    {/if}
  {/if}
</div>

<style>
  .commits {
    /* the width the pack's own page settled on, and centred for the same
       reason: a column pinned to the left of a 2560px window reads as a page
       that failed to load the rest of itself */
    max-width: 1600px;
    margin-inline: auto;
    padding-bottom: var(--space-5);
  }
  .empty {
    font-size: var(--fs-md);
    padding: var(--space-5) 0;
  }
  .day + .day {
    margin-top: var(--space-5);
  }
  /* the date leads the group the way a heading does, rather than sitting inside
     the card as another row */
  .date {
    margin: 0 0 var(--space-2);
    font-size: var(--fs-sm);
    font-weight: 600;
    letter-spacing: 0.04em;
    text-transform: uppercase;
    color: var(--fg-dim);
  }
  .list {
    list-style: none;
    margin: 0;
    padding: 0;
    overflow: hidden;
  }
  li {
    display: grid;
    grid-template-columns: minmax(0, 1fr) auto auto;
    align-items: center;
    gap: var(--space-3) var(--space-4);
    padding: var(--space-3) var(--space-4);
  }
  li + li {
    border-top: 1px solid var(--seam);
  }
  li:hover {
    background: var(--panel-2);
  }
  .said {
    min-width: 0;
  }
  .subject {
    display: block;
    font-size: var(--fs-md);
    font-weight: 600;
    color: var(--fg);
    text-decoration: none;
    overflow-wrap: anywhere;
  }
  .subject:hover {
    color: var(--accent-strong);
    text-decoration: underline;
  }
  .body {
    margin: 3px 0 0;
    font-size: var(--fs-sm);
    color: var(--fg-dim);
    white-space: pre-wrap;
    overflow-wrap: anywhere;
    /* two lines of it: the rest is on the commit's own page, and a checkpoint
       with an essay under it must not push the next one off the screen */
    display: -webkit-box;
    -webkit-line-clamp: 2;
    line-clamp: 2;
    -webkit-box-orient: vertical;
    overflow: hidden;
  }
  .who {
    display: flex;
    flex-wrap: wrap;
    gap: var(--space-1) var(--space-3);
    margin-top: 4px;
    font-size: var(--fs-sm);
  }
  .author {
    color: var(--fg);
  }
  .shipped {
    font-size: var(--fs-sm);
    text-align: right;
    font-variant-numeric: tabular-nums;
  }
  .built {
    color: var(--ok);
  }
  .unbuilt {
    font-size: var(--fs-sm);
  }
  .acts {
    display: flex;
    align-items: center;
    gap: var(--space-2);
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
  button.sm {
    padding: 4px 10px;
    font-size: var(--fs-xs);
    min-height: 0;
  }
  button.quiet {
    background: transparent;
    color: var(--fg-dim);
  }
  button.quiet:hover {
    color: var(--fg);
  }
  .more {
    margin-top: var(--space-4);
    font-size: var(--fs-sm);
  }

  /* Narrow: the three columns stack, and the actions keep their own row so a
     thumb has something to hit. */
  @container view (max-width: 760px) {
    li {
      grid-template-columns: minmax(0, 1fr);
      gap: var(--space-2);
    }
    .shipped {
      text-align: left;
    }
    .acts {
      flex-wrap: wrap;
    }
  }
</style>
