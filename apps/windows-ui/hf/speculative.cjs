'use strict';
const fs = require('node:fs');
const path = require('node:path');

// Only load strategies shipped with the application. Each entry describes one
// llama.cpp proposer and is also the source of its workbench controls.
const dir = path.join(__dirname, 'speculative');
const plugins = fs.readdirSync(dir).filter(file => file.endsWith('.json')).map(file => {
  const implementation = path.join(dir, file.replace(/\.json$/, '.cjs'));
  return {...require(path.join(dir, file)), ...(fs.existsSync(implementation) ? require(implementation) : {})};
}).sort((a, b) => a.order - b.order);
const byId = new Map(plugins.map(plugin => [plugin.id, plugin]));
const legacyTypes = new Set(['draft-eagle3', 'draft-simple']);
const DEFAULT_SPECULATIVE_MODE = 'off';
const disabled = { id: 'off', types: [], args: [] };

function usesCustomDraft(mode) {
  return mode === 'custom' || mode === 'ngram+custom';
}

function validateMode(mode) {
  if (mode === 'auto' || mode === 'off' || mode === 'custom' || byId.has(mode)) return;
  if (byId.has('ngram') && typeof mode === 'string' && mode.startsWith('ngram+') &&
      (mode === 'ngram+custom' || byId.get(mode.slice(6))?.companion)) return;
  throw Error('未知的投机解码方式，请重新选择。');
}

function companion(plugin, info, extra) {
  return extra['draft_' + plugin.id] || (info.specType === plugin.type ? extra.draft : undefined);
}

function unavailable(info, media, device, extra = {}) {
  if ((info.kind && info.kind !== 'text') ||
      ['llama-embedding', 'llama-rerank', 'llama-decision', 'llama-diffusion', 'llama-tts', 'llama-hibiki', 'llama-vocoder'].includes(info.pipeline))
    return '当前任务不使用自回归文本解码。';
  if (['llama-plm', 'llama-step35-full', 'llama-seq2seq'].includes(info.pipeline) ||
      (info.legacyCogChat && media && device === 'cpu'))
    return '此模型当前使用的专用执行器不支持投机解码。';
  if (info.pipeline === 'llama-qwen4exp-ple' && !extra.recovery_lora && !extra.draft)
    return '此模型需要专用 PLE 执行器。';
}

function bindCustomDraft(ref, runtime) {
  if (!usesCustomDraft(runtime?.speculative_mode)) return ref;
  if (ref.info.kind !== 'text') throw Error('自定义草稿仅用于语言试用。');
  const selected = runtime.speculative_draft_path;
  if (typeof selected !== 'string' || !path.isAbsolute(selected) || !/\.gguf(?:_file)?$/i.test(selected))
    throw Error('请选择本机预测头或草稿模型的 GGUF 文件。');
  const regular = filename => {
    try {
      const resolved = fs.realpathSync(filename);
      if (fs.statSync(resolved).isFile()) return resolved;
    } catch {}
    throw Error('自定义草稿文件不可用，请重新选择：' + path.basename(filename));
  };
  const file = regular(selected);
  // Keep the selected filename for llama.cpp's sibling-shard discovery (some
  // model stores expose named weights as links to extensionless blobs).
  const split = require('./gguf-metadata.cjs').metadata(file).splitCount || 1;
  const files = [selected];
  if (split > 1) {
    const match = /^(.*)-00001-of-(\d{5})\.gguf$/i.exec(selected);
    if (!match || Number(match[2]) !== split) throw Error('分片草稿请选择完整目录中的 00001 首分片。');
    for (let i = 2; i <= split; i++) {
      const next = match[1] + '-' + String(i).padStart(5,'0') + '-of-' + match[2] + '.gguf';
      regular(next);
      files.push(next);
    }
  }
  return {...ref, extra:{...ref.extra, custom_draft:selected}, customDraftFiles:files,
    verificationFiles:[...new Set([...ref.verificationFiles,...files])]};
}

