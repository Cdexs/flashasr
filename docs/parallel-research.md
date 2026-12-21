使用 llama.cpp 的话，你的思路需要调整一下：**不需要、也不应该加载多个模型权重**。llama.cpp 本身支持在**单个模型实例**内通过“并行槽位（parallel slots）”来处理并发请求。

### 核心机制：`--parallel` 参数
llama.cpp 的 `llama-server` 支持用 `--parallel`（或 `-np`）参数开启多个并发槽位。加载一份 Qwen3-ASR 权重后，服务器会在这份权重上交错处理多个请求，而不是复制多份模型。

### 780M 上的关键限制
虽然支持并行，但在你的 Radeon 780M 核显上需要特别注意**上下文（Context）的分配逻辑**：
- **显存/内存预算**：每个并行槽位都需要独立的 KV Cache。`--context-length` 是**总上下文长度**，会被平均分给各个槽位。例如设置 `--context-length 4096 --parallel 2`，每个槽位实际只有 2048 的上下文。
- **性能取舍**：780M 作为核显，内存带宽是共享的。并行跑多个 ASR 任务时，虽然能提升总吞吐量，但单个任务的延迟可能会因为资源竞争而增加。建议先从 `--parallel 2` 开始测试。

### 在 780M 上启用 GPU 加速
llama.cpp 对 AMD 核显的良好支持主要通过 **Vulkan** 后端实现。有实测报告显示，在 780M 上使用 Vulkan 跑 llama.cpp，性能表现比 Ollama 的默认路径好很多。启动服务时记得加上 `-ngl 99`（或合适的层数）来把模型层 offload 到 GPU。

### 操作建议
你的启动命令大致会是这样（需根据 Qwen3-ASR 的实际 GGUF 文件调整）：
```bash
./llama-server -m qwen3-asr-1.7b.gguf \
  --parallel 2 \
  --context-length 8192 \
  -ngl 99 \
  --host 0.0.0.0 --port 8080
```
这样只需要加载一份权重，两个并发请求会由同一个服务实例调度。对于 780M 的算力来说，ASR 模型通常比大语言模型轻量，并行 2 个任务在资源上应该是可行的，但务必监控内存占用，避免因 KV Cache 膨胀导致系统卡顿。