import React, { useState } from 'react';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { cleanup, fireEvent, render, screen } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { GenerationFields } from '../../apps/desktop/src/GenerationFields';
import Workbench, { defaultRuntime, defaultTrainingRuntime } from '../../apps/desktop/src/Workbench';
import type { Runtime, Task } from '../../apps/desktop/src/types';

const original: Runtime = { ...defaultRuntime };
beforeEach(() => {
  HTMLDialogElement.prototype.showModal = function () { this.setAttribute('open', ''); };
  HTMLDialogElement.prototype.close = function () { this.removeAttribute('open'); };
});
afterEach(() => { cleanup(); vi.unstubAllGlobals(); vi.restoreAllMocks(); });
function Fields({ initial = original, onChange = vi.fn() }: { initial?: Runtime; onChange?: (runtime: Runtime) => void }) {
  const [runtime, setRuntime] = useState(initial);
  return <GenerationFields runtime={runtime} onChange={next => { setRuntime(next); onChange(next); }} />;
}

it('旧草稿显示固定默认值，展示不写入草稿，超限和思考模式没有虚假选项', () => {
  const change = vi.fn(); render(<GenerationFields runtime={original} onChange={change} />);
  expect((screen.getByLabelText('上下文总预算（词元）') as HTMLInputElement).value).toBe('4096');
  expect((screen.getByLabelText('流式显示输出') as HTMLInputElement).checked).toBe(true);
  expect((screen.getByLabelText('输入超限处理') as HTMLSelectElement).disabled).toBe(true);
  expect((screen.getByLabelText('思考模式') as HTMLSelectElement).disabled).toBe(true);
  expect(screen.getByText(/预算包含聊天模板、输入和完整最大输出预留/)).toBeTruthy();
  expect(change).not.toHaveBeenCalled();
});

