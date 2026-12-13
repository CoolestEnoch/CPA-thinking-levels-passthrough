# thinking-levels-passthrough (CLIProxyAPI Rust 补丁插件)

通过 CLIProxyAPI 原生 C ABI（`response_interceptor` / `response.intercept_after` 钩子）拦截 `model_list` 响应，自动读取 CPA 自身 `config.yaml` 中配置的各个上游渠道（无需在插件中重复填写上游 URL 或 API Key），拉取上游 `/v1/models` 真实的思考能力元数据并合并 `config.yaml` 中显式配置的 `thinking.levels`，使下游客户端能够拿到每个模型真实的思考等级。

> 解决[该issues](https://github.com/router-for-me/CLIProxyAPI/issues/7367)中not planned的需求。

## 构建

```bash
cargo test
cargo build --release
```

编译产物位于 `target/release/libthinking_levels_passthrough.so`。

在 `x86_64-unknown-linux-gnu` 上构建时，项目会自动启用 `compat/glibc_compat.c` 符号兼容层并将 CPU 指令集基线设置为 `x86-64`，最终产物的必需 `glibc` 版本为 `GLIBC_2.17`（兼容 CentOS 7 / Debian 8+ / Ubuntu 14.04+ 及更新发行版）。

## 部署到 CLIProxyAPI

1. 将编译后的动态库复制到 CPA 的平台插件子目录 `plugins/linux/amd64/` 并命名为 `thinking-levels-passthrough.so`：

```bash
mkdir -p /path/to/cpa/plugins/linux/amd64
cp target/release/libthinking_levels_passthrough.so /path/to/cpa/plugins/linux/amd64/thinking-levels-passthrough.so
```

2. 在 CPA 的 `config.yaml` 中启用该插件（无需填写任何上游地址或密钥）：

```yaml
plugins:
  enabled: true
  dir: "/path/to/cpa/plugins"
  configs:
    thinking-levels-passthrough:
      enabled: true
      priority: 10
```

插件会自动通过 CPA 进程命令行参数（`-config` / `--config`）、当前工作目录、程序所在目录或 `WRITABLE_PATH` 定位 CPA 的 `config.yaml`，同时兼容 CPA v8 分组格式（`api-keys.*`）与旧版配置（顶层 `api-keys` 列表 + `*-api-key`），自动遍历其中所有启用的 `openai-compatibility` 以及配置了自定义 `base-url` 的 `codex`/`claude`/`xai`/`meta`/`gemini`/`interactions`/`vertex` 上游（自动复用其 `base-url`、`keys`/`api-key-entries`、`headers`、`prefix`、`proxy-url`、`excluded-models`、`models` 别名映射与显式 `thinking` 配置），支持 `vLLM -> CPA1 -> CPA2` 多级 CPA 级联透传，并监控 `config.yaml` 修改时间自动刷新缓存。

### 可选微调项

- `cache_ttl_seconds`：上游思考能力缓存秒数，默认 `120`，到期后采用 stale-while-revalidate 立即返回旧缓存并在后台异步刷新；若存在上游探测失败会自动缩短重试周期（最多 `5` 秒）且不覆盖已有有效缓存；设为 `0` 表示每次实时拉取。
- `upstream_timeout_ms`：单个上游 `/v1/models` 探测超时毫秒数，默认 `8000`（允许范围 `500` 到 `60000`），超时后自动通过 `host.http.cancel` 终止卡住的上游请求。
- `toggle_levels`：针对仅支持开关（`reasoning_control: "toggle"`）的模型，默认 `[]`；如果下游客户端需要用离散强度值表示开关，可显式配置如 `["none", "high"]`，插件会根据 `thinking_enabled_by_default` 自动选择默认值。
- `passthrough_meta`：是否在标准 `GET /v1/models` 条目中透传上游的 `meta` 对象，默认 `true`。
- `config_path`：仅当需要手动覆盖自动定位的 CPA `config.yaml` 路径时填写，默认留空自动发现。

## 兼容的 `/v1/models` 响应格式

插件会与宿主自动协商 `schema_version`（最高支持到 Schema v13，并声明 `response_interceptor_omit_request_bodies` 避免非流式推理请求体被额外克隆与编码），在解析响应体之前对 `Kind != "model_list"` 直接快速放行，同时适配 CPA 的全部模型列表输出格式：

1. **标准 `GET /v1/models`**：透传上游（如 vLLM / llama-swap / 上级 CPA）返回的扩展字段（`max_model_len`、`context_length`、`max_output_tokens`、`max_completion_tokens`、`root`、`parent`、`permission`、`description`、`status` 等），为有思考能力元数据的模型注入 `thinking` 字段（`control`、`levels`、`modes`、`default_level`、`enabled_by_default`、`toggle_parameter`），并在 `passthrough_meta: true` 时保留上游 `meta`。
2. **Codex 客户端 `GET /v1/models?client_version=cpa`**：将每个匹配模型的 `supported_reasoning_levels`（自动将 `off` 规范化为 `none`，并支持 `ultra`/`persistent` 模式选项）与 `default_reasoning_level` 替换为上游真实值，并在已知上下文长度时覆盖 `context_window`、`max_context_window` 与 `max_model_len`。
3. **Muse Code 客户端 `GET /muse-code/models`**：同步改写 `metadata.muse-code` 中的 `reasoning`、`temperature`、`variants`、`options.reasoningEffort` 与 `limit.context`。
4. **Grok 客户端 `GET /v1/models`（`User-Agent: grok-shell`）**：将每个匹配模型的 `reasoning_efforts` 替换为上游真实值，并在已知上下文长度时补齐 `context_window`、`context_length` 与 `max_model_len`。
5. **Claude / Gemini 客户端**：支持还原 Claude 伪装模型 ID（`claude-fable-5-dd-<reversed>`）并更新 `max_input_tokens`，以及为 Gemini `GET /v1beta/models` 条目更新 `inputTokenLimit`。
6. **单模型查询 `GET /v1/models/:model`**：CPA 内部先经过 `WriteModelListResponse` 拦截器再筛选单条记录，因此自动生效。
