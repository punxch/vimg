# Gridthumb 控制面板

在 Windows 或 macOS 上查看 Yazi 的视频预览队列。窗口和系统托盘共用同一份服务状态。

## 启动

将 `gridthumb-desktop` 与同一版本的 `gridthumb` 放在同一目录，Windows 下两个文件都带 `.exe`。确保 `ya` 与正在使用的 Yazi 版本匹配，能从 PATH 找到，或使用 `--ya` 指定绝对路径。将 FFmpeg 和 FFprobe 放在 `gridthumb` 旁的 `fallback/` 目录或 PATH 中。

先结束单独运行的 `gridthumb serve`，再启动桌面程序。桌面程序只管理自己启动的 DDS 服务，已有实例占用服务锁时会显示离线。解除占用后点「重启」。RustyFiles 自己启动的 HTTP 预览服务独立运行。

```text
gridthumb-desktop [--tray] [--jobs 1..10] [--gridthumb PATH] [--ya PATH]
```

- 默认打开面板，并发数为 1。`--tray` 只显示托盘图标。托盘初始化失败时仍会打开窗口。
- Yazi 未运行时，服务会定期尝试连接。启动 Yazi 后可在底栏确认连接状态和进程号。
- 关闭窗口或点「收起到托盘」后服务继续运行。用托盘图标或菜单中的「打开控制面板」返回。面板底部的「…」也能打开同一个原生菜单。

## 队列与操作

处理中和排队中的任务合计最多 10 个。「最近记录」保留当前服务的最后 20 条处理结果，包括用时和失败信息。

| 操作 | 对任务的影响 |
| --- | --- |
| 暂停调度 | 已开始的任务继续执行。新任务仍可入队，恢复后再开始处理。 |
| 停止接收新任务 | 拒绝后续请求，保留已接收的任务。可以同时暂停调度。 |
| 重启服务 | 停止当前服务、清空任务与记录，保留调度和接收开关。 |
| 退出 Gridthumb | 停止桌面程序及其 DDS 服务。 |

队列中有任务时，重启或退出会打开确认提示。要处理完积压的任务，可先关闭接收、恢复调度，等队列清空再退出。

## 从源码构建

在仓库根目录运行。桌面端是独立的 Cargo 工作区，依赖 [GPUI Kit](https://github.com/longbridge/gpui-kit) 1.0.0，使用 `gpui-pre` 后端。构建命令行服务时无需图形依赖。

```sh
cargo build --release --locked --bin gridthumb
cargo +1.100.0 build --release --locked --manifest-path desktop/Cargo.toml
```

默认产物分别在 `target/release/` 和 `desktop/target/release/`。可用 `--gridthumb` 直接指定前者的可执行文件。macOS 构建需要 Xcode 和 Metal 工具。若 `gpui_platform_apple 0.3.0` 的构建脚本在执行嵌套的 `cargo metadata` 时失败，可在专用临时 `CARGO_HOME` 内，将同一 registry 源码目录中的 `gpui-0.3.0` 链接为兄弟目录 `gpui`，再用相同的环境重试。不要覆盖已有目录。

## 回归检查

```sh
cargo test --locked --test managed
cargo test --locked --test managed -- --ignored --test-threads=1
cargo +1.100.0 test --locked --manifest-path desktop/Cargo.toml
```

第二条命令需要 FFmpeg 和 FFprobe。实测窗口时，先暂停再从 Yazi 提交预览，确认无需调整窗口大小就能看到任务。关闭接收后再提交另一条，确认队列没有增加。收起并重新打开窗口，取消一次重启，恢复调度，检查第一条任务进入最近记录。最后通过托盘重启，检查进程号变更、开关保留，退出后确认服务已停止。

应用图标改编自 [Phosphor Film Strip Fill](assets/README.md)。分发时保留 [Phosphor 许可](assets/PHOSPHOR-LICENSE)和 [Lucide 图标许可](assets/LUCIDE-LICENSE)。