it('在系统提示词前切换任务前缀缓存，保留当前提示词', () => {
  const onChange = vi.fn();
  const runtime = {...original, system_prompt:'按时间排序'};
  const {rerender} = render(<GenerationFields speculative runtime={runtime} onChange={onChange} />);
  fireEvent.click(screen.getByRole('button', {name:'高级设置'}));
  const cache = screen.getByRole('combobox', {name:'前缀缓存'}) as HTMLSelectElement;
  expect(cache.compareDocumentPosition(screen.getByLabelText('系统提示词')) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
  expect(Array.from(cache.options, option => option.text)).toEqual(['关闭', '开启']);
  expect(cache.value).toBe('off');
  fireEvent.change(cache, {target:{value:'on'}});
  expect(onChange).toHaveBeenCalledWith({...runtime, prefix_cache:true});
  rerender(<GenerationFields speculative runtime={{...runtime, prefix_cache:true}} onChange={onChange} />);
  expect(cache.value).toBe('on');
  fireEvent.change(cache, {target:{value:'off'}});
  expect(onChange).toHaveBeenLastCalledWith({...runtime, prefix_cache:false});
  rerender(<GenerationFields speculative disabled runtime={{...runtime, prefix_cache:false}} onChange={onChange} />);
  expect(cache.value).toBe('off');
  expect(cache.disabled).toBe(true);
});

it('高级设置保存 n-gram 组合、显示缺失权重并可切回关闭', async () => {
  const user = userEvent.setup();
  const change = vi.fn();
  const view = (mode?: string, disabled = false) => <GenerationFields speculative disabled={disabled}
    runtime={{...original,speculative_mode:mode}} unavailable={{mtp:'此模型缺少预测头。'}} onChange={change} />;
  const {rerender} = render(view());
  const toggle = screen.getByRole('button',{name:'高级设置',exact:true});
  const panel = document.getElementById(toggle.getAttribute('aria-controls')!)!;
  expect(toggle.getAttribute('aria-expanded')).toBe('false');
  expect(panel.hidden).toBe(true);
  toggle.focus();
  await user.keyboard('{Enter}');
  expect(toggle.getAttribute('aria-expanded')).toBe('true');
  expect(panel.hidden).toBe(false);
  expect((screen.getByLabelText('投机解码') as HTMLSelectElement).value).toBe('off');
  expect(screen.getByRole('option',{name:/MTP.*不可用/}).matches(':disabled')).toBe(true);
  await user.selectOptions(screen.getByLabelText('投机解码'),'ngram+');
  expect(change.mock.lastCall?.[0].speculative_mode).toBe('ngram+dflash');
  rerender(view('ngram+dflash'));
  await user.selectOptions(screen.getByLabelText('组合方式'),'dspark');
  expect(change.mock.lastCall?.[0].speculative_mode).toBe('ngram+dspark');
  await user.selectOptions(screen.getByLabelText('组合方式'),'custom');
  expect(change.mock.lastCall?.[0].speculative_mode).toBe('ngram+custom');
  rerender(view('ngram+dspark',true));
  expect(screen.getByLabelText('组合方式').matches(':disabled')).toBe(true);
  rerender(view('ngram+dspark'));
  await user.selectOptions(screen.getByLabelText('投机解码'),'off');
  expect(change.mock.lastCall?.[0].speculative_mode).toBe('off');
  await user.click(toggle);
  expect(panel.hidden).toBe(true);
  expect(toggle.textContent).toBe('高级设置');
});

it('投机解码下方可以启用结构化输出、编辑模板并恢复草稿', async () => {
  const user = userEvent.setup(), change = vi.fn();
  const fields = (runtime: Runtime) => <GenerationFields speculative supportsThinking runtime={runtime} onChange={change} />;
  const initial: Runtime = { ...original, thinking: 'enabled' };
  const { rerender } = render(fields(initial));
  await user.click(screen.getByRole('button', {name:'高级设置'}));
  const mode = screen.getByLabelText('约束解码');
  expect(screen.getByLabelText('投机解码').compareDocumentPosition(mode) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
  expect(screen.queryByLabelText('JSON 输出模板')).toBeNull();
  await user.selectOptions(mode, 'json');
  rerender(fields(change.mock.lastCall![0]));
  const template = screen.getByLabelText('JSON 输出模板') as HTMLTextAreaElement;
  expect(JSON.parse(template.value)).toHaveProperty('摘要');
  expect((screen.getByLabelText('思考模式') as HTMLSelectElement).value).toBe('disabled');
  fireEvent.change(template, {target:{value:'{'}});
  rerender(fields(change.mock.lastCall![0]));
  expect(template.getAttribute('aria-invalid')).toBe('true');
  expect(screen.getByRole('alert').textContent).toContain('JSON');
  fireEvent.change(template, {target:{value:'{"答案":""}'}});
  rerender(fields(change.mock.lastCall![0]));
  expect(screen.queryByRole('alert')).toBeNull();
  await user.selectOptions(mode, 'off');
  rerender(fields(change.mock.lastCall![0]));
  expect((screen.getByLabelText('思考模式') as HTMLSelectElement).value).toBe('enabled');
  await user.selectOptions(mode, 'json');
  rerender(fields(change.mock.lastCall![0]));
  expect((screen.getByLabelText('JSON 输出模板') as HTMLTextAreaElement).value).toBe('{"答案":""}');
});

it('系统提示词位于投机解码上方，保存多行草稿，切换策略时保留，也可清空', async () => {
  const user = userEvent.setup();
  const change = vi.fn();
  const fields = (runtime: Runtime, disabled = false) =>
    <GenerationFields speculative runtime={runtime} disabled={disabled} onChange={change} />;
  const { rerender } = render(fields(original));
  await user.click(screen.getByRole('button', { name: '高级设置' }));
  const prompt = screen.getByRole('textbox', { name: '系统提示词' }) as HTMLTextAreaElement;
  const mode = screen.getByLabelText('投机解码');
  expect(prompt.value).toBe('');
  expect(prompt.compareDocumentPosition(mode) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
  const system = '按以下格式回答。\n  保留缩进';
  fireEvent.change(prompt, { target: { value: system } });
  expect(change.mock.lastCall?.[0]).toEqual({ ...original, system_prompt: system });
  rerender(fields(change.mock.lastCall![0]));
  await user.selectOptions(mode, 'ngram');
  const saved = change.mock.lastCall![0];
  expect(saved).toMatchObject({ system_prompt: system, speculative_mode: 'ngram' });
  rerender(fields(saved, true));
  expect(prompt.disabled).toBe(true);
  expect(prompt.value).toBe(system);
  rerender(fields(saved));
  await user.clear(prompt);
  expect(change.mock.lastCall?.[0].system_prompt).toBeUndefined();
});

it('自定义使用所选本机 GGUF，恢复草稿时显示文件名，更换后更新运行设置', async () => {
  const user = userEvent.setup(), change = vi.fn();
  const filePath = vi.fn((file:File) => 'C:/drafts/' + file.name);
  vi.stubGlobal('ailabHF',{filePath});
  const view = (mode: string, path?: string) => <GenerationFields speculative runtime={{...original,
    speculative_mode:mode,speculative_draft_path:path}} onChange={change}/>;
  const {rerender} = render(view('auto'));
  await user.click(screen.getByText('高级设置'));
  await user.selectOptions(screen.getByLabelText('投机解码'),'custom');
  expect(change.mock.lastCall?.[0].speculative_mode).toBe('custom');
  rerender(view('custom'));
  await user.upload(screen.getByLabelText('选择预测头或草稿模型'),new File(['GGUF'],'head.gguf'));
  expect(change.mock.lastCall?.[0]).toMatchObject({speculative_mode:'custom',speculative_draft_path:'C:/drafts/head.gguf'});
  rerender(view('custom','C:/drafts/head.gguf'));
  expect(screen.getByTitle('C:/drafts/head.gguf').textContent).toBe('head.gguf');
  await user.upload(screen.getByLabelText('选择预测头或草稿模型'),new File(['GGUF'],'small.gguf'));
  expect(change.mock.lastCall?.[0].speculative_draft_path).toBe('C:/drafts/small.gguf');
  await user.selectOptions(screen.getByLabelText('投机解码'),'off');
  expect(change.mock.lastCall?.[0].speculative_draft_path).toBeUndefined();
});

it('没有配套预测头时仍可组合 n-gram 与自选 GGUF，切换两种自定义模式保留文件', async () => {
  const user = userEvent.setup();
  vi.stubGlobal('ailabHF',{filePath:(file: File) => 'C:/drafts/' + file.name});
  function Form() {
    const [runtime, setRuntime] = useState(original);
    return <GenerationFields speculative runtime={runtime} onChange={setRuntime}
      unavailable={{mtp:'缺少权重',dflash:'缺少权重',dspark:'缺少权重'}} />;
  }
  render(<Form />);
  await user.click(screen.getByRole('button',{name:'高级设置'}));
  const strategy = screen.getByLabelText('投机解码') as HTMLSelectElement;
  await user.selectOptions(strategy,'ngram+');
  expect((screen.getByLabelText('组合方式') as HTMLSelectElement).value).toBe('custom');
  await user.upload(screen.getByLabelText('选择预测头或草稿模型'),new File(['GGUF'],'my-head.gguf'));
  expect(strategy.value).toBe('ngram+');
  expect(screen.getByTitle('C:/drafts/my-head.gguf')).toBeTruthy();
  await user.selectOptions(strategy,'custom');
  expect(screen.getByTitle('C:/drafts/my-head.gguf')).toBeTruthy();
  await user.selectOptions(strategy,'ngram+');
  expect(screen.getByTitle('C:/drafts/my-head.gguf')).toBeTruthy();
  expect((screen.getByLabelText('组合方式') as HTMLSelectElement).value).toBe('custom');
});

it('真实键盘 Enter 能继续第二行，其他参数变化不会吞掉待输入换行', async () => {
  const user = userEvent.setup(); const change = vi.fn(); render(<Fields onChange={change} />);
  const textarea = screen.getByLabelText('停止序列') as HTMLTextAreaElement;
  await user.type(textarea, 'END{Enter}');
  expect(textarea.value).toBe('END\n'); expect(change.mock.calls.at(-1)?.[0].stop).toEqual(['END']);
  fireEvent.click(screen.getByLabelText('流式显示输出'));
  expect(textarea.value).toBe('END\n');
  await user.type(textarea, 'DONE');
  expect(textarea.value).toBe('END\nDONE'); expect(change.mock.calls.at(-1)?.[0]).toMatchObject({ stop: ['END', 'DONE'], stream: false });
});

it('停止词只忽略空行，保留首尾空格、空格行和制表符', () => {
  const change = vi.fn(); render(<Fields onChange={change} />);
  fireEvent.change(screen.getByLabelText('停止序列'), { target: { value: ' 完成 \n\n \n\t结束\t\n' } });
  expect(change.mock.calls.at(-1)?.[0].stop).toEqual([' 完成 ', ' ', '\t结束\t']);
  expect((screen.getByLabelText('停止序列') as HTMLTextAreaElement).value).toBe(' 完成 \n\n \n\t结束\t\n');
  expect(screen.queryByRole('alert')).toBeNull();
});

it('外部 runtime 同值回显保留本地换行，新的停止序列正确同步且不反向提交', () => {
  const change = vi.fn(); const initial = { ...original, stop: ['初始'] };
  const view = render(<GenerationFields runtime={initial} onChange={change} />);
  fireEvent.change(screen.getByLabelText('停止序列'), { target: { value: '初始\n' } });
  view.rerender(<GenerationFields runtime={{ ...initial, stream: false, stop: ['初始'] }} onChange={change} />);
  expect((screen.getByLabelText('停止序列') as HTMLTextAreaElement).value).toBe('初始\n');
  view.rerender(<GenerationFields runtime={{ ...initial, stop: [' 外部 ', '第二条'], context_limit: 1024 }} onChange={change} />);
  expect((screen.getByLabelText('停止序列') as HTMLTextAreaElement).value).toBe(' 外部 \n第二条');
  expect((screen.getByLabelText('上下文总预算（词元）') as HTMLInputElement).value).toBe('1024');
  expect(change).toHaveBeenCalledTimes(1);
  view.rerender(<GenerationFields runtime={original} onChange={change} />);
  expect((screen.getByLabelText('停止序列') as HTMLTextAreaElement).value).toBe('');
});

it.each([127, 4097, 128.5])('上下文越界 %s 显示原因并保留数值，不静默调整', value => {
  const change = vi.fn(); render(<Fields onChange={change} />);
  fireEvent.change(screen.getByLabelText('上下文总预算（词元）'), { target: { value: String(value) } });
  expect(change.mock.calls.at(-1)?.[0].context_limit).toBe(value);
  expect((screen.getByLabelText('上下文总预算（词元）') as HTMLInputElement).value).toBe(String(value));
  expect(screen.getByRole('alert').textContent).toContain('128—4096');
});

it.each([128, 4096])('上下文合法边界 %s 正确传递', value => {
  const change = vi.fn(); render(<Fields initial={{ ...original, context_limit: 256 }} onChange={change} />);
  fireEvent.change(screen.getByLabelText('上下文总预算（词元）'), { target: { value: String(value) } });
  expect(change.mock.calls.at(-1)?.[0].context_limit).toBe(value);
  expect(screen.queryByRole('alert')).toBeNull();
});

it.each([
  [Array.from({ length: 9 }, (_, index) => String(index)).join('\n'), '最多 8 条'],
  ['🙂'.repeat(129), '1—128 个字符'], ['END\nEND', '不能重复'], ['包含\u0000控制', '不能包含控制字符'],
])('停止词不合法时保留全部输入并说明原因', (value, message) => {
  const change = vi.fn(); render(<Fields onChange={change} />);
  fireEvent.change(screen.getByLabelText('停止序列'), { target: { value } });
  expect((screen.getByLabelText('停止序列') as HTMLTextAreaElement).value).toBe(value);
  expect(change.mock.calls.at(-1)?.[0].stop).toEqual(value.split('\n'));
  expect(screen.getByRole('alert').textContent).toContain(message);
});

it('停止词按 Unicode 字符计数，128 个表情合法；清空后传空数组', () => {
  const change = vi.fn(); render(<Fields onChange={change} />);
  fireEvent.change(screen.getByLabelText('停止序列'), { target: { value: '🙂'.repeat(128) } });
  expect(screen.queryByRole('alert')).toBeNull();
  fireEvent.change(screen.getByLabelText('停止序列'), { target: { value: '\n\n' } });
  expect(change.mock.calls.at(-1)?.[0].stop).toEqual([]);
  expect((screen.getByLabelText('停止序列') as HTMLTextAreaElement).value).toBe('\n\n');
});

it('流式开关传递严格布尔值，并保留所有其他运行参数', () => {
  const initial = { ...original, context_limit: 1024, stop: [' 完成 '], overflow: 'reject' as const, thinking: 'default' as const };
  const change = vi.fn(); render(<Fields initial={initial} onChange={change} />);
  fireEvent.click(screen.getByLabelText('流式显示输出')); expect(change.mock.calls.at(-1)?.[0]).toEqual({ ...initial, stream: false });
  fireEvent.click(screen.getByLabelText('流式显示输出')); expect(change.mock.calls.at(-1)?.[0]).toEqual({ ...initial, stream: true });
});

it('忙碌时所有可编辑字段禁用', () => {
  render(<GenerationFields runtime={original} disabled onChange={vi.fn()} />);
  for (const label of ['上下文总预算（词元）', '停止序列', '流式显示输出']) expect((screen.getByLabelText(label) as HTMLInputElement).disabled).toBe(true);
});

it.each(['context', 'stop', 'stream', 'preset'])('真实工作台 %s 修改清除旧检查，保存本次字段后才重新检查', async action => {
  let task: Task = { id: 'generation-task', project_id: 'project-test', name: '文本参数验证', kind: 'text', operation: 'generate', draft_revision: 1, draft: { kind: 'text', operation: 'generate', model_id: 'model-test', dataset_id: null, input: { prompt: '保留原始输入' }, runtime: { ...original } } };
  const calls: { path: string; body: any }[] = [];
  vi.stubGlobal('fetch', vi.fn(async (url: string, init: RequestInit) => {
    const path = String(url); const body = init.body ? JSON.parse(String(init.body)) : {}; calls.push({ path, body });
    if (path.includes('/execution-targets?')) return { ok: true, json: async () => ({ items: [] }) };
    if (path.endsWith('/draft')) { task = { ...task, draft: body.draft, draft_revision: task.draft_revision + 1 }; return { ok: true, json: async () => task }; }
    return { ok: true, json: async () => ({ preflight_id: 'preflight-test', can_submit: true, blocking: [], warnings: [] }) };
  }));
  render(<Workbench task={task} models={[{ id: 'model-test', name: '测试模型', format: 'safetensors', modality: 'text' }]} datasets={[]} devices={[]} onBack={() => {}} registerLeave={() => {}} onTaskChanged={() => {}} onImport={() => {}} onUpdated={() => {}} />);
  fireEvent.click(screen.getByRole('button', { name: '检查配置' })); await screen.findByRole('button', { name: '开始运行' });
  if (action === 'context') fireEvent.change(screen.getByLabelText('上下文总预算（词元）'), { target: { value: '1024' } });
  if (action === 'stop') fireEvent.change(screen.getByLabelText('停止序列'), { target: { value: ' 完成 \nEND\n' } });
  if (action === 'stream') fireEvent.click(screen.getByLabelText('流式显示输出'));
  if (action === 'preset') {
    fireEvent.change(screen.getByLabelText('运行预设'), { target: { value: 'low_memory_v2' } });
    fireEvent.click(screen.getByRole('button', { name: '预览预设差异' })); fireEvent.click(screen.getByRole('button', { name: '应用到草稿' }));
  }
  expect(screen.queryByRole('button', { name: '开始运行' })).toBeNull();
  fireEvent.click(screen.getByRole('button', { name: '检查配置' })); await screen.findByRole('button', { name: '开始运行' });
  expect(task.draft.input.prompt).toBe('保留原始输入');
  expect(task.draft.runtime).toMatchObject(action === 'context' ? { context_limit: 1024 } : action === 'stop' ? { stop: [' 完成 ', 'END'] } : action === 'stream' ? { stream: false } : { kv_precision: 'auto', prefill_step_size: 512 });
  expect(calls.filter(call => !call.path.includes('/execution-targets?')).map(call => call.path.split('/').at(-1))).toEqual(['preflight', 'draft', 'preflight']);
  expect(calls.at(-1)?.body.draft_revision).toBe(2);
});

it('训练任务不混入文本生成设置', () => {
  const task: Task = { id: 'training-task', project_id: 'project-test', name: '训练参数验证', kind: 'text', operation: 'train', draft_revision: 1, draft: { kind: 'text', operation: 'train', model_id: null, dataset_id: null, input: {}, runtime: { ...defaultTrainingRuntime } } };
  render(<Workbench task={task} models={[]} datasets={[]} devices={[]} onBack={() => {}} registerLeave={() => {}} onTaskChanged={() => {}} onImport={() => {}} onUpdated={() => {}} />);
  expect(screen.queryByLabelText('停止序列')).toBeNull(); expect(screen.queryByLabelText('流式显示输出')).toBeNull();
});