function customPlan(file) {
  if (!file) throw Error('请选择本机预测头或草稿模型的 GGUF 文件。');
  const head = require('./gguf-metadata.cjs').metadata(file);
  const plugin = plugins.find(p => p.companion && p.type === head.specType);
  if (head.component === 'draft' && (plugin || legacyTypes.has(head.specType)))
    return {id:plugin?.id || head.specType, types:[head.specType], args:plugin?.args || [], draft:file, prepareDraft:plugin?.prepareDraft};
  if (head.kind === 'text' && !head.component && !unavailable(head) && head.pipeline !== 'llama-gptj' &&
      head.pipeline !== 'llama-qwen4exp-ple' && (!head.requiresPleTable || head.hasPleTable))
    return {id:'draft-simple', types:['draft-simple'], args:[], draft:file};
  throw Error('所选 GGUF 无法用作草稿。请选择引擎支持的预测头或可独立生成文本的语言模型。');
}

function strategyPlan(id, info, extra) {
  if (id === 'custom') return customPlan(extra.custom_draft);
  const plugin = byId.get(id);
  const embedded = plugin.embedded && info[plugin.embedded];
  const draft = plugin.companion && !embedded ? companion(plugin, info, extra) : undefined;
  if (plugin.companion && !draft && !embedded) {
    const hint = plugin.embedded ? '需要含预测头的主模型，或导入包含主模型和配套预测头的目录。'
      : '请导入同时包含主模型和匹配草稿 GGUF 的目录。';
    throw Error(plugin.label + ' 缺少配套权重。' + hint);
  }
  return {id, types:[plugin.type], args:plugin.args || [], draft, prepareDraft:plugin.prepareDraft};
}

function planFor(mode, info, extra = {}, media, device) {
  mode ??= DEFAULT_SPECULATIVE_MODE;
  validateMode(mode);
  if (mode === 'off') return disabled;
  const reason = unavailable(info, media, device, extra);
  if (reason) {
    if (mode === 'auto') return disabled;
    throw Error(reason);
  }
  const automatic = mode === 'auto';
  if (automatic) {
    const matched = plugins.find(p => p.companion && (companion(p, info, extra) || (p.embedded && info[p.embedded])));
    if (matched) mode = matched.id;
    else if (extra.draft && legacyTypes.has(info.specType))
      return { id: info.specType, types: [info.specType], args: [], draft: extra.draft };
    else if (byId.has('ngram')) mode = 'ngram';
    else return disabled;
  }
  const [first, second] = mode.split('+');
  const primary = strategyPlan(first, info, extra);
  if (!second) return primary;
  const head = strategyPlan(second, info, extra);
  return {...head, id:primary.id + '+' + head.id, types:[...primary.types,...head.types], args:[...primary.args,...head.args]};
}

function weightInspectors(meta) {
  return plugins.map(p => p.inspect?.(meta)).filter(Boolean);
}

const catalog = plugins.map(({id,label,description,order,companion}) => ({id,label,description,order,companion}));

function runtimePlan(runtime, info, extra, media) {
  const requested = runtime.speculative_mode;
  const retry = requested === 'auto' && ['off','ngram'].includes(runtime.speculative_effective);
  return planFor(retry ? runtime.speculative_effective : requested, info, extra, media, runtime.device_id);
}

function availability(info, extra) {
  const reasons = {};
  const customReason = unavailable(info, undefined, undefined, extra);
  if (customReason) reasons.custom = customReason;
  for (const plugin of plugins) {
    try { planFor(plugin.id, info, extra); }
    catch (error) { reasons[plugin.id] = error.message; }
  }
  return reasons;
}

function draftRole(type) {
  const plugin = plugins.find(p => p.companion && p.type === type);
  return plugin && 'draft_' + plugin.id;
}

function isDraftRole(role) {
  return role === 'draft' || (role.startsWith('draft_') && byId.get(role.slice(6))?.companion === true);
}
module.exports = { DEFAULT_SPECULATIVE_MODE, catalog, planFor, runtimePlan, validateMode, availability, draftRole, isDraftRole, weightInspectors, bindCustomDraft, usesCustomDraft };
