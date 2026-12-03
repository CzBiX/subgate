# subgate

为 Clash / mihomo 客户端提供订阅服务：

- 把配置中 `rule-providers`、`proxy-providers` 的 `url` 重写为本服务地址，客户端看不到原始 URL；
- 支持 profile：按 `p` 参数额外读取 `{p}.yml` 并 merge 到 base config，也可以只做访问控制；
- 每个 profile 一个 token，可单独发放、单独吊销；`extends` 的 profile 可共用被继承者的 token。

完整规格见 [DESIGN.md](DESIGN.md)。

## 快速开始

```sh
cp config.example.yml config.yml   # 按需修改 base-config 与 token
cargo run --release                # 从 cwd 读取 config.yml
```

服务没有命令行参数，启动时从当前目录读取 `config.yml`，只读一次；文件缺失或校验失败直接退出。日志级别用 `RUST_LOG` 控制，例如 `RUST_LOG=debug`。

### 预编译二进制

[Releases](https://github.com/CzBiX/subgate/releases) 提供 Linux（x86_64 / aarch64，glibc ≥ 2.35）和 macOS（x86_64 / aarch64）的 `tar.gz`，附 `.sha256` 校验文件。

### Docker

镜像发布在 `ghcr.io/czbix/subgate`，支持 `linux/amd64` 与 `linux/arm64`：`latest` / `X.Y.Z` / `X.Y` / `X` 对应正式版本，`edge` 跟随 `main`。

```sh
docker run -p 8080:8080 -v "$PWD/conf:/app" ghcr.io/czbix/subgate
# 或本地构建：docker build -t subgate .
```

`conf/` 下放 `config.yml` 以及本地 base / profile / provider 文件。容器以 uid 65532 运行，挂载的文件需要对它可读，或者加 `--user "$(id -u):$(id -g)"`。

## 配置

参见 [`config.example.yml`](config.example.yml)，字段说明见 DESIGN.md §1–§2。

| 字段 | 必填 | 默认值 | 说明 |
|---|---|---|---|
| `base-config` | 是 | | base config，本地路径或 http(s) URL |
| `listen` | 否 | `0.0.0.0:8080` | 监听地址 |
| `public-url` | 否 | 按请求的 `X-Forwarded-*` / `Host` 推导 | 对外地址，可带路径前缀 |
| `profile-dir` | 否 | base config 所在目录 | `{p}.yml` 所在目录，本地路径或 URL |
| `cache-ttl` | 否 | `60` | 在线 base/profile 缓存秒数，`0` 不缓存 |
| `user-agent` | 否 | `subgate/<version>` | 拉取 base/profile 的 UA |
| `profiles` | 否 | | profile 名 → token 字符串，或 `{ token, merge, extends }`；可混用 |

本地相对路径相对 cwd 解析。

### Profile

- `default`：不带 `p` 的请求使用；`merge` 默认 `false`，直接返回 base config，写 `merge: true` 则读取 `default.yml`。
- `merge: true`（非 `default` 的默认值）：读取 `{profile-dir}/{p}.yml` 并 merge。
- `merge: false`：不读取 `{p}.yml`，直接返回 base config，只是 token 不同。
- `extends: work`：继承 `work` 的全部设置，包括 `token` 和读取 `work.yml`；自己写的字段优先（自写 `token` 即可独立吊销）。只支持一层，`work` 自己不能再写 `extends`。

profile 文件示例（`profiles/work.yml`）：

```yaml
mode: rule
dns:
  enhanced-mode: fake-ip        # map 递归合并进 base 的 dns
prepend-rules:                  # 插到合并后 rules 的前面；append-<key> 插到后面
  - DOMAIN-SUFFIX,corp.example.com,DIRECT
rule-providers:
  corp:                         # 新增 provider，相对 url 按 work.yml 所在位置解析
    type: http
    behavior: domain
    url: ./corp.yaml
```

合并规则：map 递归合并，其他类型（数组、标量、`null`）由 profile 整体覆盖；顶层 `prepend-<key>` / `append-<key>` 在合并后插到 `<key>` 数组首尾。详见 DESIGN.md §4.4。

## 接口

| 方法 | 路径 | 说明 |
|---|---|---|
| GET | `/sub?token=..&p=..` | merge 并重写后的配置 |
| GET | `/provider/{rule\|proxy}/{name}?token=..&p=..` | 透传 provider 原始内容 |
| GET | `/healthz` | 存活检查，无需 token |

客户端订阅地址：

```
https://sub.example.com/clash/sub?token=change-me-work-token&p=work
```

`p` 缺省即 `default`。`p` 必须是持有该 token 的 profile 之一，否则返回 403。重写后的 provider url 形如：

```
{public-url}/provider/rule/{name}?token={token}&p={p}
```

provider 的原始 `url` 为相对路径时，按其所在文档（base 或 profile）的位置解析；本地文件不能通过 `../` 越出文档所在目录。

### 状态码

| 状态码 | 场景 |
|---|---|
| 400 | `p` 名不合法；provider url 形式不支持 |
| 401 | 缺少 token |
| 403 | token 无效；`p` 与 token 不匹配 |
| 404 | profile 文件、provider 或本地 provider 文件不存在 |
| 500 | YAML 解析失败；merge 类型错误 |
| 502 | 上游拉取失败 |

响应体不包含原始 URL 或本地路径，细节只写服务端日志；访问日志不记录 query string。

## 开发

```sh
cargo test
cargo clippy --all-targets
cargo fmt
```
