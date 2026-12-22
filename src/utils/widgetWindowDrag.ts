import type { PointerEvent as ReactPointerEvent } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { cursorPosition, getCurrentWindow } from '@tauri-apps/api/window';
import type { PhysicalPosition } from '@tauri-apps/api/window';

// Capture on the document so removing a detached card from React keeps the drag alive.
export function startWidgetWindowDrag(
  event: ReactPointerEvent<HTMLElement>,
  widget: string,
  cardBounds?: DOMRect
) {
  if (event.button !== 0 || !event.isPrimary || !('__TAURI_INTERNALS__' in window)) return;
  if (
    event.target instanceof Element &&
    event.target.closest('button, input, select, textarea, .cursor-text, [data-window-drag-ignore]')
  ) {
    return;
  }

  const pointerId = event.pointerId;
  const startX = event.screenX;
  const startY = event.screenY;
  const captureTarget = document.documentElement;
  const currentWindow = getCurrentWindow();
  const geometry = Promise.all([
    cardBounds ? currentWindow.innerPosition() : currentWindow.outerPosition(),
    currentWindow.scaleFactor(),
  ])
    .then(([position, scaleFactor]) => ({
      x: position.x + Math.round((cardBounds?.left ?? 0) * scaleFactor),
      y: position.y + Math.round((cardBounds?.top ?? 0) * scaleFactor),
      width: Math.max(1, Math.round((cardBounds?.width ?? 0) * scaleFactor)),
      height: Math.max(1, Math.round((cardBounds?.height ?? 0) * scaleFactor)),
      pointerX: Math.round(startX * scaleFactor),
      pointerY: Math.round(startY * scaleFactor),
    }))
    .catch((error) => {
      console.error('Could not read widget drag position:', error);
      return null;
    });

  let dragging = false;
  let ended = false;
  let animationFrame = 0;
  let ready: typeof geometry | null = null;
  let pendingPointer: Promise<PhysicalPosition | null> | null = null;
  let movement: Promise<void> | null = null;

  const readPointer = () => cursorPosition().catch((error) => {
    console.error('Could not read drag pointer:', error);
    return null;
  });

  const moveWindow = () => {
    if (movement || ended) return;
    movement = (async () => {
      const origin = await ready;
      if (!origin) return;
      while (pendingPointer && !ended) {
        const nextPointer = pendingPointer;
        pendingPointer = null;
        const pointer = await nextPointer;
        if (!pointer || ended) continue;
        await invoke('move_widget_window', {
          widget,
          x: origin.x + Math.round(pointer.x - origin.pointerX),
          y: origin.y + Math.round(pointer.y - origin.pointerY),
        });
      }
    })()
      .catch((error) => console.error('Could not move widget window:', error))
      .finally(() => {
        movement = null;
        if (pendingPointer && !ended) moveWindow();
      });
  };

  const finish = () => {
    if (ended) return;
    ended = true;
    window.removeEventListener('pointermove', handleMove, true);
    window.removeEventListener('pointerup', handleEnd, true);
    window.removeEventListener('pointercancel', handleEnd, true);
    window.removeEventListener('blur', finish);
    captureTarget.removeEventListener('lostpointercapture', handleEnd);
    cancelAnimationFrame(animationFrame);
    pendingPointer = null;
    if (captureTarget.hasPointerCapture(pointerId)) {
      captureTarget.releasePointerCapture(pointerId);
    }
    if (!dragging) return;

    // Read the release position immediately, including while a new WebView is loading.
    const releasedPointer = readPointer();
    const suppressClick = (click: MouseEvent) => {
      click.preventDefault();
      click.stopImmediatePropagation();
    };
    window.addEventListener('click', suppressClick, { capture: true, once: true });
    window.setTimeout(() => window.removeEventListener('click', suppressClick, true), 0);

    void (async () => {
      await movement;
      const origin = await ready;
      const pointer = await releasedPointer;
      if (!origin || !pointer) return;
      await invoke('finish_widget_drag', {
        widget,
        x: origin.x + Math.round(pointer.x - origin.pointerX),
        y: origin.y + Math.round(pointer.y - origin.pointerY),
        cursorX: Math.round(pointer.x),
        cursorY: Math.round(pointer.y),
      });
    })().catch((error) => console.error('Could not finish widget drag:', error));
  };

  function handleMove(pointerEvent: PointerEvent) {
    if (pointerEvent.pointerId !== pointerId || ended) return;
    if ((pointerEvent.buttons & 1) === 0) {
      finish();
      return;
    }
    if (!dragging) {
      if (Math.hypot(pointerEvent.screenX - startX, pointerEvent.screenY - startY) < 8) return;
      dragging = true;
      captureTarget.setPointerCapture(pointerId);
      window.getSelection()?.removeAllRanges();
      ready = geometry.then(async (origin) => {
        if (origin && cardBounds) {
          await invoke('open_widget_window', {
            widget,
            x: origin.x,
            y: origin.y,
            width: origin.width,
            height: origin.height,
          });
        }
        return origin;
      }).catch((error) => {
        console.error('Could not prepare widget drag:', error);
        return null;
      });
    }
    pointerEvent.preventDefault();
    if (animationFrame) return;
    animationFrame = requestAnimationFrame(() => {
      animationFrame = 0;
      pendingPointer = readPointer();
      moveWindow();
    });
  }

  function handleEnd(pointerEvent: PointerEvent) {
    if (pointerEvent.pointerId === pointerId) finish();
  }

  window.addEventListener('pointermove', handleMove, true);
  window.addEventListener('pointerup', handleEnd, true);
  window.addEventListener('pointercancel', handleEnd, true);
  window.addEventListener('blur', finish);
  captureTarget.addEventListener('lostpointercapture', handleEnd);
}
