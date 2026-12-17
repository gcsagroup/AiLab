'use strict';
const fs = require('node:fs'),
  fsp = fs.promises,
  path = require('node:path');
const { randomUUID, createHash } = require('node:crypto');
const { bundle, localExtras, materialPrompt, componentPath, audioExtras } = require('./gguf-bundle.cjs');
const generation = require('./generation-packages.cjs');
const { inputModel, useService, structuredInput } = require('./llama-service.cjs');
const { checkStructuredModel } = require('./structured-output.cjs');
const { metadata } = require('./gguf-metadata.cjs');
const { DEFAULT_SPECULATIVE_MODE, catalog, planFor, availability, isDraftRole, bindCustomDraft, usesCustomDraft } = require('./speculative.cjs');
const { devices, parameters, textWorker, render, bins, invoke, prepareCompactText } = require('./trial-worker.cjs');
const { atomicJson, contained, verify } = require('./downloads.cjs');
const { fail } = require('./hub.cjs');
const { workflowEligible } = require('./workflows.cjs');
const { audioEngine, diffusionEngine } = require('./generation-runtime.cjs');
const { audioDeviceIndex, checkDiffusionDevice, deviceExecutable, textExecutable } = require('./trial-devices.cjs');
const { LocalEnvironment } = require('./environment.cjs');
const taskRuntimes = require('./task-runtimes.json');
const { performance } = require('node:perf_hooks');
const { waveSeconds } = require('./trial-timing.cjs');
const { ResidentText } = require('./resident-text.cjs');
const library = require('./work-library.cjs');
const { WorkExports } = require('./work-exports.cjs');
const conversions = require('./model-conversions.cjs');
const safetensors = require('./safetensors-source.cjs');
const id = (prefix) => prefix + '-' + randomUUID().replaceAll('-', '');
const digest = (o) => createHash('sha256').update(JSON.stringify(o)).digest('hex');
const page = (items) => ({ items, next_cursor: null });
const now = () => new Date().toISOString();
const active = new Set(['queued', 'running', 'cancelling']);
function modelExtension(file) {
  const extension=path.extname(file).toLowerCase();
  return extension==='.gguf_file' ? '.gguf' : extension;
}
const boundary = {
  scope_semantics: 'loader_policy_not_os_permissions',
  process: 'separate_process',
  os_sandbox: false,
  filesystem: 'current_user_permissions',
  network: 'offline_loader_options_not_os_block',
  credentials: 'environment_allowlist_not_filesystem_denial',
  custom_code: 'not_supported',
};
async function hash(file, signal) {
  const h = createHash('sha256');
  for await (const chunk of fs.createReadStream(file,{signal})) h.update(chunk);
  return h.digest('hex');
}
async function weightStamp(ref) {
  const files=await Promise.all(ref.verificationFiles.map(async file=>{
    const stat=await fsp.stat(file,{bigint:true});
    return [file,await fsp.realpath(file),stat.dev,stat.ino,stat.size,stat.mtimeNs,stat.ctimeNs].map(String);
  }));
  return digest([ref.model.version_id,ref.model.manifest_digest,files]);
}
async function fitsDevice(ref, device, config, plan) {
  if (device.id==='cpu' || !Number.isFinite(device.free_bytes)) return true;
  const files=[...new Set([ref.file,...Object.entries(ref.extra)
    .filter(([role]) => !isDraftRole(role) && role !== 'custom_draft').map(([,file]) => file)])];
  if (plan?.draft) files.push(...(ref.customDraftFiles || [plan.draft]));
  const sizes=await Promise.all(files.map(async file=>(await fsp.stat(file)).size));
  const bytesPerElement={q4:18/32,q8:34/32}[config.kv_precision] ?? 2;
  const kv=(ref.info.kvElementsPerToken || 0)*Math.min(config.context_limit,ref.info.trainedContext || config.context_limit)*bytesPerElement;
  return sizes.reduce((a,b)=>a+b,0)+kv <= device.free_bytes;
}
function localView(row) {
  const kind = row.modality || row.kind;
  if (row.format === 'safetensors' && row.source_files) return {...row,execution_available:false};
  try {
    const extra = localExtras(row);
    if (row.path && Object.values(extra).every(fs.existsSync) && fs.existsSync(row.path)) {
      const ref = row.generation_package ? generation.stored(row)
        : bundle([row.path, ...Object.values(extra).filter(f => /\.gguf$/i.test(f))]);
      if (ref?.info.kind && (!kind || ref.info.kind === kind)) {
        return { ...row, kind: ref.info.kind, modality: ref.info.kind, pipeline: ref.info.pipeline,
          supports_media: !!ref.info.multimodal, supports_thinking: !!ref.info.thinking,
          speculative_unavailable: ref.info.kind === 'text' ? availability(ref.info, ref.extra) : undefined,
          gguf_quantizable: conversions.quantizable(ref.info,ref.extra),
          gguf_has_experts: ref.info.hasExpertWeights,
          execution_available: Object.values(ref.extra).every(fs.existsSync) };
      }
    }
  } catch {}
  return { ...row, modality: kind, execution_available: false };
}
function manifest(base, extras) {
  const entries = Object.entries(extras).sort(([a], [b]) => a.localeCompare(b));
  if (entries.length === 0) return base;
  if (entries.length === 1 && entries[0][0] === 'motion') return digest([base, entries[0][1]]);
  return digest([base, entries]);
}
function validateWav(bytes) {
  let fmt, dataSize=0;
  for (let offset=12;offset+8<=bytes.length;) {
    const length=bytes.readUInt32LE(offset+4), start=offset+8, end=start+length;
    if(end>bytes.length)throw Error('WAV 数据不完整。');
    const tag=bytes.toString('ascii',offset,offset+4);
    if(tag==='fmt ' && length>=16) fmt={type:bytes.readUInt16LE(start),channels:bytes.readUInt16LE(start+2),rate:bytes.readUInt32LE(start+4),align:bytes.readUInt16LE(start+12),bits:bytes.readUInt16LE(start+14)};
    if(tag==='data')dataSize+=length;
    offset=end+(length%2);
  }
  if(!fmt || !dataSize || ![1,2].includes(fmt.channels) || fmt.rate<8000 || fmt.rate>192000 ||
    !(fmt.type===1 && [8,16,24,32].includes(fmt.bits) || fmt.type===3 && fmt.bits===32) ||
    fmt.align!==fmt.channels*fmt.bits/8 || dataSize%fmt.align)throw Error('请选择有效的单声道或双声道 PCM WAV。');
}
function projectKey(p) {
  if (!/^project-[a-zA-Z0-9-]+$/.test(p || '')) throw Error('项目编号无效。');
  return p;
}
function sameDecoder(a, b) {
  if ((a.prefix_cache ?? false) !== (b.prefix_cache ?? false)) return false;
  const mode = a.speculative_mode ?? DEFAULT_SPECULATIVE_MODE;
  return mode === (b.speculative_mode ?? DEFAULT_SPECULATIVE_MODE) && (!usesCustomDraft(mode) || a.speculative_draft_path === b.speculative_draft_path);
}
class Trials {
  constructor(dir, downloads, ensureRuntime) {
    this.dir = dir;
    this.ensureRuntime = ensureRuntime;
    this.downloads = downloads;
    this.environment = new LocalEnvironment(downloads.modelDir);
    this.rows = new Map();
    this.registeringConversions = new Map();
    this.exports = new WorkExports(this);
    this.plans = new Map();
    this.queue = [];
    this.queuedSince = new Map();
    this.current = null;
    this.engineWork = Promise.resolve();
    this.verifiedWeights=new Map();
    this.closing = false;
    fs.mkdirSync(dir, { recursive: true });
    for (const name of fs
      .readdirSync(dir)
      .filter((n) => /^(attempt|work|local|material|workflow|export)-[a-f0-9]{32}\.json$/.test(n))) {
      try {
        const row = JSON.parse(fs.readFileSync(path.join(dir, name)));
        if (row.id + '.json' !== name) continue;
        if (row.id.startsWith('attempt-') && active.has(row.state)) {
          if (conversions.isConversion(row.snapshot?.operation)) {
            fs.rmSync(path.join(dir,row.id,'conversion.partial.gguf'),{force:true});
            fs.rmSync(path.join(dir,row.id,'conversion-input'),{recursive:true,force:true});
          }
          row.state = 'failed';
          row.error = { message: '上次应用退出时运行中断。' };
          row.allowed_actions = [];
          this.save(row);
        }
        this.rows.set(row.id, row);
      } catch {}
    }
  }
  save(row) {
    atomicJson(path.join(this.dir, row.id + '.json'), row);
    this.rows.set(row.id, row);
    return row;
  }
  list(prefix, project) {
    return [...this.rows.values()]
      .filter((x) => x.id.startsWith(prefix + '-') && !x.deleted && (!project || x.project_id === project))
      .reverse()
      .sort((a, b) => (b.created_at || '').localeCompare(a.created_at || ''));
  }
  weight(job) {
    const files = job.files.filter(
      (f) => f.path.toLowerCase().endsWith('.gguf') && !/^(?:mmproj|.*\/mmproj)/i.test(f.path),
    );
    const firsts = files.filter(
      (f) => !/-\d{5}-of-\d{5}\.gguf$/i.test(f.path) || /-00001-of-\d{5}\.gguf$/i.test(f.path),
    );
    const first = firsts.find((f) => f.path === job.filename) || (firsts.length === 1 ? firsts[0] : null);
    if (!first) return null;
    const shard = /^(.*)-(\d{5})-of-(\d{5})\.gguf$/i.exec(first.path);
    if (shard) {
      const members = new Set(files.map((f) => f.path.toLowerCase()));
      const count = Number(shard[3]);
      if (shard[2] !== '00001' || !count || count > 10000) return null;
      for (let i = 1; i <= count; i++)
        if (
          !members.has(
            (shard[1] + '-' + String(i).padStart(5, '0') + '-of-' + shard[3] + '.gguf').toLowerCase(),
          )
        )
          return null;
    }
    return contained(path.join(this.downloads.modelDir, job.modelId), first.path);
  }
  downloadedWeights(job) {
    const pack=generation.downloaded(job,path.join(this.downloads.modelDir,job.modelId));
    if (pack !== undefined) return pack || {};
    const paths = job.files
      .filter((f) => /\.gguf(?:_file)?$/i.test(f.path) || require('./cogvlm-layout.cjs').publishedProjector(job.repoId,f))
      .map((f) => contained(path.join(this.downloads.modelDir, job.modelId), f.path));
    if (job.derivedComponents) {
      const h3 = require('./h3-weights.cjs');
      for (const role of Object.keys(h3.conversionTypes(job.repoId, job.filename))) {
        if (!job.derivedComponents[role]) break;
        const type = job.derivedTypes?.[role] ?? (role === 'encoder' ? 'q4_0' : undefined);
        paths.push(h3.derivedFile(this.downloads.dataDir, role, type));
      }
    }
    const file = this.weight(job);
    const members = paths.filter(p => !/-\d{5}-of-\d{5}\.gguf$/i.test(p) || p === file);
    if (paths.some(p=>/-\d{5}-of-\d{5}\.gguf$/i.test(p)) && !file) return {};
    let complete = bundle(paths);
    if (!complete) {
      if (!file || members.some(p => ['draft','projector','ple_table','ocr-base','speech-base'].includes(metadata(p).component))) return {};
      const info = metadata(file);
      if (info.requiresPleTable && !info.hasPleTable) return {};
      complete = {file, info, extra: audioExtras(file, info.audioFamily)};
    }
    const assets = Object.values(complete.extra).filter(f => !/\.gguf$/i.test(f));
    if (assets.length) {
      const dir = path.join(this.downloads.modelDir, job.modelId);
      const registered = new Set(job.files.map(f => contained(dir, f.path)));
      if (assets.some(f => !registered.has(f))) return {};
    }
    return complete;
  }
  describe(job) {
    const m = this.downloads.model(job);
    try {
      const { info, extra } = this.downloadedWeights(job);
      return {
        ...m,
        gguf_quantizable: conversions.quantizable(info,extra),
        gguf_has_experts: info?.hasExpertWeights,
        modality: info?.kind || m.modality,
        pipeline: info?.pipeline,
        supports_media: !!info?.multimodal,
        execution_available: !!info?.kind,
        workflow_eligible: !!info && workflowEligible(info),
        supports_thinking: !!info?.thinking,
        speculative_unavailable: info?.kind === 'text' ? availability(info, extra) : undefined,
        default_engine: info?.kind ? 'ailab-gguf' : undefined,
      };
    } catch {
      return { ...m, execution_available: false };
    }
  }
  resolve(modelId, project) {
    const local = this.rows.get(modelId);
    if (local?.id.startsWith('local-') && local.project_id === project) {
      const model = localView(local);
      if (!model.execution_available)
        throw Error(local.kind === 'video' ? '请导入完整的视频模型组合（AnimateDiff、MiniMax-H3 或 Wan 2.1）。' : '请重新导入该模型及其配套组件。');
      const extra = localExtras(local),
        ref = local.generation_package ? generation.stored(local) : bundle([local.path, ...Object.values(extra).filter(f => /\.gguf$/i.test(f))]);
      if (!ref || ref.info.kind !== model.modality ||
          Object.keys(ref.extra).some(role => ref.extra[role] !== extra[role]))
        throw Error('已登记的 GGUF 主模型和配套组件不匹配。');
      return {
        ...ref,
        motion:extra.motion,
        model,
        verificationFiles:[local.path,...Object.values(extra)],
        verify: async (signal) => {
          const hashes = {};
          for (const [role, file] of Object.entries(extra)) hashes[role] = await hash(file,signal);
          if (manifest(await hash(local.path,signal), hashes) !== local.manifest_digest)
            throw Error('导入的模型摘要已变化。');
        },
      };
    }
    const job = this.downloads
      .records(project)
      .find((j) => j.modelId === modelId && j.registeredAt && j.status === 'completed');
    if (!job) throw Error('请先将模型登记到当前项目。');
    const { file, extra = {}, info } = this.downloadedWeights(job);
    if (!file) throw Error('请在准备模型时选择一份 GGUF 权重或一组分片。');
    const dir = path.join(this.downloads.modelDir, job.modelId);
    const resources = new Set([file,...Object.values(extra)]);
    const members = job.files.filter(f=>/\.gguf$/i.test(f.path) || resources.has(contained(dir,f.path)));
    return {
      model: this.describe(job),
      file,
      extra,
      motion:extra.motion,
      info,
      verificationFiles:[...new Set([...resources,...members.map(f=>contained(dir,f.path))])],
      verify: async (signal) => {
        for (const [role, member] of Object.entries(extra)) {
          if (job.derivedComponents?.[role] && (await hash(member,signal)) !== job.derivedComponents[role])
            throw Error('GGUF 组件摘要已变化。');
        }
        for (const item of members) {
          const target = contained(dir, item.path);
          if ((await fsp.realpath(target)).toLowerCase() !== target.toLowerCase())
            throw Error('权重路径已变化。');
          await verify(target, item,signal);
        }
      },
    };
  }
  remember(key, item) {
    if (this.plans.size > 128) this.plans.delete(this.plans.keys().next().value);
    this.plans.set(key, item);
  }
  async inspectImport(type, b) {
    projectKey(b.project_id);
    if (typeof b.path !== 'string' || !path.isAbsolute(b.path)) throw Error('请输入本机绝对路径。');
    let file = await fsp.realpath(b.path);
    if (type === 'models' && (await fsp.stat(file)).isDirectory()) {
      const entries = await fsp.readdir(file);
      if (entries.includes('config.json') && entries.some(n => n.endsWith('.safetensors')) && !entries.some(n => /\.gguf$/i.test(n)) &&
          !generation.localPackage(file) && !require('./qwen-reap.cjs').localFiles(file)) {
        const src = await safetensors.sourcePlan(file);
        const key = id('plan'), name = b.name || path.basename(file);
        this.remember(key,{src,type,name,project:b.project_id,sha:src.digest});
        return {id:key,plan_id:key,can_import:true,manifest_digest:src.digest,name,format:'Safetensors',file_count:src.files.length,
          total_bytes:src.files.reduce((n,f) => n+f.size,0),blocking:[],warnings:[],trust_class:'restricted_weights',
          loader:'ailab.safetensors_conversion',execution_boundary:boundary};
      }
    }
    let group,
      extra = {};
    if (type === 'models') {
      const reapFiles=require('./qwen-reap.cjs').localFiles(file);
      group=reapFiles ? bundle(reapFiles) : generation.localPackage(file);
    }
    if (group) {
      file = group.file;
      extra = group.extra;
    } else if ((await fsp.stat(file)).isDirectory() && type === 'models') {
      const candidates = (await fsp.readdir(file)).filter((n) => /\.gguf(?:_file)?$/i.test(n) || n===require('./cogvlm-layout.cjs').projectorName);
      if (candidates.length === 1) file = path.join(file, candidates[0]);
      else {
        group = bundle(candidates.map((name) => path.join(file, name)));
        if (!group) throw Error('GGUF 模型组件缺失、重复或架构不匹配。');
        file = group.file;
        extra = group.extra;
      }
    }
    const stat = await fsp.stat(file);
    if (!stat.isFile()) throw Error('请选择普通文件。');
    let kind,
      info = {};
    if (type === 'models') {
      if (!group?.info.packageId && !/\.gguf(?:_file)?$/i.test(file)) throw Error('本机试用只接收 GGUF 模型。');
      info = group?.info || metadata(file);
      if (!group && require('./qwen-reap.cjs').requiresBundle(info)) throw require('./qwen-reap.cjs').incomplete();
      if (!group && info.requiresPleTable && !info.hasPleTable)
        throw Error('这份主模型需要配套的 PLE 词嵌入查找表。请选择包含主权重和查找表的发布目录。');
      if (!group && info.audioFamily) extra = audioExtras(file, info.audioFamily);
      kind = info.kind;
      if (info.motion && !extra.motion)
        throw Error('运动模块需要配套 SD 1.5 基座，请导入包含两份 GGUF 的目录。');
      if (!kind) {
        if (info.component === 'anima') throw Error('Anima 需要 Qwen3-0.6B-Base 文本编码器及 Qwen Image VAE，请导入三份 GGUF 所在的目录。');
        if (info.component === 'iris') throw Error('Iris-3B 需要 Qwen3-VL-4B 文本编码器，请导入两份 GGUF 所在的目录。');
        if (info.component === 'wan21-t2v' || info.component === 'wan_vae')
          throw Error('Wan 2.1 T2V 1.3B 需要主模型、UMT5-XXL 编码器和 Wan 2.1 VAE，请导入三份 GGUF 所在的目录。');
        if (info.component==='ocr-base') throw Error('DeepSeek OCR 需要匹配的视觉投影器，请导入完整发布目录。');
        if (['projector','speech-base','draft'].includes(info.component))
          throw Error('请导入含配套主模型与投影器、语音编解码器或推测头的目录。');
        if (info.arch==='gptj') throw Error('GPT-J 需要词表和分离的 Q、K、V 投影，请核对主模型文件。');
        if (info.missingVocabulary) throw Error('已识别 '+info.arch+' 架构，但这个 GGUF 缺少词表。请选择完整主模型；分片模型请导入全部分片所在的目录。');
        throw Error('尚未接入该 GGUF 架构。');
      }
      if (!group && /-\d{5}-of-\d{5}\.gguf(?:_file)?$/i.test(file)) throw Error('请导入含完整分片的目录。');
    } else {
      if (stat.size > 32 * 1024 * 1024) throw Error('素材超过 32 MiB。');
      const buf = await fsp.readFile(file);
      if (
        buf.length >= 44 &&
        buf.toString('ascii', 0, 4) === 'RIFF' &&
        buf.toString('ascii', 8, 12) === 'WAVE'
      ) {
        validateWav(buf);
        kind = 'audio';
      } else {
        if (
          buf.length < 33 ||
          buf.subarray(0, 8).toString('hex') !== '89504e470d0a1a0a' ||
          buf.toString('ascii', 12, 16) !== 'IHDR' ||
          buf[24] !== 8 ||
          ![2, 6].includes(buf[25]) ||
          buf[28] !== 0
        )
          throw Error('需要非隔行的 8-bit RGB/RGBA PNG。');
        info = { width: buf.readUInt32BE(16), height: buf.readUInt32BE(20) };
        if (!info.width || !info.height || info.width * info.height > 32000000)
          throw Error('素材尺寸超出范围。');
        kind = 'image';
      }
    }
    const baseSha = await hash(file);
    const hashes = {};
    let total = stat.size;
    for (const [role, member] of Object.entries(extra)) {
      hashes[role] = await hash(member);
      total += (await fsp.stat(member)).size;
    }
    if (info.packageId) await generation.checkHashes(group,baseSha,hashes);
    if (info.reap25) require('./qwen-reap.cjs').verifyLocal(baseSha,hashes);
    const sha = manifest(baseSha, hashes),
      key = id('plan');
    const familyName = ['tts','gen'].includes(info.audioTask) ? info.audioFamily : undefined;
    const name = b.name || (extra.motion ? 'SD 1.5 + AnimateDiff GGUF' :
      familyName || info.pipeline || info.name || path.basename(file));
    let compactImport=false;
    const warnings=[];
    if (process.platform==='win32' && type==='models' && kind==='text' &&
        !Object.keys(extra).length && info.compactTextBytes) {
      const volume=await fsp.statfs(this.dir);
      const free=volume.bavail*volume.bsize, margin=64*1024**2;
      if (free<total+margin) {
        if (free<info.compactTextBytes+margin) throw Error('模型存储目录的磁盘空间不足以保存低内存 GGUF。');
        compactImport=true;
        warnings.push({code:'COMPACT_CPU_IMPORT',message:'原精度副本超出可用磁盘空间。确认导入后将生成约 '+
          (info.compactTextBytes/1024**3).toFixed(2)+' GiB 的混合 '+info.compactTextType.toUpperCase()+' 副本。'});
      }
    }
    this.remember(key, {
      file,
      compactImport,
      sha,
      baseSha,
      extra,
      hashes,
      kind,
      info,
      project: b.project_id,
      name,
      type,
    });
    return {
      id: key,
      plan_id: key,
      can_import: true,
      manifest_digest: sha,
      name,
      format: type === 'models' ? modelExtension(file).slice(1).toUpperCase() : kind === 'audio' ? 'WAV' : 'PNG',
      file_count: 1 + Object.keys(extra).length,
      total_bytes: total,
      blocking: [],
      warnings,
      trust_class: 'restricted_weights',
      loader: 'ailab.gguf',
      execution_boundary: boundary,
    };
  }
  async confirmImport(type, b) {
    const p = this.plans.get(b.plan_id);
    if (!p || p.type !== type || p.sha !== b.manifest_digest) throw Error('请重新检查所选文件。');
    if (p.result) return p.result;
    if (p.copying) return p.copying;
    const save = async () => {
      const key = id(type === 'models' ? 'local' : 'material'),
        dir = path.join(this.dir, key);
      await fsp.mkdir(dir);
      if (p.src) {
        try {
          await safetensors.copyFiles(p.src,dir);
          return this.save({id:key,project_id:p.project,name:p.name,modality:'text',kind:'text',format:'safetensors',
            gguf_has_experts:p.src.hasExpertWeights,
            status:'ready',execution_available:false,path:dir,source_files:p.src.files,version_id:p.sha,manifest_digest:p.sha,
            total_bytes:p.src.files.reduce((n,f) => n+f.size,0)});
        } catch(e) { await fsp.rm(dir,{recursive:true,force:true}); throw e; }
      }
      const file = path.join(
        dir,
        type === 'models' ? 'model'+(/-00001-of-\d{5}(?=\.gguf(?:_file)?$)/i.exec(p.file)?.[0] || '')+modelExtension(p.file) : p.kind === 'audio' ? 'source.wav' : 'source.png',
      );
      try {
        const members = [[p.file, file, p.baseSha]];
        for (const [role, member] of Object.entries(p.extra))
          members.push([member, role.startsWith('shard_') ? file.replace('-00001-of-', '-'+role.slice(6)+'-of-') : componentPath(dir, role), p.hashes[role]]);
        let bytes = 0, storedDigest=p.sha;
        for (const [source, dest, expected] of members) {
          await fsp.mkdir(path.dirname(dest), { recursive: true });
          if (p.compactImport) {
            await prepareCompactText(source,dest,undefined,expected);
            storedDigest=await hash(dest);
          } else {
            await fsp.copyFile(source, dest);
            if ((await hash(dest)) !== expected) throw Error('复制期间文件已变化。');
          }
          bytes += (await fsp.stat(dest)).size;
        }
        return this.save({
          id: key,
          project_id: p.project,
          name: p.name,
          kind: p.kind,
          modality: p.kind,
          format: type === 'models' ? path.extname(file).slice(1).toLowerCase() : p.kind === 'audio' ? 'wav' : 'png',
          status: 'ready',
          execution_available: type === 'models',
          supports_thinking: p.info.thinking || false,
          speculative_unavailable: p.info.kind === 'text' ? availability(p.info, p.extra) : undefined,
          default_engine: 'ailab-gguf',
          path: file,
          version_id: storedDigest,
          manifest_digest: storedDigest,
          ...(p.compactImport ? {source_manifest_digest:p.sha,weight_conversion:'mixed_'+p.info.compactTextType} : {}),
          total_bytes: bytes,
          component_digests: Object.keys(p.hashes).length ? p.hashes : undefined,
          motion_digest: p.hashes.motion,
          generation_package: p.info.packageId,
          pipeline: p.info.pipeline,
          supports_media: !!p.info.multimodal,
          media_type:
            type === 'models' ? 'application/octet-stream' : p.kind === 'audio' ? 'audio/wav' : 'image/png',
          width: p.info.width,
          height: p.info.height,
        });
      } catch (error) {
        await fsp.rm(dir, { recursive: true, force: true });
        throw error;
      }
    };
    p.copying = save();
    try {
      return (p.result = await p.copying);
    } finally {
      p.copying = null;
    }
  }
  exclusive(action) {
    const result=this.engineWork.then(action);
    this.engineWork=result.catch(()=>{});
    return result;
  }
  async unload() {
    const selected=this.selected;
    this.selected=null;
    await selected?.host.close();
  }
  selectionFor(task) {
    const s=this.selected;
    return s && s.task===task.id && s.project===task.project_id && s.model===task.draft.model_id &&
      s.requested===task.draft.runtime.device_id &&
      sameDecoder(s.config,task.draft.runtime) ? s : null;
  }
  async verifyWeights(ref,signal) {
    const before=await weightStamp(ref);
    signal?.throwIfAborted();
    if (this.verifiedWeights.get(ref.model.id)===before) return before;
    await ref.verify(signal);
    if (await weightStamp(ref)!==before) throw Error('校验期间模型文件已变化。');
    if (this.verifiedWeights.size>=128) this.verifiedWeights.delete(this.verifiedWeights.keys().next().value);
    this.verifiedWeights.set(ref.model.id,before);
    return before;
  }
  selectText(b, release=false) {
    projectKey(b.project_id);
    if (!/^task-[\w-]+$/.test(b.task_id) || !/^[\da-f-]{36}$/i.test(b.owner)) throw Error('无效的试用任务。');
    if (release && this.selectionOwner!==b.owner) return Promise.resolve();
    this.selectionOwner=release ? null : b.owner;
    this.selectionRequest=release ? null : b;
    this.selectionLoad?.abort();
    const controller=new AbortController(), signal=controller.signal;
    this.selectionLoad=controller;
    const pending=this.exclusive(async()=>{
      signal.throwIfAborted();
      await this.unload();
      if (release || this.closing) return;
      const ref=bindCustomDraft(this.resolve(b.model_id,b.project_id),b.runtime);
      if (ref.info.kind!=='text') throw Error('请选择语言基座模型。');
      const before=await this.verifyWeights(ref,signal);
      const runtime={engine:'ailab-gguf',seed:0,max_tokens:1,temperature:0,top_p:1};
      for (const field of ['device_id','cpu_threads','context_limit','kv_precision','prefill_step_size','speculative_mode','speculative_draft_path','prefix_cache'])
        if (b.runtime?.[field]!==undefined) runtime[field]=b.runtime[field];
      const requested=runtime.device_id;
      const task={id:b.task_id,project_id:b.project_id,kind:'text',operation:'generate',draft_revision:0,
        draft:{kind:'text',operation:'generate',model_id:b.model_id,runtime,input:{prompt:''}}};
      const host=new ResidentText();
      const load=async()=>{
        const config=await this.check(task,true);
        signal.throwIfAborted();
        await render({...task.draft,runtime:config},ref.file,undefined,await host.directory(),signal,()=>{},ref.extra,[],host,true);
        return config;
      };
      try {
        let config;
        try { config=await load(); }
        catch(error) {
          signal.throwIfAborted();
          if (requested==='cpu' || !/out of (?:device |GPU |video )?memory|ERROR_OUT_OF_DEVICE_MEMORY|cudaMalloc|unable to allocate|failed to allocate|not enough (?:free )?(?:VRAM|memory)/i.test(error.message)) throw error;
          await host.stop();
          runtime.device_id='cpu';
          config=await load();
        }
        signal.throwIfAborted();
        if (await weightStamp(ref)!==before) throw Error('加载期间模型文件已变化。');
        this.selected={model:b.model_id,project:b.project_id,task:b.task_id,requested,host,stamp:before,config};
        return {device_id:config.device_id,device_name:config.device_name,fallback:requested!==config.device_id,
          speculative_effective:config.speculative_effective, speculative_fallback:config.speculative_fallback};
      } catch(error) { await host.close(); throw error; }
    });
    this.selectionPending=pending;
    return pending;
  }
  async check(task, loading=false) {
    if (!loading && conversions.isConversion(task.operation)) return conversions.preflight(this,task,id('preflight'));
    const key = id('preflight'),
      draft = task.draft,
      blocking = [];
    let effective = {},
      ref,
      material;
    try {
      const intent=this.selectionRequest;
      if (!loading && intent?.task_id===task.id && intent.project_id===task.project_id &&
          intent.model_id===draft.model_id && intent.runtime.device_id===draft.runtime.device_id &&
          sameDecoder(intent.runtime,draft.runtime))
        await this.selectionPending;
      projectKey(task.project_id);
      if (task.operation !== 'generate' || draft.operation !== 'generate' || draft.kind !== task.kind)
        throw Error('此次接入的是四类模型的运行 / 试用。');
      ref = bindCustomDraft(this.resolve(draft.model_id, task.project_id), draft.runtime);
      if (ref.info.kind !== task.kind) throw Error('所选 GGUF 架构与当前试用类别不匹配。');
      effective = parameters(draft, ref.info,loading);
      const hibiki = ref.info.pipeline === 'llama-hibiki';
      const engine = ref.info.pipeline==='llama-vocoder' ? bins.text : (hibiki || ref.info.pipeline==='llama-tts') ? bins.llamaService : bins[task.kind];
      if (this.ensureRuntime) {
        const group = taskRuntimes[taskRuntimes.languageAudioPipelines.includes(ref.info.pipeline) ? 'text' : task.kind];
        await this.ensureRuntime(effective.device_id?.startsWith('CUDA') ? group.cuda : group.standard);
      }
      const input = materialPrompt(draft.input);
      const audioInput = hibiki || ['asr', 'vad'].includes(ref.info.audioTask);
      if (!loading && ref.info.pipeline==='llama-ocr' && !input.reference)
        throw Error('DeepSeek OCR 需要包含文字的 PNG 图片，请拖入图片或在首行填写 @素材 加素材编号。');
      const upscale = ['esrgan-x4', 'mosr-x4'].includes(ref.info.pipeline);
      if (upscale || ['iris','anima','wan21-t2v','diffusion-image','diffusion-video'].includes(ref.info.pipeline)) await fsp.access(diffusionEngine(bins.image, undefined, effective.device_id));
      if (task.kind === 'video' || ref.info.audioTask || hibiki) await fsp.access(bins.ffmpeg);
      const recipe = generation.recipe(ref.info.packageId || ref.info.nativeRecipe,!!ref.info.nativeRecipe);
      if (recipe?.compactAudio && (await fsp.stat(ref.file)).size===recipe.files[0].size) {
        await fsp.access(bins.text);
        effective.audio_weight_conversion='q8_0_to_mixed_q4_k';
      }
      const usesAudioCli = task.kind === 'audio' && !taskRuntimes.languageAudioPipelines.includes(ref.info.pipeline);
      const audioExe = usesAudioCli && audioEngine(bins.audio, recipe, effective.device_id);
      const diffusionExe = ['image','video'].includes(task.kind) && diffusionEngine(bins.image, recipe, effective.device_id);
      if (audioExe) await fsp.access(audioExe);
      if (diffusionExe) await fsp.access(diffusionExe);
      if (recipe?.imageReference) await fsp.access(bins.ffmpeg);
      const audioRef = recipe?.voiceRef;
      const imageRef = recipe?.imageReference;
      if (recipe && input.reference && !audioRef && !imageRef)
        throw Error('此模型配方使用纯文字输入，请清除素材引用。');
      if (imageRef && (!input.reference || !input.prompt.trim()))
        throw Error('此模型需要参考图片和画面描述。请在输入首行填写 @素材 和当前项目中的图片素材编号，下一行填写画面描述。');
      if (recipe?.requiresReference && !input.reference)
        throw Error('此模型需要参考 WAV，请在输入首行填写 @素材 和当前项目中的素材编号。');
      const attached = (task.kind === 'text' || audioInput || audioRef || imageRef || ['llama-tts','h3-video'].includes(ref.info.pipeline)) && input.reference;
      if (upscale || audioInput || attached || (task.kind === 'video' && !['h3-video','wan21-t2v','diffusion-video'].includes(ref.info.pipeline))) {
        const target = attached || draft.input.material_id;
        const matches = this.list('material', task.project_id).filter(
          (m) => m.id === target || m.name === target,
        );
        if (matches.length !== 1) throw Error('请选择当前项目中的唯一素材，或在首行填写 @素材 加素材编号。');
        material = matches[0];
        if (task.kind === 'text' && !ref.extra?.projector)
          throw Error('读取素材需要与此语言模型匹配的视觉投影 GGUF。');
        const acceptsMaterial = (audioInput || audioRef || ref.info.pipeline==='llama-tts') ? material.kind==='audio' :
          task.kind==='text' ? (material.kind==='audio' ? ref.info.acceptsAudio : ref.info.acceptsImage) : material.kind==='image';
        if (!acceptsMaterial)
          throw Error('当前模型不支持这种素材。');
        if (task.kind === 'text' && !input.prompt.trim()) throw Error('请在素材引用之后输入问题。');
      }
      const inventory = await devices(effective.device_id !== 'cpu');
      const selected=loading ? null : this.selectionFor(task);
      const mode=inputModel(ref.info,input.prompt);
      checkStructuredModel(mode, material, effective, ref.extra);
      if (effective.system_prompt && ['llama-embedding', 'llama-rerank', 'llama-decision', 'llama-vocoder'].includes(mode.pipeline))
        throw Error('当前任务不支持系统提示词。请清空系统提示词后运行。');
      const resolvePlan = () => task.kind === 'text' ? planFor(effective.speculative_mode, mode, ref.extra, material, effective.device_id) : undefined;
      let plan = resolvePlan();
      let device = inventory.find((d) => d.id === effective.device_id);
      if (!device) throw Error('所选设备当前不可用。');
      if (task.kind==='text' && device.id!=='cpu' && (selected ? selected.config.device_id==='cpu' : !await fitsDevice(ref,device,effective,plan))) {
        effective=parameters({...draft,runtime:{...draft.runtime,device_id:'cpu'}},ref.info,loading);
        effective.requested_device_id=device.id;
        plan = resolvePlan();
        device=inventory.find(d=>d.id==='cpu');
        if (!device) throw Error('显存不足，本机 CPU 推理环境不可用。');
      }
      if (!audioExe && !diffusionExe) {
        if (device.cuda_compute_capability) effective.cuda_compute_capability = device.cuda_compute_capability;
        await fsp.access(textExecutable(engine, effective));
      } else if (diffusionExe) await fsp.access(deviceExecutable(engine, effective.device_id));
      if (device.id !== 'cpu') {
        if (device.id.startsWith('CUDA') && !audioExe && !diffusionExe && !device.cuda_engines.includes('text'))
          throw Error('llama.cpp 的 CUDA 环境未识别所选显卡。请刷新环境后重新检查。');
        if (audioExe) effective.audio_device_index = await audioDeviceIndex(invoke, audioExe, device);
        if (diffusionExe) await checkDiffusionDevice(invoke, diffusionExe, device);
      }
      if (ref.info.pipeline?.startsWith('h3-') && device.id !== 'cpu' && device.free_bytes > 0) {
        const freeGiB = device.free_bytes / 1024 ** 3;
        // WDDM's reported budget includes memory the desktop can reclaim during a run.
        // Keep the decoder and the prompt encoder on the CPU on smaller GPUs.
        const lowMemory = freeGiB < 8;
        if (freeGiB < 6) {
          throw Error('MiniMax-H3 的 GPU 配方需要至少 6 GiB 可用显存。请释放显存或选择 CPU 后重新检查。');
        }
        effective.vram_budget_gib = Math.max(0.25, Math.floor(freeGiB * (lowMemory ? 0.5 : 0.85) * 100) / 100);
        if (lowMemory) effective.diffusion_placement = 'diffusion=' + device.id.toLowerCase() + ',te=cpu,vae=cpu';
      }
      if (plan) {
        effective.speculative_effective = plan.id;
        if (ref.customDraftFiles) effective.speculative_weights_stamp = await weightStamp(ref);
        if (selected?.config.speculative_fallback && !material && effective.speculative_mode === 'auto') {
          effective.speculative_effective = selected.config.speculative_effective;
          effective.speculative_fallback = selected.config.speculative_fallback;
        }
      }
      delete effective.language_weight_conversion;
      delete effective.cpu_no_repack;
      delete effective.cpu_working_set_mib;
      delete effective.cpu_working_set_floor_mib;
      if (effective.device_id==='cpu' && mode.cpuNoRepack) effective.cpu_no_repack=true;
      if (selected?.host.process && effective.device_id==='cpu' && !material && selected.config.context_limit===effective.context_limit &&
          selected.config.kv_precision===effective.kv_precision) {
        for (const key of ['language_weight_conversion','cpu_no_repack','cpu_working_set_mib','cpu_working_set_floor_mib'])
          if (selected.config[key]!==undefined) effective[key]=selected.config[key];
      } else if (task.kind==='text' && effective.device_id==='cpu' && (mode.compactTextBytes || mode.mappedCpuWindowBytes)) {
        const GiB=1024**3;
        const available=require('node:os').freemem();
        const drafts = plan?.draft && effective.speculative_effective === plan.id ? (ref.customDraftFiles || [plan.draft]) : [];
        const companionSizes = await Promise.all(drafts.map(async file => (await fsp.stat(file)).size));
        const companions=(material && ref.extra.projector ? (await fsp.stat(ref.extra.projector)).size : 0) +
          companionSizes.reduce((sum, size) => sum + size, 0);
        const ctx=effective.context_limit ?? 4096;
        // The pinned, single-sequence CPU graph accounts for KV, recurrent state,
        // logits and compute arenas. Leave 1.25 GiB for backend/host allocations.
        const shortGraph=process.platform==='win32' && process.arch==='x64' && mode.shortContextGraphMiB && !companions &&
          ['auto','f16'].includes(effective.kv_precision ?? 'auto');
        if (shortGraph && ctx<=128) effective.cpu_no_repack=true;
        const shortBudget=bytes=>bytes+mode.shortContextGraphMiB*1024**2+3.25*GiB;
        const budget=bytes=>shortGraph && ctx<=128 ? shortBudget(bytes) :
          bytes+Math.max(GiB,Math.ceil(bytes*0.13))+ctx*1024**2+2.5*GiB;
        if (budget(mode.size+companions)>available) {
          const executionBytes=mode.compactTextBytes || mode.size;
          const required=budget(executionBytes+companions);
          const processLimit=Math.floor((Math.min(available,required)-2*GiB)/1024**2);
          const floor=bytes=>shortGraph && ctx<=128 && bytes
            ? Math.ceil((bytes+1.25*GiB)/1024**2)+mode.shortContextGraphMiB : Infinity;
          const originalFloor=floor(mode.mappedCpuWindowBytes);
          const preparedFloor=floor(mode.preparedCpuWindowBytes);
          const mapOriginal=originalFloor<=processLimit;
          if (mapOriginal || (required>available && preparedFloor<=processLimit)) {
            effective.cpu_working_set_floor_mib=mapOriginal ? originalFloor : preparedFloor;
            effective.cpu_working_set_mib=processLimit;
            effective.cpu_no_repack=true;
            if (!mapOriginal) effective.language_weight_conversion='mixed_'+mode.compactTextType;
          } else if (required>available) {
            const hint=shortGraph && ctx>128 && shortBudget(executionBytes)<=available ?
              '使用 128 词元的上下文总预算可通过本机预检，输入与最大输出需能放入该预算。' : '';
            throw Error('量化后的 GGUF 与当前上下文预计需要 '+(required/GiB).toFixed(2)+
              ' GiB 可用内存，当前可用 '+(available/GiB).toFixed(2)+' GiB。'+hint);
          } else {
            effective.language_weight_conversion='mixed_'+mode.compactTextType;
          }
        }
      }
      if (loading) {
        effective.context_limit=Math.min(effective.context_limit,ref.info.trainedContext || effective.context_limit);
      } else if (useService(mode,ref.extra,material,effective)) {
        await fsp.access(textExecutable(bins.llamaService, effective));
        const structured=structuredInput(input.prompt,mode.pipeline);
        if (structured?.files?.length) {
          if (!ref.extra?.projector) throw Error('决策素材需要配套投影器。');
          const available=this.list('material',task.project_id);
          effective.decision_material_ids=structured.files.map(id=>{
            const matches=available.filter(row=>row.id===id || row.name===id);
            if(matches.length!==1) throw Error('决策模型引用的素材在当前项目中不唯一或不存在。');
            const row=matches[0];
            if(!(row.kind==='image' ? ref.info.acceptsImage : ref.info.acceptsAudio)) throw Error('此投影器不支持引用的决策素材。');
            return row.id;
          });
        }
        effective.architecture=ref.info.arch;
        effective.context_limit=Math.min(effective.context_limit || 4096,ref.info.trainedContext || 4096);
      } else if (task.kind === 'text' || ref.info.pipeline==='llama-vocoder')
        await textWorker(
          {
            action: 'inspect',
            model: ref.file,
            prompt: input.prompt,
            media: material?.path,
            projector: ref.extra?.projector,
            ple_table: ref.extra?.ple_table,
            runtime: effective,
          },
          undefined,
          (e) => {
            if (e.type === 'config') Object.assign(effective, e);
          },
        );
      Object.assign(effective, {
        inference_engine: audioExe ? 'audio.cpp' : diffusionExe ? 'stable-diffusion.cpp' : 'llama.cpp',
        device_name: inventory.find((d) => d.id === effective.device_id)?.name || effective.device_id,
        model_version_id: ref.model.version_id,
        model_manifest_digest: ref.model.manifest_digest,
      });
    } catch (e) {
      if (loading) throw e;
      blocking.push({ message: e.message, code: 'GGUF_PREFLIGHT' });
    }
    if (loading) return effective;
    this.remember(key, {
      task: structuredClone(task),
      fingerprint: digest(task.draft),
      revision: task.draft_revision,
      can: !blocking.length,
      effective,
      material: material?.id,
    });
    return {
      id: key,
      preflight_id: key,
      can_submit: !blocking.length,
      draft_revision: task.draft_revision,
      blocking,
      warnings: [],
      effective_config: effective,
    };
  }
  submit(task, b, key) {
    const p = this.plans.get(b.preflight_id);
    if (
      !p?.can ||
      p.task.id !== task.id ||
      p.task.project_id !== task.project_id ||
      p.revision !== b.expected_revision ||
      p.revision !== task.draft_revision ||
      p.fingerprint !== digest(task.draft)
    )
      throw Error('草稿已变化，请重新检查配置。');
    if (p.attempt) return this.view(this.rows.get(p.attempt));
    const submitted = performance.now();
    const a = {
      id: id('attempt'),
      task_id: task.id,
      project_id: task.project_id,
      state: 'queued',
      state_version: 1,
      allowed_actions: ['cancel'],
      created_at: now(),
      snapshot: structuredClone(task.draft),
      performance: {},
      effective_config: p.effective,
      output_text: '',
      artifacts: [],
      events: [],
      idempotency_key: key,
      material_id: p.material,
      material_identity: p.material ? {
        material_version_id: this.rows.get(p.material)?.version_id,
        input_image_manifest_digest: this.rows.get(p.material)?.manifest_digest,
      } : undefined,
      last_event_sequence: 0,
    };
    this.save(a);
    p.attempt = a.id;
    this.queue.push(a);
    this.queuedSince.set(a.id, submitted);
    this.pump();
    return this.view(a);
  }
  view(a) {
    const { events, ...data } = a;
    return data;
  }
  event(a, type, payload) {
    const seq = ++a.last_event_sequence;
    a.events.push({ type, payload, sequence: seq, created_at: now() });
  }
  pump() {
    if (this.current || this.closing || !this.queue.length) return;
    const a = this.queue.shift(),
      controller = new AbortController();
    this.current = { a, controller };
    this.current.done = this.exclusive(()=>this.execute(a, controller.signal)).finally(() => {
      this.current = null;
      this.pump();
    });
  }
  async execute(a, signal) {
    const started = performance.now();
    a.started_at = now();
    const timing = a.performance;
    timing.queue_ms = started - this.queuedSince.get(a.id);
    this.queuedSince.delete(a.id);
    let phaseStarted = started, phase = 'verify_ms';
    const finishPhase = () => {
      const end = performance.now();
      timing[phase] = end - phaseStarted;
      phaseStarted = end;
    };
    let restore;
    try {
      signal.throwIfAborted();
      a.state = 'running';
      a.phase = 'loading';
      a.state_version++;
      this.save(a);
      if (conversions.isConversion(a.snapshot.operation)) {
        if (this.selected) { restore = this.selectionRequest; await this.unload(); }
        finishPhase();
        phase = 'render_ms';
        await conversions.execute(this,a,signal);
        return;
      }
      const ref = bindCustomDraft(this.resolve(a.snapshot.model_id, a.project_id), a.snapshot.runtime);
      if (ref.model.manifest_digest!==a.effective_config.model_manifest_digest || ref.model.version_id!==a.effective_config.model_version_id)
        throw Error('模型版本已变化，请重新检查配置。');
      let selected=this.selectionFor({id:a.task_id,project_id:a.project_id,draft:a.snapshot});
      const stamp = selected || ref.customDraftFiles ? await weightStamp(ref) : undefined;
      if (ref.customDraftFiles) {
        if (stamp !== a.effective_config.speculative_weights_stamp)
          throw Error('自定义草稿或基座权重在检查后已变化，请重新检查。');
        if (selected && selected.stamp !== stamp) selected = null;
      }
      // Prefix KV belongs to the verified weight revision, even if a path is reused.
      if (selected && a.effective_config.prefix_cache && stamp !== selected.stamp) selected = null;
      if (!selected || selected.config.device_id!==a.effective_config.device_id || !selected.host.process) {
        if (this.selected && this.selectionRequest) restore=this.selectionRequest;
        await this.unload();
        selected=null;
        if (a.snapshot.kind==='text') {
          const verifiedStamp = await this.verifyWeights(ref,signal);
          // Queued trials may start without a UI preload (or after cancellation).
          // Adopt one task-scoped host so subsequent attempts can use that KV.
          if (a.effective_config.prefix_cache) {
            selected = {model:a.snapshot.model_id, project:a.project_id, task:a.task_id,
              requested:a.snapshot.runtime.device_id, config:a.effective_config, host:new ResidentText(), stamp:verifiedStamp};
            this.selected = selected;
            if (restore?.task_id === a.task_id && restore.project_id === a.project_id &&
                restore.model_id === selected.model && restore.runtime.device_id === selected.requested &&
                sameDecoder(restore.runtime, a.snapshot.runtime)) restore = undefined;
          }
        } else await ref.verify(signal);
      } else if (stamp !== selected.stamp) {
        try { selected.stamp=await this.verifyWeights(ref,signal); }
        catch(error) { await this.unload(); throw error; }
      }
      signal.throwIfAborted();
      const dir = path.join(this.dir, a.id);
      await fsp.mkdir(dir, { recursive: true });
      const material = this.rows.get(a.material_id);
      if (material && (await hash(material.path)) !== material.manifest_digest)
        throw Error('输入素材摘要已变化。');
      const decisionMedia=[];
      for(const id of a.effective_config.decision_material_ids || []) {
        const row=this.rows.get(id);
        if(!row || row.project_id!==a.project_id || await hash(row.path)!==row.manifest_digest) throw Error('决策输入素材已变化。');
        decisionMedia.push(row);
      }
      finishPhase();
      phase = 'render_ms';
      const artifact = await render(
        { ...a.snapshot, runtime: a.effective_config },
        ref.file,
        material?.path,
        dir,
        signal,
        (type, e) => {
          if (type === 'execution_parameters') {
            Object.assign(a.effective_config, e);
            this.save(a);
            return;
          }
          if (['timing','prefill','metrics','config','step'].includes(type)) {
            for (const key of ['model_load_ms','service_start_ms','prefill_ms','decode_ms','prompt_tokens','prefill_tokens','cached_prompt_tokens',
              'completion_tokens','decode_tokens','decode_tokens_per_second','draft_tokens','accepted_draft_tokens','draft_verification_rounds',
              'conditioning_ms','sampling_ms','sampling_steps','vae_encode_ms','vae_decode_ms',
              'audio_decode_ms','audio_session_ms','media_encode_ms','media_input_ms','model_process_ms','weight_prepare_ms','output_frames']) {
              if (Number.isFinite(e[key]) && e[key] >= 0) timing[key] = e[key];
            }
          }
          if (type === 'first_token' && timing.first_token_ms === undefined) timing.first_token_ms = performance.now() - started;
          if (type === 'token') a.output_text += e.text;
          else if (type === 'reasoning') a.reasoning_text = (a.reasoning_text || '') + e.text;
          else if (type === 'stage' && e.name === 'unet') a.phase = 'generating';
          else if (type === 'step') {
            a.phase = 'generating';
            a.effective_config.completed_steps = e.completed;
          } else if (type === 'prefill') {
            a.phase = 'generating';
            Object.assign(a.effective_config, {
              prefill_chunks: e.chunks,
              actual_kv_precision: e.kv_precision,
              ...(a.effective_config.device_id === 'cpu' && e.threads ? { actual_cpu_threads: e.threads } : {}),
              micro_batch: e.ubatch,
            });
          } else if (type === 'metrics') a.result = e;
          this.event(a, type, e);
        },
        ref.extra,
        decisionMedia,
        selected?.host,
      );
      finishPhase();
      phase = 'collect_ms';
      signal.throwIfAborted();
      const file = path.join(dir, artifact.name),
        size = (await fsp.stat(file)).size;
      if (artifact.media_type !== 'text/plain' && (!size || size > 64 * 1024 * 1024))
        throw Error('媒体产物大小超出预览范围。');
      if (artifact.text !== undefined) a.output_text = artifact.text;
      if (artifact.media_type === 'audio/wav' || (ref.info.kind === 'audio' && material?.kind === 'audio')) {
        const output = artifact.media_type === 'audio/wav';
        const seconds = await waveSeconds(output ? file : material.path).catch(() => undefined);
        if (seconds > 0) timing[output ? 'audio_seconds' : 'input_audio_seconds'] = seconds;
      }
      const sha256 = await hash(file);
      signal.throwIfAborted();
      a.artifacts = [{ ...artifact, id: id('artifact'), sha256, size, path: file }];
      a.state = 'succeeded';
      a.compute_outcome = 'succeeded';
      a.collection_state = 'succeeded';
    } catch (e) {
      a.state = signal.aborted ? 'cancelled' : 'failed';
      if (!signal.aborted) a.error = { message: e.message };
    } finally {
      finishPhase();
      timing.run_ms = performance.now() - started;
      timing.total_ms = timing.queue_ms + timing.run_ms;
      a.phase = undefined;
      a.state_version++;
      a.allowed_actions = [];
      a.completed_at = now();
      this.event(a, 'terminal', { state: a.state, message: a.error?.message || a.state });
      this.save(a);
      if (restore && this.selectionRequest===restore && !this.closing)
        this.selectText(restore).catch(()=>{});
    }
  }
  cancel(a) {
    if (active.has(a.state)) {
      if (this.current?.a === a) {
        a.state = 'cancelling';
        this.current.controller.abort();
      } else {
        this.queue = this.queue.filter((x) => x !== a);
        a.state = 'cancelled';
        a.completed_at = now();
        a.performance.queue_ms = performance.now() - this.queuedSince.get(a.id);
        a.performance.total_ms = a.performance.queue_ms;
        this.queuedSince.delete(a.id);
        a.allowed_actions = [];
      }
      a.state_version++;
      this.save(a);
    }
    return this.view(a);
  }
  async close() {
    this.closing = true;
    this.selectionLoad?.abort();
    for (const a of [...this.queue]) this.cancel(a);
    if (this.current) {
      this.current.controller.abort();
      await this.current.done;
    }
    await this.exclusive(()=>this.unload());
  }
  async request({ method, path: route, body: b = {}, task, idempotencyKey }) {
    const url = new URL(route, 'https://local.invalid'),
      s = url.pathname,
      p = url.searchParams.get('project_id');
    const refresh = url.searchParams.get('refresh') === 'true';
    if (method === 'POST' && ['/conversions','/format-conversions'].includes(s))
      return conversions.task(s === '/conversions' ? 'quantize' : 'convert',b,idempotencyKey);
    const converted = /^\/attempts\/(attempt-[a-f0-9]{32})\/converted-models$/.exec(s);
    if (method === 'POST' && converted) {
      const a = this.rows.get(converted[1]);
      if (!a || (p && p !== a.project_id)) throw Error('当前项目缺少该转换记录。');
      if (!this.registeringConversions.has(a.id)) this.registeringConversions.set(a.id,
        conversions.register(this,a).finally(() => this.registeringConversions.delete(a.id)));
      return this.registeringConversions.get(a.id);
    }
    if (s === '/exports/prepare' && method === 'POST') return this.exports.prepare(b);
    if (s === '/exports' && method === 'POST') return this.exports.submit(b);
    if (s === '/exports' && method === 'GET') return page(await Promise.all(this.list('export',p).map(row => this.exports.read(row))));
    if (method === 'GET' && /^\/exports\/export-[a-f0-9]{32}$/.test(s)) {
      const row = this.rows.get(s.split('/')[2]);
      if (!row || (p && row.project_id !== p)) throw Error('当前项目缺少该导出记录。');
      return this.exports.read(row);
    }
    if (s === '/models/speculative-strategies' && method === 'GET') return catalog;
    if (s==='/models/resident' && (method==='POST' || method==='DELETE')) return this.selectText(b,method==='DELETE');
    if (s === '/devices' && method === 'GET') return page(await devices(refresh));
    if (s === '/environment' && method === 'GET') return this.environment.get(refresh);
    if (s === '/capabilities' && method === 'GET') return page((await this.environment.get(refresh)).capabilities);
    const imported = /^\/(models|materials)\/(import-plans|imports)$/.exec(s);
    if (imported && method === 'POST')
      return imported[2] === 'imports'
        ? this.confirmImport(imported[1], b)
        : this.inspectImport(imported[1], b);
    if (s === '/models')
      return page([
        ...this.downloads
          .records(p)
          .filter((j) => j.registeredAt)
          .map((j) => this.describe(j)),
        ...this.list('local', p).map(localView).map(row => ({ ...row, workflow_eligible: workflowEligible(row) })),
      ]);
    if (method === 'DELETE' && /^\/models\/(?:local-[a-f0-9]{32}|hf-[a-f0-9]{24})$/.test(s)) {
      projectKey(p);
      const modelId = s.split('/')[2];
      if (this.list('attempt', p).some(a => active.has(a.state) && a.snapshot?.model_id === modelId))
        throw Error('模型正在运行或排队，请先停止相关任务。');
      if (this.selected?.project === p && this.selected.model === modelId) await this.unload();
      const local = this.rows.get(modelId);
      if (local) {
        if (local.project_id !== p) throw Error('当前项目缺少该模型。');
        const directory = path.join(this.dir, modelId);
        if (fs.existsSync(directory)) {
          const stat = fs.lstatSync(directory);
          if (stat.isSymbolicLink() || !stat.isDirectory() ||
              path.dirname(fs.realpathSync(directory)).toLowerCase() !== fs.realpathSync(this.dir).toLowerCase())
            throw Error('模型目录已变化，无法删除。');
          fs.rmSync(directory, { recursive: true });
        }
        fs.rmSync(path.join(this.dir, modelId + '.json'), { force: true });
        this.rows.delete(modelId);
      } else {
        const job = this.downloads.records(p).find(item => item.modelId === modelId && item.registeredAt);
        if (!job) throw Error('当前项目缺少该模型。');
        this.downloads.remove(job.id);
      }
      return {deleted:true};
    }
    if (method === 'DELETE' && /^\/tasks\/task-[\w-]+\/record$/.test(s)) {
      projectKey(p);
      const taskId = s.split('/')[2];
      if (/^task-export-[a-f0-9]{32}$/.test(taskId)) {
        const exportId = taskId.slice(5);
        if (this.rows.get(exportId)?.project_id !== p) throw Error('当前项目缺少该导出记录。');
        fs.rmSync(path.join(this.dir, exportId + '.json'), {force:true});
        this.rows.delete(exportId);
        return {deleted:true};
      }
      if (this.list('attempt', p).some(a => a.task_id === taskId && active.has(a.state)))
        throw Error('任务仍在运行或排队，请先停止。');
      if (this.selected?.project === p && this.selected.task === taskId) await this.unload();
      for (const [key, plan] of this.plans) if (plan.task?.id === taskId && plan.task.project_id === p) this.plans.delete(key);
      return {deleted:true};
    }
    if (s === '/materials' && method === 'GET') return page(this.list('material', p));
    if (method === 'DELETE' && /^\/materials\/material-[a-f0-9]{32}$/.test(s))
      return library.deleteMaterial(this,s.split('/')[2],p);
    if (s.startsWith('/models/') || s.startsWith('/materials/')) {
      const mid = s.split('/')[2];
      const row = this.rows.get(mid);
      if (
        row?.id.startsWith(s.startsWith('/models/') ? 'local-' : 'material-') &&
        (!p || p === row.project_id)
      )
        return row.id.startsWith('local-') ? localView(row) : row;
      const j = this.downloads.records(p).find((j) => j.registeredAt && j.modelId === mid);
      if (j && s.startsWith('/models/')) return this.describe(j);
      throw Error('当前项目缺少该资源。');
    }
    if (s === '/attempts')
      return page(
        this.list('attempt', p)
          .filter((a) => !url.searchParams.get('task_id') || url.searchParams.get('task_id') === a.task_id)
          .map((a) => this.view(a)),
      );
    const tr = /^\/tasks\/(task-[\w-]+)\/(attempts|preflight)$/.exec(s);
    if (tr) {
      if (method === 'GET' && tr[2] === 'attempts')
        return page(
          this.list('attempt', p)
            .filter((a) => a.task_id === tr[1])
            .map((a) => this.view(a)),
        );
      if (method !== 'POST' || task?.id !== tr[1]) throw Error('任务记录无效。');
      return tr[2] === 'preflight' ? this.check(task) : this.submit(task, b, idempotencyKey);
    }
    const ar = /^\/attempts\/(attempt-[a-f0-9]{32})(?:\/(events|cancel|force-stop))?$/.exec(s);
    if (ar) {
      const a = this.rows.get(ar[1]);
      if (!a || (p && a.project_id !== p)) throw Error('运行记录不存在。');
      if (ar[2] === 'events')
        return page(a.events.filter((e) => e.sequence > Number(url.searchParams.get('after') || 0)));
      if (method === 'POST' && ['cancel', 'force-stop'].includes(ar[2])) return this.cancel(a);
      if (method === 'GET' && !ar[2]) return this.view(a);
    }
    if (s.startsWith('/artifacts/') && method === 'GET') {
      const key = s.split('/')[2];
      const f = this.list('attempt', p)
        .flatMap((a) => a.artifacts || [])
        .find((a) => a.id === key);
      if (
        !f ||
        !['image/png', 'video/mp4', 'audio/wav'].includes(f.media_type) ||
        (await hash(f.path)) !== f.sha256
      )
        throw Error('媒体产物不存在或摘要已变化。');
      return { media_type: f.media_type, base64: (await fsp.readFile(f.path)).toString('base64') };
    }
    if (s === '/works' && method === 'POST') {
      const a = this.rows.get(b.attempt_id),
        f = a?.artifacts?.find((i) => i.id === b.artifact_id);
      if (
        !f ||
        a.state !== 'succeeded' ||
        (p && a.project_id !== p) ||
        (b.project_id && a.project_id !== b.project_id)
      )
        throw Error('所选产物不可保存。');
      await library.verifiedBytes(f);
      if (!this.rows.get(a.id)?.artifacts?.some(item => item.id === f.id)) throw Error('所选产物已删除。');
      const prev = this.list('work', a.project_id).find((w) => w.artifact_id === f.id);
      if (prev) return library.publicWork(prev);
      const w = this.save({
        id: id('work'),
        project_id: a.project_id,
        kind: a.snapshot.kind,
        name: f.name,
        attempt_id: a.id,
        artifact_id: f.id,
        media_type: f.media_type,
        text: f.text,
        artifacts: [f],
        recipe: library.recipeOf(a),
        created_at: now(),
        revision: 1,
      });
      a.saved_work_artifact_ids = [...new Set([...(a.saved_work_artifact_ids || []), f.id])];
      this.save(a);
      return library.publicWork(w);
    }
    if (s === '/works' && method === 'GET') return page(this.list('work', p).map(library.publicWork));
    if (/^\/works\/work-[a-f0-9]{32}(?:\/(?:materials|recipe|favorite|reuse-task|revisions))?$/.test(s)) {
      if (method === 'DELETE' && p) {
        for (const record of this.list('export',p).filter(row => row.state === 'running' && row.object_id === s.split('/')[2]))
          await this.exports.read(record);
      }
      return library.workAction(this,method,url,b,idempotencyKey);
    }
    throw fail('当前 GGUF 执行器未提供该操作。', 'UNSUPPORTED_TRIAL');
  }
}
module.exports = { Trials };
