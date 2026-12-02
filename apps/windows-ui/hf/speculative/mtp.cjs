'use strict';
function inspect(meta) {
  const arch = meta['general.architecture'];
  if (arch === 'gemma4-assistant') return { result: () => ({component:'draft', specType:'draft-mtp'}) };
  if (!(meta[arch + '.nextn_predict_layers'] > 0 || meta['split.count'] > 1)) return;
  let head = false, trunk = false;
  return {
    tensor(name) {
      head ||= /^blk\.\d+\.nextn\.eh_proj\.weight$/.test(name);
      trunk ||= /^blk\.0\.(?!nextn\.)/.test(name);
    },
    result() {
      if (!head) return {};
      return !trunk && !(meta['split.count'] > 1)
        ? {component:'draft', specType:'draft-mtp'} : {hasMtp:true};
    },
  };
}
module.exports = { inspect };
