import React, { useState, useEffect, useMemo } from 'react';
import type { LucideIcon } from 'lucide-react';
import type { CardKind } from '../utils/cardPalette';

interface PanelProps {
  children: React.ReactNode;
  className?: string;
  card?: CardKind;
}

export const Panel: React.FC<PanelProps> = ({ children, className = '', card }) => (
  <div
    data-card-kind={card}
    className={`flex flex-col mb-1 bg-[var(--glass-bg)] border border-[var(--glass-border)] rounded-md p-1.5 shadow-[var(--shadow-sm)] hover:shadow-[var(--shadow-md)] hover:border-[var(--border-hover)] transition-all duration-300 ${className}`}
  >
    {children}
  </div>
);

interface PanelHeaderProps {
  icon?: LucideIcon;
  title: string;
  rightText?: React.ReactNode;
  onTitleChange?: (newTitle: string) => void;
}

export const PanelHeader: React.FC<PanelHeaderProps> = ({ icon: Icon, title, rightText, onTitleChange }) => {
  const [isEditing, setIsEditing] = useState(false);
  const [editValue, setEditValue] = useState(title);

  // 当外部 title 变化(例如从设置加载)时同步本地编辑值
  useEffect(() => {
    setEditValue(title);
  }, [title]);

  const handleBlur = () => {
    setIsEditing(false);
    if (onTitleChange && editValue.trim() !== '') {
      onTitleChange(editValue.trim());
    } else {
      setEditValue(title);
    }
  };

  const handleKeyDown = (e: React.KeyboardEvent) => {
    if (e.key === 'Enter') handleBlur();
    else if (e.key === 'Escape') {
      setIsEditing(false);
      setEditValue(title);
    }
  };

  return (
    <div className="flex items-center justify-between font-mono text-[15px] uppercase tracking-[2px] text-[var(--accent)] mb-0.5 px-1 border-b border-[var(--border-color)]/50 pb-0.5 leading-none">
      <div className="flex items-center gap-2 flex-1">
        {Icon && <Icon size={13} strokeWidth={2} className="opacity-80" />}
        {isEditing ? (
          <input
            autoFocus
            value={editValue}
            onChange={(e) => setEditValue(e.target.value)}
            onBlur={handleBlur}
            onKeyDown={handleKeyDown}
            className="bg-transparent border-b border-[var(--accent)] outline-none text-[var(--accent)] w-full font-semibold"
          />
        ) : (
          <span
            onClick={() => onTitleChange && setIsEditing(true)}
            className={
              onTitleChange
                ? 'cursor-text hover:text-[var(--text-primary)] transition-colors font-semibold'
                : 'font-semibold'
            }
          >
            {title}
          </span>
        )}
      </div>
      {rightText && <span className="ml-2 text-[11px]">{rightText}</span>}
    </div>
  );
};

interface StatRowProps {
  icon?: LucideIcon;
  label: string | React.ReactNode;
  compactLabel?: string;
  value: string | React.ReactNode;
  colorClass?: string;
}

export const StatRow: React.FC<StatRowProps> = ({
  icon: Icon,
  label,
  compactLabel,
  value,
  colorClass = 'text-[var(--text-primary)]',
}) => (
  <div className="flex min-w-0 items-center justify-between px-1 py-0 font-mono text-[14px] leading-tight hover:bg-[var(--bg-gradient-1)]/30 transition-colors rounded">
    <div
      className="stat-row-label flex items-center gap-2 text-[var(--text-secondary)] w-24 shrink-0"
      title={typeof label === 'string' ? label.replace(/:$/, '') : undefined}
    >
      {Icon && <Icon size={12} className="opacity-60 shrink-0" />}
      <span className="stat-row-label-text truncate">{label}</span>
      {compactLabel && <span className="stat-row-compact-label hidden">{compactLabel}</span>}
    </div>
    <div className={`min-w-0 overflow-hidden font-mono ${colorClass} text-right`}>{value}</div>
  </div>
);

interface BarGraphProps {
  load?: number;
}

