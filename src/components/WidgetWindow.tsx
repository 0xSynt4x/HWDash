import type { ReactNode } from 'react';
import { startWidgetWindowDrag } from '../utils/widgetWindowDrag';
import type { WidgetWindowId } from './DetachableCard';
import type { CardPaletteSettings } from '../utils/cardPalette';
import { cardPaletteVariables } from '../utils/cardPalette';

interface WidgetWindowProps {
  widget: WidgetWindowId;
  zoom: number;
  palette: CardPaletteSettings;
  children: ReactNode;
}

export function WidgetWindow({
  widget,
  zoom,
  palette,
  children,
}: WidgetWindowProps) {
  return (
    <div
      data-card-palette={palette.enabled ? 'enabled' : 'disabled'}
      className="widget-window-surface flex h-screen w-screen flex-col overflow-hidden bg-transparent font-mono text-[var(--text-primary)]"
      style={{
        ...cardPaletteVariables(palette),
      }}
      onPointerDown={(event) => startWidgetWindowDrag(event, widget)}
    >
      <div className="widget-window-card-area min-h-0 flex-1 overflow-hidden">
        <div
          className="widget-window-scaled-content h-full"
          style={{
            width: String(100 / zoom) + '%',
            height: String(100 / zoom) + '%',
            transform: 'scale(' + zoom + ')',
            transformOrigin: 'top left',
          }}
        >
          {children}
        </div>
      </div>
    </div>
  );
}
