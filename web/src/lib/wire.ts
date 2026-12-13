// When the shell's activity wire is drawn.
//
// The wire reports that the panel is waiting on the mirror. Bound straight to
// "is anything in flight" it reported something else: that the panel is in use.
// A cached read answers in tens of milliseconds, a filter asks on a keystroke,
// a list of rows asks for an icon each, and every one of those lit a travelling
// hairline for a few frames. The result is a line that flickers continuously
// while somebody works, which is noise wearing the costume of a status.
//
// So the wire waits before it is drawn, and stays once it is. The threshold is
// the one a placeholder already uses (see Skeleton): below it nobody learns
// anything from a line that comes and goes. The floor underneath is the other
// half -- work that crosses the threshold by a hair would otherwise light the
// wire and take it away in the same glance.
//
// Kept out of the rune module so it can be driven by a fake clock and checked
// without a browser.

/// How long work must last before the wire is drawn at all.
export const SHOW_AFTER = 250;
/// Once drawn, the least it stays.
export const MIN_VISIBLE = 400;

/// The timing the wire runs on. Real time by default; a check supplies its own.
export interface Clock {
  now(): number;
  after(ms: number, fn: () => void): unknown;
  cancel(handle: unknown): void;
}

const realClock: Clock = {
  now: () => Date.now(),
  after: (ms, fn) => setTimeout(fn, ms),
  cancel: (handle) => clearTimeout(handle as ReturnType<typeof setTimeout>),
};

export interface Wire {
  begin(): void;
  end(): void;
  /// Requests in flight. Not the same question as whether the wire is drawn.
  readonly inflight: number;
}

/// A wire that calls `onChange` when it should be drawn or taken away.
///
/// `onChange` is called only when the answer changes, so a caller may assign
/// straight into reactive state without reading it back.
export function createWire(onChange: (lit: boolean) => void, clock: Clock = realClock): Wire {
  let inflight = 0;
  let lit = false;
  let litAt = 0;
  let pendingShow: unknown = null;
  let pendingHide: unknown = null;

  function light() {
    pendingShow = null;
    // it finished inside the threshold, which is the case this exists for
    if (inflight === 0) return;
    litAt = clock.now();
    lit = true;
    onChange(true);
  }

  function darken() {
    pendingHide = null;
    // more work arrived while the wire was being held open
    if (inflight > 0) return;
    lit = false;
    onChange(false);
  }

  return {
    get inflight() {
      return inflight;
    },
    begin() {
      inflight++;
      if (pendingHide) {
        clock.cancel(pendingHide);
        pendingHide = null;
      }
      if (lit || pendingShow) return;
      pendingShow = clock.after(SHOW_AFTER, light);
    },
    end() {
      inflight = Math.max(0, inflight - 1);
      if (inflight > 0) return;
      if (pendingShow) {
        clock.cancel(pendingShow);
        pendingShow = null;
      }
      if (!lit || pendingHide) return;
      const held = clock.now() - litAt;
      pendingHide = clock.after(Math.max(0, MIN_VISIBLE - held), darken);
    },
  };
}
