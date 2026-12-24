# 移植到其他硬件

HWDash 当前只承诺覆盖作者机器的硬件类型：AMD Zen CPU、NVIDIA GPU、
主板 SuperIO IT8696E（决定与理由见 `docs/design-decisions.md` 末尾
「硬件覆盖范围」）。在其他机器上，内存、网卡、硬盘、帧指标等
Windows API / ETW 路径通常照常工作；未覆盖的 CPU/GPU/主板传感器
显示缺失，不编造数值。

想让它在自己的机器上读全传感器，需要按下面步骤适配。
本文是手动流程；不想手动的，文末有一段可直接丢给 AI 的 prompt。
**适配成功欢迎提 PR 回主线**，让同硬件的人开箱可用；增加皮肤/换
前端同样欢迎 PR，见 [docs/skins.md](skins.md)。

## 第一步：先跑诊断，看清缺什么

1. 从 [Releases](https://github.com/0xSynt4x/HWDash/releases/latest)
   下载便携包，解压，运行一次 `HWDash.exe`，在设置里打开
   「内核传感器」开关（驱动缺失时会自动静默安装 PawnIO）。
2. 在 exe 同目录以管理员身份运行诊断：

   ```powershell
   .\HWDash.exe --diag
   ```

   生成 `diag.txt`，含主板/SuperIO 探测、GPU 识别与原始返回值、
   帧指标事件计数、内存归因、单轮采集耗时。硬盘温度路径有问题时
   再跑 `.\HWDash.exe --diag-disks`（生成 `diag-disks.txt`）。
3. 对照覆盖表确认缺口：

   | 部件 | 已覆盖 | 未覆盖时的表现 |
   | --- | --- | --- |
   | CPU | AMD Zen（SMN/SMU 表精确匹配） | Intel：温度/电压/功耗缺失，负载/频率仍有 |
   | GPU | NVIDIA（NVAPI + NVML） | AMD/Intel：GPU 键全为 `0` |
   | 主板 | IT8696E（CHIP/VRM/电压/双风扇） | 其他 SuperIO：主板键显示 `--`，VCPU 可能回退 SMU |
   | 内存条温度 | DDR5 SPD5118 / DDR4 TSOD（SMBus） | 控制器不匹配时 `TDIMM1..4` 为空 |
   | 网卡/硬盘/帧指标 | Windows API / 存储 IOCTL / ETW | 一般与品牌无关，异常先看 diag |

4. 记录你的硬件型号：CPU 型号与步进、GPU 型号、主板型号与
   SuperIO 芯片（用 HWiNFO 看传感器树确认芯片名，不要只看主板
   宣传名）。适配只认芯片 ID 与表版本，不认整机/主板型号。

## 第二步：按缺口选数据路径

### Intel CPU

- 路径：PawnIO 的 IntelMSR 模块（上游 PawnIO.Modules 的官方签名
  模块，与现有 AMD 模块同渠道获取）。温度读温度 MSR，功耗读
  RAPL 能量计数器差分，电压读 VID 相关 MSR；寄存器定义与单位
  换算参考 LibreHardwareMonitor 的 Intel CPU 实现（只参考接口与
  寄存器事实，不复制 AGPL 代码）。
- 注意：RAPL 能量单位随代际变化，必须按 CPUID 家族/型号选单位；
  温度的 TjMax 偏移要从 MSR 读，不要写死 100°C。未知代际宁可
  显示缺失，不套相邻代际布局。
- 改动位置：`native/src/collector.rs` 的 PawnIO 模块嵌入区
  （`include_bytes!` 常量与函数白名单 `pawn_function_allowed`）、
  CPU 采集分支；新模块 .bin 放 `native/resources/pawnio/`，
  并在同目录 `NOTICE.md` 补文件名、版本与 SHA-256（LGPL 声明
  随包分发的要求不变）。

### AMD GPU

- 路径：AMD 官方 ADLX 库动态加载（运行时 `LoadLibrary`，不要
  静态链接、不要把厂商 DLL 打进包）。温度、功耗、频率、风扇、
  显存占用映射到现有 `GpuReading` 字段，键名与格式不变
  （见 `docs/contracts.md`）。
- 注意：先量常驻内存代价并记在本地改动说明里；ADLX 不存在或初始化
  失败时 GPU 键回落缺失，不影响其他采集；多 GPU 时选主卡的
  规则要写明（现有 NVIDIA 路径按 NVAPI 主卡 + PCI bus 匹配
  NVML，AMD 侧自定但须确定性）。
- 改动位置：`native/src/collector.rs` 的 GPU 读取层
  （`gpu_reading` 分发与 `GpuReading` 填充），与 NVAPI/NVML
  路径并列、互不干扰。Intel GPU 同理走 IGCL，收益低、优先级
  最后。

### 其他 SuperIO（主板温度/电压/风扇）

- 路径：继续用 PawnIO LpcIO 模块读 LPC 配置空间与硬件监控
  寄存器，每个芯片一张寄存器表：芯片 ID 判定、温度/电压/风扇
  寄存器地址、电压分压系数。寄存器事实参考 LibreHardwareMonitor
  的 SuperIO 表（只参考事实，不复制代码）。
- 注意：分压系数是板级参数不是芯片参数，同一芯片在不同主板上
  系数可能不同；系数未经实机核对的电压宁可缺失。识别只认芯片
  ID，DMI 主板字符串只作诊断，绝不作硬门控（原因见
  design-decisions「主板识别与 DMI」）。
- 改动位置：`native/src/collector.rs` 的 SuperIO 探测与读数
  （现有 IT8696E 实现旁新增芯片分支）、`--diag` 的 board 段
  输出新芯片的探测结果。

### 内存条温度（SMBus 控制器不匹配时）

- 现有路径：SmbusPIIX4（AMD）/ SmbusI801（Intel）模块 +
  SPD5118/TSOD。若你的平台 SMBus 控制器不同，先在 diag 与
  HWiNFO 里确认 DIMM 温度传感器是否存在，再决定是否加控制器
  支持；读不到就保持空串，不要用主板温度冒充。

## 第三步：验证（没有实机证据不算覆盖）

1. 构建与静态验证：

   ```powershell
   cd native
   cargo fmt --check
   cargo check --target x86_64-pc-windows-msvc
   cargo test
   cargo build --release --target x86_64-pc-windows-msvc
   ```

   新增解析逻辑（寄存器换算、表版本判定）要配单元测试，
   用 diag 抓到的原始值做样本。
2. 实机对照：与 HWiNFO 或 LibreHardwareMonitor 并排运行，
   空载与满载各看几分钟，逐项核对温度/电压/功耗/频率/风扇的
   量级与变化趋势。显示了但口径错，与缺失同等严重——对不上
   就回落缺失并记录原因，不要调系数凑数。
3. 跑 `HWDash.exe --diag` 确认新硬件被正确识别、原始返回值
   合理；把 diag 关键段与对照结论记在本地改动说明里。
4. 更新文档：README 硬件覆盖表、`docs/contracts.md` 的覆盖与
   降级段、`docs/acceptance.md` 的已验证清单、`CHANGELOG.md`
   的 Unreleased 条目。覆盖表只写实机验证过的型号范围。

适配验证通过后欢迎提 PR 回主线：PR 里附 `--diag` 关键段、与
HWiNFO 并排对照的结论（空载/满载）、新增依赖或厂商库的常驻内存
代价；覆盖表只写你实机验证过的范围。只在自己机器上用、不想提
PR 的，本地副本照常可用，不受影响。

## 不可违背的设计规范

适配时以下规范不许破例，完整版见 `docs/design-decisions.md`：

- **零落盘**：平时不写磁盘；仅报错往 exe 同目录
  `hwdash-error.log` 写一行，配置只在退出/用户操作时写 exe 同目录 `config/`
  同目录三份 JSON，不写 AppData/注册表。例外只有用户主动跑
  `--diag` 和打开内核传感器开关时临时释放 PawnIO 安装器。
- **2Hz 上限**：周期行为不超过 2Hz；硬件采集 500ms 一轮，
  降 CPU 靠减少每轮重复开销，不降采样 Hz、不加高频轮询；
  低频任务用条件变量睡到下一拍（天气 10 分钟查一次）。
- **机械盘保护**：机械硬盘只在启动时读一次，之后双击存储
  卡片才刷新，平时零周期读取；SSD/NVMe 才周期读。新增存储
  读取不得绕过这条。
- **传感器不编造**：未知芯片/表版本/驱动缺失时显示缺失；
  不套相邻型号布局、不写死偏移、不拿其他传感器冒充。
  已承诺覆盖的传感器不许用 `--` 占位交付。
- **PawnIO 开关**：驱动只在用户打开「内核传感器」开关时
  静默安装，不首次运行自动装；关闭开关停用采集不卸载驱动。
  PawnIO 模块只调用只读入口，函数白名单不得放宽到写操作
  （现有 SuperIO 索引口写除外，那是读寄存器的必要步骤）。
- **数据契约**：快照键名、键序、格式以 `docs/contracts.md`
  为准（含 `SFREEVEM` 历史拼写），新硬件只填已有键，
  不新造字段。
- **软件渲染**：Direct2D 软件光栅、显存占用 0，不引入
  WebView2/GPU 渲染；不引入 sidecar、.NET、本地 HTTP 服务。

## 丢给 AI 的 prompt

把下面整段复制给你的 AI 编程助手，替换尖括号里的硬件信息，
并把 `--diag` 生成的 `diag.txt` 一并给它：

```text
你要在 HWDash 仓库（Rust 单 exe 的 Win32 硬件监控面板）里做硬件适配，
让我这台机器的传感器能被正确读取。我的硬件：CPU <型号>，GPU <型号>，
主板 <型号>，SuperIO 芯片 <HWiNFO 里看到的芯片名>。diag.txt 附在后面。

开工前先读：AGENTS.md、docs/design-decisions.md、docs/porting.md、
docs/contracts.md。已拍板设计不得推翻，确需改变时先说明理由和实机证据。

任务：
1. 对照 diag.txt 与 README 硬件覆盖表，列出我这台机器缺失的传感器
   和各自的数据路径（Intel CPU 走 PawnIO IntelMSR 模块；AMD GPU 走
   ADLX 动态加载；其他 SuperIO 用 PawnIO LpcIO 加寄存器表；寄存器
   事实可参考 LibreHardwareMonitor/Argus 的公开资料，但不要复制
   AGPL 代码）。先把方案、改动文件清单、内存/CPU 代价告诉我，
   我确认后再写代码。
2. 实现时遵守：快照键名/键序/格式以 docs/contracts.md 为准，只填
   已有键；未知芯片/表版本显示缺失，不套相邻型号布局、不写死
   偏移、不编造数值；识别认芯片 ID，不按 DMI 主板型号硬门控。
3. 不可违背：平时零落盘（仅报错写 hwdash-error.log 一行，配置落
   exe 同目录 `config/`）；周期行为不超过 2Hz、采集 500ms 一轮、低频任务
   条件变量睡到下一拍；机械硬盘启动读一次+双击刷新、零周期读；
   PawnIO 只在用户打开「内核传感器」开关时安装，模块只调用只读
   入口并维护函数白名单；软件渲染显存 0；不引入 sidecar/.NET/
   本地 HTTP 服务。
4. 新增 PawnIO 模块 .bin 放 native/resources/pawnio/，同步更新
   NOTICE.md（版本、SHA-256、LGPL 声明）；厂商库一律运行时动态
   加载，缺失时对应键回落缺失、不影响其他采集，并报告常驻内存
   代价。
5. 验证：cargo fmt --check、cargo check --target
   x86_64-pc-windows-msvc、cargo test 全过；新增解析逻辑配单元
   测试（用 diag 原始值做样本）。然后告诉我如何与 HWiNFO 并排
   对照空载/满载数值，我把结果和新的 diag.txt 发回给你确认；
   对不上的传感器回落缺失并记录原因，不要调系数凑数。
6. 验证通过后欢迎提 PR 回主线：准备 PR 描述——适配了什么硬件、
   diag 关键段、HWiNFO 对照结论、资源占用代价。不要改
   .github/workflows/，不要提交 target/、本地配置或个人信息。
7. 收尾更新 README 覆盖表（只写实机验证过的范围）、
   docs/contracts.md、docs/acceptance.md、CHANGELOG.md 的
   Unreleased 条目；按仓库版本约定判断是否升版。
```
