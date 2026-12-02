'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const { compileOutputTemplate, checkStructuredModel } = require('../../apps/windows-ui/hf/structured-output.cjs');
const { useService, runService } = require('../../apps/windows-ui/hf/llama-service.cjs');
const fs = require('node:fs/promises');
const os = require('node:os');
const path = require('node:path');

async function match(example, visit) {
  const constraint = await compileOutputTemplate(JSON.stringify(example));
  try { await visit(constraint); }
  finally { constraint.dispose(); }
}

test('模板固定嵌套字段、类型和转义字段名，数组元素可重复', async () => {
  const name = '字段_🤖"\\\n';
  const example = { [name]: [{ qty: 0, valid: true }], note: null };
  const result = JSON.stringify({ [name]: [{ qty: 8, valid: false }, {qty: -2, valid: true}], note: null }, null, 2);
  await match(example, c => {
    for (const char of result) c.accept(char);
    c.finish('stop');
  });
  for (const invalid of [result.replace('"qty"', '"price"'), result.replace('8', '"8"'), result.replace('null', 'false')]) {
    await match(example, c => assert.throws(() => c.accept(invalid), /约束/));
  }
});

test('截断和额外输出不能成为结构化结果，多个请求不共享匹配状态', async () => {
  await match({ x: '' }, async a => {
    a.accept('{');
    assert.throws(() => a.finish('length'), /最大输出 token/);
    await match([], b => { b.accept('[]'); b.finish('stop'); });
    a.accept('\n  "x": "ok"\n}');
    a.finish('length');
    assert.throws(() => a.accept(' outside'), /约束/);
  });
});

test('数组示例支持多种类型，空数组允许任意 JSON 元素', async () => {
  await match([0, ''], c => { c.accept('[\n  "x",\n  12\n]'); c.finish('stop'); });
  await match([], c => { c.accept('[\n  {"x": true}\n]'); c.finish('stop'); });
});

test('无效模板和专用执行器在生成前被拒绝，普通文本强制使用支持语法的服务', async () => {
  for (const bad of ['', '[', '42', 'null']) await assert.rejects(compileOutputTemplate(bad), /模板/);
  const runtime = { structured_output:true, speculative_mode:'off' };
  assert.throws(() => checkStructuredModel({kind:'text',pipeline:'llama-embedding'}, null, runtime), /执行器/);
  assert.equal(useService({kind:'text'}, {}, null, runtime), true);
  assert.equal(useService({kind:'text'}, {}, null, {speculative_mode:'off'}), false);
});

test('采样请求携带生成语法，异常服务返回的非法片段不会发布或保存', async t => {
  const out = await fs.mkdtemp(path.join(os.tmpdir(), 'ailab-schema-test-'));
  t.after(() => fs.rm(out, {recursive:true, force:true}));
  const signal = new AbortController().signal;
  for (const chat of [true, false]) {
    let sample;
    const post = async (route, body) => {
      if (route.endsWith('input_tokens')) return Response.json({input_tokens:12});
      if (route === '/tokenize') return Response.json({tokens:[1, 2]});
      sample = body;
      assert.equal(route, chat ? '/v1/chat/completions' : '/v1/completions');
      const choice = chat ? {delta:{content:'outside'}} : {text:'outside'};
      return new Response('data: ' + JSON.stringify({choices:[choice]}) + '\n\ndata: [DONE]\n');
    };
    const events = [];
    await assert.rejects(runService({exe:'llama-server', file:'base.gguf', info:{kind:'text', chat},
      r:{structured_output:true, output_template:'{"count":0}', speculative_mode:'off', device_id:'cpu',
        max_tokens:48, context_limit:512, stream:true}, extra:{}, prompt:'hello', out, signal,
      event:type=>events.push(type), resident:{connect:async()=>[post, undefined, {signal}]} }), /XGrammar/);
    assert.match(sample.grammar, /^root ::=.*basic-integer/m);
    assert.ok(!events.includes('token'));
    assert.deepEqual(await fs.readdir(out), []);
  }
});
