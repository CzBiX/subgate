# subgate 设计文档

为 Clash（mihomo）客户端提供配置文件订阅服务：

- 把 `rule-providers` / `proxy-providers` 的 `url` 重写为本服务地址，隐藏原始 URL；
- 支持 profile：按 `p` 参数额外读取 `{p}.yml` 并 merge 到 base config（可按 profile 关闭，仅做访问控制）；
- 每个 profile 有自己的 token，可通过 `extends` 与被继承的 profile 共用。

## 1. 服务配置文件

无命令行参数。启动时从 **cwd** 读取 `config.yml`，只读一次，修改后需重启；文件不存在或校验失败即退出。

```yaml
base-config: https://example.com/clash/base.yaml   # 必填，本地路径或 http(s) URL
listen: 0.0.0.0:8080                                # 默认 0.0.0.0:8080
public-url: https://sub.example.com/clash           # 可选，对外地址，可带路径前缀
profile-dir: ./profiles                             # 可选，本地路径或 http(s) URL
cache-ttl: 60                                       # 可选，在线 base/profile 缓存秒数，0 = 不缓存，默认 60
user-agent: clash.meta                              # 可选，拉取 base/profile 的 UA，默认 subgate/<version>

profiles:
  default: 9f2c4e...    # 简写：值为字符串即 token；不带 p 参数时使用
  work:
    token: 7ab1d0...    # merge 默认 true：读取 work.yml 并 merge
  guest:
    token: 31e8c2...
    merge: false        # 仅访问控制：不读取 guest.yml，直接返回 base config
  team:
    extends: work       # 继承 work 的全部设置（含 token）：merge 为 true，读取 work.yml
```

- `base-config`、`profile-dir` 为本地相对路径时，相对 cwd 解析。
- `profile-dir` 缺省时取 base config 所在目录（本地）或 URL base（在线）。
- `public-url` 缺省时按请求推导：`{X-Forwarded-Proto | http}://{X-Forwarded-Host | Host}`。
- `profiles` 每项可写成字符串（即 `token`，其余字段取默认值）或 `{ token, merge, extends }` map，两种写法可混用。

## 2. Profiles 校验（任一失败即退出）

- profile 名匹配 `^[A-Za-z0-9_-]{1,64}$`（同时防止 `{p}.yml` 路径穿越）；
- `token` 非空，未写 `extends` 时必填；不要求唯一，多个 profile 共用同一 token 时按 `p` 区分（§3.1）；
- `merge` 可选；`default` 默认 `false`（直接返回 base config），其他 profile 默认 `true`；`default` 写 `merge: true` 时读取 `default.yml`；
- `extends` 可选，值为另一个 profile 名：继承其全部设置，包括 `token` 与 merge 的文件（读取 `{extends}.yml` 而非 `{p}.yml`）；自己显式写的字段优先；未写的字段取被继承 profile 的最终值（`merge` 含其默认值）；
- `extends` 只支持一层：目标必须存在、不能是自身、自身不能再写 `extends`；`default` 同样可写 `extends`，也可被继承；
- 继承来的 token 与被继承者共用，持有该 token 可分别以两个 profile 名访问；吊销被继承者的 token 会同时影响未自写 token 的继承者；
- 重写 URL 中的 `p` 始终使用 profile 自己的名字；
- 未配置 `default` 则不带 `p` 的请求一律拒绝。

## 3. HTTP 接口

| 方法 | 路径 | 说明 |
|---|---|---|
| GET | `/sub?token=..&p=..` | 返回 merge + 重写后的配置 |
| GET | `/provider/{kind}/{name}?token=..&p=..` | 透传 provider 原始内容；`kind` ∈ `rule` / `proxy` |
| GET | `/healthz` | 存活检查，无需 token |

### 3.1 鉴权

1. 缺少 `token` → 401。
2. `p` 缺省视为 `default`；`p` 不符合 profile 名格式 → 400（先于 token 校验）。
3. 按 `p` 找到 profile，以常量时间比较其 token；profile 不存在或 token 不符 → 403（不区分两者）。profile 名不视为机密（会出现在订阅 URL 中），不防时序探测。

