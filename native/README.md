# HWDash 原生前端（迁移分支）

Rust 原生 Win32 + Direct2D/DirectWrite + DirectComposition 前端，
替换 Tauri/WebView2/React。C# sidecar、PresentMon、PawnIO 链路不变。
契约与验收状态见 `docs/migration/contracts.md`，基线见 `docs/migration/baseline.md`。

## 构建（Windows）

```powershell
cd native
cargo build --release --target x86_64-pc-windows-msvc
```

产物 `target\x86_64-pc-windows-msvc\release\hwdash-native.exe`，
需与 `hwdash-sidecar.exe`、`PresentMon64.exe` 同目录运行（管理员权限）。

完整打包（sidecar 自包含发布 + NSIS perMachine 安装包）：

```powershell
powershell -ExecutionPolicy Bypass -File .\native\build-release.ps1
```

## 开发验证（任意平台）

```bash
cd native
cargo test                                        # 配置/数据/几何/布局单元测试
cargo check --target x86_64-pc-windows-msvc       # Windows 代码交叉检查
```

## 模块

| 文件 | 职责 |
|---|---|
| `src/contract.rs` | 第 0 波冻结契约：设置/窗口状态/硬件快照/应用状态 |
| `src/render.rs` | D3D11→交换链→Direct2D/DirectWrite→DirectComposition |
| `src/window.rs` | 显示器枚举、吸附/限位几何、托盘 |
| `src/data.rs` | sidecar 守护、500ms 单飞轮询、天气 |
| `src/config.rs` | 三份 JSON 原子写、损坏备份、三方合并 |
| `src/cards.rs` | 主题、布局、全部卡片绘制 |
| `src/settings_ui.rs` | 设置界面自绘控件与草稿状态机 |
| `src/app_win.rs` | 单实例、窗口过程、拖动/分离/贴附、菜单、退出清理 |

旧 Tauri 入口在验收通过前保留（`src/` + `src-tauri/`），不要在本分支删除。
