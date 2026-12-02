'use strict';
const fs = require('node:fs/promises');
const path = require('node:path');
const { source, verifiedBytes, sha, digest, uid } = require('./work-library.cjs');
const { revisionFiles, renderContent } = require('./work-revisions.cjs');
const json = value => Buffer.from(JSON.stringify(value, null, 2) + '\n');
const extensions = { 'text/plain':'txt', 'image/png':'png', 'video/mp4':'mp4', 'audio/wav':'wav' };
function manifest(files) {
  return files.map(([name, bytes]) => ({ path:name, size:bytes.length, sha256:sha(bytes) }));
}
async function filesFor(trials, selection) {
  const { work, file, recipe } = source(trials,selection.object_id,selection.project_id);
  const revision = work.history?.find(r => r.id === selection.work_revision_id);
  if (selection.work_revision_id !== null && !revision) throw Error('所选作品版本不存在。');
  const bytes = await verifiedBytes(file);
  source(trials,work.id,work.project_id);
  if (!extensions[file.media_type]) throw Error('不支持该作品文件格式。');
  const files = [['original.' + extensions[file.media_type], bytes], ['recipe.json', json(recipe)]];
  if (revision) {
    const {request_key, request_digest, ...record} = revision;
    files.push([revisionFiles[revision.content_kind], Buffer.from(renderContent(revision.content))], ['revision.json', json(record)]);
  }
  files.push(['manifest.json', json({ work_id:work.id, attempt_id:work.attempt_id, artifact_id:file.id,
    work_revision_id:selection.work_revision_id, files:manifest(files) })]);
  return files;
}
class WorkExports {
  constructor(trials) { this.trials = trials; this.plans = new Map(); this.pending = new Map(); }
  async prepare(body) {
    if (body.object_type !== 'work' || !body.project_id || !path.isAbsolute(body.target_dir || '')) throw Error('请选择作品和本机保存目录。');
    const dir = await fs.realpath(body.target_dir);
    if (!(await fs.stat(dir)).isDirectory()) throw Error('请选择已有的保存目录。');
    const relative = path.relative(await fs.realpath(this.trials.dir), dir);
    if (!relative || (!relative.startsWith('..' + path.sep) && relative !== '..' && !path.isAbsolute(relative)))
      throw Error('请选择作品库内部存储以外的导出目录。');
    const selection = {project_id:body.project_id, object_id:body.object_id, work_revision_id:body.work_revision_id};
    const files = manifest(await filesFor(this.trials,selection));
    const id = uid('exportplan'), plan = { id, ...selection, target_dir:dir, files };
    plan.plan_digest = digest(plan);
    this.plans.set(id,plan);
    if (this.plans.size > 128) this.plans.delete(this.plans.keys().next().value);
    return {...plan, can_export:true, blocking:[], dependencies:[], file_count:files.length,
      total_bytes:files.reduce((sum,file) => sum + file.size,0)};
  }
  async submit(body) {
    if (!/^exportplan-[a-f0-9]{32}$/.test(body.plan_id || '')) throw Error('导出计划无效。');
    const id = body.plan_id.replace('exportplan-', 'export-'), existing = this.trials.rows.get(id);
    if (existing && existing.plan_digest === body.plan_digest) return this.read(existing);
    const plan = this.plans.get(body.plan_id);
    if (!plan || plan.plan_digest !== body.plan_digest) throw Error('导出计划已过期，请重新检查。');
    if (!this.pending.has(id))
      this.pending.set(id, this.write(id,plan).finally(() => this.pending.delete(id)));
    return this.pending.get(id);
  }
  async read(record) {
    if (this.pending.has(record.id)) return this.pending.get(record.id);
    if (record.state !== 'running') return record;
    const recovery = this.recover(record).finally(() => this.pending.delete(record.id));
    this.pending.set(record.id,recovery);
    return recovery;
  }
  async recover(record) {
    const {journal, ...base} = record;
    const destination = path.join(journal.dir,'AiLab-' + record.id);
    let finalized = false;
    try {
      const names = await fs.readdir(destination);
      if (names.length === journal.files.length) {
        finalized = true;
        for (const file of journal.files) {
          const bytes = await fs.readFile(path.join(destination,file.path));
          if (bytes.length !== file.size || sha(bytes) !== file.sha256) { finalized = false; break; }
        }
      }
    } catch (e) { if (e.code !== 'ENOENT') throw e; }
    if (path.dirname(journal.stage) !== journal.dir || !path.basename(journal.stage).startsWith('.ailab-' + record.id + '-'))
      throw Error('导出暂存目录无效。');
    await fs.rm(journal.stage,{recursive:true,force:true});
    return this.trials.save({...base,state_version:record.state_version+1,...(finalized
      ? {state:'succeeded',verified_path:destination} : {state:'failed',error:{message:'上次导出中断，请重新导出。'}})});
  }
  async write(id, plan) {
    const {work} = source(this.trials,plan.object_id,plan.project_id);
    const record = {id, task_id:'task-' + id, attempt_id:id.replace(/^export-/,'attempt-'), project_id:plan.project_id,
      object_type:'work', object_id:work.id, object_name:work.name, work_revision_id:plan.work_revision_id,
      plan_digest:plan.plan_digest, state_version:1, created_at:new Date().toISOString(), allowed_actions:[]};
    let stage, published = false;
    try {
      const files = await filesFor(this.trials,plan);
      if (digest(manifest(files)) !== digest(plan.files)) throw Error('作品文件清单已变化，请重新检查。');
      const destination = path.join(plan.target_dir, 'AiLab-' + id);
      stage = await fs.mkdtemp(path.join(plan.target_dir, '.ailab-' + id + '-'));
      this.trials.save({...record,state:'running',journal:{stage, dir:plan.target_dir, files:plan.files}});
      for (const [name,bytes] of files) {
        const target = path.join(stage,name);
        await fs.writeFile(target,bytes,{flag:'wx'});
        if (sha(await fs.readFile(target)) !== sha(bytes)) throw Error('导出文件校验失败。');
      }
      source(this.trials,work.id,work.project_id);
      await fs.rename(stage,destination);
      stage = null;
      published = true;
      return this.trials.save({...record,state_version:2,state:'succeeded',verified_path:destination});
    } catch (error) {
      if (published) throw error;
      if (stage) {
        await fs.rm(stage,{recursive:true,force:true});
        stage = null;
      }
      return this.trials.save({...record,state_version:2,state:'failed',error:{message:error.message}});
    }
  }
}
module.exports = {WorkExports};
