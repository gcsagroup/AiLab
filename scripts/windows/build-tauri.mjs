// Build an isolated Windows distribution. The embedded Tauri sources use
// ../app for the generated UI and the versioned GGUF manifests.
import { spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { access, copyFile, cp, mkdir, readFile, writeFile } from 'node:fs/promises';
import { homedir } from 'node:os';
import { basename, dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const root = fileURLToPath(new URL('../../', import.meta.url));
const output = resolve(process.env.AILAB_WINDOWS_OUTPUT_DIR || join(root, 'release', 'AiLab-Windows-Tauri-x64'));
const resources = join(output, 'resources');
const app = join(resources, 'app');
const native = join(resources, 'native');
const target = resolve(process.env.CARGO_TARGET_DIR || join(root, '.artifacts', 'tauri-target'));
const scripts = join(root, 'scripts', 'windows');
const converter = join(root, 'apps/windows-ui/hf/bin/hf-to-gguf.exe');
const project = JSON.parse(await readFile(join(root, 'package.json'), 'utf8'));
if (process.platform !== 'win32' || process.arch !== 'x64') throw Error('Requires Windows x64');
await access(converter).catch(() => { throw Error('Run workers/hf-converter/build.ps1 first.'); });
const run = (cmd, args, cwd = root, extra = {}) => {
  const proc = spawnSync(cmd, args, { cwd, env: { ...process.env, ...extra }, stdio: 'inherit', windowsHide: true });
  if (proc.error) throw proc.error;
  if (proc.status !== 0) throw Error(cmd + ' failed (' + proc.status + ')');
};
await mkdir(dirname(output), { recursive: true });
// Refuse to mix files from an existing build with a release.
await mkdir(output);
await mkdir(join(app, 'hf', 'bin'), { recursive: true });
await mkdir(join(app, 'hf', 'speculative'));
const source = join(root, 'apps/windows-tauri/native');
await mkdir(native);
for (const entry of ['Cargo.toml','Cargo.lock','tauri.conf.json','build.rs','runtime-components.json','src','icons'])
  await cp(join(source, entry), join(native, entry), {recursive: true});
for (const file of [
  'generation-packages.json','gguf-targets.json','h3-components.json','language-releases.json',
  'language-sources.json','mira-layout.json','task-runtimes.json','llama-architectures.json',
  'speculative/dflash.json','speculative/dspark.json','speculative/mtp.json','speculative/ngram.json',
  'bin/hf-to-gguf.exe','bin/THIRD-PARTY-NOTICES.txt'
]) await copyFile(join(root, 'apps/windows-ui/hf', file), join(app, 'hf', file));
await copyFile(join(root, 'downloads/hf-language-repos.txt.gz'), join(app, 'hf-language-repos.txt.gz'));
await copyFile(join(root, 'apps/desktop/src-tauri/icons/icon.png'), join(app, 'icon.png'));
for (const file of ['smoke.cjs','smoke-gguf-trial.cjs'])
  await copyFile(join(scripts, 'tauri', file), join(app, file));
for (const file of ['smoke-model-download.cjs','smoke-ai-assistance.cjs'])
  await copyFile(join(scripts, file), join(app, file));
await copyFile(join(scripts, 'tauri/README-Windows.txt'), join(output, '使用说明.txt'));
await copyFile(join(scripts, 'tauri/third-party-licenses.txt'), join(output, 'third-party-licenses.txt'));
run(process.execPath, ['node_modules/typescript/bin/tsc','--noEmit','-p','apps/desktop/tsconfig.json']);
run(process.execPath, ['node_modules/vite/bin/vite.js','build','--config','apps/desktop/vite.config.ts',
  '--base','./','--outDir',join(app, 'dist')], root, { VITE_UI_PREVIEW: 'true' });
const maps = [homedir(), root, output, target, process.env.CARGO_HOME].filter(Boolean)
  .map((dir, i) => '--remap-path-prefix=' + resolve(dir) + '=/build/' + i);
const env = { CARGO_TARGET_DIR:target, CARGO_ENCODED_RUSTFLAGS:maps.join('\x1f') };
if (process.argv.includes('--test')) run('cargo', ['test','--locked','--release'], native, env);
run('cargo', ['build','--locked','--release'], native, env);
const entry = 'AiLab-UI.exe';
await copyFile(join(target, 'release/ailab-windows.exe'), join(output, entry));
await copyFile(join(target, 'release/WebView2Loader.dll'), join(output, 'WebView2Loader.dll'));
const lock = await readFile(join(native,'Cargo.lock'),'utf8');
const manifest = {
  app: 'GCSA AI Lab Windows UI Preview', version: project.version, platform: 'win32-x64',
  framework: 'Tauri', tauri: /name = "tauri"\s+version = "([^"]+)"/.exec(lock)[1],
  modelService: 'Rust', webview: 'Microsoft Edge WebView2', builtAt: new Date().toISOString(),
  entry, mode: 'local-gguf-workbench',
  sha256: createHash('sha256').update(await readFile(join(output, entry))).digest('hex')
};
await writeFile(join(output, 'build-info.json'), JSON.stringify(manifest, null, 2) + '\n');
console.log('Built', basename(output), manifest.sha256);
