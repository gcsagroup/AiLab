'use strict';
const fs = require('node:fs/promises');
const path = require('node:path');
const {createHash, randomUUID} = require('node:crypto');
const {verify, contained, atomicJson} = require('./downloads.cjs');
const {metadata} = require('./gguf-metadata.cjs');
const {bins, invoke, parameters, textWorker} = require('./trial-worker.cjs');
const safetensors = require('./safetensors-source.cjs');

const targets = new Map(require('./gguf-targets.json').map(target => [target.name,target]));
const formatExe = path.join(__dirname,'bin','hf-to-gguf.exe');
const quantExe = path.join(path.dirname(bins.text),'llama-quantize.exe');
const isConversion = op => op === 'quantize' || op === 'convert';
const digest = input => createHash('sha256').update(JSON.stringify(input)).digest('hex');
const quantizable = (info, extra) => info?.kind === 'text' && info.floatWeights && !info.splitCount &&
  !info.component && !info.multimodal && (!info.pipeline || info.pipeline === 'llama-chat') && !Object.keys(extra || {}).length;

function validateRecipe(operation, name, matrix) {
  const format = targets.get(name);
  if (!format || !isConversion(operation)) throw Error('目标 GGUF 精度无效。');
  if (format.requiresMatrix && !matrix) throw Error(name+' 需要与源模型匹配的重要性矩阵。');
  if (matrix !== undefined && (format.bits >= 16 || typeof matrix !== 'string' ||
      !path.isAbsolute(matrix) || !/\.(dat|gguf)$/i.test(matrix))) throw Error('请选择本机的 .gguf 或 .dat 重要性矩阵文件。');
  return format;
}

