# RYKEN-X3
一款USB Meter设备的上位机，配合官方固件，已完成各类功能配置。点击下载，安装后即可使用。
https://github.com/12-yuba/RYKEN-X3/releases
请选择最新版本，如有更新情况下。
# 实时曲线
已支持曲线记录**1/10/50/100/200/MAX**多采样。自由导入导出曲线，导入曲线弹出窗口用于独立交互。
测量功能：曲线范围内点击两次即可选取查看范围，弹出弹窗查看范围内具体数据<img width="690" height="540" alt="image" src="https://github.com/user-attachments/assets/ad9e5ae3-9930-4ab6-9ab4-c02d0b84864f" />

复位视图用于快捷恢复视图完整预览；绘制设置用于启动功率曲线投影，调整曲线偏移防止曲线重叠。

数据线电压值独享曲线分区，鼠标自由选点查看，同步主轨曲线，缩放亦同步。<img width="1720" height="136" alt="image" src="https://github.com/user-attachments/assets/01bd41b6-1e99-4ff2-b9b0-94fd88313c63" />

# 协议诱骗
支持调用机内预设ZIMI 50*5信息，可读取机内主动复制保存的信息，选择并使用，用于您的诱骗功能。<img width="505" height="369" alt="image" src="https://github.com/user-attachments/assets/31a32190-5f2a-45cc-879f-a4b328ce1bc1" />

启动诱骗后，协议诱骗卡片项将转为红色闪烁状态“诱骗正在运行中”。固定档点击卡片即可下发诱骗命令，**PPS/AVS**等则需手动右侧选择调压，点击下发命令，电压值自动定位至数值最接近档位。点击停止诱骗则退出。
现已支持**PD3.2、私有加密PPS、QC、UFCS、VFCP、SCP、FCP、AFC、SVOOC等主流快充协议**

# 报文分析
**已支持PD/UFCS**，均可直接抓包解析；SCP/SVOOC不可用。**抓包解析为世界上最人性化设置**
<img width="420" height="265" alt="image" src="https://github.com/user-attachments/assets/cb269ec3-0b95-4c0e-b774-e75e8b80a789" /><img width="420" height="265" alt="image" src="https://github.com/user-attachments/assets/7354a94e-efa8-4631-871a-a246c63b5b8a" />
<img width="554" height="117" alt="image" src="https://github.com/user-attachments/assets/0ecc8da9-4bf8-46c5-9ad4-90f7b1a4f602" />
<img width="430" height="71" alt="image" src="https://github.com/user-attachments/assets/9eaa60ef-b55c-4ab7-8d87-1d2223104ba2" />
<img width="271" height="84" alt="image" src="https://github.com/user-attachments/assets/b40068ab-454d-4932-bd9d-115ce3620b7c" />

由于PD解析问题，可能部分解析不完整，后续进行更新补足。

# 协议检测
得益于 **RKX3** 的能力，在自动模式下，可以一次性测出支持：*小米私有快充、SPR AVS、EPR*下协议具体档位。左图来自酷态科15ULTRA充电宝，右图来自小米P25新国标。图片用于展示参考。上位机支持快捷查看具体档位/电压电流范围。同时可导出***检测结果协议图片***，图片内协议排版为准自适应，用于适配不同充电器布局。防止因充电器PD协议条目过多，导致图片比例不当，影响查看。

<img width="350" height="420" alt="image" src="https://github.com/user-attachments/assets/d6cab4bb-9742-4393-8be3-e625462596fd" /><img width="350" height="420" alt="image" src="https://github.com/user-attachments/assets/c9ca62b7-b0b3-4142-a4f0-238be0b83fa4" />
<img width="900" height="502" alt="image" src="https://github.com/user-attachments/assets/79839ac2-bfd0-4843-a0e1-6f99ce016ba5" />

# 源码

本仓库 `main` 分支包含 RYKEN-X3 上位机完整源码（Rust + Slint，v0.1.2）：

| crate | 说明 |
|---|---|
| `rkx3-core` | USB PD 功率表协议核心（帧 / 测量 / 信息 / PD 对象 / 档位表） |
| `rkx3-hid` | Windows HID 传输层，零第三方依赖，直接绑 SetupAPI / hid.dll |
| `rkx3-app` | 业务状态层：连接状态机 / 心跳看门狗 / 记录积分 / 丢帧统计 |
| `rkx3-ui` | 桌面界面（Slint）：实时曲线 / 诱骗 / 检测 / 报文 / 设置 |
| `rkx3-cli` | 协议命令行工具：回放报文、校验 CRC、组帧 |

构建：`cargo build --release`（产物 `target/release/RYKEN-X3.exe`）。Windows 构建需要资源编译器 `rc`（MSVC 开发者命令行）或 `windres`（GNU 工具链）。

# 许可证

本项目采用 [GNU General Public License v3.0 or later](LICENSE)（GPL-3.0-or-later）开源。

```
RYKEN-X3  Copyright (C) 2026  12-yuba

This program is free software: you can redistribute it and/or modify
it under the terms of the GNU General Public License as published by
the Free Software Foundation, either version 3 of the License, or
(at your option) any later version.

This program is distributed in the hope that it will be useful,
but WITHOUT ANY WARRANTY; without even the implied warranty of
MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
GNU General Public License for more details.

You should have received a copy of the GNU General Public License
along with this program.  If not, see <https://www.gnu.org/licenses/>.
```

> 第三方字体声明：`rkx3-ui/resources/` 内的字体文件「黑糖话梅 / Black Sugar Plum Candy」（文件名为 `Roboto-Regular.ttf`）按 [SIL Open Font License 1.1](rkx3-ui/resources/OFL.txt) 独立授权，不适用本项目的 GPL-3.0-or-later。
