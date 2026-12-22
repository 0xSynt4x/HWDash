# PawnIO.Modules（随包模块）

`AMDFamily17.bin`、`RyzenSMU.bin`、`LpcIO.bin`、`SmbusPIIX4.bin`、`SmbusI801.bin` 为 PawnIO.Modules 0.2.12 官方签名模块，
未经修改，以 `include_bytes!` 嵌入主程序（不落盘），仅调用只读入口。

- 上游：https://github.com/namazso/PawnIO.Modules （tag 0.2.12，
  commit 40a95f0c812b09f78e05b2d5aa4614cbcef67b0a）
- 许可证：LGPL-2.1-or-later，全文见同目录 `COPYING`
- 版权：Copyright (C) 2025-2026 namazso; Copyright (C) 2026 Gen Li
- 对应源码：https://github.com/namazso/PawnIO.Modules/archive/refs/tags/0.2.12.tar.gz
- SHA-256：
  - AMDFamily17.bin `dae74615761b78bdf064dfb3e136252ddcc6fc727d88f14738d0e5800d427a91`
  - RyzenSMU.bin `301d9ca397108e09f31bfbd5ac4c9bb4f352a5de68532c32db3ba7ddcde93450`
  - LpcIO.bin `b3896a1cab0d808fca31fe2ebcae045d59dac690da87b17c858bb8da357eb45e`
  - SmbusPIIX4.bin `91f9b4b1c39e3d399ce48477a89d8f6bd3e58a2241064a4daec3a1513dff56e5`
  - SmbusI801.bin `a0f7d066e7efda28c0e754c1f52dbd8dc280d388ba8575b514a80cb67490530c`

分发时须随包保留本说明与 `COPYING`（LGPL-2.1 第 6 条：显著声明 +
许可证副本 + 对应源码获取方式，上游链接即满足源码提供）。
PawnIO 驱动本体不在包内，由用户经官方安装器安装。
