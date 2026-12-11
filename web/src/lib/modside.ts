import { t } from './i18n.svelte';
import type { ModStatus } from './types';

/// The side a mod runs on, as the chip a row shows. A required mod says so
/// instead: that it cannot be turned off matters more than where it runs.
export function sideChip(s: ModStatus | undefined): { cls: string; text: string } | null {
  if (!s) return null;
  if (s.required) return { cls: 'lock', text: t('ml.required') };
  if (s.side === 'client') return { cls: 'client', text: t('ml.client') };
  if (s.side === 'server') return { cls: 'server', text: t('ml.server') };
  if (s.side === 'both') return { cls: 'both', text: t('ml.both') };
  return null;
}

/// The channels worth naming next to a version. A release is the default and
/// goes unsaid.
export const CHANNEL_LABEL: Record<string, 'catalog.ch.beta' | 'catalog.ch.alpha'> = {
  beta: 'catalog.ch.beta',
  alpha: 'catalog.ch.alpha',
};