function task(operation, b, key) {
  if (!/^project-[\w-]+$/.test(b.project_id) || !/^(?:local-[\da-f]{32}|hf-[\da-f]{24})$/.test(b.model_id) ||
      typeof key !== 'string' || !key.length || key.length > 150) throw Error('请选择当前项目中的源模型。');
  const target = b.target_format;
  const matrix = b.imatrix_path;
  validateRecipe(operation,target,matrix);
  return {id:'task-'+digest([b.project_id,key,operation,b.model_id,target,...(matrix ? [matrix] : [])]).slice(0,32), project_id:b.project_id,
    name:(operation === 'convert' ? 'Safetensors → GGUF ' : 'GGUF 量化 · ')+target,
    kind:'text', operation, created_at:new Date().toISOString(), draft_revision:1,
    draft:{kind:'text',operation,model_id:b.model_id,dataset_id:null,input:{},
      runtime:{engine:'gguf-conversion',device_id:'cpu',seed:0,target_format:target,...(matrix ? {imatrix_path:matrix} : {})}}};
}
async function source(trials, t) {
  const modelId = t.draft.model_id, target = t.draft.runtime.target_format;
  if (t.operation !== t.draft.operation || t.draft.runtime.engine !== 'gguf-conversion' ||
      t.kind !== 'text' || t.draft.kind !== 'text') throw Error('转换任务配方无效。');
  const format = validateRecipe(t.operation,target,t.draft.runtime.imatrix_path);
  if (t.operation === 'quantize') {
    const ref = trials.resolve(modelId,t.project_id);
    if (!quantizable(ref.info,ref.extra)) throw Error('量化需要一份独立、未量化的语言 GGUF 主模型。');
    if (format.expertsOnly && !ref.info.hasExpertWeights) throw Error(target+' 需要带专家权重的 MoE 源模型。');
    return {model:ref.model, file:ref.file, weightBytes:(await fs.stat(ref.file)).size, verify:ref.verify};
  }
  let model = trials.rows.get(modelId), files;
  if (model?.project_id === t.project_id && model.format === 'safetensors' && model.source_files) {
    files = model.source_files;
  } else {
    const job = trials.downloads.records(t.project_id).find(j => j.registeredAt && j.modelId === modelId && j.format === 'safetensors');
    if (!job) throw Error('请在当前项目模型库中导入或登记完整的 Safetensors 源模型。');
    model = trials.downloads.model(job);
    files = job.files;
  }
  const src = await safetensors.inspect(model.path);
  if (format.expertsOnly && !src.hasExpertWeights) throw Error(target+' 需要带专家权重的 MoE 源模型。');
  const manifest = new Map(files.map(f => [f.path,f]));
  for (const f of src.files) {
    const stored = manifest.get(f.path);
    if (!stored || stored.size !== f.size) throw Error('源模型文件与已登记的清单不一致：' + f.path);
  }
  return {...src, model, verify: async signal => {
    for (const f of src.files) await verify(contained(src.directory,f.path),manifest.get(f.path),signal);
  }};
}
async function preflight(trials, t, id) {
  const blocking = [];
  const warnings = [];
  let effective = {};
  try {
    const src = await source(trials,t);
    const fromHf = t.operation === 'convert';
    const target = t.draft.runtime.target_format;
    const needsQuantizer = !fromHf || !['F16','F32'].includes(target);
    const matrix = t.draft.runtime.imatrix_path;
    let matrixSha;
    if (matrix) {
      const stat = await fs.stat(matrix).catch(() => null);
      if (!stat?.isFile() || !stat.size) throw Error('重要性矩阵不存在或为空，请重新选择。');
      if (/\.gguf$/i.test(matrix) && !metadata(matrix).isImatrix)
        throw Error('所选 GGUF 并非重要性矩阵，请选择 llama-imatrix 生成的文件。');
      matrixSha = await safetensors.sha256(matrix);
    }
    if (trials.ensureRuntime) await trials.ensureRuntime(needsQuantizer ? 'gguf-quantize' : 'base');
    if (fromHf) await fs.access(formatExe);
    if (needsQuantizer) await fs.access(quantExe);
    await fs.access(bins.text);
    const disk = await fs.statfs(trials.dir);
    const freeBytes = disk.bavail * disk.bsize;
    if (fromHf && needsQuantizer && freeBytes < 3*src.weightBytes + 64*1024**2)
      warnings.push({message:'转换期间需要同时存放临时 F32 权重与目标文件，请确认磁盘有足够空间。'});
    else if (freeBytes < src.weightBytes + 64*1024**2)
      warnings.push({message:'可用空间少于原权重体积，输出大小取决于目标精度。写入失败时会清理未完成的文件。'});
    effective = {...t.draft.runtime, ...(matrix ? {imatrix_sha256:matrixSha} : {}), source_weight_bytes:src.weightBytes, model_manifest_digest:src.model.manifest_digest,
      model_version_id:src.model.version_id, source_architecture:src.arch};
  } catch (e) { blocking.push({code:'MODEL_CONVERSION',message:e.message}); }
  trials.remember(id,{task:structuredClone(t),fingerprint:digest(t.draft),revision:t.draft_revision,can:!blocking.length,effective});
  return {id,preflight_id:id,can_submit:!blocking.length,draft_revision:t.draft_revision,blocking,warnings,effective_config:effective};
}
async function execute(trials,a,signal) {
  const t = {project_id:a.project_id,kind:a.snapshot.kind,operation:a.snapshot.operation,draft:a.snapshot};
  const src = await source(trials,t);
  if (src.model.manifest_digest !== a.effective_config.model_manifest_digest || src.model.version_id !== a.effective_config.model_version_id)
    throw Error('源模型版本已变化，请重新检查配置。');
  await src.verify(signal);
  signal.throwIfAborted();
  const dir = path.join(trials.dir,a.id);
  await fs.mkdir(dir,{recursive:true});
  const target = a.snapshot.runtime.target_format, file = path.join(dir,'model-'+target+'.gguf');
  const pending = path.join(dir,'conversion.partial.gguf');
  const staged = path.join(dir,'conversion-input');
  const fromHf = t.operation === 'convert';
  const intermediate = path.join(dir,'conversion-f32.partial.gguf');
  const matrix = t.draft.runtime.imatrix_path;
  const format = targets.get(target);
  try {
    a.phase = 'generating';
    trials.save(a);
    if (matrix && await safetensors.sha256(matrix,signal) !== a.effective_config.imatrix_sha256)
      throw Error('重要性矩阵已变化，请重新检查配置。');
    let quantInput = src.file;
    if (fromHf) {
      await safetensors.stage(src,staged,signal);
      const direct = target === 'F16' || target === 'F32';
      await invoke(formatExe,[staged,direct ? pending : intermediate,direct ? target : 'F32'],{signal});
      quantInput = direct ? null : intermediate;
    }
    if (quantInput) {
      await invoke(quantExe,[...(matrix ? ['--imatrix',matrix] : []),quantInput,pending,target],{signal});
    }
    await src.verify(signal);
    signal.throwIfAborted();
    const info = metadata(pending);
    if (info.kind !== 'text' || info.floatWeights !== (format.bits >= 16) || info.fileTypeId !== format.fileType)
      throw Error('输出文件的 GGUF 架构或张量精度未通过检查。');
    const runtime = parameters({kind:'text',input:{prompt:'Hello'},runtime:{engine:'ailab-gguf',device_id:'cpu',
      seed:0,temperature:0,top_p:1,context_limit:128,max_tokens:1,cpu_threads:2}},info);
    await textWorker({action:'generate',model:pending,prompt:'Hello',runtime},signal);
    const sha = await safetensors.sha256(pending,signal);
    const size = (await fs.stat(pending)).size;
    const report = {source_model_id:src.model.id,source_version:src.model.version_id,source_manifest:src.model.manifest_digest,
      source_weight_bytes:src.weightBytes,output_weight_bytes:size,target_format:target,architecture:info.arch,sha256:sha,
      ...(matrix ? {imatrix_sha256:a.effective_config.imatrix_sha256} : {})};
    const reportPath = path.join(dir,'conversion.json');
    atomicJson(reportPath,report);
    const reportHash = await safetensors.sha256(reportPath,signal);
    const reportSize = (await fs.stat(reportPath)).size;
    signal.throwIfAborted();
    await fs.rename(pending,file);
    a.converted_weight = {file,sha,size,name:src.model.name+' · '+target};
    a.artifacts = [{id:'artifact-'+randomUUID().replaceAll('-',''),name:'conversion.json',media_type:'application/json',
      path:reportPath,sha256:reportHash,size:reportSize}];
    Object.assign(a.effective_config,{output_weight_bytes:size,output_path:file,architecture:info.arch});
    a.output_text = '已生成 '+target+' GGUF，并已通过本机执行器加载检查。';
    a.state = a.compute_outcome = a.collection_state = 'succeeded';
  } finally {
    await fs.rm(pending,{force:true});
    if (fromHf) {
      await fs.rm(intermediate,{force:true});
      await fs.rm(staged,{recursive:true,force:true});
    }
  }
}
async function register(trials,a) {
  if (!a || !isConversion(a.snapshot?.operation) || a.state !== 'succeeded' || !a.converted_weight)
    throw Error('请先完成量化或格式转换。');
  const id = 'local-'+a.id.slice('attempt-'.length);
  const previous = trials.rows.get(id);
  if (previous) return previous;
  const {file,sha,size,name} = a.converted_weight;
  const dir = path.join(trials.dir,id), output = path.join(dir,'model.gguf');
  await fs.mkdir(dir,{recursive:true});
  try {
    await fs.link(file,output).catch(async e => {
      if (e.code === 'EEXIST') return;
      if (!['EPERM','EXDEV','ENOTSUP'].includes(e.code)) throw e;
      await fs.copyFile(file,output,require('node:fs').constants.COPYFILE_EXCL);
    });
    await verify(output,{size,sha256:sha,path:'model.gguf'});
    const model = {id,project_id:a.project_id,name,format:'gguf',kind:'text',modality:'text',status:'experimental',
      path:output,version_id:sha,manifest_digest:sha,total_bytes:size,execution_available:true,default_engine:'ailab-gguf',
      source_model_id:a.snapshot.model_id,source_model_version_id:a.effective_config.model_version_id,
      source_attempt_id:a.id,gguf_precision:a.snapshot.runtime.target_format};
    return trials.save(model);
  } catch (e) { await fs.rm(output,{force:true}); throw e; }
}
module.exports = {isConversion, quantizable, task, preflight, execute, register};
