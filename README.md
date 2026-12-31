# ARLink · 星传

> 把自己手机、电脑、平板之间的文件传输，变回「面对面递东西」。

Mac · Windows · 安卓 三端互通。同一个 WiFi 下设备间直接传，原文件名不改、原图不压、不绕服务器、没有收费项目。

## 这版是 v2.5.8

- 🖼 **发图直接出缩略图**：聊天窗里立刻看到图，原图后台稳稳送到
- ⚡ **同 WiFi 秒达**：去掉多余握手，消息确认实测 32–84 ms，一张照片约 0.2 秒
- 📛 **联系人式设备名**：自定义好记的名字，右键 / 长按 / ✎ 都能改，所有位置同步
- 🔒 **隐私自己攥着**：只连你点头的设备，可拉黑、可移除，不会自动连进群组
- 🧾 **界面更白话**：未选设备给清楚提示，菜单可滚动，反馈就地显示
- 🆓 **永久免费**：无会员、无限速、无广告

## 技术底子

- 核心用 **Rust** 编写：内存占用小、安装包十来兆、不拖机器
- 同网段走 TCP 直连，跨网走加密 P2P 兜底，支持断点续传与文件去重
- 内置本地 AI 助手接入能力（MCP）
- 自带升级校验（密码门 + SHA256）

## 下载

| 平台 | 版本 | 地址 |
|---|---|---|
| Mac arm64 | v2.5.8 | [Releases](https://github.com/cscb603/arlink2/releases/tag/v2.5.8) |
| Windows x64 | v2.5.8 | [Releases](https://github.com/cscb603/arlink2/releases/tag/v2.5.8) |
| Android | v2.5.8 | [Releases](https://github.com/cscb603/arlink2/releases/tag/v2.5.8) |

> Mac 首次打开：右键 → 打开（未签名应用，系统第一次会拦一下）。
> Windows 首次打开：防火墙弹窗两个网络都勾允许。

## 快速开始

1. 下载解压 / 安装
2. Mac 右键打开，Win 防火墙放行
3. 双方都打开 → 同一个 WiFi 自动发现
4. 给设备起个好记的名字 → 点选对方 → 拖文件、选图片、或直接粘贴

## 分享页

`share_page/index.html` 是面向朋友圈的图文分享页（含模拟演示），可直接打开预览。

## 源码结构

- `arlink2/` — Rust 核心（传输、发现、加密、HTTP/SSE、WebUI 内嵌）
- `arlink2/webui/index.html` — 三端共用 WebUI
- `libs/` — 共享库
- `android/` — Android 壳工程
- `pack_v25.sh` / `build_release_apk.sh` — 打包脚本
