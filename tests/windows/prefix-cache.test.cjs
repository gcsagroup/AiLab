'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs/promises');
const path = require('node:path');
const os = require('node:os');
const { randomUUID } = require('node:crypto');
const { flags, useService } = require('../../apps/windows-ui/hf/llama-service.cjs');
const { parameters } = require('../../apps/windows-ui/hf/trial-worker.cjs');

test('only supported generation requests opt into the bounded resident prefix cache', () => {
  const info = { kind: 'text' };
  assert.equal(useService(info, {}, null, {}), false);
  assert.equal(useService(info, {}, null, { prefix_cache: true }), true);
  for (const pipeline of ['llama-embedding', 'llama-seq2seq', 'llama-decision', 'llama-diffusion']) {
    assert.throws(() => useService({ ...info, pipeline }, {}, null, { prefix_cache: true }), /不支持前缀缓存/);
  }
  assert.throws(() => parameters({kind:'text', runtime:{prefix_cache:'false'}}, info), /开启或关闭/);
  for (const enabled of [undefined, false, true]) {
    const args = flags('model', info, { prefix_cache: enabled, device_id: 'cpu' }, {}, 'key');
    assert.equal(args[args.indexOf('--cache-ram') + 1], enabled ? '256' : '0');
    assert.ok(args.includes(enabled ? '--cache-prompt' : '--no-cache-prompt'));
  }
});

// Supply a small local causal chat GGUF and the installed AiLab runtime for the real engine check.
test('resident trials reuse token prefixes, restore earlier branches and isolate tasks', {
  skip: !process.env.AILAB_PREFIX_TEST_MODEL || !process.env.AILAB_RUNTIME_DIR,
}, async t => {
  const { Trials } = require('../../apps/windows-ui/hf/trials.cjs');
  const { metadata } = require('../../apps/windows-ui/hf/gguf-metadata.cjs');
  const file = process.env.AILAB_PREFIX_TEST_MODEL;
  const dir = await fs.mkdtemp(path.join(os.tmpdir(), 'ailab-prefix-'));
  const trials = new Trials(dir, {modelDir:dir});
  t.after(async () => { await trials.close(); await fs.rm(dir, {recursive:true, force:true}); });
  const model = {id:'model', version_id:'v1', manifest_digest:'test-model'};
  trials.resolve = () => ({ file, info:metadata(file), extra:{}, model, verificationFiles:[file], verify:() => fs.access(file) });
  const runtime = {engine:'ailab-gguf', device_id:'cpu', cpu_threads:4, seed:0, temperature:0,
    top_p:1, context_limit:1024, max_tokens:2, prefix_cache:true, system_prompt:'Read the supplied record carefully.'};
  const task = {id:'task-first', project_id:'project-example', kind:'text', operation:'generate', draft_revision:1,
    draft:{kind:'text', operation:'generate', model_id:model.id, runtime, input:{prompt:''}}};
  async function select() {
    await trials.selectText({owner:randomUUID(), project_id:task.project_id, task_id:task.id, model_id:model.id, runtime});
  }
  async function run(prompt) {
    task.draft.input.prompt = prompt;
    ++task.draft_revision;
    const pre = await trials.check(task);
    assert.equal(pre.can_submit, true, JSON.stringify(pre.blocking));
    const attempt = trials.submit(task, {preflight_id:pre.id, expected_revision:task.draft_revision}, randomUUID());
    await trials.current.done;
    const row = trials.rows.get(attempt.id);
    assert.equal(row.state, 'succeeded', row.error?.message);
    const {cached_prompt_tokens:cached, prefill_tokens:prefill, prompt_tokens:total} = row.performance;
    t.diagnostic(JSON.stringify({task:task.id, cached, prefill, total}));
    return {cached, prefill, total};
  }
  const a = 'A copper coin was found under the bridge. '.repeat(18);
  const b = 'Every other page describes the lighthouse. '.repeat(19);
  await select();
  const cold = await run(a + 'What material?');
  assert.equal(cold.cached, 0);
  const edited = await run(a + 'What color?');
  assert.ok(edited.cached > 100 && edited.prefill < cold.prefill / 2);
  const other = await run(b + 'Which building?');
  assert.ok(other.cached > 0 && other.cached < edited.cached);
  const restored = await run(a + 'When?');
  assert.ok(restored.cached > 100);
  runtime.system_prompt = 'Count each object.';
  assert.ok((await run(a + 'When?')).cached < restored.cached);
  task.id = 'task-second';
  await select();
  assert.equal((await run(a + 'When?')).cached, 0);
  assert.ok((await run(a + 'When?')).cached > 100);
  const oldHost = trials.selected.host;
  assert.ok(oldHost.process);
  runtime.prefix_cache = false;
  await select();
  assert.equal(oldHost.process, null);
  await run(a + 'When?');
  const off = await run(a + 'When?');
  assert.equal(off.cached, undefined);
  assert.equal(off.prefill, off.total);
  runtime.prefix_cache = true;
  await select();
  assert.equal((await run(a + 'When?')).cached, 0);
  assert.ok((await run(a + 'When?')).cached > 100);
  delete runtime.system_prompt;
  task.id = 'task-queued';
  await trials.selectText({owner:trials.selectionOwner, project_id:task.project_id, task_id:'task-second'}, true);
  assert.equal((await run(a)).cached, 0);
  assert.ok((await run(a)).cached > 100);
});
