import React, { useState, useEffect, useMemo, useCallback, useRef } from 'react';
import { getCurrentWindow, LogicalSize } from '@tauri-apps/api/window';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { Calendar } from 'lucide-react';
import { SettingsMenu } from './components/SettingsMenu';
import { useHardware } from './hooks/useHardware';
import { useWeather } from './hooks/useWeather';
import { useSettings } from './hooks/useSettings';
import { UptimeCard } from './components/UptimeCard';
import { CpuWidget, GpuWidget, RamWidget, NetworkWidget, StorageWidget, SystemTelemetryWidget } from './components/Widgets';
import { FrameMetricsWidget } from './components/FrameMetricsWidget';
import { AnimatedWeather } from './components/AnimatedWeather';
import { CardPaletteEditor } from './components/CardPaletteEditor';
import { DetachableCard } from './components/DetachableCard';
import type { WidgetWindowId } from './components/DetachableCard';
import { WidgetWindow } from './components/WidgetWindow';
import { cardPaletteVariables, normalizeCardPalette } from './utils/cardPalette';
import type { CardPaletteSettings } from './utils/cardPalette';
import './components/CardPaletteEditor.css';

const isTauri = (): boolean => '__TAURI_INTERNALS__' in window;

const widgetWindowIds: WidgetWindowId[] = [
  'cpu',
  'gpu',
  'system',
  'memory',
  'network',
  'storage',
  'frames',
  'uptime',
];

const currentWidgetWindow = (): WidgetWindowId | null => {
  if (!isTauri()) return null;
  const widget = new URLSearchParams(window.location.search).get('widget');
  return widgetWindowIds.find((id) => id === widget) ?? null;
};

const BASE_SIZES = {
  vertical: { w: 280, h: 960 },
  horizontal: { w: 860, h: 480 },
} as const;

const MIN_WIDTHS = {
  vertical: 240,
  horizontal: 794,
} as const;

const MIN_HEIGHTS = {
  vertical: 760,
  horizontal: 360,
} as const;

