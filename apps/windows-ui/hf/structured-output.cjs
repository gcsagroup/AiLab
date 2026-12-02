'use strict';
const { parseOutputTemplate } = require('./output-template.mjs');

// XGrammar's JSON Schema frontend in 0.1.27 interpolates property names in
// EBNF. Compile safe identifiers first, then replace the quoted terminals.
function templateSchema(value, fields) {
  if (Array.isArray(value)) {
    const variants = new Map();
    for (const example of value) {
      const schema = templateSchema(example, fields);
      variants.set(JSON.stringify(schema), schema);
    }
    const items = [...variants.values()];
    return { type: 'array', items: items.length > 1 ? { anyOf: items } : items[0] ?? {} };
  }
  if (value !== null && typeof value === 'object') {
    const properties = {};
    for (const [name, example] of Object.entries(value)) {
      if (!fields.has(name)) fields.set(name, 'field' + fields.size);
      properties[fields.get(name)] = templateSchema(example, fields);
    }
    return { type: 'object', properties, required: Object.keys(properties), additionalProperties: false };
  }
  return { type: value === null ? 'null' : Number.isInteger(value) ? 'integer' : typeof value };
}

function samplerGrammar(source, fields) {
  const terminals = new Map([...fields].map(([name, alias]) =>
    [JSON.stringify(JSON.stringify(alias)), JSON.stringify(JSON.stringify(name))]));
  // This generated lookahead optimizes string recognition. Object/array rules
  // already require the corresponding separator after every string.
  const stringFollow = String.raw` (=([ \n\t]* [,}\]:]))`;
  return source.split('\n').map(line => {
    if (line.startsWith('basic_string_sub ::=') && line.endsWith(stringFollow))
      line = line.slice(0, -stringFollow.length);
    // Rewrite grammar identifiers and NUL escapes only outside user literals.
    return line.replace(/"(?:\\.|[^"\\])*"|\[(?:\\.|[^\]\\])*\]|[a-zA-Z_][\w-]*/g, token => {
      if (token.startsWith('"')) return terminals.get(token) ?? token;
      if (token.startsWith('[')) return token.replaceAll('\\0', '\\x00');
      return token.replaceAll('_', '-');
    });
  }).join('\n');
}

function checkStructuredModel(info, media, runtime, extra = {}) {
  if (!runtime.structured_output) return;
  if (info.kind !== 'text' || ['llama-embedding', 'llama-rerank', 'llama-decision', 'llama-tts',
    'llama-vocoder', 'llama-hibiki', 'llama-plm', 'llama-step35-full', 'llama-seq2seq'].includes(info.pipeline) ||
    (info.pipeline === 'llama-qwen4exp-ple' && !extra.recovery_lora && !extra.draft) ||
    (info.legacyCogChat && media && runtime.device_id === 'cpu'))
    throw Error('当前模型或任务使用的执行器不支持结构化文本输出。');
}

async function compileOutputTemplate(source) {
  const value = parseOutputTemplate(source);
  const fields = new Map();
  const schema = templateSchema(value, fields);
  const { Grammar, TokenizerInfo, GrammarCompiler, GrammarMatcher } = require('./vendor/xgrammar/xgrammar.cjs');
  const handles = [];
  try {
    const grammar = await Grammar.fromJSONSchema(JSON.stringify(schema), false, 2, [',', ': ']);
    handles.push(grammar);
    const rules = samplerGrammar(grammar.toString(), fields);
    // The GGUF server masks its own vocabulary. The independent XGrammar
    // matcher consumes decoded UTF-8 fragments and needs no copy of the vocab.
    const tokenizer = await TokenizerInfo.createTokenizerInfo(['<eos>'], 'RAW', false, 1, [0]);
    handles.push(tokenizer);
    const compiler = await GrammarCompiler.createGrammarCompiler(tokenizer, false);
    handles.push(compiler);
    const compiled = await compiler.compileGrammar(rules);
    handles.push(compiled);
    const matcher = await GrammarMatcher.createGrammarMatcher(compiled, undefined, true);
    return {
      rules, example: JSON.stringify(value),
      accept(fragment) {
        if (fragment && !matcher._acceptString(fragment)) throw Error('引擎输出违反了 XGrammar 模板约束。');
      },
      finish(reason) {
        if (!matcher.isTerminated()) throw Error(reason === 'length'
          ? '结构化输出尚未完成，已达到最大输出 token。请增加输出预算。'
          : '结构化输出在 JSON 完整之前停止。请检查停止序列和输出预算。');
      },
      dispose() { matcher.dispose(); },
    };
  } finally { for (const handle of handles.reverse()) handle.dispose(); }
}

module.exports = { checkStructuredModel, compileOutputTemplate };
