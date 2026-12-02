export const exampleTemplate = '{\n  "摘要": "",\n  "关键词": [""]\n}';

export function parseOutputTemplate(source) {
  if (typeof source !== 'string' || !source.trim()) throw Error('请填写 JSON 输出模板。');
  if (source.length > 32768) throw Error('输出模板最多支持 32768 个字符。');
  let value;
  try { value = JSON.parse(source); }
  catch { throw Error('模板不是有效的 JSON。请检查双引号、逗号和括号。'); }
  if (value === null || typeof value !== 'object') throw Error('模板的最外层需要是 JSON 对象或数组。');
  function check(item, depth) {
    if (depth > 48) throw Error('输出模板最多支持 48 层嵌套。');
    if (typeof item === 'number' && !Number.isFinite(item)) throw Error('模板中的数字超出可表示范围。');
    if (item !== null && typeof item === 'object')
      for (const child of Object.values(item)) check(child, depth + 1);
  }
  check(value, 1);
  return value;
}

export function outputTemplateError(source) {
  try { parseOutputTemplate(source); return ''; }
  catch (error) { return error.message; }
}
