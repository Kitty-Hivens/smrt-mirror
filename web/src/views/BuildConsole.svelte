<script lang="ts">
  import { api } from '../lib/api';
  import { notifyFail, toasts } from '../lib/toasts.svelte';
  import { t } from '../lib/i18n.svelte';
  import { TEXT_LANGUAGES } from '../lib/languages';
  import type { CommitStatus, JobStatus } from '../lib/types';
  import JobLog from './JobLog.svelte';
  import PackHistory from './PackHistory.svelte';
  import Section from './ui/Section.svelte';
  import Select from './ui/Select.svelte';

  let {
    packId,
    historyTick = 0,
    buildFrom = null,
    onBuildStarted = () => {},
    onHistoryMoved = () => {},
    jobId = $bindable(null),
    busy = $bindable(false),
  }: {
    packId: string;
    historyTick?: number;
    /// A commit or a build happened here; whoever holds the log re-reads it.
    onHistoryMoved?: () => void;
    /// The build in flight, held by the editor rather than by this view: the
    /// console unmounts whenever another surface opens over it, and a build
    /// does not stop because somebody opened a commit.
    jobId?: string | null;
    busy?: boolean;
    // A commit page asked for this build. The console owns building, so the
    // request arrives here rather than being made twice in two places.
    buildFrom?: string | null;
    onBuildStarted?: () => void;
  } = $props();

  // Read here because a build is made from a commit (#122): the state that
  // decides whether the build button can do anything is the same state the
  // commit box shows. The list of past commits is the editor's, because it is
  // consulted from tabs this console is not on.
  let status = $state<CommitStatus | null>(null);
  // Which read is the current one. Two reads in flight do not land in the order
  // they were sent, and the later answer is not always the newer: without this
  // an older count settles on screen, which is how a tab with four mods added
  // to it says that nothing has changed since the last commit.
  let statusGeneration = 0;

  /// Where the history stands, read. Says nothing to anyone: this is the
  /// console catching up, not the history moving.
  ///
  /// Keeping the two apart is load-bearing. Announcing every read made the
  /// editor bump `historyTick`, which this effect is subscribed to, which read
  /// again: one open Build tab sent some three hundred and seventy requests a
  /// second, for as long as it was open.
  async function readStatus() {
    const generation = ++statusGeneration;
    try {
      const s = await api.commitStatus(packId);
      if (generation === statusGeneration) status = s;
    } catch {
      // a pack with no history yet answers nothing useful; the console still
      // works and says so rather than pretending the pack has none
    }
  }

  /// The history moved here -- somebody committed, restored or published. Read
  /// again, and tell the editor, which holds the log.
  async function historyMoved() {
    await readStatus();
    onHistoryMoved();
  }

  $effect(() => {
    // re-read when the pack changes, and when anyone in the pack commits
    void packId;
    void historyTick;
    void readStatus();
  });

  // A build asked for from a commit page: the console is where a build happens,
  // so the request lands here and the log below shows it. Clearing the request
  // first keeps the effect from re-firing on its own build.
  $effect(() => {
    if (!buildFrom) return;
    const id = buildFrom;
    onBuildStarted();
    void build(false, id);
  });

  let packVersion = $state('');
  // publishing a release is an explicit act; the everyday build is a beta
  let channel = $state<'release' | 'beta' | 'alpha'>('beta');
  const CHANNELS = [
    { value: 'beta', label: 'beta' },
    { value: 'release', label: 'release' },
    { value: 'alpha', label: 'alpha' },
  ];
  // Release notes per language rather than one box. The launcher renders them
  // to the player, and a mirror serving one community in its own language is
  // the ordinary case. The languages offered are the ones a client can render
  // rather than the ones the panel itself speaks, and the wire accepts any tag.
  let notes = $state<Record<string, string>>(
    Object.fromEntries(TEXT_LANGUAGES.map((l) => [l, ''])),
  );
  let noteLang = $state<string>(TEXT_LANGUAGES[0]);
  // What the pre-publish check refused to publish over. Read from the job
  // rather than scraped out of the log, so the offer below only appears for a
  // refusal an override can actually answer.
  let blocked = $state<string[]>([]);
  // The commit message, held here rather than in the history view: a build with
  // uncommitted work declares the checkpoint itself, so the same sentence is
  // the one the button uses.
  let commitMessage = $state('');
  // True while the history view is committing or restoring on its own. The
  // console's button would otherwise stay live through a commit it cannot see,
  // and pressing it would write the same message a second time.
  let historyBusy = $state(false);
  // The rest of the message, under the subject line -- git's shape, and the
  // room a curator needs to say why rather than only what.
  let commitBody = $state('');

  // Whether the next publish has to declare a checkpoint first -- work sitting
  // uncommitted, or a pack that has never committed at all.
  const needsCommit = $derived(!status?.head || (status?.uncommitted ?? 0) > 0);

  async function build(overrideChecks = false, fromCommit?: string) {
    // Committing is the first half of building, not a hoop before it. The
    // mirror refuses a publish that has uncommitted work -- that refusal is the
    // honest answer for anything driving the API, but nobody should have to
    // meet it here and press the same button twice.
    if (!fromCommit && needsCommit) {
      const subject = commitMessage.trim();
      if (!subject) {
        toasts.push({ kind: 'info', text: t('bld.needsMessage') });
        return;
      }
      const rest = commitBody.trim();
      busy = true;
      try {
        await api.commit(packId, rest ? `${subject}\n\n${rest}` : subject);
        commitMessage = '';
        commitBody = '';
        await historyMoved();
      } catch (e) {
        notifyFail(e);
        busy = false;
        return;
      }
    }
    busy = true;
    jobId = null;
    blocked = [];
    try {
      const { job_id } = await api.buildPack(packId, {
        packVersion: packVersion.trim() || undefined,
        channel,
        changelogI18n: written(),
        overrideChecks,
        fromCommit,
      });
      jobId = job_id;
    } catch (e) {
      notifyFail(e);
      busy = false;
    }
  }

  // Only the languages actually written. An empty box is a language the curator
  // skipped, not an empty release note.
  function written(): Record<string, string> | undefined {
    const out = Object.fromEntries(
      Object.entries(notes)
        .map(([k, v]) => [k, v.trim()])
        .filter(([, v]) => v),
    );
    return Object.keys(out).length ? out : undefined;
  }

  async function finished(jobStatus: JobStatus) {
    busy = false;
    // A build that landed published a commit's state; the history view says
    // which, so it is re-read rather than left showing the state before.
    void historyMoved();
    if (jobStatus !== 'failed' || !jobId) return;
    try {
      blocked = (await api.jobStatus(jobId)).blocked ?? [];
    } catch {
      // the log already carries the findings; the offer is the only casualty
    }
  }
