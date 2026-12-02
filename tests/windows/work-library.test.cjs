const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { OfficialModels } = require('../../apps/windows-ui/hf/official.cjs');
const { sha, uid } = require('../../apps/windows-ui/hf/work-library.cjs');

const project = 'project-library';
function fixture(t) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(),'ailab-library-test-'));
  t.after(() => fs.rmSync(dir,{recursive:true,force:true}));
  let service;
  function reopen() {
    service = new OfficialModels({dataDir:path.join(dir,'app')});
    service.trials.resolve = () => ({model:{id:'model-x',version_id:'v1',manifest_digest:'model-sha'}});
  }
  reopen();
  async function api(method,path,body,key = 'request') {
    return (await service.request({method,path,body,idempotencyKey:key})).data;
  }
  async function seed(media_type, bytes, kind = 'text') {
    const id = uid('attempt'), folder = path.join(service.trials.dir,id);
    const name = { 'text/plain':'result.txt','image/png':'image.png','video/mp4':'video.mp4','audio/wav':'speech.wav' }[media_type];
    const file = {id:uid('artifact'), path:path.join(folder,name), name, media_type, size:bytes.length, sha256:sha(bytes)};
    const text = media_type === 'text/plain' ? bytes.toString() : '';
    fs.mkdirSync(folder); fs.writeFileSync(file.path,bytes);
    const a = service.trials.save({id, project_id:project,task_id:uid('task'), state:'succeeded',
      snapshot:{kind,operation:'generate',model_id:'model-x',input:{prompt:'配音输入'},runtime:{engine:'ailab-gguf',device_id:'cpu',seed:0}},
      effective_config:{model_version_id:'v1',model_manifest_digest:'model-sha'}, events:[{type:'token',payload:{text}}],
      output_text:text, artifacts:[{...file,text}]});
    return {a,file,work:await api('POST','/works',{project_id:project,attempt_id:id,artifact_id:file.id})};
  }
  return {dir, api, reopen, seed, trials:() => service.trials};
}
test('作品配方、修订与分版导出可重开，永久删除会清除磁盘记录、输出和运行正文', async t => {
  const {dir,api,reopen,seed,trials} = fixture(t);
  const {work,a,file} = await seed('text/plain',Buffer.from('原始生成的正文'));
  const route = '/works/'+work.id, scoped = '?project_id='+project;
  const recipe = await api('GET',route+'/recipe'+scoped);
  assert.equal(recipe.recipe.attempt_id,a.id);
  assert.equal((await api('PATCH',route+'/favorite',{project_id:project,favorite:true})).favorite,true);
  const reuse = () => api('POST',route+'/reuse-task',{project_id:project},'reuse');
  assert.equal((await reuse()).id,(await reuse()).id);
  assert.equal((await reuse()).source_recipe_digest,recipe.source_recipe_digest);
  const body = {expected_revision:1,parent_revision_id:null,content_kind:'text',content:{text:'第一份修订'}};
  const [one,replay] = await Promise.all([api('POST',route+'/revisions',body),api('POST',route+'/revisions',body)]);
  assert.equal(one.revision.id,replay.revision.id);
  await assert.rejects(api('POST',route+'/revisions',body,'stale'),{code:'REVISION_CONFLICT'});
  await api('POST',route+'/revisions',{...body,expected_revision:2,parent_revision_id:one.revision.id,content:{text:'新修订'}},'next');
  reopen();
  const view = await api('GET',route+'/revisions?limit=1');
  assert.equal(view.work_revision,3); assert.equal(view.has_more,true);
  assert.equal((await api('GET',route+'/revisions?limit=1&before_revision='+view.next_before_revision)).items[0].id,one.revision.id);
  assert.equal((await api('GET',route)).favorite,true);
  await assert.rejects(api('DELETE',route+'?project_id=project-foreign'));
  for (const revision of [null,one.revision.id]) {
    const plan = await api('POST','/exports/prepare',{project_id:project,object_type:'work',object_id:work.id,work_revision_id:revision,target_dir:dir});
    const submit = {plan_id:plan.id,plan_digest:plan.plan_digest};
    const [record,duplicate] = await Promise.all([api('POST','/exports',submit),api('POST','/exports',submit)]);
    assert.equal(record.id,duplicate.id); assert.equal(record.state,'succeeded');
    assert.equal(fs.readFileSync(path.join(record.verified_path,'original.txt'),'utf8'),'原始生成的正文');
    const revised = path.join(record.verified_path,'revised-text.txt');
    if (revision) assert.equal(fs.readFileSync(revised,'utf8'),'第一份修订');
    else assert.equal(fs.existsSync(revised),false);
    reopen(); assert.equal((await api('POST','/exports',submit)).verified_path,record.verified_path);
  }
  await api('DELETE',route+scoped);
  assert.equal(fs.existsSync(file.path),false); assert.equal(fs.existsSync(path.join(trials().dir,work.id+'.json')),false);
  assert.doesNotMatch(fs.readFileSync(path.join(trials().dir,a.id+'.json'),'utf8'),/原始生成的正文|第一份修订/);
  reopen();
  assert.deepEqual((await api('GET','/works'+scoped)).items,[]);
  assert.deepEqual((await api('GET','/attempts/'+a.id)).artifacts,[]);
  await assert.rejects(api('POST','/works',{project_id:project,attempt_id:a.id,artifact_id:file.id}));
});
test('独立首帧和旧版共享首帧可在删除作品后使用，删除素材会清除私有副本', async t => {
  const {seed,trials,api,reopen} = fixture(t);
  for (const legacy of [false,true]) {
    const bytes = Buffer.from('iVBORw0KGgoAAAANSUhEUgAAAAEAAAAB','base64');
    const {work,file} = await seed('image/png',bytes,'image');
    const mat = await api('POST','/works/'+work.id+'/materials',{project_id:project});
    assert.notEqual(mat.path,file.path);
    assert.equal((await api('POST','/works/'+work.id+'/materials',{})).id,mat.id);
    if (legacy) { fs.unlinkSync(mat.path); trials().save({...mat,path:file.path}); }
    await api('DELETE','/works/'+work.id+'?project_id='+project); reopen();
    assert.equal(fs.existsSync(file.path),false);
    const saved = await api('GET','/materials/'+mat.id);
    assert.deepEqual(fs.readFileSync(saved.path),bytes);
    await assert.rejects(api('DELETE','/materials/'+mat.id+'?project_id=project-foreign'));
    await api('DELETE','/materials/'+mat.id+'?project_id='+project); reopen();
    assert.equal(fs.existsSync(saved.path),false); assert.deepEqual((await api('GET','/materials?project_id='+project)).items,[]);
  }
});
test('字幕按真实 MP4 时长校验并导出 WebVTT，音频按输出类型提供文案或转写修订', async t => {
  const {seed,api,dir} = fixture(t);
  function box(tag,body) {
    const h = Buffer.alloc(8); h.writeUInt32BE(8+body.length); h.write(tag,4);
    return Buffer.concat([h,body]);
  }
  const header = Buffer.alloc(100); header.writeUInt32BE(1000,12); header.writeUInt32BE(2000,16);
  const {work,file} = await seed('video/mp4',box('moov',box('mvhd',header)),'video');
  const route = '/works/'+work.id+'/revisions';
  assert.equal((await api('GET',route)).duration_ms,2000);
  const body = end_ms => ({content_kind:'subtitles',expected_revision:1,parent_revision_id:null,content:{cues:[{start_ms:0,end_ms,text:'字幕 <&>'}]}});
  await assert.rejects(api('POST',route,body(2001)));
  const {revision} = await api('POST',route,body(2000));
  const plan = await api('POST','/exports/prepare',{project_id:project,object_id:work.id,object_type:'work',work_revision_id:revision.id,target_dir:dir});
  const record = await api('POST','/exports',{plan_id:plan.id,plan_digest:plan.plan_digest});
  assert.match(fs.readFileSync(path.join(record.verified_path,'subtitles.vtt'),'utf8'),/00:00:02\.000\n字幕 &lt;&amp;&gt;/);
  fs.appendFileSync(file.path,'changed'); await assert.rejects(api('GET',route));
  const audio = await seed('audio/wav',Buffer.from('test-wave'),'audio');
  assert.deepEqual((await api('GET','/works/'+audio.work.id+'/revisions')).original.content,{text:'配音输入'});
  const transcript = await seed('text/plain',Buffer.from('识别文本'),'audio');
  assert.equal(transcript.work.kind,'text');
  assert.equal((await api('GET','/works/'+transcript.work.id+'/recipe?project_id='+project)).recipe.kind,'audio');
});
