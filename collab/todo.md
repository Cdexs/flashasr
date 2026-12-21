# flashasr · 待办

> 只放待办。方案 `docs/SPLIT-PLAN.md`（DEC-114，决策记录在 voice-ime `collab/decisions.md`）。
> 版本号 / 出包 / push 一律等 Gavin 指令。测试与构建派低成本子 agent。

## ✅ FLASH-P1 · 建仓搬家（10-29 完成）（Gavin 10-29「改完直接开发二期」）

> 方案 §8 P1：把识别服务从 voice-ime 搬到本仓库并能独立编译、测试通过；删 performance / accuracy / qwen-audio。
> **搬法（主控 10-29 定）**：从 voice-ime `7c1e6ae` **复制**，voice-ime 原样不动（其 `main.rs` 有大量按源码逐字检查的测试，
> 原地抽模块牵动面大；P3 输入法本就整块删除识别代码）。（P3 已完成：识别代码只在本仓库，不再两边同步。）

| 单号 | 子项 | 状态 |
| --- | --- | --- |
| FLASH-P1-01 | 工程骨架：`Cargo.toml`（flashasr 0.1.0，两个程序 `flashasr-core` / `flashasr-gateway`）、`build.rs`（llama.cpp 适配层 + 图标版本资源）、`.cargo/config.toml`；体积小的补丁 / 原生代码复制，大的预编译库（sherpa-onnx / llama-runtime / ctranslate2 补丁）暂引用 voice-ime 目录 | ✅ |
| FLASH-P1-02 | 复制模块：`asr_service` `asr_shared` `transcription` `localrt_session` `punctuation` `itn` `homophone` `text_normalizer` `translation` `llm` `scene` `config` 等；网关程序；规则 toml | ✅ |
| FLASH-P1-03 | `src/core/glue.rs`（`include!` 进 crate 根，脚本 `localtest/extract_glue.py` 生成，共 79 项）：从 voice-ime `main.rs` 复制识别核心依赖的约 45 项（精解窗口规划 / 解码、预览回灌合成、`PipelineEvent` / `AccInput`、标点服务、去口水重复等）及其传递依赖 | ✅ |
| FLASH-P1-04 | `flashasr-core` 主程序（无界面）：启动加载本地实时双模型 + 对齐器 → 登记 → 看护线程（起 IPC + 拉起网关）→ 常驻；`--add-terminal` 无界面配对（打印连接码） | ✅ |
| FLASH-P1-05 | 删 performance / accuracy / qwen-audio：`AsrModel` 只留本地实时 + 在线 FunASR，删其加载 / 迁移 / 测试代码 | ✅ |
| FLASH-P1-06 | 测试（子 agent）：搬来的测试全过；Python 参考客户端对 `flashasr-core` 冒烟 | ✅ |
| FLASH-P1-07 | 文档：README / CLAUDE.md 入口、CHANGELOG、logs；voice-ime 侧记录 | ✅ |

## 🔄 FLASH-P2a · 服务能力（Gavin 10-29「继续」；方案 §8 P2 拆成 P2a 服务能力 + P2b 管理界面 / 安装包）

| 单号 | 子项 | 状态 |
| --- | --- | --- |
| FLASH-P2-01 | 进程结构反转：前台 `flashasr`（原网关，常驻、单实例）拉起并看护引擎 `flashasr-engine`（原内核）；引擎先开 IPC 再后台加载模型，前台一断（标准输入 EOF）即退；引擎崩溃 ⇒ 前台 5s 内重启重连，进行中的会话回 `task-failed EngineRestarted`；端口 / 总开关改动前台进程内跟上；`--add-terminal` 移到前台 | ✅ |
| FLASH-P2-02 | 删在线 FunASR：`AsrModel` 只剩本地实时（不做中转，Gavin 10-29：「我们自己后端的 FlashASR 就不保留直连 FunASR 的能力了，不做这个中转了，只做我们本地实时语音识别服务。」）；`run-task` `model` 忽略 | ✅ |
| ~~FLASH-P2-03~~ | ~~在线 FunASR 转发~~ —— **取消**（同上） | — |
| FLASH-P2-04 | `GET /v1/status`：协议版本、已开引擎、本地实时是否加载完、剩余路数、是否配了大模型 | ✅ 剩余路数未做（引擎侧无此查询，留作后续） |
| FLASH-P2-05 | 协议扩展：`feiyin.scene`（场景给输出优化）、`usage.speech_ms`、终稿 `wordbook_hits` / `learn_suggestions`、未配大模型时的提示字段、`POST /v1/profile/voiceprint/reset` | ✅ 冒烟：词表命中、speech_ms、未配大模型提示、声纹重置（401 无 key）全过 |
| FLASH-P2-06 | 本机自动配对：首次运行自动建「本机」终端，配对信息写到当前用户目录（只本人可读），供输入法自动发现 | ✅ |
| FLASH-P2-07 | 测试（子 agent）+ 端到端冒烟 + 文档 | ✅ 协议文档 / README 同步；前台 52 / 引擎 1540 全过 |
| FLASH-P2-08 | **详细 API 文档**（Gavin 10-29「Flashasr 开发完毕，要生成一份详细的 api 文档，方便调用者查阅和接入开发」）：在 `docs/ASR-PROTOCOL.md` 基础上出完整接入文档 —— 连接与配对、鉴权、`run-task` 全部参数与默认值、结果 / 译文 / 逐字时间格式、错误码全表与处理建议、`/v1/status`、声纹接口、时序图、多语言调用示例（Python / JavaScript / Kotlin / Swift 片段）、版本兼容规则。flashasr 功能开发完毕后做 | ✅ `docs/API.md`（`fc986e2`；Python 示例在 websockets 13 / 17 实跑通过，`e3888c1`） |

