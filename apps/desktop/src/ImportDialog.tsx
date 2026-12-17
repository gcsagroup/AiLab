import { useEffect, useId, useLayoutEffect, useRef, useState } from 'react';
import { FolderOpen, ArrowRight, FileCheck2 } from 'lucide-react';
import { isTauri } from '@tauri-apps/api/core';
import { api, canPickFile, errorMessage, pickImport, type ImportKind, type ImportSelection } from './api';
import { Button, Dialog, ErrorNotice, readableSize } from './ui';
import type { ImportPlan, Model } from './types';
import { hasKnownModelBoundary, ModelExecutionNotice } from './ModelExecutionNotice';

function modelLoadingLabel(plan: ImportPlan): string | null {
  if (plan.trust_class === 'restricted_weights' && plan.loader === 'ailab.safetensors_conversion') return 'Safetensors · 本机 GGUF 转换器';
  if (plan.trust_class === 'restricted_weights' && plan.loader === 'ailab.gguf') return 'GGUF · 本机固定加载器';
  if (plan.trust_class === 'restricted_weights' && plan.loader === 'mlx_lm.local_restricted') return '受限权重 · 本机 MLX 加载器';
  if (plan.trust_class === 'restricted_weights' && plan.loader === 'diffusers.fixed_local_safetensors') return '受限权重 · 固定媒体 safetensors 加载器';
  if (plan.trust_class === 'restricted_official_torch' && plan.loader === 'kokoro.fixed_official_weights_only_cpu') return '固定官方权重 · Kokoro 受限加载器';
  return null;
}

type ImportProps = { projectId: string; onClose: () => void } & (
  { kind: ImportKind; sourceFor?: never; onImported: () => void } |
  { kind: 'model'; sourceFor: 'convert' | 'quantize'; onImported: (model: Model) => void }
);

