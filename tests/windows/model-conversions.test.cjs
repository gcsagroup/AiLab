'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs/promises');
const os = require('node:os');
const path = require('node:path');
const {randomUUID} = require('node:crypto');
const {OfficialModels} = require('../../apps/windows-ui/hf/official.cjs');
const {inspect} = require('../../apps/windows-ui/hf/safetensors-source.cjs');
const conversions = require('../../apps/windows-ui/hf/model-conversions.cjs');
const targets = require('../../apps/windows-ui/hf/gguf-targets.json');
const {metadata} = require('../../apps/windows-ui/hf/gguf-metadata.cjs');

test('F32 conversion preserves source values that an F16 intermediate would round', {skip:process.platform !== 'win32'}, async t => {
  const dir = await fs.mkdtemp(path.join(os.tmpdir(),'ailab-f32-'));
  t.after(() => fs.rm(dir,{recursive:true,force:true}));
  await fs.writeFile(path.join(dir,'config.json'),JSON.stringify({architectures:['Qwen2ForCausalLM'],vocab_size:1}));
  await fs.writeFile(path.join(dir,'tokenizer.json'),JSON.stringify({model:{type:'BPE',vocab:{a:0},merges:[]}}));
  const weights = Buffer.alloc(8);
  weights.writeFloatLE(1 + 2**-20,0); weights.writeFloatLE(2**-100,4);
  const header = Buffer.from(JSON.stringify({'model.embed_tokens.weight':{dtype:'F32',shape:[1,2],data_offsets:[0,8]}}));
  const size = Buffer.alloc(8); size.writeBigUInt64LE(BigInt(header.length));
  await fs.writeFile(path.join(dir,'model.safetensors'),Buffer.concat([size,header,weights]));
  const out = path.join(dir,'out.gguf');
  require('node:child_process').execFileSync(path.resolve(__dirname,'../../apps/windows-ui/hf/bin/hf-to-gguf.exe'),[dir,out,'F32'],{windowsHide:true});
  const table = metadata(out,true);
  const tensor = table.tensors.find(t => t.name === 'token_embd.weight');
  const offset = Math.ceil(table.headerEnd / table.alignment)*table.alignment + tensor.offset;
  assert.equal(tensor.type,0);
  assert.deepEqual((await fs.readFile(out)).subarray(offset,offset + weights.length),weights);
});

test('GGUF recipes require calibration for low-bit targets and reject unsupported precisions', () => {
  const body = {project_id:'project-qa',model_id:'local-'+'a'.repeat(32)};
  const recipe = (target, extra={}) => conversions.task('quantize',{...body,target_format:target,...extra},'key');
  for (const name of ['Q4_0','Q4_1','Q3_K_S','Q3_K_M','Q3_K_L','IQ3_M','TQ1_0','Q6_K','F32'])
    assert.equal(recipe(name).draft.runtime.target_format,name);
  for (const name of ['Q2_K_S','IQ1_M','IQ2_M','IQ3_XS']) {
    assert.throws(() => recipe(name),/矩阵/);
    const file = path.resolve('imatrix.gguf');
    assert.equal(recipe(name,{imatrix_path:file}).draft.runtime.imatrix_path,file);
  }
  assert.throws(() => recipe('Q7_0'),/精度/);
  assert.throws(() => recipe('BF16',{imatrix_path:path.resolve('matrix.dat')}),/矩阵/);
});

test('Safetensors import rejects incomplete shards and quantized tensors',async t => {
  const dir = await fs.mkdtemp(path.join(os.tmpdir(),'ailab-weight-'));
  t.after(() => fs.rm(dir,{recursive:true,force:true}));
  await fs.writeFile(path.join(dir,'config.json'),JSON.stringify({architectures:['Qwen2ForCausalLM']}));
  await fs.writeFile(path.join(dir,'tokenizer.json'),'{}');
  const save = async (dtype,bytes) => {
    const header = Buffer.from(JSON.stringify({w:{dtype,shape:[2,2],data_offsets:[0,bytes]}}));
    const size = Buffer.alloc(8); size.writeBigUInt64LE(BigInt(header.length));
    await fs.writeFile(path.join(dir,'model.safetensors'),Buffer.concat([size,header,Buffer.alloc(bytes)]));
  };
  await save('F16',8);
  assert.equal((await inspect(dir)).arch,'Qwen2ForCausalLM');
  await fs.writeFile(path.join(dir,'model.safetensors.index.json'),JSON.stringify({weight_map:{w:'model.safetensors',missing:'other.safetensors'}}));
  await assert.rejects(inspect(dir),/缺失/);
  await save('I8',4);
  await assert.rejects(inspect(dir),/F16/);
});

