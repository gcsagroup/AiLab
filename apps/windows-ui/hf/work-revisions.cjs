'use strict';
const { randomUUID } = require('node:crypto');
const { fail } = require('./hub.cjs');

const revisionFiles = { text: 'revised-text.txt', subtitles: 'subtitles.vtt', voice_script: 'voice-script.txt' };
function boxes(buffer) {
  const result = [];
  for (let i = 0; i < buffer.length;) {
    let size = buffer.readUInt32BE(i), header = 8;
    if (size === 0) size = buffer.length - i;
    else if (size === 1) { size = Number(buffer.readBigUInt64BE(i + 8)); header = 16; }
    if (size < header || size > buffer.length - i) throw Error();
    result.push([buffer.toString('ascii', i + 4, i + 8), buffer.subarray(i + header, i + size)]);
    i += size;
  }
  return result;
}
function duration(bytes) {
  try {
    const top = boxes(bytes), movies = top.filter(([tag]) => tag === 'moov');
    if (movies.length !== 1 || top.some(([tag]) => tag === 'moof')) return null;
    const children = boxes(movies[0][1]), headers = children.filter(([tag]) => tag === 'mvhd');
    if (headers.length !== 1 || children.some(([tag]) => tag === 'mvex')) return null;
    const data = headers[0][1], version = data[0];
    if (![0, 1].includes(version) || data.length !== (version ? 112 : 100) || data.readUIntBE(1, 3)) return null;
    const scale = BigInt(data.readUInt32BE(version ? 20 : 12));
    const ticks = version ? data.readBigUInt64BE(24) : BigInt(data.readUInt32BE(16));
    if (!scale || ticks === (version ? 0xffffffffffffffffn : 0xffffffffn)) return null;
    const ms = Number(ticks * 1000n / scale);
    return ms > 0 && ms <= 3600000 ? ms : null;
  } catch { return null; }
}
function original(file, bytes, recipe) {
  switch (file.media_type) {
    case 'text/plain': return { kind: 'text', content: { text: bytes.toString('utf8') }, basis: 'artifact_text' };
    case 'audio/wav': return { kind: 'voice_script', content: { text: recipe.input?.prompt || '' }, basis: 'snapshot_prompt' };
    case 'video/mp4': return { kind: 'subtitles', content: { cues: [] }, basis: 'no_embedded_subtitle_source', duration_ms: duration(bytes) };
    default: throw fail('此作品不支持文字修订。', 'WORK_REVISION_UNSUPPORTED');
  }
}
function checkText(text, max) {
  if (typeof text !== 'string' || !text.trim() || Array.from(text).length > max ||
      /[\u0000-\u0008\u000b-\u001f]/.test(text) || Buffer.from(text).toString('utf8') !== text)
    throw fail('文字为空、过长或包含无效字符。', 'WORK_REVISION_INVALID');
}
function validate(source, value) {
  if (source.kind !== 'subtitles') { checkText(value?.text, 16000); return { text: value.text }; }
  if (source.duration_ms == null) throw fail('无法确认源视频时长。', 'SUBTITLE_DURATION_UNKNOWN');
  if (!Array.isArray(value?.cues) || value.cues.length > 200) throw fail('最多可保存 200 条字幕。', 'WORK_REVISION_INVALID');
  let end = 0, total = 0;
  const cues = value.cues.map(({ start_ms, end_ms, text }) => {
    checkText(text, 500);
    total += Array.from(text).length;
    if (![start_ms, end_ms].every(Number.isSafeInteger) || start_ms < end || start_ms >= end_ms ||
        end_ms > source.duration_ms || total > 16000 || text.includes('-->') || text.includes('\n\n') || text.split('\n').length > 3)
      throw fail('请检查字幕时段、顺序和文字长度。', 'WORK_REVISION_INVALID');
    end = end_ms;
    return { start_ms, end_ms, text };
  });
  return { cues };
}
function renderContent(content) {
  if ('text' in content) return content.text;
  const time = ms => new Date(ms).toISOString().slice(11, 23);
  return 'WEBVTT\n\n' + content.cues.map((cue, i) => {
    const escaped = cue.text.replaceAll('&', '&amp;').replaceAll('<', '&lt;').replaceAll('>', '&gt;');
    return `${i + 1}\n${time(cue.start_ms)} --> ${time(cue.end_ms)}\n${escaped}\n\n`;
  }).join('');
}
function difference(before, after) {
  const a = renderContent(before).split('\n'), b = renderContent(after).split('\n');
  let first = 0, last = 0;
  while (first < Math.min(a.length,b.length) && a[first] === b[first]) first++;
  while (last < Math.min(a.length,b.length) - first && a[a.length-1-last] === b[b.length-1-last]) last++;
  return [...a.slice(first,a.length-last).map(line => '- ' + line), ...b.slice(first,b.length-last).map(line => '+ ' + line)].join('\n');
}
function history(work, source, file, params) {
  const limit = Number(params.get('limit') ?? 100), before = Number(params.get('before_revision') ?? Infinity);
  if (!Number.isInteger(limit) || limit < 1 || limit > 100 || !(before > 0)) throw Error('版本分页参数无效。');
  const rows = (work.history || []).filter(r => r.revision < before);
  const items = rows.slice(-limit), more = rows.length > items.length;
  return { work_id: work.id, work_revision: work.revision, current_revision_id: work.current_revision_id || null,
    content_kind: source.kind, duration_ms: source.duration_ms ?? null, original: { revision_id: null, artifact_id: file.id,
      sha256: file.sha256, content: source.content, basis: source.basis }, items,
    has_more: more, next_before_revision: more ? items[0].revision : null };
}
function append(work, source, file, body, key, digest) {
  if (!key) throw Error('保存修订需要请求编号。');
  const signature = digest(body), replay = (work.history || []).find(row => row.request_key === key);
  if (replay) {
    if (replay.request_digest !== signature) throw fail('重试内容已变化。', 'IDEMPOTENCY_CONFLICT');
    return replay;
  }
  if (work.revision !== body.expected_revision || (work.current_revision_id || null) !== body.parent_revision_id)
    throw fail('作品已有后续修订，请重新读取当前版本。', 'REVISION_CONFLICT');
  if (body.content_kind !== source.kind) throw fail('修订类型与作品不符。', 'WORK_REVISION_INVALID');
  const before = work.history?.at(-1)?.content || source.content, content = validate(source, body.content);
  if (renderContent(before) === renderContent(content)) throw fail('修订内容与父版本相同。', 'WORK_REVISION_UNCHANGED');
  return { id: 'revision-' + randomUUID().replaceAll('-', ''), work_id: work.id,
    artifact_id: 'artifact-' + randomUUID().replaceAll('-', ''), revision: work.revision + 1,
    parent_revision_id: body.parent_revision_id, content_kind: source.kind, content, editor: 'user_action',
    source_artifact_sha256: file.sha256, changes: { diff: difference(before, content) }, created_at: new Date().toISOString(),
    request_key: key, request_digest: signature };
}
module.exports = { original, history, append, renderContent, revisionFiles };