</script>

<!-- Two acts, two cards. Declaring a checkpoint and publishing one are done in
     the same breath and from the same sentence, which is why they share a tab,
     but they are not one form: loose rows down the page gave no sign of where
     one ended and the other began. -->
<div class="bc">
  <Section title={t('bld.checkpoint')}>
    <PackHistory
      {packId}
      {status}
      {busy}
      onChanged={historyMoved}
      bind:working={historyBusy}
      bind:message={commitMessage}
      bind:body={commitBody}
    />
  </Section>

  <Section title={t('bld.publish')}>
    <div class="bar">
      <button class="primary" onclick={() => build()} disabled={busy || historyBusy}>
        {busy ? t('bld.building') : needsCommit ? t('bld.commitAndBuild') : t('bld.build')}
      </button>
      <label class="ver">
        {t('bld.version')}
        <input class="mono" bind:value={packVersion} placeholder={t('bld.versionPlaceholder')} />
      </label>
      <div class="ver">
        <span>{t('bld.channel')}</span>
        <span class="chan">
          <Select
            full
            value={channel}
            options={CHANNELS}
            ariaLabel={t('bld.channel')}
            onChange={(v) => (channel = v as typeof channel)}
          />
        </span>
      </div>
    </div>
    <div class="notes">
      <div class="notes-h">
        <span>{t('bld.changelog')}</span>
        <div class="langs">
          {#each TEXT_LANGUAGES as l (l)}
            <button
              class="lang"
              class:on={noteLang === l}
              onclick={() => (noteLang = l)}
              title={notes[l]?.trim() ? t('bld.langWritten') : t('bld.langEmpty')}
            >
              {l}{notes[l]?.trim() ? '' : ' ·'}
            </button>
          {/each}
        </div>
      </div>
      {#each TEXT_LANGUAGES as l (l)}
        {#if noteLang === l}
          <textarea rows="3" bind:value={notes[l]} placeholder={t('bld.changelogPlaceholder')}
          ></textarea>
        {/if}
      {/each}
    </div>
    <p class="muted hint">{t('bld.hint')}</p>
  </Section>

  {#if jobId}
    {#key jobId}
      <JobLog {jobId} onDone={finished} />
    {/key}
  {/if}
  {#if blocked.length}
    <div class="gate">
      <h4>{t('bld.blocked')}</h4>
      <ul>
        {#each blocked as line (line)}
          <li>{line}</li>
        {/each}
      </ul>
      <p class="muted">{t('bld.overrideHint')}</p>
      <button onclick={() => build(true)} disabled={busy}>{t('bld.override')}</button>
    </div>
  {/if}
</div>

<style>
  .bc {
    padding: 4px 0 var(--space-5);
    max-width: 1600px;
    margin-inline: auto;
  }
  .bc :global(.section) {
    margin-bottom: var(--space-4);
  }
  .bar {
    display: flex;
    flex-wrap: wrap;
    align-items: flex-end;
    gap: var(--space-3) var(--space-4);
  }
  .ver {
    display: flex;
    flex-direction: column;
    gap: 5px;
    font-size: var(--fs-sm);
    color: var(--fg-dim);
  }
  .ver input {
    width: 180px;
  }
  .chan {
    display: flex;
    width: 140px;
  }
  .notes {
    display: flex;
    flex-direction: column;
    gap: 5px;
    font-size: var(--fs-sm);
    color: var(--fg-dim);
    margin-top: var(--space-4);
  }
  .notes-h {
    display: flex;
    align-items: baseline;
    justify-content: space-between;
    gap: 10px;
  }
  .langs {
    display: flex;
    gap: 4px;
  }
  .lang {
    background: none;
    border: 1px solid transparent;
    padding: 1px 7px;
    font: inherit;
    color: var(--fg-dim);
    cursor: pointer;
  }
  .lang.on {
    border-color: var(--seam);
    color: var(--fg);
  }
  .notes textarea {
    resize: vertical;
    font: inherit;
  }
  .hint {
    font-size: var(--fs-sm);
    margin: var(--space-3) 0 0;
    max-width: 78ch;
  }
  .gate {
    border: 1px solid var(--danger);
    border-left-width: 3px;
    padding: 12px 16px;
    margin-top: 16px;
    max-width: 640px;
  }
  .gate h4 {
    margin: 0;
    font-size: var(--fs-sm);
    color: var(--danger);
  }
  .gate ul {
    margin: 8px 0;
    padding-left: 18px;
    font-size: var(--fs-sm);
    line-height: 1.6;
  }
  .gate p {
    font-size: var(--fs-sm);
    margin: 0 0 10px;
  }
  @container view (max-width: 560px) {
    .bar {
      flex-wrap: wrap;
    }
    .ver {
      flex: 1 1 100%;
    }
    .ver input,
    .chan {
      width: 100%;
    }
  }
</style>
