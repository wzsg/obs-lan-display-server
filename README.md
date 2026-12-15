# OBS LAN Display Desktop App (Tauri 2 + Rust)

超低延迟（局域网 `<80ms`）的 OBS 画面无线推流 **Tauri 2 桌面客户端**，无需安装任何虚拟显示器驱动。配套 Flutter 手机客户端仓库：[wzsg/obs-lan-display-app](https://github.com/wzsg/obs-lan-display-app)。

## 核心特性

- **Tauri 2 原生桌面图形控制台**：
  - 实时查看 OBS 推流状态、实时视频码率（Mbps）、累计转发包数及在线手机设备列表。
  - 一键复制 `http://127.0.0.1:8080/whip` 推流地址，内置可随时开关的低延迟本地画面预览窗。
  - 支持 **隐藏到系统托盘**（点击窗口关闭按钮保持后台静默推流）、**开机自动启动** 与 **单实例防重复打开**。
- **纯原生 mDNS 自动广播 (`mdns-sd`)**：在局域网自动注册 `_obsdisplay._tcp.local.` 服务，手机打开配套 App 即可零配置自动发现并连接（Windows 无需安装 Apple Bonjour）。
- **OBS WHIP 原生接入 + WHEP 零转码分发**：
  - 直接对接 OBS Studio 30.0+ 内置的 `WHIP` 推流，RTP 视频包零拷贝直通转发，CPU 占用率极低。
  - 内置 `NACK` 毫秒级丢包重传、`RTCP PLI` 关键帧秒开请求，以及 `RtpContinuity` 序列号/时间戳连续性重写（OBS 停止后再重新开播，手机无需重连即可无缝续播）。
- **安装包分发 + 官方 Ed25519 签名静默自动更新 (`tauri-plugin-updater`)**：
  - 提供标准 Windows **`setup.exe` (NSIS) / `.msi`**、macOS **`.dmg`**、Linux **`.deb` / `.AppImage`** 安装包。
  - 后台自动检查 GitHub Releases 中的签名清单 `latest.json` 并静默下载更新包；校验通过后在桌面窗口与手机端同时提示一键安装重启升级。

## 本地开发与打包

需要安装 **Rust 工具链** 与 **Node.js (LTS)**：

```bash
npm install

# 启动开发调试窗口
npm run dev

# 编译生产环境安装包（如 Windows setup.exe / .msi）
npm run build
```

## OBS Studio 推流设置

1. 打开 **OBS Studio (30.0+)** $\rightarrow$ **设置** $\rightarrow$ **直播**：
   - **服务**：`WHIP`
   - **服务器**：`http://127.0.0.1:8080/whip`
   - **Bearer 令牌**：留空
2. **设置** $\rightarrow$ **输出（高级模式）**：
   - **关键帧间隔**：`1 s`
   - **最大 B 帧**：`0`（关闭 B 帧可消除解码重排延迟；x264 建议开启 `tune=zerolatency`，NVENC 建议选择超低延迟调优）
3. 点击 **开始直播**。