## 🔄 FLASH-P2b · 管理界面 + 安装包（Gavin 10-30「继续」）

设计要点（主控定）：
- 前台 `flashasr` 加托盘（打开管理界面 / 暂停·恢复接入 / 退出）；管理界面是独立程序 `flashasr-ui`（Tauri 2 + React，样式 / 组件 / 三语 i18n 沿用 voice-ime 设置界面，目录 `ui/` + `src-tauri/`），经本机控制通道（只当前用户可连）跟前台说话；前台没在运行时界面只读文件并提示「服务未运行」。
- 大模型统一配置写 `config.toml` 后经控制通道 → 引擎**热重载**（新帧 `ReloadConfig`），不重启引擎、不打断进行中的识别。
- 模型不进安装包：界面显示每个模型在不在 + 下载地址（同 voice-ime 做法）。
- 安装包：Inno Setup，按用户安装（不要管理员，`{autopf}` = 用户目录，数据目录可写）；可选开机自启前台；卸载前先关前台与界面。

| 单号 | 子项 | 状态 |
| --- | --- | --- |
| FLASH-P2b-01 | 控制通道扩展：状态加引擎在线 / 本地实时就绪 / 大模型已配置；终端列表（名称、设备、是否本机、在线、最近使用、用量）；`reset_voiceprint{terminal_id}`；`reload_config`（→ 引擎 `Kind::ReloadConfig` 热重载 `config.toml`）；模型加载状态 + 失败原因（改用引擎实报，不另维护清单） | ✅ 控制通道实测：状态 / 终端列表 / 声纹重置 / 热重载全过 |
| FLASH-P2b-02 | 前台托盘：打开管理界面 / 暂停·恢复 / 退出；图标提示显示状态 | ✅ 创建无报错；Gavin 10-30 认可 |
| FLASH-P2b-03 | 管理界面 `flashasr-ui`：服务页（总开关、暂停、端口、外网地址、证书指纹、引擎 / 模型状态）、终端页（添加 + 二维码 / 连接码、列表、重置声纹、撤销）、大模型页（统一配置 + 测试连接）、关于页；三语 | 🔄 代码完成（后端 cargo check、前端 tsc + 构建通过），冒烟中；待 Gavin 目视 |
| FLASH-P2b-04 | Windows 安装包脚本（Inno Setup；不出包，等 Gavin 指令） | ✅ `installer/flashasr.iss` 已写（只按用户装；卸载可选删数据、保留模型）；未编译。出包前还缺「组装 Publish 目录」脚本 |
| FLASH-P2b-05 | 测试（子 agent）+ 界面请 Gavin 目视确认 + 文档 | ✅ |

## 🔄 FLASH-P3 · 输入法变薄（Gavin 10-30「继续开发」；代码在 voice-ime，依赖地图 `collab/p3-survey.md`）

