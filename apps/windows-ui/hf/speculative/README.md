# 语言试用的投机解码插件

每种草稿方式占用一个同名 JSON 文件。Windows 后端启动时读取本目录，工作台通过 `GET /models/speculative-strategies` 读取选项和说明。修改已安装应用中的插件后，重新启动 AiLab 即可生效。

| JSON 字段 | 用途 |
| --- | --- |
| `id` | 唯一策略名，保存进任务草稿。已有策略应保持此值稳定。 |
| `label`、`description`、`order` | 工作台名称、右侧说明和排列顺序。自动模式按此顺序选择可用的模型草稿。 |
| `type`、`args` | 本机 llama-server 已实现的投机类型和可选附加参数。 |
| `companion` | 接受配套 GGUF，并可与 n-gram 组合。 |
| `embedded` | 可选的主模型能力字段，例如 MTP 的 `hasMtp`。 |

需要识别新权重或适配布局时，可以提供同名 CommonJS 模块，其接口如下。

- `inspect(meta)` 在读取 GGUF 目录时调用。可返回含 `tensor(name)`、`result()` 的检查器。前者观察张量名，后者返回基座能力字段，或用 `component: 'draft'` 和 `specType` 标记草稿。插件应按权重结构识别模型。
- `prepareDraft(file, target, media, manifest, signal, cacheDirectory)` 可在加载草稿前返回引擎要打开的文件路径。处理自定义文件时，应将派生文件写入传入的缓存目录。DFlash 插件示范了如何为旧版视觉草稿补写 GGUF 元数据，保留原始权重并响应取消请求。

工作台的「自定义」与「n-gram+ → 自定义」均将所选 GGUF 路径保存在当前任务中。组合模式 `ngram+custom` 同时启用 n-gram 和从该文件识别出的草稿方式。已识别的预测头使用对应插件，独立的自回归语言模型使用 `draft-simple`。分片草稿选择首分片。加载时由引擎检查兼容性，运行前会再次核对检查时的文件版本。

主模型、草稿和可选投影器通过现有模型目录导入流程一起登记。运行时只向引擎传递本次所选的草稿。组合方式使用一个逗号分隔的 `--spec-type`，由同一主模型验证。对于新的底层解码算法，需要先在所用引擎中实现，再通过插件接入。
