'use strict';
const fs = require('node:fs');
const path = require('node:path');
const { createHash, randomUUID } = require('node:crypto');
const revisions = require('./work-revisions.cjs');
const sha = bytes => createHash('sha256').update(bytes).digest('hex');
const digest = value => sha(JSON.stringify(value));
const uid = prefix => prefix + '-' + randomUUID().replaceAll('-', '');
const kinds = { 'text/plain': 'text', 'image/png': 'image', 'audio/wav': 'audio', 'video/mp4': 'video' };

function publicWork(row) {
  const { history, recipe, ...work } = row;
  return { ...work, kind: kinds[row.media_type] || row.kind };
}
function recipeOf(attempt) {
  const draft = attempt.snapshot, effective = attempt.effective_config || {};
  return { ...structuredClone(draft), project_id: attempt.project_id, task_id: attempt.task_id, attempt_id: attempt.id,
    requested_config: draft.runtime, effective_config: effective, model_version_id: effective.model_version_id,
    model_manifest_digest: effective.model_manifest_digest, ...attempt.material_identity };
}
function source(trials, id, project) {
  const work = trials.rows.get(id);
  if (!work || work.deleted || !id.startsWith('work-') || (project && work.project_id !== project)) throw Error('当前项目缺少该作品。');
  const attempt = trials.rows.get(work.attempt_id);
  const file = attempt?.artifacts?.find(item => item.id === work.artifact_id);
  if (!file || attempt.state !== 'succeeded' || attempt.project_id !== work.project_id ||
      work.artifacts?.[0]?.sha256 !== file.sha256) throw Error('作品来源已变化。');
  return { work, attempt, file, recipe: work.recipe || recipeOf(attempt) };
}
async function verifiedBytes(file) {
  const bytes = await fs.promises.readFile(file.path);
  if (bytes.length !== file.size || sha(bytes) !== file.sha256) throw Error('作品文件大小或摘要已变化。');
  return bytes;
}
function storedPath(trials, owner, filename) {
  if (!/^(?:attempt|material)-[a-f0-9]{32}$/.test(owner) || !filename || path.basename(filename) !== filename || ['.', '..'].includes(filename)) throw Error('文件位置无效。');
  const dir = path.resolve(trials.dir, owner);
  if (fs.existsSync(dir) && fs.lstatSync(dir).isSymbolicLink()) throw Error('文件目录已变化。');
  return path.join(dir, filename);
}
function materialCopy(trials, row, bytes) {
  const file = storedPath(trials, row.id, 'source.png');
  fs.mkdirSync(path.dirname(file), {recursive:true});
  if (fs.existsSync(file)) {
    if (fs.lstatSync(file).isSymbolicLink() || sha(fs.readFileSync(file)) !== row.manifest_digest) throw Error('已保存的素材文件不匹配。');
  } else {
    const temp = file + '.' + randomUUID();
    try { fs.writeFileSync(temp, bytes, {flag:'wx'}); fs.renameSync(temp, file); }
    finally { fs.rmSync(temp, {force:true}); }
  }
  return trials.save({...row, path:file});
}
function imageMaterial(trials, work, file, bytes, name) {
  if (file.media_type !== 'image/png' || bytes.length < 24 || bytes.toString('hex',0,8) !== '89504e470d0a1a0a' ||
      bytes.toString('ascii',12,16) !== 'IHDR') throw Error('仅可将 PNG 图片作品用作首帧。');
  const id = file.id.replace(/^artifact-/, 'material-'), existing = trials.rows.get(id);
  if (existing && (existing.project_id !== work.project_id || existing.manifest_digest !== file.sha256)) throw Error('素材来源不符。');
  return materialCopy(trials, existing || { id, project_id:work.project_id, kind:'image', name:name || work.name,
    status:'ready', format:'png', media_type:file.media_type, width:bytes.readUInt32BE(16), height:bytes.readUInt32BE(20),
    version_id:file.sha256, manifest_digest:file.sha256, total_bytes:bytes.length, source_work_id:work.id,
    source_attempt_id:work.attempt_id, created_at:new Date().toISOString() }, bytes);
}
function forget(trials, id) {
  fs.rmSync(path.join(trials.dir, id + '.json'), {force:true});
  fs.rmSync(path.join(trials.dir, id + '.json.tmp'), {force:true});
  trials.rows.delete(id);
}
function deleteMaterial(trials, id, project) {
  const row = trials.rows.get(id);
  if (!row || !project || row.project_id !== project) throw Error('当前项目缺少该素材。');
  if (trials.list('attempt',project).some(a => ['queued','running','cancelling'].includes(a.state) &&
    (a.material_id === id || a.effective_config?.decision_material_ids?.includes(id)))) throw Error('素材正在使用，请等待运行结束。');
  const ownFile = storedPath(trials, id, path.basename(row.path));
  // Older workflow materials point directly to an attempt's output.
  if (path.resolve(row.path) === ownFile) fs.rmSync(path.dirname(ownFile), {recursive:true,force:true});
  forget(trials,id);
  return {deleted:true};
}
function deleteWork(trials, id, project) {
  const work = trials.rows.get(id);
  if (!work || !project || work.project_id !== project) throw Error('当前项目缺少该作品。');
  const attempt = trials.rows.get(work.attempt_id), artifactId = work.artifact_id;
  if (attempt && attempt.project_id !== project) throw Error('作品来源项目不符。');
  const file = attempt?.artifacts?.find(f => f.id === artifactId) || work.artifacts?.find(f => f.id === artifactId);
  if (file) {
    const owned = storedPath(trials, work.attempt_id, path.basename(file.path));
    if (path.resolve(file.path) !== owned) throw Error('作品文件位于来源运行目录之外，无法确认删除范围。');
    for (const material of trials.list('material',project).filter(m => path.resolve(m.path) === owned)) {
      if (trials.list('attempt',project).some(a => ['queued','running','cancelling'].includes(a.state) &&
          (a.material_id === material.id || a.effective_config?.decision_material_ids?.includes(material.id))))
        throw Error('关联的旧版素材正在使用，请等待运行结束。');
      const bytes = fs.readFileSync(owned);
      if (sha(bytes) !== material.manifest_digest) throw Error('关联素材文件已变化。');
      materialCopy(trials, material, bytes);
    }
    if (attempt?.artifacts?.some(f => f.id !== artifactId)) fs.rmSync(owned, {force:true});
    else fs.rmSync(path.dirname(owned), {recursive:true,force:true});
  }
  if (attempt) {
    const remaining = (attempt.artifacts || []).filter(f => f.id !== artifactId);
    trials.save({...attempt, artifacts:remaining, saved_work_artifact_ids:(attempt.saved_work_artifact_ids || []).filter(i => i !== artifactId),
      ...(!remaining.length || file?.media_type === 'text/plain' ? {output_text:'', reasoning_text:'', result:undefined,
        events:remaining.length ? (attempt.events || []).filter(e => !['token','reasoning','result','done','metrics'].includes(e.type)) : []} : {})});
  }
  for (const row of [...trials.rows.values()]) {
    if (row.id.startsWith('work-') && row.project_id === project && row.artifact_id === artifactId) forget(trials,row.id);
  }
  return {deleted:true};
}
async function workAction(trials, method, url, body, key) {
  const [, , id, action] = url.pathname.split('/');
  const project = url.searchParams.get('project_id') || body.project_id;
  if (!action && method === 'DELETE') return deleteWork(trials,id,project);
  const { file, recipe } = source(trials,id,project);
  const bytes = action && action !== 'favorite' ? await verifiedBytes(file) : null;
  const {work, attempt} = source(trials,id,project);
  const lineage = {source_work_id:id, source_attempt_id:attempt.id, source_recipe_digest:digest(recipe)};
  if (!action && method === 'GET') return publicWork(work);
  if (action === 'favorite' && method === 'PATCH' && project && typeof body.favorite === 'boolean')
    return publicWork(trials.save({...work, favorite:body.favorite}));
  if (action === 'recipe' && method === 'GET') return { work:publicWork(work), recipe, ...lineage };
  if (action === 'reuse-task' && method === 'POST' && project && key) {
    const draft = structuredClone(attempt.snapshot);
    const model = trials.resolve(draft.model_id,project).model;
    if ((recipe.model_manifest_digest && model.manifest_digest !== recipe.model_manifest_digest) ||
        (recipe.model_version_id && model.version_id !== recipe.model_version_id)) throw Error('原配方引用的模型版本已变化。');
    const materialId = attempt.material_id || draft.input?.material_id;
    if (materialId) {
      const material = trials.rows.get(materialId);
      if (material?.project_id !== project || (recipe.input_image_manifest_digest && material.manifest_digest !== recipe.input_image_manifest_digest))
        throw Error('原配方引用的素材已删除或变化。');
    }
    return { id:'task-' + digest([id,key]).slice(0,32), project_id:project, kind:draft.kind, operation:'generate',
      name:work.name + ' · 配方复用', draft_revision:1, draft:{...draft, operation:'generate'}, ...lineage, created_at:new Date().toISOString() };
  }
  if (action === 'materials' && method === 'POST') return imageMaterial(trials, work, file, bytes, typeof body.name === 'string' ? body.name.slice(0,200) : undefined);
  if (action === 'revisions') {
    const original = revisions.original(file,bytes,recipe);
    if (method === 'GET') return revisions.history(work,original,file,url.searchParams);
    if (method === 'POST') {
      const revision = revisions.append(work,original,file,body,key,digest);
      const saved = work.history?.some(r => r.id === revision.id) ? work : trials.save({...work,
        current_revision_id:revision.id, revision:revision.revision, history:[...(work.history || []), revision]});
      return {work:publicWork(saved), revision};
    }
  }
  throw Error('作品操作无效。');
}
module.exports = { publicWork, recipeOf, source, verifiedBytes, workAction, deleteMaterial, sha, digest, uid };