| 单号 | 子项 | 状态 |
| --- | --- | --- |
| FLASH-P3-A | 删本地引擎与模型：AsrModel 只留 FunAsrRealtime（直连阿里）+ FeiyinServer（连 flashasr）；删 asr_service 服务端 + 网关、本地实时 / performance / accuracy / qwen-audio、标点模型（拆出纯规则）、离线翻译（留方向判定）、VAD / 声纹 / llama / 对齐；在线 VAD 门控、接缝重判、本地标点、离线翻译回退去掉；有效时长改整段；设置界面去模型下拉多余项与模型下载提示、去「识别服务」页；Cargo 依赖与 build.rs 去模型部分。**不删任何目录**（vendor / patches / models / sherpa-onnx-lib 留到 P3-D 列清单确认）、不动 `src/main - 副本.rs`（未入库） | ✅ voice-ime `540e817` / `9b20542`；测试全过；macOS 待编译 |
| FLASH-P3-B | 连 flashasr 补全：处理开关随请求传（输出优化 / 翻译 / ITN / 标点 / 繁简 / 去句末标点 / 场景）；收终稿译文、词库命中、学习建议、优化未做原因、`usage.speech_ms`；服务端已处理的文字本机不再重复处理；本机自动配对文件；连接码 `flash-asr://` | ✅ voice-ime + flashasr（finish-task 带翻译终值）；测试全过、冒烟通过；设置页「输出优化不要求本机 Key」并入 P3-C |
| FLASH-P3-C | 首次使用连接向导（本机 flashasr 一键连 / 连接码 / 直连阿里 Key）+ 设置页连接方式；连 flashasr 时输出优化 / 翻译不要求本机 Key、显示服务端大模型状态（任务书 `collab/p3c-spec.md`）；本机需用户确认才连（Gavin 10-30） | ✅ voice-ime `3b840a0`，测试全过；待 Gavin 目视 |
| FLASH-P3-D | 清理：目录清单（vendor/sherpa-onnx、vendor/llama-runtime、vendor/whisper-rs-sys、vendor/cmake、patches、sherpa-onnx-lib、models、`src/main - 副本.rs`）Gavin 确认后删；构建脚本 / 安装包 / macOS 脚本去模型运行库 | ✅ 模型唯一一份迁到 `FlashASR\models`（其余联接）；编译 / 打包依赖迁入本仓库（`394ba0d`）；清单 A 类 Gavin「A 删」已执行；B 类（编译输出约 52GB）出包前执行，见 `collab/cleanup-manifest.md` |
| FLASH-P3-E | 直连阿里断句方式 | ✅ Gavin 10-30「直连阿里直接采用语义断句，这个不必要再测试了，以前测试过」⇒ 缺省改语义断句（voice-ime 配置两处同步） |
| FLASH-P3-F | 测试 + 端测 + 文档 + 跨端交接 | ✅ 全量回归：voice-ime feiyin-ime 1253 / crash-reporter 62 / 集成 36 / src-tauri 114 / ui 147；flashasr 前台 58 / 引擎 1476 / 管理界面 31 / Python 客户端 45，全过；Gavin 10-30 端测「测试OK」 |

## 📌 Gavin 10-30 交代（长期有效）

- **出包前清理**：「记得最终出包构建前，将debug的输出和缓存全部清理掉，现在voice-ime、flashasr目录都占用了十多个G的磁盘」⇒ 正式出包构建前先列清单（两仓库 target/debug、src-tauri/target、ui/dist 等）给 Gavin 确认，再按「先拆 models 目录联接、再逐目录删」执行（禁 cargo clean：会穿透联接删模型）。
- **模型只存一份**：「模型目录（文件）只要存一份就好，其他目录只需要建立链接访问即可」⇒ 模型唯一一份放 flashasr（模型归识别服务），voice-ime / 各运行目录用目录联接访问；随 P3-D 实施。
- **flashasr 图标**：「flashasr是一个ASR服务，的图标不要再用麦克风了。换成标识语音识别服务的图标」。

## ⏳ 待实施新改进（Gavin 11-13 交代，暂不改代码，待后续需求提交后合并实施）

| 单号 | 子项 | 状态 |
| --- | --- | --- |
| PAIR-AUTH-01 | **词库合并与加载策略**：保留 `merge_user_vocabulary`（识别时以加载服务端 `user_id` 词库为主，若前端请求附带 `parameters.vocabulary` 则去重追加合并），兼容旧版前端调用及升级后前端按需追加词条，将接口使用方式交给前端决定 | ⏳ 待合并实施 |
| PAIR-AUTH-02 | **非 local 终端强制新协议鉴权**：除本机终端（`local: true`）保留兼容兜底外，所有远程终端（`local: false`）必须严格按新协议校验鉴权 —— 每次请求必须显式携带合法 `user_id`（`^[A-Za-z][A-Za-z0-9]{0,11}$`）且终端本身已完成新协议配对绑定（含 `pin_hash` 校验与 `user_id` 绑定），禁止未传 `user_id` 的旧远程终端或省传 `user_id` 的远程请求绕过校验 | ⏳ 待合并实施 |

## ⏳ 后续（方案 §8）

- P2 flashasr 独立可用：前台 / 引擎双进程、`/v1/status`、管理界面、本机配对文件、安装包。
- P3 输入法变薄。**⚠️ 输入法保留直连阿里 FunASR**（Gavin 10-29 最终定：「剥离出的前端输入法要保留直连阿里 FunASR 服务的能力。也就是说，前端输入法既可以直连阿里的 FunASR 服务，也可以连接我们自己部署的 FlashASR 服务。先记下来，后面改前端语音输入法的时候再实施。」）：直连 + 连 flashasr 两条路并存，直连模式下哪些处理环节可用随 P3 方案定。P4 发版。
- FLASH-P1 遗留：连接码前缀已改为 `flash-asr://`（Gavin 10-30；P3 输入法按新前缀解析，不认旧前缀）；单实例保护（两个内核会抢端口 / 管道）P2 做。
- ✅（10-30）公开仓库首次推送代码前：把引用 voice-ime 的预编译库 / 补丁改为本仓库自带或下载脚本 —— 已迁入 `patches/`、`vendor/sherpa-onnx/`、`vendor/llama-runtime/`、`vendor/runtime/`、`scripts/fetch-*.ps1`，本仓库不再引用 voice-ime 任何目录。
