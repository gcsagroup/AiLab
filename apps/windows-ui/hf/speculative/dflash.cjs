'use strict';
const fs = require('node:fs');
const { pipeline } = require('node:stream/promises');
const { cachedLayout } = require('../cached-layout.cjs');

function inspect(meta) {
  if (meta['general.architecture'] !== 'dflash') return;
  let markov = false;
  return { tensor(name) { markov ||= name === 'markov_w1.weight'; },
    result: () => markov ? {} : ({component:'draft', specType:'draft-dflash',
    draftHeadWidth:meta['dflash.attention.key_length'] ??
      meta['dflash.embedding_length'] / meta['dflash.attention.head_count']}) };
}

// Older DFlash exports omit the section array that the llama.cpp converter
// writes for M-RoPE targets. Without it the draft KV rejects image position gaps.
async function prepareDraft(file, target, media, manifest, signal, cacheDirectory) {
  if (!media || !target.hasMrope) return file;
  const { metadata } = require('../gguf-metadata.cjs');
  const info = metadata(file);
  if (info.hasMrope) return file;
  const {fields, headerEnd, alignment} = metadata(file, true);
  if (fields.some(f => f.key === 'dflash.rope.dimension_sections')) return file;
  if (info.splitCount > 1) throw Error('此分片 DFlash 草稿缺少视觉位置编码，请选择支持 M-RoPE 的配套草稿。');
  const width = info.draftHeadWidth;
  if (!Number.isInteger(width) || width < 2 || width > 4096 || width % 2 ||
      !Number.isInteger(alignment) || alignment < 1 || alignment > 65536 || (alignment & (alignment - 1)))
    throw Error('DFlash 草稿缺少可用的视觉位置编码参数，请使用支持 M-RoPE 的配套 GGUF。');
  const name = Buffer.from('dflash.rope.dimension_sections');
  const field = Buffer.alloc(8 + name.length + 32);
  field.writeBigUInt64LE(BigInt(name.length));
  name.copy(field, 8);
  const pos = 8 + name.length;
  field.writeUInt32LE(9, pos);          // GGUF array of four int32s
  field.writeUInt32LE(5, pos + 4);
  field.writeBigUInt64LE(4n, pos + 8);
  field.writeInt32LE(width / 2, pos + 16);
  const aligned = size => Math.ceil(size / alignment) * alignment;
  const oldStart = aligned(headerEnd), newStart = aligned(headerEnd + field.length);
  return cachedLayout(file, 'dflash-mrope', manifest, info.size + newStart - oldStart, signal, async partial => {
    const prefix = Buffer.alloc(24);
    const handle = await fs.promises.open(file, 'r');
    try {
      if ((await handle.read(prefix,0,24,0)).bytesRead !== 24) throw Error('DFlash GGUF 文件头不完整。');
    } finally { await handle.close(); }
    prefix.writeBigUInt64LE(BigInt(fields.length + 1), 16);
    async function* contents() {
      yield prefix;
      yield field;
      yield* fs.createReadStream(file, {start:24, end:headerEnd - 1, signal});
      yield Buffer.alloc(newStart - headerEnd - field.length);
      yield* fs.createReadStream(file, {start:oldStart, signal});
    }
    await pipeline(contents(), fs.createWriteStream(partial, {flags:'wx'}), {signal});
  }, cacheDirectory);
}
module.exports = { inspect, prepareDraft };
