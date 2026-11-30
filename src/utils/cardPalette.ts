import type { CSSProperties } from 'react';

export const CARD_KINDS = ['cpu', 'gpu', 'system', 'frames', 'history'] as const;
export type CardKind = (typeof CARD_KINDS)[number];

export interface CardPaletteSettings {
  enabled: boolean;
  strength: number;
  colors: Record<CardKind, string>;
}

export const CARD_LABELS: Record<CardKind, string> = {
  cpu: 'CPU',
  gpu: 'GPU',
  system: '系统数据',
  frames: '帧指标',
  history: '历史图表',
};

export const createDefaultCardPalette = (): CardPaletteSettings => ({
  enabled: true,
  strength: 4,
  colors: {
    cpu: '#3058FF',
    gpu: '#4EB58D',
    system: '#C9A05C',
    frames: '#9D81C3',
    history: '#FFDE48',
  },
});

export function normalizeCardPalette(value: unknown): CardPaletteSettings {
  const defaults = createDefaultCardPalette();
  if (!value || typeof value !== 'object') return defaults;
  const input = value as Partial<CardPaletteSettings>;
  return {
    enabled: typeof input.enabled === 'boolean' ? input.enabled : defaults.enabled,
    strength: typeof input.strength === 'number' && Number.isFinite(input.strength)
      ? Math.min(12, Math.max(0, input.strength))
      : defaults.strength,
    colors: Object.fromEntries(CARD_KINDS.map((kind) => {
      const color = input.colors?.[kind];
      return [kind, typeof color === 'string' && /^#[0-9a-f]{6}$/i.test(color)
        ? color.toUpperCase()
        : defaults.colors[kind]];
    })) as Record<CardKind, string>,
  };
}

/** Only background variables: card dimensions, typography and spacing stay with the existing layout. */
export function cardPaletteVariables(palette: CardPaletteSettings): CSSProperties {
  const variables: Record<string, string> = { '--card-tint-opacity': String(palette.strength / 100) };
  for (const kind of CARD_KINDS) {
    const hex = palette.colors[kind];
    variables[`--card-color-${kind}`] = [1, 3, 5]
      .map((offset) => parseInt(hex.slice(offset, offset + 2), 16))
      .join(' ');
  }
  return variables as CSSProperties;
}
