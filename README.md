# OBS LAN Display Server (Rust)

超低延迟（局域网 `<80ms`）的 OBS 画面无线推流桌面服务端，无需安装虚拟显示器驱动。配套 Flutter 手机客户端仓库：[wzsg/obs-lan-display-app](https://github.com/wzsg/obs-lan-display-app)。

## 核心特性

- **纯原生 mDNS 自动广播 (`mdns-sd`)**：在局域网自动注册 `_obsdisplay._tcp.local.` 服务，手机打开配套 App 即可零配置自动发现并连接（在 Windows 上无需安装 Apple Bonjour）。
- **OBS WHIP 原生接入 (`POST /whip`)**：直接对接 OBS Studio 30.0+ 内置的 WHIP (WebRTC) 推流，无需任何 OBS 第三方插件。
- **WHEP 零转码极速分发 (`POST /whep`)**：RTP 视频包零拷贝直通转发，CPU 占用率接近 0%。
- **Wi-Fi 防花屏与秒开画面**：
  - 内置 WebRTC `NACK` 毫秒级丢包重传，抵御局域网 Wi-Fi 抖动。
  - 客户端接入瞬间自动向 OBS 发送 `RTCP PLI` 关键帧请求，实现点开秒出画面。
  - 内置 RTP 序列号与时间戳连续性重写（`RtpContinuity`）：OBS 随时停止再重新开播，已连接的手机端无需断开即可无缝续播。
- **自带网页预览与模拟器穿透**：浏览器可直接访问 `http://<电脑局域网IP>:8080/` 全屏预览；同时自动兼容本机 Android 模拟器 `10.0.2.2` 回环 UDP 候选穿透。
- **GitHub 后台静默自动更新 (`self-replace`)**：启动后自动检查 GitHub Releases 中的静态清单 `latest.json`，在后台静默下载对应平台的最新版二进制并校验 `SHA256`；校验就绪后只需在终端输入 `u` 回车，或在网页/手机端点击 **“立即更新”**，即可原子替换自身并无缝热重启。

## 编译与运行

```bash
cargo run --release
```

默认监听端口为 `8080`，可通过环境变量 `OBS_SERVER_PORT` 修改：

```powershell
$env:OBS_SERVER_PORT = "8080"
cargo run --release
```

> **防火墙提示**：首次在 Windows 上运行时，请允许程序通过 Windows Defender 防火墙（勾选专用网络与公用网络），以便局域网手机发现并建立 WebRTC UDP 连接。

## OBS Studio 推流设置

1. 打开 **OBS Studio (30.0+)** $\rightarrow$ **设置** $\rightarrow$ **直播**：
   - **服务**：`WHIP`
   - **服务器**：`http://127.0.0.1:8080/whip`
   - **Bearer 令牌**：留空
2. **设置** $\rightarrow$ **输出（高级模式）**：
   - **关键帧间隔**：`1 s`
   - **最大 B 帧**：`0`（关闭 B 帧可消除解码重排延迟；x264 建议开启 `tune=zerolatency`，NVENC 建议选择超低延迟调优）
3. 点击 **开始直播**。

### 无 OBS 快速测试

若本机安装了支持 WHIP muxer 的 FFmpeg（7.1+），可直接运行测试脚本推送 60fps 动态彩条流：

```powershell
.\push-test-stream.ps1
```

## HTTP 接口说明

| 路径 | 方法 | 说明 |
| --- | --- | --- |
| `/` | `GET` | 内置零依赖 WebRTC 网页全屏播放器 |
| `/api/info` | `GET` | 服务状态、局域网 IP、当前推流状态与在线观看端数量 JSON |
| `/whip` | `POST` | OBS WHIP 推流 SDP 握手入口 (`application/sdp`) |
| `/whep` | `POST` | 手机 App / 播放器 WHEP 拉流 SDP 握手入口 (`application/sdp`) |
