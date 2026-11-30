import { useEffect, useRef, useState } from 'react';
import { CARD_KINDS, CARD_LABELS, createDefaultCardPalette } from '../utils/cardPalette';
import type { CardKind, CardPaletteSettings } from '../utils/cardPalette';

interface Props {
  value: CardPaletteSettings;
  collapsed: boolean;
  saving: boolean;
  error: string | null;
  onChange: (value: CardPaletteSettings) => void;
  onCollapse: (collapsed: boolean) => void;
  onCancel: () => void;
  onSave: () => void;
}

function ColorField({ kind, value, onChange }: { kind: CardKind; value: string; onChange: (color: string) => void }) {
  const [text, setText] = useState(value);
  useEffect(() => setText(value), [value]);
  return (
    <div className="card-palette-row">
      <input id={`card-color-${kind}`} type="color" value={value}
        onChange={(event) => onChange(event.target.value.toUpperCase())}
        aria-label={`${CARD_LABELS[kind]}底色`} />
      <label htmlFor={`card-color-${kind}`}>{CARD_LABELS[kind]}</label>
      <input type="text" value={text} maxLength={7} spellCheck={false} autoComplete="off"
        aria-label={`${CARD_LABELS[kind]}色号`}
        aria-invalid={!/^#?[0-9a-f]{6}$/i.test(text)}
        title="输入六位十六进制色号，例如 #3058FF；无效输入离开后恢复"
        onChange={(event) => {
          const next = event.target.value;
          setText(next);
          if (/^#?[0-9a-f]{6}$/i.test(next)) onChange(`#${next.replace(/^#/, '').toUpperCase()}`);
        }}
        onBlur={() => setText(value)}
        onKeyDown={(event) => {
          if (event.key === 'Enter') event.currentTarget.blur();
        }} />
    </div>
  );
}

export function CardPaletteEditor({ value, collapsed, saving, error, onChange, onCollapse, onCancel, onSave }: Props) {
  const title = useRef<HTMLHeadingElement>(null);
  const exportField = useRef<HTMLTextAreaElement>(null);
  const [copyText, setCopyText] = useState('');
  const [message, setMessage] = useState('改动即时预览，满意后保存。');

  useEffect(() => {
    if (!collapsed) title.current?.focus({ preventScroll: true });
  }, [collapsed]);
  useEffect(() => {
    const escape = (event: KeyboardEvent) => {
      const target = event.target;
      if (target instanceof HTMLElement &&
        target.closest('input, textarea, select, [contenteditable="true"]') &&
        !target.closest('.card-palette-editor')) return;
      if (event.key === 'Escape' && !event.defaultPrevented && !saving) {
        event.preventDefault();
        onCancel();
      }
    };
    window.addEventListener('keydown', escape);
    return () => window.removeEventListener('keydown', escape);
  }, [onCancel, saving]);
  useEffect(() => {
    if (copyText) { exportField.current?.focus(); exportField.current?.select(); }
  }, [copyText]);

  const setColor = (kind: CardKind, color: string) => {
    onChange({ ...value, enabled: true, colors: { ...value.colors, [kind]: color } });
  };
  const copy = async () => {
    const text = [`启用底色：${value.enabled ? '是' : '否'}`, `底色浓度：${value.strength}%`, ...CARD_KINDS.map((kind) => `${CARD_LABELS[kind]}：${value.colors[kind]}`)].join('\n');
    try {
      if (!navigator.clipboard?.writeText) throw new Error('Clipboard unavailable');
      await navigator.clipboard.writeText(text);
      setCopyText('');
      setMessage('配色已复制。');
    } catch {
      setCopyText(text);
      setMessage('按 Ctrl+C 复制选中的色号。');
    }
  };

  if (collapsed) return (
    <button type="button" className="card-palette-resume" onClick={() => onCollapse(false)}
      onWheel={(event) => event.stopPropagation()}>
      <span className="card-palette-swatches" aria-hidden="true">{CARD_KINDS.map((kind) => <i key={kind} style={{ backgroundColor: value.colors[kind] }} />)}</span>
      继续调整配色 <span aria-hidden="true">⌃</span>
    </button>
  );

  return (
    <section className="card-palette-editor" role="dialog" aria-labelledby="card-palette-title" aria-busy={saving}
      onWheel={(event) => event.stopPropagation()} onContextMenu={(event) => { event.preventDefault(); event.stopPropagation(); }}>
      <header className="card-palette-header">
        <div><span>外观</span><h2 id="card-palette-title" ref={title} tabIndex={-1}>卡片配色</h2></div>
        <button type="button" disabled={saving} onClick={() => onCollapse(true)} title="收起弹窗，查看完整面板">收起 ⌄</button>
      </header>
      <div className="card-palette-body" inert={saving}>
        <label className="card-palette-enabled">启用卡片底色
          <input type="checkbox" role="switch" checked={value.enabled}
            onChange={(event) => onChange({ ...value, enabled: event.target.checked })} />
        </label>
        <div className="card-palette-label"><span>卡片颜色</span><span>点色块调整</span></div>
        <div className="card-palette-fields">
          {CARD_KINDS.map((kind) => <ColorField key={kind} kind={kind} value={value.colors[kind]} onChange={(color) => setColor(kind, color)} />)}
        </div>
        <div className="card-palette-strength-label"><label htmlFor="card-palette-strength">底色浓度</label><output htmlFor="card-palette-strength">{value.strength}%</output></div>
        <input id="card-palette-strength" type="range" min={0} max={12} step={0.5} value={value.strength}
          aria-label="底色浓度" onChange={(event) => onChange({ ...value, enabled: true, strength: Number(event.target.value) })} />
        <div className="card-palette-scale"><span>无底色</span><span>更明显</span></div>
        <div className="card-palette-utilities">
          <button type="button" onClick={() => { onChange(createDefaultCardPalette()); setMessage('已恢复默认，保存后保留。'); }}>恢复默认</button>
          <button type="button" onClick={copy}>复制配色</button>
        </div>
        <p role="status">{message}</p>
        {copyText && <textarea aria-label="可复制的配色结果" ref={exportField} value={copyText} readOnly rows={6} />}
      </div>
      {error && <p className="card-palette-error" role="alert">{error}</p>}
      <footer className="card-palette-footer">
        <button type="button" disabled={saving} onClick={onCancel}>取消</button>
        <button type="button" disabled={saving} onClick={onSave}>{saving ? '正在保存…' : '保存配色'}</button>
      </footer>
    </section>
  );
}
