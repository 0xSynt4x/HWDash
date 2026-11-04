/**
 * 前端诊断:捕捉「面板 freeze」和运行时错误。
 *
 * 🔴 为什么需要:
 *   面板 freeze(卡住一会儿)的时候,后端日志是**完全看不到线索**的 ——
 *   采集正常、接口正常,但界面就是不动。要定位它,必须从 webview 这一侧
 *   记录:什么时候开始不刷新了、当时的 JS 状态是什么、有没有报错。
 *
 * 记录方式:把事件通过 Tauri command 写进 exe 同目录的 hwdash-webview.log。
 * 浏览器调试模式(非 Tauri)下退化成 console,不影响开发。
 */

import { invoke } from '@tauri-apps/api/core';

const isTauri = (): boolean => '__TAURI_INTERNALS__' in window;

/** 最近一次成功渲染的时间戳(performance.now())。 */
let lastPaintAt = performance.now();

/**
 * 记录一次心跳 —— 由 useHardware 的每次 tick 调用。
 *
 * 看门狗逻辑:如果两次心跳之间隔了远超正常周期(正常 500ms),
 * 说明主线程被阻塞了(真的 freeze 了),记录一条。
 */
const HEARTBEAT_INTERVAL_MS = 500;
/** 超过这个间隔才算异常 —— 留 6 倍余量,免得正常抖动被误报。 */
const FREEZE_THRESHOLD_MS = HEARTBEAT_INTERVAL_MS * 6;

let lastHeartbeatAt = performance.now();
let freezeReported = false;

/** 把一条诊断消息发给 Rust 落盘。 */
async function sendLog(level: string, message: string): Promise<void> {
  if (!isTauri()) {
    console.log(`[hwdash:${level}] ${message}`);
    return;
  }
  try {
    await invoke('write_diagnostic', { level, message });
  } catch {
    // 落盘失败也不能影响主流程
    console.log(`[hwdash:${level}] ${message}`);
  }
}

/**
 * 心跳:每次数据刷新时调用。
 * 顺便检测"上一次心跳到现在隔太久"—— 那就是主线程被卡住的信号。
 */
export function heartbeat(): void {
  const now = performance.now();
  const gap = now - lastHeartbeatAt;

  if (gap > FREEZE_THRESHOLD_MS && !freezeReported) {
    freezeReported = true;
    sendLog(
      'FREEZE',
      `Main thread stalled for ${Math.round(gap)}ms ` +
        `(expected ~${HEARTBEAT_INTERVAL_MS}ms). Last paint was ` +
        `${Math.round(now - lastPaintAt)}ms ago.`
    );
  } else if (gap <= FREEZE_THRESHOLD_MS) {
    freezeReported = false;
  }

  lastHeartbeatAt = now;
}

/** 标记一次成功渲染(用于计算"距上次画面更新多久")。 */
export function markPaint(): void {
  lastPaintAt = performance.now();
}

/**
 * 安装全局错误捕获。
 *
 * 未捕获的异常 / Promise 拒绝以前只会打在 DevTools 里(用户看不到),
 * 面板表现就是"莫名其妙不动了"。现在全部落盘。
 */
export function installErrorCapture(): void {
  window.addEventListener('error', (e) => {
    sendLog(
      'ERROR',
      `Uncaught error: ${e.message} @ ${e.filename}:${e.lineno}:${e.colno}`
    );
  });

  window.addEventListener('unhandledrejection', (e) => {
    const reason = e.reason;
    sendLog(
      'REJECT',
      `Unhandled rejection: ${
        reason instanceof Error ? `${reason.name}: ${reason.message}` : String(reason)
      }`
    );
  });

  // 记一条启动标记 —— 日志里看到这条就知道 webview 确实起来了。
  sendLog('INFO', 'Webview diagnostics installed');
}
