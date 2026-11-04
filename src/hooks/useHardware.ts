import { useState, useEffect, useCallback } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { heartbeat, markPaint } from '../utils/diagnostics';

const isTauri = (): boolean => '__TAURI_INTERNALS__' in window;

export type HardwareData = Record<string, string>;

const TICK_INTERVAL_MS = 500;

/**
 * 驱动硬件数据读取(通过 LibreHardwareMonitor Sidecar)与时钟更新
 * 合并为单个 2Hz tick,减少 React state 更新次数
 *
 * 500ms 必须与 sidecar 的 CacheTtl(400ms)配套:TTL 一旦 >= 本间隔,
 * 就会每隔一拍命中缓存、拿到上一拍的重复值。
 */
export function useHardware() {
  const [hwData, setHwData] = useState<HardwareData>({});
  const [time, setTime] = useState(() => new Date());
  const [status, setStatus] = useState('Connecting...');

  useEffect(() => {
    let cancelled = false;
    // 🔴 防止请求堆积:
    //   setInterval 每 500ms 触发一次 tick,但 tick 里的 invoke 是异步的 ——
    //   上一次没返回时,下一次照发。sidecar 启动要 ~7 秒,这期间每个请求
    //   都会耗满超时,于是堆积十几��并发请求,每个返回都触发一次 React 重渲染,
    //   **面板看上去就是卡死的**。这就是 freeze 的真正机制。
    //
    //   所以:上一个请求还在飞就跳过这一拍,绝不并发。
    let inFlight = false;

    const tick = async () => {
      if (cancelled) return;
      // 时钟总是更新
      setTime(new Date());

      // 🔴 心跳:检测主线程被卡住(面板 freeze)。
      //   两拍之间隔太久 ⇒ 这段时间主线程没跑定时器 ⇒ 真的卡住了。
      heartbeat();

      // 硬件数据仅在 Tauri 环境下读取
      if (!isTauri()) {
        setStatus('Browser mode (No Hardware)');
        return;
      }

      if (inFlight) return;
      inFlight = true;
      try {
        const rawData = await invoke<HardwareData>('get_hardware_data');
        if (cancelled) return;
        if (rawData && Object.keys(rawData).length > 0) {
          setHwData(rawData);
          setStatus('Connected');
          // 数据到位 = 一帧已经渲染出去
          markPaint();
        } else {
          setStatus('No sensor data. Is Sidecar running?');
        }
      } catch (e) {
        if (cancelled) return;
        setStatus(`Error: ${String(e)}`);
      } finally {
        inFlight = false;
      }
    };

    // 立即执行一次,后续每秒
    tick();
    const timer = window.setInterval(tick, TICK_INTERVAL_MS);

    return () => {
      cancelled = true;
      window.clearInterval(timer);
    };
  }, []);

  const getStr = useCallback(
    (key: string, fallback = '0'): string =>
      hwData[`Value.${key}`] ?? hwData[key] ?? fallback,
    [hwData]
  );

  const getNum = useCallback(
    (key: string): number => {
      const raw = hwData[`Value.${key}`] ?? hwData[key];
      if (raw === undefined || raw === null) return 0;
      const n = parseFloat(raw);
      return Number.isFinite(n) ? n : 0;
    },
    [hwData]
  );

  return { hwData, time, status, getStr, getNum };
}
