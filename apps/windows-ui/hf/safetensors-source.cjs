'use strict';
const fs = require('node:fs');
const fsp = fs.promises;
const path = require('node:path');
const {createHash} = require('node:crypto');
const {verify, contained} = require('./downloads.cjs');

const architectures = new Set(['Qwen2ForCausalLM', 'LlamaForCausalLM', 'GemmaForCausalLM',
  'Gemma2ForCausalLM', 'Phi3ForCausalLM', 'MixtralForCausalLM', 'CohereForCausalLM']);
const sidecar = /^(?:config\.json|generation_config\.json|tokenizer\.json|tokenizer\.model|tokenizer_config\.json|special_tokens_map\.json|added_tokens\.json|model\.safetensors\.index\.json|chat_template\.jinja)$/;

async function sha256(file, signal) {
  const hash = createHash('sha256');
  for await (const bytes of fs.createReadStream(file, {signal})) hash.update(bytes);
  return hash.digest('hex');
}
async function json(file, limit) {
  if ((await fsp.stat(file)).size > limit) throw Error('模型配置文件过大。');
  return JSON.parse(await fsp.readFile(file, 'utf8'));
}
async function tensors(file, size) {
  const fd = await fsp.open(file, 'r');
  try {
    const prefix = Buffer.alloc(8);
    if ((await fd.read(prefix, 0, 8, 0)).bytesRead !== 8) throw Error('Safetensors 文件头不完整。');
    const n = Number(prefix.readBigUInt64LE());
    if (!Number.isSafeInteger(n) || n < 2 || n > Math.min(64 * 1024 ** 2, size - 8)) throw Error('Safetensors 文件头长度无效。');
    const header = Buffer.alloc(n);
    if ((await fd.read(header, 0, n, 8)).bytesRead !== n) throw Error('Safetensors 文件头不完整。');
    const entries = Object.entries(JSON.parse(header.toString('utf8'))).filter(([name]) => name !== '__metadata__');
    let end = 0;
    for (const [name, tensor] of entries.sort((a,b) => a[1].data_offsets[0] - b[1].data_offsets[0])) {
      const width = {F16:2, BF16:2, F32:4}[tensor.dtype];
      const [from,to] = tensor.data_offsets;
      if (!width || !Array.isArray(tensor.shape) || !tensor.shape.length || !tensor.shape.every(x => Number.isSafeInteger(x) && x > 0) ||
          !Number.isSafeInteger(to) || from !== end || to - from !== width * tensor.shape.reduce((a,b) => a*b,1) || to > size - n - 8)
        throw Error('模型需要完整的 F16、BF16 或 F32 权重，请检查张量 ' + name);
      end = to;
    }
    if (!entries.length || end !== size - n - 8) throw Error('Safetensors 权重数据不完整。');
    return entries.map(([name]) => name);
  } finally { await fd.close(); }
}

async function inspect(directory) {
  const names = await fsp.readdir(directory);
  const weights = names.filter(name => name.endsWith('.safetensors')).sort();
  if (!weights.length || !names.includes('config.json') || !names.some(n => ['tokenizer.json','tokenizer.model'].includes(n)))
    throw Error('请选择同一目录下包含 Safetensors 权重、config.json 和分词器的完整模型。');
  const files = [];
  for (const name of [...weights, ...names.filter(n => sidecar.test(n)).sort()]) {
    const file = contained(directory, name);
    const stat = await fsp.lstat(file);
    if (!stat.isFile() || !stat.size) throw Error('模型文件缺失或为链接：' + name);
    files.push({path:name, size:stat.size});
  }
  const config = await json(path.join(directory,'config.json'), 4 * 1024 ** 2);
  const arch = config.architectures?.[0];
  if (!architectures.has(arch) || config.quantization_config || config.quantization)
    throw Error('此 Safetensors 架构或量化方式尚未适配：' + (arch || '未知架构'));
  const indexFile = 'model.safetensors.index.json';
  const mapping = names.includes(indexFile) ? (await json(path.join(directory,indexFile), 32 * 1024 ** 2)).weight_map : undefined;
  if ((names.includes(indexFile) && (!mapping || typeof mapping !== 'object' || Array.isArray(mapping))) || (!mapping && weights.length !== 1))
    throw Error('分片模型需要完整的 model.safetensors.index.json。');
  const seen = new Set();
  let weightBytes = 0;
  for (const f of files.filter(f => weights.includes(f.path))) {
    weightBytes += f.size;
    for (const name of await tensors(path.join(directory,f.path), f.size)) {
      if (seen.has(name) || (mapping && mapping[name] !== f.path)) throw Error('Safetensors 分片与索引不一致：' + name);
      seen.add(name);
    }
  }
  if (mapping && seen.size !== Object.keys(mapping).length) throw Error('索引引用的张量或权重分片缺失。');
  const hasExpertWeights = arch === 'MixtralForCausalLM' &&
    [...seen].some(name => /\.block_sparse_moe\.experts\.\d+\.w1\.weight$/.test(name));
  return {directory, files, weightBytes, arch, hasExpertWeights};
}
async function sourcePlan(directory) {
  const src = await inspect(directory);
  for (const f of src.files) f.sha256 = await sha256(path.join(directory,f.path));
  src.digest = createHash('sha256').update(JSON.stringify(src.files)).digest('hex');
  return src;
}
async function copyFiles(src, target) {
  for (const f of src.files) {
    const dest = contained(target,f.path);
    await fsp.copyFile(contained(src.directory,f.path),dest,fs.constants.COPYFILE_EXCL);
    await verify(dest,f);
  }
}

// Present only verified inputs to the converter. Newer HF snapshots may store
// the default template separately from tokenizer_config.json.
async function stage(src, target, signal) {
  await fsp.mkdir(target);
  const template = src.files.find(f => f.path === 'chat_template.jinja');
  for (const f of src.files) {
    signal.throwIfAborted();
    if (template && ['tokenizer_config.json','chat_template.jinja'].includes(f.path)) continue;
    const from = contained(src.directory,f.path), to = contained(target,f.path);
    try { await fsp.link(from,to); } catch(e) {
      if (!['EXDEV','ENOTSUP','EPERM'].includes(e.code)) throw e;
      await fsp.copyFile(from,to,fs.constants.COPYFILE_EXCL);
    }
  }
  if (template) {
    if (template.size > 4 * 1024**2) throw Error('聊天模板过大。');
    const config = src.files.some(f => f.path === 'tokenizer_config.json') ?
      await json(path.join(src.directory,'tokenizer_config.json'),16 * 1024**2) : {};
    config.chat_template = await fsp.readFile(path.join(src.directory,template.path),'utf8');
    await fsp.writeFile(path.join(target,'tokenizer_config.json'),JSON.stringify(config),{flag:'wx'});
  }
}
module.exports = {inspect, sourcePlan, copyFiles, stage, sha256};