`/provider` 与 `/sub` 使用同一套鉴权，重写出的 URL 自带当前 profile 的 token。

## 4. 配置处理流程

`/sub` 与 `/provider` 共用同一条流水线，得到 **resolved config**（所有 provider url 均为绝对地址）：

```
load base ──► expand `<<` ──► resolve provider urls (相对 base 位置)
                                         │
                          profile.merge == false ? ──► 是：跳过，不发起任何 profile 文件请求
                                         │ 否
load {root}.yml ──► expand `<<` ──► resolve provider urls (相对 profile 文件位置)
                                         │
                                   merge(base, profile)
                                         │
                                  resolved config
                     ┌───────────────────┴───────────────────┐
            /sub: 重写 url 为本服务地址并输出       /provider: 按 name 查找 url 并拉取
```

先 resolve 再 merge 的原因：profile 只覆盖某个 provider 的 `interval` 等字段时，`url` 保持 base 中解析好的地址；profile 覆盖 `url` 时，按 profile 文件位置解析。

`merge: false` 的 profile 与未 merge 的 `default` 输出内容相同，区别仅在于 token 与重写 URL 中的 `p`，便于独立发放、独立吊销。同理，`extends` 同一 profile 的多个 profile 输出相同；各自写 token 即可独立吊销。

### 4.1 加载 Source

```rust
enum Source {
    Local(PathBuf),
    Remote(Url),
}
```

- base config：`base-config`。
- profile：`{profile-dir}/{root}.yml`，仅当该 profile `merge` 为 `true` 时加载；`root` 为 `extends` 目标，未写 `extends` 时为 `p` 本身；在线时即 `Url::join("{root}.yml")`。
- 文件不存在 / 上游 404 → 返回 404；其他上游错误 → 502。
- Remote 的 base/profile 按 URL 做内存缓存（TTL = `cache-ttl`），缓存内容为 body 及第 6 节列出的透传响应头。
- 拉取 base/profile 时使用 `user-agent`。

### 4.2 YAML 解析

- 使用 `serde_yaml_ng`，`Value` 内部为有序 map，保持 key 顺序。
- 解析后展开 `<<: *anchor`：输出时锚点会丢失，必须先展开。不直接用 `Value::apply_merge()`：它用 `swap_remove` 删除 `<<` 会打乱 key 顺序，且不展开嵌套在合并源里的 `<<`；自实现版本把合并进来的 key 放在 `<<` 原位置，显式 key 优先。
- 输出不保留注释和锚点（已知限制）。

### 4.3 Provider url 解析（resolve）

只处理顶层 `rule-providers`、`proxy-providers` 中每个 provider 的 **`url` 字段**（字符串）。没有 `url` 的 provider（`type: file` / `inline`）、`health-check.url`、`path` 一律不动。

| url 形式 | 文档来自 Remote | 文档来自 Local |
|---|---|---|
| `http(s)://...` | 原样 | 原样 |
| 相对路径 | `Url::join` 拼接 | 相对文档所在目录拼接为本地文件 |
| 其他（绝对路径、`file://` 等） | 400/500 拒绝 | 拒绝 |

本地相对路径的安全约束：拼接后 canonicalize，必须位于该文档所在目录（canonicalize 后）之内，否则拒绝，防止 `../` 穿越。该检查在请求 `/provider` 时执行，文件不存在 → 404。

### 4.4 Merge 规则

设 base 为 B，profile 为 P：

1. **特殊键**：P 顶层形如 `prepend-<key>` / `append-<key>` 的键先摘出，不参与深度合并。
2. **深度合并**：P 其余键合并进 B——
   - map + map → 递归合并；
   - 其余情况（数组、标量、类型不一致、`null`）→ P 的值整体覆盖。
3. **前后插入**：对每个 `<key>`，结果 = `prepend-<key>` + 合并后的 `<key>` + `append-<key>`。
   - 合并后 `<key>` 不存在视为空数组；
   - 合并后 `<key>` 或特殊键的值不是数组 → 500。
   - 仅作用于顶层键，例如 `prepend-rules`、`append-proxies`、`prepend-proxy-groups`。

示例：

