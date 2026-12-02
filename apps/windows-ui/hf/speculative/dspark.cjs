'use strict';
function inspect(meta) {
  if (meta['general.architecture'] !== 'dflash') return;
  let markov = false;
  return {
    tensor(name) { markov ||= name === 'markov_w1.weight'; },
    result: () => markov ? {component:'draft', specType:'draft-dspark'} : {},
  };
}
module.exports = { inspect };