export default function ImportDialog({ kind, projectId, sourceFor, onClose, onImported }: ImportProps) {
  const localModelPicker = kind === 'model' && isTauri() && !!window.ailabHF?.pickAssetPath;
  const pickerAvailable = localModelPicker || (kind === 'dataset' && !!window.ailabHF?.remoteNodes) || canPickFile() || (kind === 'material' && !!window.ailabHF?.pickAssetPath);
  const sourceLabel = sourceFor === 'convert' ? 'Safetensors 模型目录' : 'GGUF 模型文件';
  const label = kind === 'model' ? '模型' : kind === 'material' ? (window.ailabHF ? '素材' : '图片素材') : '数据集';
  const endpoint = kind === 'model' ? 'models' : kind === 'material' ? 'materials' : 'datasets';
  const [selection, setSelection] = useState<ImportSelection>({ path: '' });
  const [name, setName] = useState('');
  const [plan, setPlan] = useState<ImportPlan | null>(null);
  const [error, setError] = useState('');
  const [busy, setBusy] = useState(false);
  const id = useId();
  const review = useRef<HTMLElement>(null);
  const checkOrigin = useRef<HTMLButtonElement | null>(null);
  const loadingLabel = plan && kind === 'model' ? modelLoadingLabel(plan) : null;
  const modelBoundaryKnown = kind !== 'model' || Boolean(plan && loadingLabel && hasKnownModelBoundary(plan.execution_boundary));
  const importKey = useRef<string | null>(null);
  const live = useRef(true);
  const identity = `${projectId}:${kind}`;
  const scope = useRef({ identity });
  if (scope.current.identity !== identity) scope.current = { identity };
  useEffect(() => { live.current = true; return () => { live.current = false; }; }, []);
  useLayoutEffect(() => {
    if (busy) return;
    const origin = checkOrigin.current; checkOrigin.current = null;
    // 检查入口保持可聚焦；只有用户仍留在该入口时，才把焦点交给新结果。
    if (plan && origin === document.activeElement) review.current?.focus();
  }, [busy, plan]);
  function capture() { const started = scope.current; return () => live.current && scope.current === started; }
  async function choose(modelDirectory = false) {
    const isCurrent = capture();
    try {
      const pickAsset = window.ailabHF?.pickAssetPath;
      const result = modelDirectory && pickAsset ? await pickAsset('model-directory')
        : localModelPicker && pickAsset ? await pickAsset('model-file')
        : kind === 'dataset' && window.ailabHF?.remoteNodes && pickAsset ? await pickAsset('dataset')
        : kind === 'material' && pickAsset ? await pickAsset('material') : await pickImport(kind);
      if (isCurrent() && result) { setSelection(result); setPlan(null); setError(''); }
    } catch (e) { if (isCurrent()) setError(errorMessage(e)); }
  }
  async function inspect(origin: HTMLButtonElement) {
    if (busy || !selection.path.trim() || (plan && importKey.current)) return;
    const isCurrent = capture();
    checkOrigin.current = origin;
    setBusy(true); setError(''); setPlan(null);
    try {
      const result = await api<ImportPlan>('POST', `/${endpoint}/import-plans`, { ...selection, name: name.trim() || undefined, project_id: projectId, source_for: sourceFor, ...(kind === 'image-dataset' ? { schema: 'image_caption_v1' } : {}) });
      if (isCurrent()) { setPlan(result); importKey.current = null; }
    } catch (e) { if (isCurrent()) setError(errorMessage(e)); }
    finally { if (isCurrent()) setBusy(false); }
  }
  async function confirm() {
    if (!plan || plan.can_import !== true || !modelBoundaryKnown) return;
    const isCurrent = capture();
    setBusy(true); setError('');
    try {
      importKey.current ||= crypto.randomUUID();
      const result = await api<Model>('POST', `/${endpoint}/imports`, { project_id: projectId, plan_id: plan.plan_id || plan.id, manifest_digest: plan.manifest_digest }, importKey.current);
      if (isCurrent()) {
        if (sourceFor) onImported(result);
        else onImported();
      }
    } catch (e) { if (isCurrent()) setError(errorMessage(e)); }
    finally { if (isCurrent()) setBusy(false); }
  }
  const issues = plan?.blocking || (plan?.issues || []).filter(issue => issue.severity !== 'warning');
  const fileInvalid = Boolean(plan && (plan.can_import !== true || issues.length > 0 || !modelBoundaryKnown));
  const fileErrors = fileInvalid ? `${id}-file-errors` : undefined;
  return <Dialog title={sourceFor ? `添加${sourceLabel}` : `导入本机${label}`} onClose={onClose} preventClose={busy}>
    <p className="muted">{sourceFor === 'convert' ? '选择包含 config.json、分词器和全部 Safetensors 权重的语言模型目录。确认后会自动选中它用于格式转换。' : sourceFor === 'quantize' ? '选择单文件 F16、BF16 或 F32 语言 GGUF。确认后会自动选中它用于量化。' : kind === 'model' ? (localModelPicker ? '可选择 GGUF 文件或完整模型目录。' : '选择完整模型文件夹。语言模型需有权重、配置和分词器。') : kind === 'material' ? (window.ailabHF ? '选择非隔行的 8-bit RGB/RGBA PNG 或 PCM WAV，最多 32 MiB。素材可用于对应模型的本机试用。' : '选择 PNG 静态图片，支持非隔行的 8-bit RGB/RGBA，最多 32 MiB。检查后作为视频的独立输入素材保存。') : kind === 'image-dataset' ? '选择同时包含 dataset.json 和 1—8 张 512×512 RGB PNG 的目录。每张图需有描述、来源说明和摘要；只复制清单引用的文件。' : '选择 JSONL 数据文件，检查样本结构后保存为独立数据版本。'}原文件会保留。</p>
    <div className="form-stack">
      {!sourceFor && kind === 'model' && window.ailabHF?.pickAssetPath && <Button disabled={busy} onClick={() => void choose(true)}><FolderOpen size={16} />选择模型目录</Button>}
      <label>名称（可选）<input disabled={busy} value={name} onChange={e => { setName(e.target.value); setPlan(null); }} placeholder={`沿用${label}文件名`} /></label>
      <div className="field"><label htmlFor={`${id}-path`}>{sourceFor ? sourceLabel : label}位置</label><div className="input-action"><input id={`${id}-path`} aria-label={`${label}文件路径`} aria-invalid={fileInvalid} aria-describedby={fileErrors} disabled={busy} readOnly={pickerAvailable && !localModelPicker} value={selection.path} onChange={e => { setSelection({ path: e.target.value }); setPlan(null); setError(''); }} placeholder={localModelPicker ? '点击选择，或粘贴完整路径' : pickerAvailable ? '点击选择本机文件' : '输入开发环境已授权目录内的绝对路径'} />{pickerAvailable && <Button aria-label={sourceFor ? `选择${sourceLabel}` : `选择${label}文件`} aria-describedby={fileErrors} onClick={() => void choose(sourceFor === 'convert')} disabled={busy}><FolderOpen size={16} />{sourceFor === 'convert' ? '选择目录' : sourceFor === 'quantize' ? '选择文件' : '选择'}</Button>}</div></div>
      <Button primary onClick={event => void inspect(event.currentTarget)} aria-busy={busy} aria-disabled={busy || !selection.path.trim() || Boolean(plan && importKey.current)} disabled={!selection.path.trim()}><FileCheck2 size={16} />{busy ? '正在处理…' : `${plan ? '重新检查' : '检查'}${label}`}</Button>
      {plan && <section ref={review} tabIndex={-1} className="review-box" aria-label="导入检查结果"><h3>导入检查</h3><dl className="facts"><div><dt>名称</dt><dd>{String(plan.name || name || label)}</dd></div><div><dt>{kind === 'model' ? '模型格式' : '数据结构'}</dt><dd>{String(plan.detected_format || plan.format || plan.schema || '已检查')}</dd></div>{plan.file_count !== undefined && <div><dt>文件数</dt><dd>{plan.file_count}</dd></div>}{plan.total_bytes !== undefined && <div><dt>占用空间</dt><dd>{readableSize(plan.total_bytes)}</dd></div>}{plan.sample_count !== undefined && <div><dt>样本数</dt><dd>{plan.sample_count}</dd></div>}</dl>
        {kind === 'model' && modelBoundaryKnown && <ModelExecutionNotice loadingLabel={loadingLabel!} />}
        {fileInvalid && <div id={fileErrors}>
          {kind === 'model' && !modelBoundaryKnown && <ErrorNotice message="模型加载信任或权限说明缺失、未知，暂不能确认导入。请更新应用后重新检查。" />}
          {issues.map((issue, i) => <ErrorNotice key={i} message={issue.line !== undefined ? `第 ${issue.line} 行：${issue.message}` : issue.message} />)}
          {!issues.length && modelBoundaryKnown && <ErrorNotice message="所选文件未通过导入检查，请核对后重新检查。" />}
        </div>}
        {(plan.warnings || []).map((warning, i) => <p key={i} className="warning">{warning.message}</p>)}<Button primary busy={busy} onClick={confirm} disabled={fileInvalid}>{sourceFor ? '确认添加并选用' : '确认导入'}<ArrowRight size={16} /></Button></section>}
      {Boolean(plan?.selection_scope) && <p className="muted">{String(plan?.selection_scope)}</p>}
      <ErrorNotice message={error} />
    </div>
  </Dialog>;
}
