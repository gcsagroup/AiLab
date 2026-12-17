import { useEffect, useId, useRef, useState } from 'react';
import { api } from './api';

type Strategy = { id: string; label: string; description: string; order: number; companion?: boolean };
const definitions = import.meta.glob<Strategy>('../../windows-ui/hf/speculative/*.json', { eager: true, import: 'default' });
const bundled = Object.values(definitions).sort((a, b) => a.order - b.order);
const customOption = { id: 'custom', label: '自定义', description: '选择本机的预测头或草稿模型，AiLab 会根据 GGUF 权重识别解码方式。' };
const optionsFor = (strategies: Strategy[]) => [
  { id: 'auto', label: '自动', description: '优先使用配套预测头或草稿模型，其次尝试 n-gram。' },
  ...strategies,
  ...(strategies.some(p => p.id === 'ngram')
    ? [{ id: 'ngram+', label: 'n-gram+', description: '先从系统提示词、用户输入和已生成文本中查找重复片段，查不到时由所选模型起草。' }] : []),
  customOption,
  { id: 'off', label: '关闭', description: '仅使用主模型逐词元生成。' },
];

export function usesCustomDraft(mode?: string) {
  return mode === 'custom' || mode === 'ngram+custom';
}

export function decoderLabel(mode: string) {
  const options = optionsFor(bundled);
  return mode.split('+').map(id => {
    if (id === 'draft-simple') return '独立草稿模型';
    if (id === 'draft-eagle3') return 'EAGLE-3';
    return options.find(option => option.id === id)?.label ?? id;
  }).join(' + ');
}

export function SpeculativeSettings({ mode = 'off', draftPath, unavailable = {}, disabled, onChange }: {
  mode?: string; draftPath?: string; unavailable?: Record<string, string>; disabled?: boolean;
  onChange: (mode: string, draftPath?: string) => void;
}) {
  const id = useId();
  const picker = useRef<HTMLInputElement>(null);
  const [fileError, setFileError] = useState('');
  const [strategies,setStrategies] = useState(bundled);
  useEffect(() => {
    let current = true;
    if (window.ailabHF) void api<Strategy[]>('GET','/models/speculative-strategies').then(items => {
      if (current && Array.isArray(items)) setStrategies(items);
    }).catch(() => {});
    return () => { current = false; };
  }, []);
  const options = optionsFor(strategies);
  const companions = [...strategies.filter(option => option.companion), customOption];
  const combined = mode.startsWith('ngram+');
  const availableCompanions = companions.filter(option => !unavailable[option.id]);
  const preferredCompanion = availableCompanions.find(option => option.id === mode) ?? availableCompanions[0];
  const selected = options.find(option => option.id === (combined ? 'ngram+' : mode));
  const reason = (value: string) => value === 'ngram+' ? unavailable.ngram ||
    (!preferredCompanion && '当前模型没有可用的组合方式。') : unavailable[value];
  const filename = draftPath?.split(/[\\/]/).pop();
  function chooseMode(value: string) {
    if (value === 'ngram+') {
      if (!preferredCompanion) return;
      value += preferredCompanion.id;
    }
    setFileError('');
    onChange(value, usesCustomDraft(value) ? draftPath : undefined);
  }
  return <>
      <label htmlFor={id}>投机解码</label>
      <div className="speculative-choice">
        <select id={id} value={combined ? 'ngram+' : mode} disabled={disabled} aria-describedby={id + '-help'}
          onChange={e => chooseMode(e.target.value)}>
          {options.map(option => <option key={option.id} value={option.id} disabled={Boolean(reason(option.id))}
            title={reason(option.id) || option.description}>{option.label}{reason(option.id) ? '（不可用）' : ''}</option>)}
        </select>
        <small className="muted" id={id + '-help'}>{reason(selected?.id || '') || selected?.description}</small>
      </div>
      {combined && <label className="speculative-extra">组合方式
        <select disabled={disabled} value={mode.slice(6)} onChange={e => chooseMode('ngram+' + e.target.value)}>
          {companions.map(item => <option key={item.id} value={item.id} disabled={Boolean(unavailable[item.id])}>n-gram + {item.label}</option>)}
        </select>
      </label>}
      {usesCustomDraft(mode) && <div className="speculative-extra">
        <button type="button" className="button" disabled={disabled} onClick={() => picker.current?.click()}>
          {filename ? '更换 GGUF 文件' : '选择 GGUF 文件'}
        </button>
        <input ref={picker} type="file" hidden accept=".gguf,.gguf_file" aria-label="选择预测头或草稿模型" disabled={disabled}
          onChange={async event => {
            const file = event.target.files?.[0];
            event.target.value = '';
            if (!file) return;
            const path = await window.ailabHF?.filePath?.(file);
            if (!path) { setFileError('无法读取所选文件的位置，请重新选择本机文件。'); return; }
            setFileError(''); onChange(mode, path);
          }} />
        <small className="muted" title={draftPath} aria-live="polite">{filename || '尚未选择文件'}</small>
        {fileError && <small role="alert">{fileError}</small>}
      </div>}
  </>;
}