test('project converts Safetensors, quantizes GGUF, persists both and generates from the saved model',{
  skip:!process.env.AILAB_CONVERSION_TEST_DIR || !process.env.AILAB_RUNTIME_DIR,
},async t => {
  const dir = await fs.mkdtemp(path.join(os.tmpdir(),'ailab-conversion-'));
  let service = new OfficialModels({dataDir:dir});
  t.after(async () => {await service.close();await fs.rm(dir,{recursive:true,force:true});});
  const project = 'project-qa';
  const api = async (method,path,body,task,key=randomUUID()) => (await service.request({method,path,body,task,idempotencyKey:key})).data;
  const plan = await api('POST','/models/import-plans',{path:process.env.AILAB_CONVERSION_TEST_DIR,project_id:project});
  const source = await api('POST','/models/imports',{plan_id:plan.id,manifest_digest:plan.manifest_digest});
  async function run(task) {
    const url = '/tasks/'+task.id;
    const pre = await api('POST',url+'/preflight',{},task);
    assert.equal(pre.can_submit,true,JSON.stringify(pre.blocking));
    const attempt = await api('POST',url+'/attempts',{preflight_id:pre.id,expected_revision:1},task);
    await service.trials.current.done;
    const row = await api('GET','/attempts/'+attempt.id);
    assert.equal(row.state,'succeeded',row.error?.message);
    return row;
  }
  async function convert(op,model,target,extra={}) {
    const task = await api('POST',op,{project_id:project,model_id:model.id,target_format:target,...extra});
    const row = await run(task);
    const route = '/attempts/'+row.id+'/converted-models';
    const [a,b] = await Promise.all([api('POST',route,{}),api('POST',route,{})]);
    assert.equal(a.id,b.id);
    assert.equal(a.total_bytes,(await fs.stat(a.path)).size);
    t.diagnostic(target+' '+a.total_bytes+' bytes');
    return a;
  }
  const float = await convert('/format-conversions',source,'F16');
  const floatInfo = await api('GET','/models/'+float.id);
  assert.equal(floatInfo.gguf_quantizable,true);
  const matrix = process.env.AILAB_CONVERSION_IMATRIX;
  const precisions = matrix ? targets.filter(item => !item.expertsOnly).map(item => item.name) :
    ['Q4_0','Q3_K_L','Q4_K_M','Q5_K_M','Q6_K','Q8_0'];
  if (floatInfo.gguf_has_experts) precisions.push('MXFP4_MOE');
  else {
    const task = await api('POST','/conversions',{project_id:project,model_id:float.id,target_format:'MXFP4_MOE'});
    const pre = await api('POST','/tasks/'+task.id+'/preflight',{},task);
    assert.equal(pre.can_submit,false);
    assert.match(pre.blocking[0].message,/MoE/);
  }
  for (const precision of precisions) {
    const target = targets.find(item => item.name === precision);
    const extra = target.requiresMatrix ? {imatrix_path:matrix} : {};
    if ((matrix && precision !== 'F16') || ['Q4_0','MXFP4_MOE'].includes(precision)) {
      const direct = await convert('/format-conversions',source,precision,extra);
      assert.equal(direct.source_model_id,source.id);
      assert.equal(metadata(direct.path).fileTypeId,target.fileType);
      const attempt = await api('GET','/attempts/'+direct.source_attempt_id);
      const output = path.dirname(attempt.effective_config.output_path);
      assert.equal((await fs.readdir(output)).some(file => file.includes('.partial') || file === 'conversion-input'),false);
    }
    const quant = await convert('/conversions',float,precision,extra);
    assert.equal(quant.gguf_precision,precision);
    if (target.bits < 16) assert.ok(quant.total_bytes < float.total_bytes);
    assert.equal((await api('GET','/models/'+quant.id)).gguf_quantizable,target.bits >= 16);
    if (precision === 'Q4_0') {
      await service.close();
      service = new OfficialModels({dataDir:dir});
      const selection = {project_id:project,object_type:'model',object_id:quant.id,target_dir:dir};
      await assert.rejects(api('POST','/exports/prepare',{...selection,project_id:'project-other'}));
      const plan = await api('POST','/exports/prepare',selection);
      const record = await api('POST','/exports',{plan_id:plan.id,plan_digest:plan.plan_digest});
      assert.equal(record.state,'succeeded',record.error?.message);
      assert.equal((await fs.stat(path.join(record.verified_path,'model-Q4_0.gguf'))).size,quant.total_bytes);
      assert.equal(JSON.parse(await fs.readFile(path.join(record.verified_path,'conversion.json'))).sha256,quant.manifest_digest);
      const gen = await run({id:'task-generate',project_id:project,kind:'text',operation:'generate',draft_revision:1,
        draft:{kind:'text',operation:'generate',model_id:quant.id,input:{prompt:'What is 2 + 2?'},runtime:{engine:'ailab-gguf',
          device_id:'cpu',seed:0,temperature:0,top_p:1,max_tokens:24,context_limit:256,cpu_threads:4}}});
      assert.ok(gen.output_text.trim());
      t.diagnostic('saved GGUF generated '+gen.output_text.trim().slice(0,80));
    }
  }
  await fs.access(float.path);
});
