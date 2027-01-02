# 设备树硬件模型与板卡目录

Machina 完全通过设备树源码（`.dts` / `.dtsi` / `.overlay`）、板卡清单
（`board.yml`）与 SoC 清单（`soc.yml`）动态构建虚拟机，不再保留硬编码的板卡装配代码。

## 目录结构

源码仓库的 `catalog/` crate 与系统安装后的 `$PREFIX/share/machina/` 保持
完全一致的 1:1 目录结构：

```text
catalog/ (或 $PREFIX/share/machina/)
├── VERSION                      # 安装时写入，与 `machina --catalog-version` 校验
├── boards/<vendor>/<board>/
│   ├── board.yml                # 板卡元数据、SoC 列表与可选变体
│   └── <board>.dts              # 顶层板卡设备树
├── socs/<vendor>/<soc>/
│   ├── soc.yml                  # SoC 元数据与 CPU 集群定义
│   └── <soc>.dtsi               # 可复用 SoC 设备树头文件
├── include/dt-bindings/         # 设备树 C 预处理头文件
├── snippets/<name>/             # 可复用设备树片段（overlay）
└── firmware/                    # 预构建启动固件（RustSBI）
```

## 查找优先级

解析板卡、SoC、片段与固件时，`HwRoot` 按如下顺序查找：

```mermaid
flowchart LR
    C["1. -B / --board-root (递归搜索)"] --> E["2. MACHINA_BOARD_ROOT (递归搜索)"]
    E --> U["3. 用户数据目录"]
    U --> S["4. 系统 share/machina (校验 VERSION)"]
    S --> B["5. 内嵌 machina-catalog"]
```

- 通过 `-B <path[:path...]>` / `--board-root <path[:path...]>`（可重复指定，
  支持与宿主 `PATH` 相同的分隔符）传入单个工程目录或一组工程目录。Machina
  会自动递归遍历目录树，识别 `board.yml` 工程、`<name>/<name>.dts` 工程目录
  及独立 `.dts` 文件，并全部注册到 `-M` 板卡列表中。
- 传入 `--isolated` 可忽略环境变量、用户目录与系统目录，仅使用显式
  `-B` / `--board-root` 与内嵌目录。
- 当系统目录的 `VERSION` 与当前二进制的 `machina --catalog-version` 不一致时，
  会自动跳过旧版系统目录并回退到内嵌目录。

## 板卡工程用法

通过 `-B` / `--board-root`（或 `MACHINA_BOARD_ROOT`）指定一个或多个工程搜索
路径，使用 `-M ?` 列出已识别的板卡名称，再使用 `-M <board>` 按名称启动：

```bash
# 递归扫描单个或一组工程路径并列出板卡名称
machina -B ./my-projects -M ?
machina -B ./samples:./vendor-boards -M ?

# 按板卡名称直接启动
machina -B ./samples:./vendor-boards -M my-board -kernel app.elf

# 导出内置板卡作为定制模板
machina --export-board riscv64-ref ./my-projects/my-board

# 查看生效的搜索路径与已注册板卡
machina -B ./my-projects --list-roots
machina -B ./my-projects --list-boards
```

当选中工程目录中的板卡时，Machina 会自动识别并按顺序叠加：
1. `project.overlay`（存在时优先叠加）
2. `overlays/`（回退至 `boards/`）下最精确匹配的一份目标 overlay：
   - `<board>_<soc>_<variant>.overlay`
   - `<board>_<soc>.overlay`
   - `<board>.overlay`
3. 若上述文件均不存在，则回退查找 `app.overlay`

命令行显式传入的 `--overlay <file>` 与 `--snippet <name>` 会叠加在自动发现的
工程 overlay 之后。借助 `--overlay` 可在不修改内置板卡文件的前提下，将任意外设
节点替换为可配置的 `machina,fault-stub` 故障桩设备以进行故障注入与 MMIO 追踪，
详见[仿真验证、可观测性与多机建模指南](verification-and-modeling.md)。

## 系统安装

```bash
just PREFIX=/usr/local install
# 或打包安装到暂存目录：
just PREFIX=/usr DESTDIR=./stage install
```

安装后可执行文件位于 `$PREFIX/bin/machina`，板卡目录与 `VERSION` 校验文件位于
`$PREFIX/share/machina/`。