export default function App() {
  const widgetId = currentWidgetWindow();
  const { settings, loaded, update, saveCardPalette, savingPalette } = useSettings();
  const { time, status, pawnIoStatus, getStr, getNum, hwData } = useHardware();
  const { weather } = useWeather(settings.weather_province, settings.weather_city, !widgetId);

  const [detachedWidgets, setDetachedWidgets] = useState<WidgetWindowId[]>([]);
  const [widgetZoom, setWidgetZoom] = useState(1);
  const [widgetZoomLoaded, setWidgetZoomLoaded] = useState(!widgetId);
  const widgetZoomRef = useRef(1);
  const [showNicMenu, setShowNicMenu] = useState(false);
  const [menuPos, setMenuPos] = useState({ x: 0, y: 0 });
  const [showSettings, setShowSettings] = useState(false);
  const [settingsPos, setSettingsPos] = useState({ x: 0, y: 0 });
  const [paletteDraft, setPaletteDraft] = useState<CardPaletteSettings | null>(null);
  const [paletteCollapsed, setPaletteCollapsed] = useState(false);
  const [paletteError, setPaletteError] = useState<string | null>(null);
  const pawnIoWarning =
    pawnIoStatus === 'missing'
      ? '未检测到 PawnIO。安装 PawnIO 驱动并重启 HWDash，部分 CPU 和主板传感器才能读取。'
      : null;
  const statusColor =
    status !== 'Connected' ? '#ff0055' : pawnIoWarning ? '#ffb347' : '#00ff00';
  const windowSizeQueue = useRef<Promise<void>>(Promise.resolve());
  const canvasSize = useRef<{ width: number; height: number }>({
    width: BASE_SIZES.vertical.w,
    height: BASE_SIZES.vertical.h,
  });
  const appliedZoom = useRef(1);
  const appliedLayout = useRef(settings.layout);
  const hasAppliedWindowSize = useRef(false);
  const programmaticResize = useRef(false);
  const previewPalette = paletteDraft ?? settings.card_palette;

  useEffect(() => {
    if (!widgetId || !loaded || !isTauri()) return;
    let cancelled = false;
    invoke<number>('get_widget_zoom')
      .then((zoom) => {
        if (!cancelled) {
          widgetZoomRef.current = zoom;
          setWidgetZoom(zoom);
        }
      })
      .catch((error) => {
        console.error('Could not load widget zoom:', error);
      })
      .finally(() => {
        if (!cancelled) setWidgetZoomLoaded(true);
      });
    return () => {
      cancelled = true;
    };
  }, [loaded, widgetId]);

  useEffect(() => {
    if (!isTauri() || widgetId) return;
    let cancelled = false;
    let unlisten: (() => void) | undefined;

    listen<string[]>('widget-windows-changed', (event) => {
      setDetachedWidgets(event.payload.filter((widget): widget is WidgetWindowId =>
        widgetWindowIds.includes(widget as WidgetWindowId)
      ));
    }).then((stopListening) => {
      if (cancelled) {
        stopListening();
        return;
      }
      unlisten = stopListening;
    });

    invoke<string[]>('get_detached_widgets')
      .then((widgets) => {
        if (cancelled) return;
        setDetachedWidgets(widgets.filter((widget): widget is WidgetWindowId =>
          widgetWindowIds.includes(widget as WidgetWindowId)
        ));
      })
      .catch((error) => console.error('Could not load detached widgets:', error));

    return () => {
      cancelled = true;
      unlisten?.();
    };
  }, [widgetId]);

  const changeWidgetZoom = useCallback(async (zoom: number) => {
    if (!widgetId || !isTauri()) return;
    const nextZoom = Math.min(2, Math.max(0.5, Number(zoom.toFixed(2))));
    const currentZoom = widgetZoomRef.current;
    if (nextZoom === currentZoom) return;
    const canvasWidth = window.innerWidth / currentZoom;
    const canvasHeight = window.innerHeight / currentZoom;

    try {
      const savedZoom = await invoke<number>('set_widget_zoom', { zoom: nextZoom });
      widgetZoomRef.current = savedZoom;
      setWidgetZoom(savedZoom);
    } catch (error) {
      widgetZoomRef.current = currentZoom;
      setWidgetZoom(currentZoom);
      console.error('Could not save widget zoom:', error);
      return;
    }

    try {
      await getCurrentWindow().setSize(
        new LogicalSize(
          canvasWidth * widgetZoomRef.current,
          canvasHeight * widgetZoomRef.current
        )
      );
    } catch (error) {
      console.error('Could not resize widget window:', error);
    }
  }, [widgetId]);

  const captureDraggedSize = useCallback(() => {
    if (programmaticResize.current || !hasAppliedWindowSize.current) return;

    const currentZoom = appliedZoom.current;
    const currentLayout = appliedLayout.current;
    canvasSize.current = {
      width: Math.max(MIN_WIDTHS[currentLayout], window.innerWidth / currentZoom),
      height: Math.max(MIN_HEIGHTS[currentLayout], window.innerHeight / currentZoom),
    };
  }, []);

  const openCardPalette = useCallback(() => {
    if (!loaded) return;
    setShowSettings(false);
    setShowNicMenu(false);
    setPaletteDraft((draft) => draft ?? normalizeCardPalette(settings.card_palette));
    setPaletteCollapsed(false);
    setPaletteError(null);
  }, [loaded, settings.card_palette]);

  const cancelCardPalette = useCallback(() => {
    if (savingPalette) return;
    setPaletteDraft(null);
    setPaletteCollapsed(false);
    setPaletteError(null);
  }, [savingPalette]);

  const commitCardPalette = async () => {
    if (!paletteDraft || savingPalette) return;
    setPaletteError(null);
    try {
      await saveCardPalette(paletteDraft);
      setPaletteDraft(null);
      setPaletteCollapsed(false);
    } catch (error) {
      console.error('Failed to save card palette:', error);
      setPaletteError('保存失败，配色草稿仍保留。请重试，或取消恢复原配色。');
    }
  };

  // 动态获取可用的网卡编号
  const availableNics = useMemo(() => {
    const nics = new Set<number>();
    Object.keys(hwData).forEach((key) => {
      const match = key.match(/^(?:Value\.)?SNIC(\d+)/);
      if (match) nics.add(parseInt(match[1], 10));
    });
    return Array.from(nics).sort((a, b) => a - b);
  }, [hwData]);

  // 自动选择第一个可用 NIC(若当前未选或失效)
  useEffect(() => {
    if (!loaded) return;
    const current = settings.nic_index;
    if ((current < 0 || !availableNics.includes(current)) && availableNics.length > 0) {
      update('nic_index', availableNics[0]);
    }
  }, [availableNics, loaded, settings.nic_index, update]);

  const handleNetworkRightClick = useCallback((e: React.MouseEvent) => {
    e.preventDefault();
    e.stopPropagation();
    if (paletteDraft) return;
    setMenuPos({ x: e.clientX, y: e.clientY });
    setShowNicMenu(true);
  }, [paletteDraft]);

  const handleGlobalContextMenu = useCallback((e: React.MouseEvent) => {
    e.preventDefault();
    if (paletteDraft) {
      setPaletteCollapsed(false);
      return;
    }
    setSettingsPos({ x: e.clientX, y: e.clientY });
    setShowSettings(true);
  }, [paletteDraft]);

  useEffect(() => {
    const closeMenu = () => {
      setShowNicMenu(false);
      setShowSettings(false);
    };
    window.addEventListener('click', closeMenu);
    return () => window.removeEventListener('click', closeMenu);
  }, []);

  const formatTime = (date: Date) =>
    `${date.getHours().toString().padStart(2, '0')}:${date.getMinutes().toString().padStart(2, '0')}`;
  const formatDate = (date: Date) =>
    `${date.getFullYear()}/${(date.getMonth() + 1).toString().padStart(2, '0')} ${date
      .getDate()
      .toString()
      .padStart(2, '0')}`;

  // 滚轮缩放
  const handleWheel = useCallback(
    (e: React.WheelEvent) => {
      if (showSettings || paletteDraft) return;
      if (widgetId) {
        void changeWidgetZoom(widgetZoomRef.current + (e.deltaY < 0 ? 0.05 : -0.05));
        return;
      }
      // 在缩放前读取实际窗口尺寸，确保刚拖拽后的尺寸立刻参与缩放比例计算。
      captureDraggedSize();
      const step = 0.05;
      const newZoom = Math.min(
        3.0,
        Math.max(0.3, settings.zoom + (e.deltaY < 0 ? step : -step))
      );
      update('zoom', Number(newZoom.toFixed(2)));
    },
    [captureDraggedSize, changeWidgetZoom, settings.zoom, showSettings, paletteDraft, update, widgetId]
  );

  const isVertical = settings.layout === 'vertical';
  const baseW = isVertical ? BASE_SIZES.vertical.w : BASE_SIZES.horizontal.w;
  const baseH = isVertical ? BASE_SIZES.vertical.h : BASE_SIZES.horizontal.h;
  const zoom = settings.zoom;
  const minW = (isVertical ? MIN_WIDTHS.vertical : MIN_WIDTHS.horizontal) * zoom;
  const minH = (isVertical ? MIN_HEIGHTS.vertical : MIN_HEIGHTS.horizontal) * zoom;

  useEffect(() => {
    if (!loaded || widgetId) return;
    window.addEventListener('resize', captureDraggedSize);
    return () => window.removeEventListener('resize', captureDraggedSize);
  }, [captureDraggedSize, loaded, widgetId]);

  useEffect(() => {
    if (!isTauri() || !loaded || widgetId) return;
    const cardArea = document.querySelector<HTMLElement>('.dashboard-card-area');
    if (!cardArea) return;

    const currentWindow = getCurrentWindow();
    let active = true;
    let frame = 0;
    const reportCardArea = () => {
      if (frame) cancelAnimationFrame(frame);
      frame = requestAnimationFrame(() => {
        frame = 0;
        const bounds = cardArea.getBoundingClientRect();
        void currentWindow
          .scaleFactor()
          .then((scaleFactor) => {
            if (!active) return;
            return invoke('report_main_card_area', {
              left: Math.round(bounds.left * scaleFactor),
              width: Math.max(1, Math.round(bounds.width * scaleFactor)),
            });
          })
          .catch((error) => console.error('Could not report main card area:', error));
      });
    };
    const observer = new ResizeObserver(reportCardArea);
    observer.observe(cardArea);
    reportCardArea();

    return () => {
      active = false;
      observer.disconnect();
      if (frame) cancelAnimationFrame(frame);
    };
  }, [loaded, settings.layout, widgetId, zoom]);

  // 把主题 class 应用到 <html> 上,使 fixed 定位的弹层(SettingsMenu / NIC 菜单)也能继承主题变量
  useEffect(() => {
    const root = document.documentElement;
    root.classList.remove('theme-light', 'theme-tesla', 'theme-ferrari');
    if (settings.theme !== 'dark') {
      root.classList.add(`theme-${settings.theme}`);
    }
  }, [settings.theme]);

  // Tauri 窗口尺寸跟随缩放后的视觉尺寸:
  // 等设置加载完成后再调用,避免首屏把"默认尺寸"先施加一遍造成闪烁
  useEffect(() => {
    if (!isTauri() || !loaded || widgetId) return;
    const currentWindow = getCurrentWindow();
    // 顺序提交尺寸更新，连续缩放时最终应用最后一次尺寸。
    const resize = windowSizeQueue.current
      .catch(() => {})
      .then(async () => {
        if (!hasAppliedWindowSize.current || appliedLayout.current !== settings.layout) {
          canvasSize.current = { width: baseW, height: baseH };
        }

        const previousZoom = appliedZoom.current;
        appliedZoom.current = zoom;
        appliedLayout.current = settings.layout;
        hasAppliedWindowSize.current = true;
        programmaticResize.current = true;

        try {
          // 先解除旧下限，再按拖拽后保存的画布尺寸缩放窗口。
          await currentWindow.setMinSize(null);
          await currentWindow.setSize(
            new LogicalSize(canvasSize.current.width * zoom, canvasSize.current.height * zoom)
          );
          await currentWindow.setMinSize(new LogicalSize(minW, minH));
        } catch (error) {
          appliedZoom.current = previousZoom;
          throw error;
        }
      })
      .catch((error) => {
        console.error('Failed to resize main window:', error);
      });
    windowSizeQueue.current = resize;
    resize.then(() => {
      if (windowSizeQueue.current !== resize) return;
      requestAnimationFrame(() => {
        if (windowSizeQueue.current !== resize) return;
        programmaticResize.current = false;
        captureDraggedSize();
      });
    });
  }, [baseW, baseH, captureDraggedSize, loaded, minH, minW, settings.layout, widgetId, zoom]);

  // 恢复保存的尺寸后等待两帧，再显示隐藏窗口。
  useEffect(() => {
    if (!isTauri() || !loaded || (widgetId && !widgetZoomLoaded)) return;
    let raf1 = 0;
    let raf2 = 0;
    let cancelled = false;
    windowSizeQueue.current
      .catch(() => {})
      .then(
        () =>
          new Promise<void>((resolve) => {
            raf1 = requestAnimationFrame(() => {
              raf2 = requestAnimationFrame(() => resolve());
            });
          })
      )
      .then(() => {
        if (!cancelled) return invoke('show_main_window');
      })
      .catch((error) => {
        console.error('Failed to show main window:', error);
      });

    return () => {
      cancelled = true;
      if (raf1) cancelAnimationFrame(raf1);
      if (raf2) cancelAnimationFrame(raf2);
    };
  }, [loaded, widgetId, widgetZoomLoaded]);

  const wrapCard = (
    widget: WidgetWindowId,
    title: string,
    card: React.ReactNode,
    className = ''
  ) => {
    if (detachedWidgets.includes(widget)) return null;
    return (
      <DetachableCard widget={widget} title={title} className={className}>
        {card}
      </DetachableCard>
    );
  };

  if (widgetId) {
    let widgetContent: React.ReactNode;
    switch (widgetId) {
      case 'cpu':
        widgetContent = (
          <CpuWidget
            cpuName={settings.cpu_name}
            setCpuName={(value) => update('cpu_name', value)}
            getNum={getNum}
            getStr={getStr}
          />
        );
        break;
      case 'gpu':
        widgetContent = (
          <GpuWidget
            gpuName={settings.gpu_name}
            setGpuName={(value) => update('gpu_name', value)}
            getNum={getNum}
            getStr={getStr}
          />
        );
        break;
      case 'system':
        widgetContent = (
          <SystemTelemetryWidget
            networkName={settings.network_name}
            setNetworkName={(value) => update('network_name', value)}
            nicIndex={settings.nic_index}
            getStr={getStr}
            getNum={getNum}
            onContextMenu={handleNetworkRightClick}
          />
        );
        break;
      case 'memory':
        widgetContent = <RamWidget getNum={getNum} getStr={getStr} />;
        break;
      case 'network':
        widgetContent = (
          <NetworkWidget
            networkName={settings.network_name}
            setNetworkName={(value) => update('network_name', value)}
            nicIndex={settings.nic_index}
            getStr={getStr}
            getNum={getNum}
            onContextMenu={handleNetworkRightClick}
          />
        );
        break;
      case 'storage':
        widgetContent = <StorageWidget getStr={getStr} getNum={getNum} />;
        break;
      case 'frames':
        widgetContent = <FrameMetricsWidget getStr={getStr} />;
        break;
      case 'uptime':
        widgetContent = <UptimeCard getStr={getStr} getNum={getNum} />;
        break;
    }

    return (
      <div className="h-screen w-screen overflow-hidden" onWheel={handleWheel} onContextMenu={handleGlobalContextMenu}>
        <WidgetWindow
          widget={widgetId}
          zoom={widgetZoom}
          palette={previewPalette}
        >
          {widgetContent}
        </WidgetWindow>

        {paletteDraft && (
          <CardPaletteEditor
            value={paletteDraft}
            collapsed={paletteCollapsed}
            saving={savingPalette}
            error={paletteError}
            onChange={(value) => {
              setPaletteDraft(value);
              setPaletteError(null);
            }}
            onCollapse={setPaletteCollapsed}
            onCancel={cancelCardPalette}
            onSave={commitCardPalette}
          />
        )}

        {showSettings && (
          <SettingsMenu
            x={settingsPos.x}
            y={settingsPos.y}
            onClose={() => setShowSettings(false)}
            onOpenCardPalette={openCardPalette}
            settings={settings}
            update={update}
          />
        )}

        {showNicMenu && (
          <div
            className="fixed z-[100] rounded border border-[var(--accent)] bg-[var(--bg-panel)] py-1 font-mono text-[13px] shadow-lg"
            style={{ top: menuPos.y, left: menuPos.x }}
            onClick={(event) => event.stopPropagation()}
            onContextMenu={(event) => event.stopPropagation()}
          >
            <div className="mb-1 border-b border-[var(--border-color)] px-2 py-1 text-[var(--text-secondary)]">
              Select Network Adapter
            </div>
            {availableNics.length > 0 ? (
              availableNics.map((nic) => (
                <div
                  key={nic}
                  className={
                    'cursor-pointer px-4 py-1 hover:bg-[var(--accent)] hover:bg-opacity-20 ' +
                    (settings.nic_index === nic ? 'text-[var(--accent)]' : 'text-[var(--text-primary)]')
                  }
                  onClick={() => {
                    update('nic_index', nic);
                    setShowNicMenu(false);
                  }}
                >
                  {getStr('SNIC' + nic + 'NAME', 'NIC ' + nic)}
                </div>
              ))
            ) : (
              <div className="px-4 py-1 text-[var(--text-primary)]">No NICs found</div>
            )}
          </div>
        )}
      </div>
    );
  }

  return (
    <div
      className="w-screen h-screen overflow-hidden bg-transparent"
      onWheel={handleWheel}
    >
      {/* 按窗口反算逻辑画布尺寸，再用缩放倍率映射回实际窗口宽高。 */}
      <div
        style={{
          width: `${100 / zoom}%`,
          height: `${100 / zoom}%`,
          transform: `scale(${zoom})`,
          transformOrigin: 'top left',
        }}
      >
        <div
          onContextMenu={handleGlobalContextMenu}
          onMouseDown={(event) => {
            if (event.button !== 0 || event.target !== event.currentTarget || !isTauri()) return;
            getCurrentWindow().startDragging().catch((error) => {
              console.error('startDragging failed:', error);
            });
          }}
          data-card-palette={previewPalette.enabled ? 'enabled' : 'disabled'}
          className="dashboard-surface relative bg-[var(--bg-main)] text-[var(--text-primary)] font-mono flex shadow-2xl overflow-hidden p-4"
          style={{
            width: '100%',
            height: '100%',
            ...cardPaletteVariables(previewPalette),
            backgroundImage:
              'radial-gradient(circle at 20% 30%, var(--bg-gradient-1) 0%, transparent 40%), radial-gradient(circle at 80% 70%, var(--bg-gradient-2) 0%, transparent 40%)',
          }}
        >
          {/* Tauri v2 拖动区域:左键按下顶部 32px 区域开始拖动窗口 */}
          <div
            data-tauri-drag-region
            className="pointer-events-none absolute top-0 left-0 w-full h-8 z-50 cursor-move select-none"
          />

          {/* 状态指示灯 */}
          <div
            className="absolute top-4 right-4 w-2 h-2 rounded-full z-50 shadow-[0_0_8px_currentColor] transition-colors"
            style={{
              color: statusColor,
              backgroundColor: 'currentColor',
            }}
            title={pawnIoWarning ?? status}
            aria-label={pawnIoWarning ?? status}
          />

          {isVertical ? (
            // ============ 纵向布局 ============
            <div className="dashboard-card-area dashboard-layout-vertical flex flex-col gap-2 w-full h-full pt-2">
              <div
                data-tauri-drag-region
                className="dashboard-drag-region flex flex-row items-center justify-between pb-2 border-b border-[var(--border-color)]/50 mt-1 px-1 cursor-move"
              >
                <div className="flex items-center gap-3">
                  <div className="flex flex-col items-start leading-none gap-1">
                    <AnimatedWeather
                      icon={weather.split('|')[0]}
                      className="text-4xl text-[var(--accent)] font-semibold"
                    />
                    <span className="text-lg font-light text-[var(--text-secondary)]">
                      {weather.split('|')[1]}
                    </span>
                  </div>
                </div>
                <div className="flex flex-col items-end">
                  <div className="font-digital text-4xl tracking-widest leading-none font-bold text-[var(--text-primary)]">
                    {formatTime(time)}
                  </div>
                  <div className="flex items-center gap-1 text-base text-[var(--text-secondary)] uppercase mt-1">
                    <Calendar size={12} />
                    {formatDate(time)}
                  </div>
                </div>
              </div>

              <div className="dashboard-card-stack flex flex-col gap-2 w-full">
                {wrapCard(
                  'cpu',
                  settings.cpu_name,
                  <CpuWidget
                    cpuName={settings.cpu_name}
                    setCpuName={(value) => update('cpu_name', value)}
                    getNum={getNum}
                    getStr={getStr}
                  />,
                  'w-full'
                )}
                {wrapCard(
                  'gpu',
                  settings.gpu_name,
                  <GpuWidget
                    gpuName={settings.gpu_name}
                    setGpuName={(value) => update('gpu_name', value)}
                    getNum={getNum}
                    getStr={getStr}
                  />,
                  'w-full'
                )}
                {wrapCard(
                  'system',
                  'System',
                  <SystemTelemetryWidget
                    networkName={settings.network_name}
                    setNetworkName={(value) => update('network_name', value)}
                    nicIndex={settings.nic_index}
                    getStr={getStr}
                    getNum={getNum}
                    onContextMenu={handleNetworkRightClick}
                  />,
                  'w-full'
                )}
              </div>

              {wrapCard('frames', 'Frame Metrics', <FrameMetricsWidget getStr={getStr} />, 'w-full')}

              {wrapCard(
                'uptime',
                'Uptime',
                <UptimeCard className="flex-1 mt-auto min-h-[88px]" getStr={getStr} getNum={getNum} />,
                'flex-1 mt-auto min-h-[88px] w-full'
              )}
            </div>
          ) : (
            // ============ 横向布局 ============
            <div className="dashboard-card-area flex flex-col gap-3 w-full h-full pt-2 pb-1">
              <div className="grid grid-cols-[250px_1fr] gap-4 min-h-0 shrink overflow-y-auto" onWheel={(event) => event.stopPropagation()}>
                <div className="flex flex-col justify-between h-full pb-0">
                  <div
                    data-tauri-drag-region
                    className="dashboard-drag-region flex flex-row items-center justify-between pb-2 border-b border-[var(--border-color)]/40 px-1 mt-1 cursor-move"
                  >
                    <div className="flex items-center gap-3">
                      <div className="flex flex-col items-start leading-none gap-1">
                        <AnimatedWeather 
                          icon={weather.split('|')[0]} 
                          className="text-4xl text-[var(--accent)] font-semibold" 
                        />
                        <span className="text-lg font-light text-[var(--text-secondary)]">
                          {weather.split('|')[1]}
                        </span>
                      </div>
                    </div>
                    <div className="flex flex-col items-end">
                      <div className="font-digital text-4xl tracking-widest leading-none font-bold text-[var(--text-primary)]">
                        {formatTime(time)}
                      </div>
                      <div className="flex items-center gap-1 text-base text-[var(--text-secondary)] uppercase mt-1">
                        <Calendar size={12} />
                        {formatDate(time)}
                      </div>
                    </div>
                  </div>

                  <div className="flex flex-col gap-2 w-full mt-auto pt-2">
                    {wrapCard('memory', 'Memory', <RamWidget getNum={getNum} getStr={getStr} />)}
                    {wrapCard(
                      'storage',
                      'Storage',
                      <StorageWidget getStr={getStr} getNum={getNum} />
                    )}
                    {wrapCard(
                      'network',
                      settings.network_name,
                      <NetworkWidget
                        networkName={settings.network_name}
                        setNetworkName={(value) => update('network_name', value)}
                        nicIndex={settings.nic_index}
                        getStr={getStr}
                        getNum={getNum}
                        onContextMenu={handleNetworkRightClick}
                      />
                    )}
                  </div>
                </div>

                <div
                  className={
                    'grid gap-4 h-full ' +
                    (detachedWidgets.includes('cpu') !== detachedWidgets.includes('gpu')
                      ? 'grid-cols-1'
                      : 'grid-cols-2')
                  }
                >
                  {wrapCard(
                    'cpu',
                    settings.cpu_name,
                    <CpuWidget
                      cpuName={settings.cpu_name}
                      setCpuName={(value) => update('cpu_name', value)}
                      getNum={getNum}
                      getStr={getStr}
                    />,
                    'h-full min-w-0'
                  )}
                  {wrapCard(
                    'gpu',
                    settings.gpu_name,
                    <GpuWidget
                      gpuName={settings.gpu_name}
                      setGpuName={(value) => update('gpu_name', value)}
                      getNum={getNum}
                      getStr={getStr}
                    />,
                    'h-full min-w-0'
                  )}
                </div>
              </div>

              {wrapCard('frames', 'Frame Metrics', <FrameMetricsWidget getStr={getStr} />, 'w-full')}

              {wrapCard(
                'uptime',
                'Uptime',
                <UptimeCard className="uptime-card-landscape flex-1 w-full" getStr={getStr} getNum={getNum} />,
                'flex-1 min-h-0 w-full'
              )}
            </div>
          )}

          {paletteDraft && (
            <CardPaletteEditor
              value={paletteDraft}
              collapsed={paletteCollapsed}
              saving={savingPalette}
              error={paletteError}
              onChange={(value) => {
                setPaletteDraft(value);
                setPaletteError(null);
              }}
              onCollapse={setPaletteCollapsed}
              onCancel={cancelCardPalette}
              onSave={commitCardPalette}
            />
          )}
        </div>
      </div>

      {/* 设置右键菜单 */}
      {showSettings && (
        <SettingsMenu
          x={settingsPos.x}
          y={settingsPos.y}
          onClose={() => setShowSettings(false)}
          onOpenCardPalette={openCardPalette}
          settings={settings}
          update={update}
        />
      )}

      {/* 网卡选择右键菜单 */}
      {showNicMenu && (
        <div
          className="fixed z-[100] bg-[var(--bg-panel)] border border-[var(--accent)] rounded shadow-lg py-1 font-mono text-[13px]"
          style={{ top: menuPos.y, left: menuPos.x }}
          onClick={(e) => e.stopPropagation()}
          onContextMenu={(e) => e.stopPropagation()}
        >
          <div className="px-2 py-1 text-[var(--text-secondary)] border-b border-[var(--border-color)] mb-1">
            Select Network Adapter
          </div>
          {availableNics.length > 0 ? (
            availableNics.map((nic) => (
              <div
                key={nic}
                className={`px-4 py-1 cursor-pointer hover:bg-[var(--accent)] hover:bg-opacity-20 ${
                  settings.nic_index === nic
                    ? 'text-[var(--accent)]'
                    : 'text-[var(--text-primary)]'
                }`}
                onClick={() => {
                  update('nic_index', nic);
                  setShowNicMenu(false);
                }}
              >
                {getStr(`SNIC${nic}NAME`, `NIC ${nic}`)}
              </div>
            ))
          ) : (
            <div className="px-4 py-1 text-[var(--text-primary)]">No NICs found</div>
          )}
        </div>
      )}
    </div>
  );
}