```yaml
# work.yml
mode: rule
dns:
  enhanced-mode: fake-ip      # 深度合并进 base 的 dns
prepend-rules:
  - DOMAIN-SUFFIX,corp.example.com,DIRECT
rule-providers:
  corp:                       # 新增 provider，url 相对 work.yml 解析
    type: http
    behavior: domain
    url: ./corp.yaml
```

### 4.5 重写（仅 `/sub`）

对 resolved config 中每个带 `url` 的 provider：

```
url: {public-url}/provider/{rule|proxy}/{percent-encode(name)}?token={token}[&p={p}]
```

`p` 为 `default` 时省略。provider 的其他字段原样保留。

## 5. `/provider` 行为

1. 鉴权 → 跑流水线得到 resolved config。
2. 在 `rule-providers`（kind=rule）或 `proxy-providers`（kind=proxy）中按 `name` 查找；不存在或无 `url` → 404。
3. 拉取：
   - Remote：转发客户端的 `User-Agent`，流式透传 body，不缓存；上游非 2xx 或网络错误 → 502；超时 30s。
   - Local：执行 4.3 的穿越检查后读取文件返回。

## 6. 响应头

- `/sub`：`Content-Type: text/yaml; charset=utf-8`；base 为 Remote 时透传其 `subscription-userinfo`、`profile-update-interval`、`content-disposition`。
- `/provider`：透传上游 `content-type`、`subscription-userinfo`、`profile-update-interval`、`content-disposition`。

## 7. 错误与日志

| 状态码 | 场景 |
|---|---|
| 400 | `p` 名不合法；provider url 形式不支持 |
| 401 | 缺少 token |
| 403 | token 无效；`p` 与 token 不匹配 |
| 404 | profile 文件不存在；provider 不存在；本地 provider 文件不存在 |
| 500 | YAML 解析失败；merge 类型错误 |
| 502 | 上游拉取失败 |

- 响应体只给简短文字，**不得包含任何原始 URL 或本地路径**；细节写服务端日志。
- 访问日志只记录 method、path、请求的 profile 名（`p`，缺省为 `default`）、状态码与耗时，不记录 query string（避免 token 进日志）；认证失败也记录 profile，但 `p` 不符合 profile 名格式时不记录。

## 8. 技术选型

| 用途 | crate |
|---|---|
| HTTP 服务 | `axum`、`tokio` |
| HTTP 客户端 | `reqwest`（`rustls-tls`、`stream`） |
| YAML | `serde_yaml_ng` |
| URL | `url` |
| 日志 | `tracing`、`tracing-subscriber` |
| 错误 | `thiserror`、`anyhow`（仅 main） |
| 常量时间比较 | `subtle` |

## 9. 模块划分

```
src/
  main.rs       # 读取 cwd/config.yml、初始化、启动服务
  config.rs     # 服务配置结构、默认值、profiles 校验、鉴权（常量时间 token 比较）
  source.rs     # Source、相对地址解析、穿越检查、本地/远程读取、TTL 缓存
  merge.rs      # 深度合并 + prepend/append
  pipeline.rs   # 加载 → 展开 → resolve → merge，产出 resolved config
  rewrite.rs    # provider url 重写
  server.rs     # axum 路由、鉴权、响应头透传
  error.rs      # AppError -> HTTP 状态码
```

## 10. 测试

- `merge`：map 递归、数组替换、类型冲突覆盖、prepend/append、目标非数组报错。
- `source`：Remote 相对 join、Local 相对拼接、`../` 穿越拒绝、非法 url 形式拒绝。
- `config`：非法名 / 无 `extends` 且缺 token / `extends` 目标不存在、指向自身或多层继承时启动失败；`merge` 默认值（`default` 为 `false`）与 `extends` 继承（含 token）、自身字段优先；共用 token 时按 `p` 区分 profile；`p` 不匹配 403。
- `pipeline`：`merge: false` 的 profile 不发起 `{p}.yml` 读取（mock 上游计数为 0）；`extends` 的 profile 读取被继承者的文件。
- 集成测试：本地 base + profile + 本地 provider 文件，以及用本地 axum 起的 mock 上游，验证 `/sub` 输出不含原始 URL、`/provider` 透传内容与 UA/响应头。
