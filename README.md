# Skyward for Xiaomi Pad 8 (`yupei`)

> **配套主线 Linux / Ubuntu 26.04 仓库**：[Denverzzq/xiaomi-pad8-ubuntu](https://github.com/Denverzzq/xiaomi-pad8-ubuntu) · 上游 Skyward 完整功能说明：[README.zh-CN.md](README.zh-CN.md)

基于上游 [kirklin/skyward](https://github.com/kirklin/skyward)（Rust 从零编写的 Android Recovery）移植并扩展的 **小米平板 8（`yupei` / 型号 `25097RP43C` / SM8735P）** 适配版本，新增对**主线 Linux 双系统（单槽三分区 `init_boot` + `vendor_boot` + `boot` 轮换 + AVB Footer 保留）**的支持。

> [!TIP]
> **✅ 全栈实机验收通过**：
> - `recovery_a` 持久化冷启动、3200×2136 横屏显示、NT36532E THP 270° 旋转触控、电量显示、Android 17 FBE `/data` 解密、ADB 与 MTP 全部实机稳定运行。
> - **零改写 GPT 双系统实机验收通过**：100 GiB 原生 Ubuntu 26.04 LTS（Linux 7.4-rc2）与 HyperOS `OS4.0.12.0.XPZCNXM` 多次往返一键互切、冷启、休眠唤醒均验证通过。
> - GitHub Actions CI（`clippy`、`cargo test`、`cargo-ndk` 与 `Recovery for yupei` 自动打包）已打通，可直接从 release 下载自动构建好的 `yupei` 镜像[Xiaomi Pad 8 (yupei)](https://github.com/Denverzzq/skyward-pad8-main/releases/download/v0.6.1/skyward-v0.6.1-yupei-OS4.0.12.0.XPZCNXM.zip)，或按下方步骤本地构建。

---

## 适配目标与机型信息

| 项目 | 规格 |
| --- | --- |
| **机型 / 代号** | 小米平板 8（`yupei` / `25097RP43C`） |
| **SoC** | Qualcomm SM8735P（第四代骁龙 8s / `TunaP`） |
| **适配基线 ROM** | HyperOS `OS4.0.12.0.XPZCNXM`（Android 17） |
| **屏幕** | 11.2 英寸，原生 DRM `3200×2136` 横屏，`density = 440`，圆角半径 `54` |
| **触控** | Novatek NT36532E（SPI 纯 THP 模式，`touchfeature-service` + `270°` 坐标旋转） |
| **双系统目标** | Android (HyperOS) + 原生主线 Linux / Ubuntu 26.04 LTS（单 A 槽三分区轮换，**不修改 GPT 分区表**） |

---

## 相比上游 `kirklin/skyward` 的核心改动

### 1. 小米平板 8（`yupei`）机型适配
- **设备配置**：新增 `devices/yupei.toml`，对齐 `OS4.0.12.0` 原厂 `recovery.img`、横屏显示、NT36532E THP 守护服务（`vendor.xiaomi.hw.touchfeature-service`）及节点权限、`persist`/`modem` 挂载与 EFS 备份清单。
- **平板横屏触控旋转**（`crates/skyward-config`、`crates/skyward`）：在 `[touch]` 中新增可选字段 `rotation`（支持 `0 / 90 / 180 / 270`，默认 `0` 向下兼容），解决 `yupei` 竖屏触控面板与横屏 DRM 帧缓冲相差 270° 的坐标映射问题。
- **直连 TEE Weaver 识别**（`crates/skyward-programs/src/secure.rs`）：新增 `Through::Direct` 支持 `yupei` 的 `/odm/bin/hw/android.hardware.weaver`，打通 Android 17 FBE 锁屏密码解密。
- **电池属性容错**（`crates/skyward-info`）：读取可选电池 sysfs 属性时容忍 `ENODATA`，避免早期 `cycle_count` 暂未就绪导致电量信息整体失效。

### 2. 主线 Linux 双系统：单槽三分区轮换与 AVB Footer 保留
上游 Skyward 默认面向共享原厂 `vendor_boot` 的第二系统，仅轮换 `boot` 与 `init_boot`。为了在**不修改 GPT 分区表**的前提下原生运行带独立主线设备树（DTB）的 Ubuntu 26.04，本项目对 `crates/skyward-systems` 与 `crates/skyward-install` 进行了向下兼容的扩展：
- **支持可选 `vendor_boot.img`**：第二系统 `.zip` 安装包支持携带 `vendor_boot.img`（自动校验 `VNDRBOOT` v3/v4 头）；不含 `vendor_boot.img` 的原有两分区包仍 100% 向下兼容。
- **单槽三分区轮换（`init_boot → vendor_boot → boot`）**：Store 扩展至三分区（`yupei` 单槽 `200 MiB`，双缓冲 3 槽共 `600 MiB`），严格按 `init_boot → vendor_boot → boot` 顺序写入，每分区执行 `sync + drop_cache + SHA-256` 回读校验，并完整保留 `/metadata/skyward/systems.toml` 断电续传与 `Held::Rewritten` 外部篡改拦截。
- **`init_boot` AVB Footer 与属性描述符保留（`crates/skyward-systems/src/avb.rs`）**：在向 `init_boot` 追加 `/skyward/map` 时，自动剥离旧 AVB Footer、重建完整分区大小的 VBMeta 哈希页脚，并无损保留原厂 `com.android.build.init_boot.*` 属性描述符，满足 SM8735P ABL 的 Boot Image v4 启动校验要求。
- **保持不动的关键分区**：切换系统绝不触碰 `recovery`、`dtbo`、`vbmeta`、`persist`、`super`、另一槽位（`_b`）及 GPT 分区表；第二系统根文件系统与启动镜像库通过 F2FS `pin_file` + `immutable` + `FIEMAP` + `dm-linear` 驻留在 `userdata` 中，开机由 `/skyward/map` 自动映射为 `/dev/skyward-root`。

### 第二系统安装包结构（`.zip`）

| 文件 | 必需 | 说明 |
| --- | --- | --- |
| `system.toml` | 是 | 包含 `id`、`name`、`version`、`filesystem`、`init`、`minimum` |
| `boot.img` | 是 | 第二系统 Boot Image v4 内核镜像 |
| `rootfs.img` | 是 | 第二系统根文件系统镜像（如 ext4） |
| `init_boot.img` | 可选 | 自带第一阶段 initramfs 的系统提供，Skyward 会自动追加 `/skyward/map` |
| `vendor_boot.img` | 可选 | **本仓库新增**：主线 Linux 所需的独立 DTB / `vendor_boot` v4 镜像 |

---

## 构建与测试

构建环境需 Rust（按 `rust-toolchain.toml`）、`aarch64-linux-android` 目标、Android NDK r29 及 `cargo-ndk`：

```sh
# 1. 运行主机端单元测试与双端 Clippy 校验
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo ndk -t arm64-v8a --platform 30 clippy --workspace --all-targets -- -D warnings

# 2. 交叉编译 Recovery、打包工具与静态 system-init
cargo ndk -t arm64-v8a --platform 30 build --release -p skyward
cargo build --release -p skyward-pack
RUSTFLAGS="-C target-feature=+crt-static" cargo ndk -t arm64-v8a --platform 30 build --release -p skyward-system-init --target-dir target/system-init

# 3. 从小米官方 OTA 自动提取并校验 OS4.0.12.0 原厂 recovery.img（无需下载整包）
target/release/skyward-pack stock --config devices/yupei.toml --out target/stock/yupei/recovery.img

# 4. 打包最终可刷入的 Skyward Recovery 镜像
target/release/skyward-pack recovery \
  --stock target/stock/yupei/recovery.img \
  --binary target/aarch64-linux-android/release/skyward \
  --system-init target/system-init/aarch64-linux-android/release/system-init \
  --config devices/yupei.toml \
  --font resources/fonts/MiSansVF.ttf \
  --mono resources/fonts/KirkMono-Regular.ttf \
  --mono-license resources/fonts/KirkMono-OFL.txt \
  --out target/skyward-yupei-recovery.img
```

---

## 刷入与使用（需已解锁 Bootloader）

> [!CAUTION]
> 刷入前请先备份原厂 `recovery_a`、`boot_a`、`init_boot_a`、`vendor_boot_a`、`misc`、`metadata`、`persist` 与基带 EFS 分区；请勿刷写 `dtbo`、`vbmeta` 或另一槽位。

```sh
fastboot flash recovery_a skyward-yupei-recovery.img
fastboot reboot recovery
```

---

## 致谢与许可证

- 上游项目：[kirklin/skyward](https://github.com/kirklin/skyward)（全部 Recovery 架构、UI、FBE 解密与双系统框架均源自上游）
- 配套 Ubuntu 26.04 主线移植项目：[Denverzzq/xiaomi-pad8-ubuntu](https://github.com/Denverzzq/xiaomi-pad8-ubuntu)
- 许可证：沿用上游 [AGPL-3.0-or-later](LICENSE)
