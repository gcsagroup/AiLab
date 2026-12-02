'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const { spawn } = require('node:child_process');
const { once } = require('node:events');
const { setTimeout: delay } = require('node:timers/promises');

const addon = require.resolve('../../apps/windows-ui/windows-process-job.node');

// Exercise kernel cleanup with no JS shutdown hook and no open stdio pipe
// whose EOF could otherwise make the stand-in inference worker exit by itself.
const hold = 'setInterval(() => {}, 1000)';
const workerCode = `
  const child = require('node:child_process').spawn(process.execPath, ['-e', ${JSON.stringify(hold)}], {stdio:'ignore'});
  process.send(child.pid);
  process.disconnect();
  ${hold};
`;
const ownerCode = `
  if (require(${JSON.stringify(addon)}) !== 0) throw Error('Job initialization failed');
  const child = require('node:child_process').spawn(process.execPath, ['-e', ${JSON.stringify(workerCode)}], {stdio:['ignore','ignore','ignore','ipc']});
  child.once('message', pid => process.send([child.pid, pid]));
  ${hold};
`;

function alive(pid) {
  try { process.kill(pid, 0); return true; }
  catch (e) { if (e.code !== 'ESRCH') throw e; return false; }
}

test('killing only the owner releases its worker and grandchild; a second instance survives',
  {skip:process.platform !== 'win32', timeout:20000}, async t => {
    async function launch() {
      const owner = spawn(process.execPath, ['-e', ownerCode], {stdio:['ignore','ignore','inherit','ipc'], windowsHide:true});
      t.after(() => owner.kill());
      const [pids] = await once(owner, 'message', {signal:AbortSignal.timeout(8000)});
      t.after(() => { for (const pid of pids) if (alive(pid)) process.kill(pid); });
      assert.ok(pids.every(alive));
      return {owner, pids};
    }
    const first = await launch(), second = await launch();
    const exited = once(first.owner, 'exit');
    first.owner.kill('SIGKILL');
    await exited;
    for (let retry = 0; retry < 100 && first.pids.some(alive); ++retry) await delay(25);
    assert.ok(first.pids.every(pid => !alive(pid)));
    assert.ok([second.owner.pid, ...second.pids].every(alive));
  });
