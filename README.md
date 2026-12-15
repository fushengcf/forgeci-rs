# ForgeCI (Rust) — 局域网自建 GitHub 持续构建服务

> 一台局域网机器：**监听 GitHub 推送 → 自动构建 → 产物发布到 GitHub Releases**。
> 用本地算力替代 GitHub Actions 的付费额度，自托管构建**不消耗任何 Actions 分钟数**。
>
> 这是原 Python 单文件版的 **Rust 1:1 重写**：行为、配置格式、`state.json`、`.forgeci.json`、
> Web API 与 URL 完全兼容，可以把现有 Python 部署无缝替换。

## 为什么自研

| 方案 | 无公网的内网机器 | 问题 |
|---|---|---|
| Woodpecker / Drone / Gitea Actions | ❌ | 依赖 GitHub webhook 回调，无法穿过 NAT 触达内网 |
| Jenkins | ✅ | JVM + 大量插件 + 持续安全维护，每仓库要写 pipeline |
| GitHub self-hosted runner | ✅ | 个人账号没有 org，每仓库注册 runner + 写 workflow |
| **ForgeCI** | ✅ | 主动出站轮询（零公网暴露），按文件特征自动识别项目类型 |

## 架构

```
┌──────────┐   每 poll_interval 秒轮询（出站 HTTPS）    ┌────────────────────┐
│  GitHub  │ ◄─────────────────────────────────────── │ Ubuntu 构建机       │
│ repos    │   新 commit / tag → 入队                  │ for geci.service    │
│ Releases │ ── 构建 → commit status → 上传 Release ──► │  ├ 轮询线程         │
└──────────┘                                          │  ├ worker 线程(串行) │
                                                       │  └ Web 面板 :8095   │
                                                       └────────────────────┘
```

- **技术栈**：Rust + tokio（Web/信号）+ reqwest（阻塞式 GitHub 客户端）+ axum（面板）+ serde。
  构建/轮询跑在普通 std 线程上，与 Python 版并发模型一致；只依赖一个二进制，无需 Python 运行时。
- **触发**：默认分支新 commit、新 tag（tag 构建用 tag 名、非预发布）。
- **识别**（优先级）：`pubspec.yaml`→flutter、`package.json`→node、`Cargo.toml`→rust、
  `go.mod`→go、`pom.xml`→maven、`settings.gradle`+`app/`→android、其余 gradle→java-gradle；
  仓库根放 `.forgeci.json` 可完全自定义。
- **Release**：分支构建发布为预发布 `ci-<sha7>`（自动清理旧的，默认保留 10 个）；
  tag 构建发布为该 tag 的正式 Release；同一 commit 的 tag 构建会**复用** `ci-<sha7>` 的产物，跳过重复编译。
- **状态回写**：每个 commit 带 `forgeci/build` 的 ✅/❌ 状态（GitHub commit 页可见，可点进本机面板看日志）。

## 构建

需要 Rust 1.75+（建议用 rustup 或系统包）：

```bash
cargo build --release
# 二进制：target/release/forgeci
```

可选：`cargo build --release --target x86_64-unknown-linux-musl` 得到完全静态二进制（需 musl 工具链）。

## 部署（新机器复现步骤）

机器要求：Linux x86_64 + git + curl + tar + bash，能出网访问 GitHub；按项目类型装对应工具链。

```bash
# 1. 把二进制 + forgeci.service + install.sh + config.json + install-toolchains.sh 放同一目录
sudo bash install.sh
#    install.sh：建 forgeci 系统用户 → 装二进制 → 装工具链 → 装 systemd 服务并启动
# 2. 配置 /etc/forgeci/config.json（token 需 repo 权限）
# 3. sudo systemctl restart forgeci
```

`install-toolchains.sh` 负责装 JDK、Rust、Gradle、Flutter、Android SDK；env 文件放 `/etc/forgeci/env`
（`gradle`/pub/npm 镜像等，运行时通过 `EnvironmentFile` 注入）。

## 配置

`/etc/forgeci/config.json`（缺省值已内置，只需写想覆盖的字段）：