export const BarGraph: React.FC<BarGraphProps> = ({ load = 0 }) => {
  const [history, setHistory] = useState<number[]>(() => Array(30).fill(0));
  useEffect(() => {
    setHistory((prev) => [...prev.slice(1), load]);
  }, [load]);

  // 🔴 缓存渲染用的数组,避免每次父组件重渲染都重建 30 个 div。
  //
  //   这个组件挂在 CPU/GPU 卡片里,父组件每 500ms 至少渲染两次
  //   (hwData 变化 + 自己的 setHistory)⇒ 每秒重建 60 次 × 30 个 div。
  //   而且 div 上有 transition-all,重建 DOM 会让过渡动画重新开始 ——
  //   缓存后只有 history 真变了才重建,视觉更稳(不是更花)。
  const bars = useMemo(
    () =>
      history.map((h, i) => ({
        h,
        opacity: Math.max(0.3, (i + 1) / history.length),
        isLast: i === history.length - 1,
      })),
    [history]
  );

  return (
    <div className="flex items-end justify-between h-7 px-1 pt-1 gap-[2px]">
      {bars.map((b, i) => (
        <div key={i} className="w-full bg-[var(--border-color)]/30 rounded-t-sm relative" style={{ height: '100%' }}>
          <div
            className="absolute bottom-0 w-full rounded-t-sm transition-all duration-300"
            style={{
              height: `${Math.max(2, b.h)}%`,
              backgroundColor: 'var(--accent)',
              opacity: b.opacity,
              boxShadow: b.isLast ? '0 0 8px var(--accent-glow)' : 'none',
            }}
          />
        </div>
      ))}
    </div>
  );
};

interface DynamicLineGraphProps {
  cpuPower?: number;
  gpuPower?: number;
  fps?: number;
}

interface HistoryPoint {
  cpu: number;
  gpu: number;
  fps: number;
}

export const DynamicLineGraph: React.FC<DynamicLineGraphProps> = ({
  cpuPower = 0,
  gpuPower = 0,
  fps = 0,
}) => {
  const [history, setHistory] = useState<HistoryPoint[]>(() =>
    Array.from({ length: 60 }, () => ({ cpu: 0, gpu: 0, fps: 0 }))
  );
  useEffect(() => {
    setHistory((prev) => [...prev.slice(1), { cpu: cpuPower, gpu: gpuPower, fps }]);
  }, [cpuPower, gpuPower, fps]);

  // Keep the same 60 samples and per-series scales; only the chart geometry changes.
  const paths = useMemo(() => {
    const maxValues = { cpu: 150, gpu: 350, fps: 144 };
    return (['cpu', 'gpu', 'fps'] as const).map((key) => {
      const coordinates = history.map((data, i) => ({
        x: 2 + (i / (history.length - 1)) * 232,
        y: 139 - (Math.min(data[key], maxValues[key]) / maxValues[key]) * 135,
      }));
      return {
        key,
        points: coordinates.map(({ x, y }) => `${x},${y}`).join(' '),
      };
    });
  }, [history]);

  return (
    <div className="relative w-full h-full">
      <svg
        className="absolute inset-0 w-full h-full"
        preserveAspectRatio="none"
        viewBox="0 0 236 143"
        role="img"
        aria-label="CPU power, GPU power and FPS history"
      >
        <title>CPU / GPU / FPS history</title>
        <desc>CPU: 0–150 W. GPU: 0–350 W. FPS: 0–144. Each series uses its own scale.</desc>
        {[14.3, 50.05, 85.8, 121.55].map((y) => (
          <line
            key={y}
            x1="2"
            y1={y}
            x2="234"
            y2={y}
            stroke="var(--border-color)"
            strokeWidth="0.5"
            opacity="0.5"
            strokeDasharray="1 4"
            vectorEffect="non-scaling-stroke"
          />
        ))}
        <line x1="2" y1="139" x2="234" y2="139" stroke="var(--border-color)" strokeWidth="0.6" vectorEffect="non-scaling-stroke" />
        {paths.map(({ key, points }) => (
          <g key={key} style={{ color: `var(--chart-${key})` }}>
            <polyline
              points={points}
              fill="none"
              stroke="currentColor"
              strokeWidth="1.1"
              strokeLinecap="round"
              strokeLinejoin="round"
              opacity="0.95"
              vectorEffect="non-scaling-stroke"
            />
          </g>
        ))}
      </svg>
    </div>
  );
};
