"""Exercise the installed Tauri UI against an isolated executor-v1 loopback fixture."""
import hashlib
import json
from pathlib import Path
import secrets
import subprocess
import sys
import tempfile
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from threading import Thread
from urllib.parse import urlsplit, parse_qs

ROOT = Path(__file__).resolve().parents[2]
sys.path[:0] = [str(ROOT / "services/control"), str(ROOT)]
from adapters.nvidia_text.adapter import source_identity, validate_snapshot
from adapters.mlx_text.recipe import TEMPLATE_SHA256
from ailab_control.remote.protocol import digest, encode, MAX_CHUNK

TOKEN = secrets.token_hex(32)
IDENTITY = dict(executor_id="executor-" + secrets.token_hex(16), transport="loopback_http",
                validation_scope="loopback_protocol_only")
SAMPLE = (encode({"messages": [{"role": "user", "content": "测试"},
                               {"role": "assistant", "content": "回复"}]}) + "\n").encode() * 12500
SHA = hashlib.sha256(SAMPLE).hexdigest()
SOURCE = source_identity()
MODEL = {item["sha256"]: item["size"] for item in json.loads(
    (ROOT / "tests/nvidia/model-manifest.json").read_bytes())["manifest"]}


class Fixture(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def reply(self, value, status=200):
        binary = isinstance(value, bytes)
        data = value if binary else encode(value).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/octet-stream" if binary else "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def request(self):
        server = self.server
        if self.headers.get("Authorization") != "Bearer " + TOKEN or self.headers.get("X-AILab-Executor") != IDENTITY["executor_id"]:
            return self.reply({}, 403)
        url = urlsplit(self.path)
        path = url.path.removeprefix("/executor/v1")
        args = parse_qs(url.query)
        body = self.rfile.read(int(self.headers.get("Content-Length", 0)))
        if path == "/identity":
            adapters = {"protocol-copy": {"operation": "copy"}}
            if server.model:
                adapters["nvidia-text"] = dict(installed=True, source_code_digest=SOURCE)
            return self.reply(dict(IDENTITY, network_remote_ready=False, protocol_version=1,
                                   adapters=adapters))
        if path == "/adapters/nvidia-text/probe" and server.model:
            return self.reply(dict(ready=True, source_code_digest=SOURCE))
        if path.startswith("/blobs/") and path[7:] in MODEL:
            # Model blobs already resident at the fixture. Verify their pinned identities only.
            sha = path[7:]
            assert self.command == "GET" and not body
            return self.reply(dict(sha256=sha, size=MODEL[sha], complete=True, offset=MODEL[sha]))
        if path == "/blobs/" + SHA:
            if self.command == "PUT":
                assert int(args["offset"][0]) == len(server.data)
                assert int(args["size"][0]) == len(SAMPLE) and 0 < len(body) <= MAX_CHUNK
                server.data.extend(body)
            return self.reply(dict(sha256=SHA, size=len(SAMPLE) if server.data else None,
                                   complete=server.data == SAMPLE, offset=len(server.data)))
        if path == "/attempts":
            assert self.command == "POST" and server.data == SAMPLE
            req = json.loads(body)
            snap = req["snapshot"]
            assert req["snapshot_sha256"] == digest(snap)
            if snap["adapter_id"] == "nvidia-text":
                # Validate with the real executor's adapter. No GPU or model execution here.
                effective = validate_snapshot(snap)
                server.submissions += 1
                server.record = dict(IDENTITY, **req, id=snap["attempt_id"], state_version=2,
                                     state="running", last_event_sequence=1)
                if snap["operation"] == "generate":
                    effective.update(input_unchanged=True, model_manifest_digest=snap["input"]["model_manifest_digest"],
                                     source_code_digest=SOURCE, tokenization_recipe=dict(template_sha256=TEMPLATE_SHA256))
                    files = {"environment.json": encode(dict(ready=True, platform="linux", source_code_digest=SOURCE)).encode(),
                             "effective-config.json": encode(effective).encode(), "input-check.json": b"{}",
                             "metrics.json": b'{"compute_device":"cuda:0"}', "result.txt": b"fixture-response"}
                    server.outputs = list(files.values())
                    server.manifest = dict(IDENTITY, schema_version=1, attempt_id=snap["attempt_id"],
                                           snapshot_sha256=digest(snap), files=[
                        dict(name=k, size=len(v), sha256=hashlib.sha256(v).hexdigest(),
                             media_type="text/plain" if k.endswith(".txt") else "application/json") for k,v in files.items()])
                    server.record.update(state="succeeded", manifest_sha256=digest(server.manifest), effective_config=effective)
                return self.reply(server.record)
            assert snap["operation"] == "copy" and snap["adapter_id"] == "protocol-copy"
            assert snap["inputs"] == [dict(path="train.jsonl", sha256=SHA, size=len(SAMPLE))]
            assert self.headers["Idempotency-Key"] == "submit-" + snap["attempt_id"]
            server.submissions += 1
            server.manifest = dict(IDENTITY, schema_version=1, attempt_id=snap["attempt_id"],
                                   snapshot_sha256=digest(snap), files=[dict(name="file-000.bin",
                                   size=len(SAMPLE), sha256=SHA, media_type="application/octet-stream")])
            server.record = dict(IDENTITY, **req, id=snap["attempt_id"], state_version=3,
                                 state="succeeded", last_event_sequence=1, manifest_sha256=digest(server.manifest))
            return self.reply(server.record)
        prefix = "/attempts/" + server.record["id"]
        if path == prefix:
            if server.disconnect:
                server.disconnect = False
                return self.reply({}, 503)
            return self.reply(server.record)
        if path == prefix + "/cancel":
            assert json.loads(body)["expected_state_version"] == server.record["state_version"]
            assert server.record["state"] == "running" and server.record["snapshot"]["operation"] == "train"
            server.cancellations += 1
            server.record.update(state="cancelled", state_version=3)
            return self.reply(server.record)
        if path.startswith(prefix + "/artifacts/") and server.record["snapshot"]["operation"] == "generate":
            assert args["manifest_sha256"][0] == digest(server.manifest)
            return self.reply(server.outputs[int(path.split("/")[-1])])
        if path == prefix + "/events":
            return self.reply(dict(items=[dict(attempt_id=server.record["id"], sequence=1,
                                  type="state_changed", data={"state": "succeeded"})], next_cursor=1))
        if path == prefix + "/manifest":
            return self.reply(dict(manifest=server.manifest, manifest_sha256=digest(server.manifest)))
        if path == prefix + "/artifacts/0":
            assert args["manifest_sha256"][0] == digest(server.manifest)
            i = int(args["offset"][0])
            chunk = SAMPLE[i:i + int(args["limit"][0])]
            if server.corrupt:
                chunk = b"!" + chunk[1:]
                server.corrupt = False
            return self.reply(chunk)
        self.reply({}, 404)

    do_GET = do_PUT = do_POST = request


SMOKE = r"""
(async () => {
  const checks = [];
  const wait = async (fn,name) => {
    const end = Date.now() + 18000;
    while (Date.now()<end) {
      const item=fn();
      if(item) { checks.push(name); return item; }
      await new Promise(r=>setTimeout(r,75));
    }
    throw Error(name+' / '+document.body.innerText.slice(-800));
  };
  const find = name => [...document.querySelectorAll('button')].find(b=>b.textContent.trim()===name && !b.disabled);
  const click = async name => (await wait(()=>find(name),name)).click();
  const shown = name => wait(()=>document.body.innerText.includes(name),name);
  const change = (el,v) => {
    Object.getOwnPropertyDescriptor(Object.getPrototypeOf(el),'value').set.call(el,v);
    el.dispatchEvent(new Event(el.tagName==='SELECT'?'change':'input',{bubbles:true}));
  };
  const api = async(method,path,body) => {
    const r=await window.ailabHF.request('workbench',{method,path,body,idempotencyKey:crypto.randomUUID()});
    if(!r.ok)throw Error(r.error.message);
    return r.data.data;
  };
  const project_id='project-ui-preview';
  await wait(()=>document.querySelector('main .category-grid'),'应用启动');
  const data=await api('POST','/datasets/import-plans',{project_id,path:FILE});
  await api('POST','/datasets/imports',{project_id,plan_id:data.id,manifest_digest:data.manifest_digest});
  const modelDir = MODEL_DIR;
  let model;
  if (modelDir) {
    const plan = await api('POST','/models/import-plans',{project_id,path:modelDir});
    model = await api('POST','/models/imports',{project_id,plan_id:plan.id,manifest_digest:plan.manifest_digest});
  }
  await click('设备与环境');
  await click('远程节点');
  await click('登记执行目标');
  const inputs=await wait(()=>document.querySelector('form[aria-label="登记执行目标"]')?.querySelectorAll('input'),'显示登记表单');
  ['测试节点',ORIGIN,EXECUTOR,TOKEN].forEach((v,i)=>change(inputs[i],v));
  await click('保存并验证连接');
  await shown('回环协议连接已验证');
  const items=(await api('GET','/execution-targets?project_id='+project_id)).items;
  if(items.length!==1 || JSON.stringify(items).includes(TOKEN) || items[0].nvidia_ready!==Boolean(modelDir))throw Error('节点记录或凭据错误');
  if((await api('GET','/execution-targets?project_id=project-other')).items.length)throw Error('跨项目读取');
  const place=await wait(()=>document.querySelector('[aria-label="项目默认执行位置"] select')?.options.length===2 && document.querySelector('[aria-label="项目默认执行位置"] select'),'节点可选');
  if(place.value!=='')throw Error('擅自改变默认位置');
  change(place,items[0].id);
  await click('保存默认执行位置');
  await shown('现有草稿保持原位置');
  await click('验证文件传输');
  const file=await wait(()=>[...document.querySelectorAll('dialog select')].find(s=>[...s.options].some(o=>o.value.startsWith('dataset-'))),'只列出项目数据');
  change(file,file.options[1].value);
  await click('检查发送范围');
  await shown('train.jsonl');
  await click('开始传输验证');
  await click('重连并核实原执行');
  await click('只补收已有产物');
  await shown('文件传输验证完成');
  await shown('打开已接收文件夹');
  await click('清除保存的凭据');
  await shown('需要凭据');
  await click('重新输入凭据');
  const secret=await wait(()=>document.querySelector('dialog input[type=password]'),'可重新输入');
  change(secret,TOKEN);
  await click('保存并验证连接');
  await shown('回环协议连接已验证');
  document.querySelector('dialog button[aria-label="关闭对话框"]').click();
  await click('新建训练');
  await wait(()=>document.querySelector('.composer [aria-label="本次执行位置"] select')?.value===items[0].id,'训练草稿继承节点');
  await wait(()=>document.querySelector('#training-data option[value^="dataset-"]'),'已导入数据可用于训练');
  if (model) {
    change(await wait(()=>document.querySelector('#base-model'),'选择原权重'),model.id);
    change(document.querySelector('#training-data'),document.querySelector('#training-data option[value^="dataset-"]').value);
    await click('检查配置');
    await shown('10 个文件');
    await click('确认发送并开始训练');
    const end=Date.now()+30000;
    let cancelVersion;
    for (;;) {
      const attempts=(await api('GET','/attempts?project_id='+project_id)).items;
      const train=attempts.find(a=>a.snapshot?.operation==='train');
      if(train?.allowed_actions?.includes('cancel')) cancelVersion ??= train.state_version;
      if(train?.remote_state_version) {
        if (!cancelVersion || train.state_version !== cancelVersion) throw Error('上传切换到执行时停止按钮已失效');
        checks.push('节点已接受训练请求','上传到执行期间停止按钮持续有效');
        break;
      }
      if (train?.error || Date.now()>end) throw Error(train?.error?.message || '训练未到达节点');
      await new Promise(resolve=>setTimeout(resolve,150));
    }
    await click('停止运行');
    await shown('已取消');
  }
  await wait(()=>document.querySelector('.breadcrumb button'),'返回入口').then(b=>b.click());
  await click('运行 / 试用');
  await click('新建试用');
  await wait(()=>document.querySelector('.composer [aria-label="本次执行位置"] select')?.value===items[0].id,'新建文本任务继承节点');
  await wait(()=>document.querySelector('.composer input[readonly]')?.value.includes('NVIDIA CUDA'),'远程设备与精度');
  if (model) {
    change(document.querySelector('#base-model'),model.id);
    change(document.querySelector('textarea[aria-label="输入内容"]'),'远程测试');
    await click('检查配置');
    await shown('9 个文件');
    await click('确认发送并开始运行');
    await shown('fixture-response');
    await shown('打开已接收文件夹');
  }
  if(JSON.stringify(localStorage).includes(TOKEN))throw Error('草稿保存了凭据');
  return {passed:true,checks};
})()
"""


def main():
    exe = Path(sys.argv[1]).resolve(strict=True)
    with ThreadingHTTPServer(("127.0.0.1", 0), Fixture) as server, tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        server.data, server.submissions, server.cancellations = bytearray(), 0, 0
        server.model = str(Path(sys.argv[2]).resolve(strict=True)) if len(sys.argv) > 2 else None
        server.disconnect = server.corrupt = True
        Thread(target=server.serve_forever, daemon=True).start()
        source = root / "数据.jsonl"
        source.write_bytes(SAMPLE)
        script = SMOKE.replace("MODEL_DIR", json.dumps(server.model)).replace("ORIGIN", json.dumps(f"http://127.0.0.1:{server.server_port}"))
        script = script.replace("TOKEN", json.dumps(TOKEN)).replace("EXECUTOR", json.dumps(IDENTITY["executor_id"]))
        (root / "app").mkdir()
        (root / "app/smoke.cjs").write_text(script.replace("FILE", json.dumps(str(source))), encoding="utf8")
        result = root / "report.json"
        proc = subprocess.run([str(exe), f"--smoke-result={result}", f"--smoke-resources={root}"], timeout=160)
        server.shutdown()
        report = json.loads(result.read_bytes())
        print(encode(dict(report, submissions=server.submissions, exit_code=proc.returncode)).replace(TOKEN, "***"))
        assert report.get("passed") and not proc.returncode and server.submissions == (3 if server.model else 1)
        assert server.cancellations == (1 if server.model else 0)
        profile = root / "smoke-profile"
        assert all(TOKEN.encode() not in p.read_bytes() for p in profile.glob("remote-nodes/*.json"))
        copies = list(profile.glob("official-models/trials/*/received/file-000.bin"))
        assert len(copies) == 1 and copies[0].read_bytes() == SAMPLE


if __name__ == "__main__":
    main()
