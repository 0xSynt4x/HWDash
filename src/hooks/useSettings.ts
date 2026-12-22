import { useEffect, useRef, useState, useCallback } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { createDefaultCardPalette, normalizeCardPalette } from '../utils/cardPalette';
import type { CardPaletteSettings } from '../utils/cardPalette';

export type Theme = 'dark' | 'light' | 'tesla' | 'ferrari';
export type Layout = 'vertical' | 'horizontal';

export interface AppSettings {
  theme: Theme;
  layout: Layout;
  zoom: number;
  cpu_name: string;
  gpu_name: string;
  network_name: string;
  nic_index: number;
  latitude: number;
  longitude: number;
  location_name: string;
  weather_province: string;
  weather_city: string;
  card_palette: CardPaletteSettings;
}

const DEFAULT_SETTINGS: AppSettings = {
  theme: 'dark',
  layout: 'vertical',
  zoom: 1,
  cpu_name: 'AMD RYZEN 7 9800X3D',
  gpu_name: 'INNO3D RTX 5070 TI',
  network_name: 'NETWORK',
  nic_index: -1,
  latitude: 43.8,
  longitude: 87.6,
  location_name: 'Urumqi',
  weather_province: '新疆',
  weather_city: '乌鲁木齐',
  card_palette: createDefaultCardPalette(),
};

const isTauri = (): boolean => '__TAURI_INTERNALS__' in window;

/**
 * 设置 hook:启动时从便携 settings.json 读取,变更时去抖写回。
 * 浏览器调试模式下退化为内存态(不持久化)。
 *
 * 关键约束:
 * - 仅在用户/程序通过 update/updateMany 修改后才写回(dirtyRef),避免启动时把刚读到的内容再回写一遍。
 */
export function useSettings() {
  const [settings, setSettings] = useState<AppSettings>(DEFAULT_SETTINGS);
  const [loaded, setLoaded] = useState(false);
  const [savingPalette, setSavingPalette] = useState(false);
  const settingsRef = useRef(settings);
  const baseSettingsRef = useRef<AppSettings>(DEFAULT_SETTINGS);
  const writeTimer = useRef<number | null>(null);
  const dirtyRef = useRef(false);
  const savingPaletteRef = useRef(false);
  const writeQueue = useRef<Promise<unknown>>(Promise.resolve());

  // 自动保存与显式保存共用队列，避免旧快照在新配色之后落盘。
  const persist = useCallback((snapshot: AppSettings) => {
    const baseSnapshot = baseSettingsRef.current;
    const pending = writeQueue.current.catch(() => {}).then(() =>
      invoke<AppSettings>('write_settings', { settings: snapshot, baseSettings: baseSnapshot })
    );
    writeQueue.current = pending;
    return pending.then((saved) => {
      baseSettingsRef.current = saved;
      if (!dirtyRef.current && !savingPaletteRef.current) {
        settingsRef.current = saved;
        setSettings(saved);
      }
      return saved;
    });
  }, []);

  useEffect(() => {
    if (!loaded || !isTauri()) return;
    let cancelled = false;
    let unlisten: (() => void) | undefined;

    listen<AppSettings>('settings-changed', (event) => {
      if (dirtyRef.current || savingPaletteRef.current) return;
      const restored = {
        ...DEFAULT_SETTINGS,
        ...event.payload,
        card_palette: normalizeCardPalette(event.payload.card_palette),
      };
      baseSettingsRef.current = restored;
      settingsRef.current = restored;
      setSettings(restored);
    }).then((stopListening) => {
      if (cancelled) {
        stopListening();
        return;
      }
      unlisten = stopListening;
    });

    return () => {
      cancelled = true;
      unlisten?.();
    };
  }, [loaded]);

  // 启动时加载
  useEffect(() => {
    let cancelled = false;
    (async () => {
      if (!isTauri()) {
        setLoaded(true);
        return;
      }
      try {
        const remote = await invoke<AppSettings>('read_settings');
        if (!cancelled) {
          const restored = {
            ...DEFAULT_SETTINGS,
            ...remote,
            card_palette: normalizeCardPalette(remote.card_palette),
          };
          baseSettingsRef.current = restored;
          settingsRef.current = restored;
          setSettings(restored);
        }
      } catch (e) {
        console.error('Failed to read settings:', e);
      } finally {
        if (!cancelled) setLoaded(true);
      }
    })();
    return () => {
      cancelled = true;
    };
  }, []);

  // 去抖写回:仅当 dirtyRef 为真时执行；配色草稿不进入这里。
  useEffect(() => {
    if (!loaded || !isTauri() || !dirtyRef.current || savingPalette) return;
    if (writeTimer.current !== null) window.clearTimeout(writeTimer.current);
    writeTimer.current = window.setTimeout(() => {
      writeTimer.current = null;
      if (savingPaletteRef.current) return;
      dirtyRef.current = false;
      persist(settingsRef.current).catch((e) => {
        dirtyRef.current = true;
        console.error('Failed to write settings:', e);
      });
    }, 300);
    return () => {
      if (writeTimer.current !== null) window.clearTimeout(writeTimer.current);
    };
  }, [settings, loaded, savingPalette, persist]);

  const update = useCallback(<K extends keyof AppSettings>(key: K, value: AppSettings[K]) => {
    const previous = settingsRef.current;
    if (previous[key] === value) return;
    dirtyRef.current = true;
    const next = { ...previous, [key]: value };
    settingsRef.current = next;
    setSettings(next);
  }, []);

  const updateMany = useCallback((patch: Partial<AppSettings>) => {
    dirtyRef.current = true;
    const next = { ...settingsRef.current, ...patch };
    settingsRef.current = next;
    setSettings(next);
  }, []);

  // 只有落盘成功才提交配色；失败时保留草稿，取消仍能恢复原配色。
  const saveCardPalette = useCallback(async (palette: CardPaletteSettings) => {
    if (!loaded || savingPaletteRef.current) throw new Error('设置尚未就绪，请稍后重试');
    savingPaletteRef.current = true;
    setSavingPalette(true);
    if (writeTimer.current !== null) {
      window.clearTimeout(writeTimer.current);
      writeTimer.current = null;
    }
    let hadPendingChanges = false;
    try {
      await writeQueue.current.catch(() => {});
      const normalized = normalizeCardPalette(palette);
      const snapshot = { ...settingsRef.current, card_palette: normalized };
      hadPendingChanges = dirtyRef.current;
      dirtyRef.current = false;
      const committed = isTauri() ? await persist(snapshot) : snapshot;
      settingsRef.current = committed;
      baseSettingsRef.current = committed;
      setSettings(committed);
    } catch (error) {
      dirtyRef.current = hadPendingChanges || dirtyRef.current;
      throw error;
    } finally {
      savingPaletteRef.current = false;
      setSavingPalette(false);
    }
  }, [loaded, persist]);

  return { settings, loaded, update, updateMany, saveCardPalette, savingPalette };
}
