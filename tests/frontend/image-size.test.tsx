import React, { useState } from 'react';
import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { cleanup, fireEvent, render, screen } from '@testing-library/react';
import { MediaFields, defaultMediaRuntime } from '../../apps/desktop/src/Media';
import { windowsWorkbenchApi } from '../../apps/desktop/src/windowsWorkbenchApi';
import type { Draft, Runtime, Task } from '../../apps/desktop/src/types';

beforeEach(() => vi.stubGlobal('ailabHF', { request: vi.fn() }));
afterEach(() => { cleanup(); vi.unstubAllGlobals(); });

function Fields({ initial = defaultMediaRuntime('image', false) }: { initial?: Runtime }) {
  const [draft, change] = useState<Draft>({kind:'image', operation:'generate', model_id:null, dataset_id:null,
    input:{prompt:'Sunset'}, runtime:{...initial, engine:'ailab-gguf',device_id:'cpu'}});
  return <MediaFields draft={draft} models={[]} datasets={[]} adapters={[]} materials={[]} onChange={change} onImport={vi.fn()} />;
}
const field = (name: string) => screen.getByLabelText(name) as HTMLInputElement;
const edit = (name: string, value: string) => fireEvent.change(field(name), {target:{value}});

it('生成次数默认一张，在种子之前，可以逐次增加且不覆盖起始种子', () => {
  render(<Fields />);
  const count = screen.getByRole('spinbutton', { name: '生成次数' }) as HTMLInputElement;
  expect([count.value, count.min, count.step]).toEqual(['1', '1', '1']);
  expect(count.compareDocumentPosition(field('随机种子')) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
  edit('随机种子', '42'); edit('生成次数', '2');
  expect(screen.getByRole('status').textContent).toContain('42 和 43');
  edit('生成次数', '3');
  expect(screen.getByRole('status').textContent).toContain('42 到 44');
  expect(field('随机种子').value).toBe('42');
  edit('随机种子', '4294967295');
  expect(screen.getByRole('status').textContent).toContain('从 0 继续');
  for (const n of ['0', '1.5', '101']) {
    edit('生成次数', n); expect(screen.getByRole('alert')).toBeTruthy();
  }
  edit('生成次数', '1');
  expect(screen.queryByRole('alert')).toBeNull();
  expect(screen.queryByRole('status')).toBeNull();
});

it('图片比例在尺寸上方，默认 1024 正方形，预设均按长边换算', () => {
  render(<Fields />);
  expect(field('图片比例').compareDocumentPosition(field('长')) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
  expect([field('图片比例').value,field('长').value,field('宽').value]).toEqual(['1:1','1024','1024']);
  expect(Array.from((field('图片比例') as unknown as HTMLSelectElement).options, o => o.text)).toEqual(['自定义','1:1','3:2','4:3','16:9','21:9']);
  for (const [ratio, height] of [['3:2','683'],['4:3','768'],['16:9','576'],['21:9','439'],['1:1','1024']]) {
    edit('图片比例', ratio);
    expect([field('长').value,field('宽').value,field('图片比例').value]).toEqual(['1024',height,ratio]);
  }
  edit('图片比例','custom');
  expect(field('图片比例').value).toBe('custom');
  expect(field('宽').value).toBe('1024');
});

it('两端下拉按 64 递增，手工输入能反推预设和自定义竖图', () => {
  render(<Fields />);
  for (const name of ['选择图片长度','选择图片宽度']) {
    const menu = screen.getByLabelText(name) as HTMLSelectElement;
    expect(Array.from(menu.options).filter(o => !o.disabled).map(o => Number(o.value))).toEqual(Array.from({length:64},(_,i)=>64*(i+1)));
  }
  edit('选择图片长度','1536');
  expect(field('图片比例').value).toBe('3:2');
  edit('选择图片宽度','1152');
  expect(field('图片比例').value).toBe('4:3');
  edit('长','1920'); edit('宽','1080');
  expect(field('图片比例').value).toBe('16:9');
  edit('长','810');
  expect(field('图片比例').value).toBe('custom');
  expect(screen.getByText('实际比例 3:4')).toBeTruthy();
  edit('长',''); expect(screen.getByRole('alert')).toBeTruthy();
  edit('长','4097'); expect(screen.getByRole('alert')).toBeTruthy();
  edit('长','1025'); expect(screen.queryByRole('alert')).toBeNull();
  edit('图片比例','4:3');
  expect(field('宽').value).toBe('769');
});

it('保留旧草稿中的方形尺寸，允许修改', () => {
  render(<Fields initial={{engine:'ailab-gguf',device_id:'cpu',size:512,seed:0}} />);
  expect([field('长').value,field('宽').value]).toEqual(['512','512']);
  edit('宽','288');
  expect(field('图片比例').value).toBe('16:9');
});

it('新任务和提交给 Windows 执行器的草稿均带独立的长宽', async () => {
  const request = vi.fn().mockResolvedValue({ok:true,data:{handled:true,data:{items:[]}}});
  vi.stubGlobal('ailabHF', {request});
  const task = await windowsWorkbenchApi<Task>('POST','/tasks',{project_id:'project-ui-preview',kind:'image',operation:'generate',name:'尺寸'});
  expect(task.draft.runtime).toMatchObject({width:1024,height:1024,image_count:1});
  expect(task.draft.runtime.size).toBeUndefined();
  const draft = {...task.draft,runtime:{...task.draft.runtime,width:1013,height:667,image_count:2,seed:42}};
  await windowsWorkbenchApi('PATCH','/tasks/'+task.id+'/draft',{expected_revision:task.draft_revision,draft});
  await windowsWorkbenchApi('POST','/tasks/'+task.id+'/preflight',{});
  expect(request.mock.lastCall?.[1].task.draft.runtime).toMatchObject({width:1013,height:667,image_count:2,seed:42});
});