```jsonc
{
  "token": "gho_xxx",              // GitHub PAT（repo 权限）
  "api": "https://api.github.com", // 可改 GitHub Enterprise API 地址
  "poll_interval": 60,             // 轮询间隔秒（最小 15）
  "max_parallel": 1,               // 同时构建数（小机器建议 1）
  "build_timeout": 3600,           // 单命令超时
  "workdir": "/var/lib/forgeci",
  "keep_builds": 5,                // 每仓库保留的产物目录数
  "release_keep": 10,              // 每仓库保留的 ci-* 自动 Release 数
  "cache_idle_hours": 24,          // 同一项目超过 N 小时没打包就清缓存
                                   // （cargo-target/work/artifacts；日志与 Release 保留；0=关闭）
  "build_on_start": false,         // 首次启动是否立即构建积压 commit
  "discover": { "mode": "manual", "topics": ["forgeci"], "exclude": [] },
  "repos": ["fushengcf/demo-flutter"],
  "web": { "enabled": true, "host": "0.0.0.0", "port": 8095, "token": "随机串" }
}
```

**仓库发现三模式**（`discover.mode`）：
- `manual`：只构建 `repos` 列表（默认）。
- `all`：名下所有非 fork、非 archived 仓库。
- `topics`：只构建打了指定 topic 的仓库（给仓库加 topic 即接入）。

**仓库级覆盖**：仓库根放 `.forgeci.json`：
```jsonc
{
  "skip": false,
  "type": "flutter",               // 强制项目类型
  "build": ["make all"],           // 自定义构建命令（自动 type=custom）
  "artifacts": ["out/*.bin"],      // 自定义产物 glob
  "env": { "FOO": "bar" },
  "timeout": 3600,
  "no_reuse": false,               // tag 构建是否禁用产物复用
  "release": {
    "tag": "auto",                 // auto=ci-<sha7> | version=从清单读 | 固定 tag
    "name": "optional name",
    "prerelease": null,            // 默认：分支 true / tag false
    "latest": false                // 是否维护滚动 ci-latest Release
  },
  "flutter": { "targets": ["apk", "aab", "web", "linux"] }
}
```

## 日常操作

| 操作 | 命令/地址 |
|---|---|
| 面板 | `http://<构建机IP>:8095` |
| 自动构建开关 | 面板每仓库旁「自动:开/关」 |
| 手动构建 | 面板「▶ 构建」，或 `POST /api/build?repo=owner/name&token=...` |
| 立即轮询 | 面板按钮，或 `POST /api/trigger?token=<web.token>` |
| 队列排序/取消 | 面板拖拽 / ✕，或 `POST /api/reorder`、`POST /api/queue/cancel` |
| 状态 JSON | `GET /api/status` |
| 服务日志 | `journalctl -u forgeci -f` |
| 构建日志 | 面板点进构建，或 `/var/lib/forgeci/logs/<owner>__<repo>/<id>.log` |

CLI：
```bash
forgeci --config /etc/forgeci/config.json            # 常驻
forgeci --config ... --once                          # 轮询一次后退出
forgeci --config ... --build owner/repo              # 立即构建指定仓库后退出（成功码 0）
forgeci --config ... --discover                      # 列出发现的仓库
```
也可通过 `RUST_LOG=debug` 打开调试日志。

## 队列语义

串行执行（可配 `max_parallel`）；同一 `仓库+类型+分支/tag` 的待构建任务被新请求命中时，
新任务**顶替**旧任务的排位；正在执行的构建不受影响；构建结束后清理 Gradle/Kotlin 守护进程防内存累积。
队列持久化到 `state.json`，重启不丢。

## 空闲缓存清理

每小时最多扫一次：某仓库最后构建时间超过 `cache_idle_hours`（默认 24h）且当前未在构建/排队时，
删除其 `cargo-target/<owner>__<repo>/`、`work/<owner>__<repo>/`、`artifacts/<owner>__<repo>/`；
**日志、`state.json`、GitHub Release 全部保留**。最后构建时间优先取 `last_build_at`，
其次构建记录，最后回退到缓存目录 mtime。设为 `0` 关闭。

## 安全

- GitHub token 存 `/etc/forgeci/config.json`（root:forgeci 640）。
- Web 面板只读无需认证、**仅建议局域网访问**；POST 接口需要 `web.token`。
- 不暴露任何公网端口：对 GitHub 全程出站轮询。
- 构建在 `forgeci` 系统用户下运行（无 sudo、无登录 shell）。

## 从 Python 版迁移

1. 停服务：`sudo systemctl stop forgeci`。
2. 备份：`sudo cp /opt/forgeci/forgeci.py /opt/forgeci/forgeci.py.bak`。
3. 装 Rust 二进制到 `/opt/forgeci/forgeci`，把 systemd `ExecStart` 改成
   `/opt/forgeci/forgeci --config /etc/forgeci/config.json`（本仓库的 `forgeci.service` 已改好）。
4. `state.json`、`config.json`、各仓库 `.forgeci.json` **无需修改**，直接复用。
5. `sudo systemctl daemon-reload && sudo systemctl restart forgeci`。

## License

MIT
