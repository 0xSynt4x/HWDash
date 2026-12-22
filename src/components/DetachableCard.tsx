import type { ReactNode } from 'react';
import { startWidgetWindowDrag } from '../utils/widgetWindowDrag';

export type WidgetWindowId =
  | 'cpu'
  | 'gpu'
  | 'system'
  | 'memory'
  | 'network'
  | 'storage'
  | 'frames'
  | 'uptime';

interface DetachableCardProps {
  widget: WidgetWindowId;
  title: string;
  className?: string;
  children: ReactNode;
}

export function DetachableCard({ widget, className = '', children }: DetachableCardProps) {
  return (
    <div
      className={'detachable-card flex min-h-0 min-w-0 flex-col ' + className}
      onPointerDown={(event) => {
        startWidgetWindowDrag(event, widget, event.currentTarget.getBoundingClientRect());
      }}
    >
      {children}
    </div>
  );
}
