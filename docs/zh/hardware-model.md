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
    P["1. 工程目录 (-M ./dir)"] --> C["2. --board-root"]
    C --> E["3. MACHINA_BOARD_ROOT"]
    E --> U["4. 用户数据目录"]
    U --> S["5. 系统 share/machina (校验 VERSION)"]
    S --> B["6. 内嵌 machina-catalog"]
```

- 传入 `--isolated` 可忽略环境变量、用户目录与系统目录，仅使用显式
  `--board-root` 与内嵌目录。
- 当系统目录的 `VERSION` 与当前二进制的 `machina --catalog-version` 不一致时，
  会自动跳过旧版系统目录并回退到内嵌目录。

## 板卡工程用法

任意包含 `board.yml` 的目录或单个 `.dts` 文件都可以直接传入 `-M` 启动：

```bash
# 直接启动自定义板卡工程目录
machina -M ./my-board -kernel app.elf

# 直接启动单个独立 .dts 文件
machina -M ./custom.dts -kernel app.elf

# 导出内置板卡作为定制模板
machina --export-board riscv64-ref ./my-board

# 查看生效的搜索路径与已注册板卡
machina --list-roots
machina --list-boards
```

当 `-M` 指向工程目录时，Machina 会自动识别并按顺序叠加：
1. `project.overlay`（存在时优先叠加）
2. `overlays/`（回退至 `boards/`）下最精确匹配的一份目标 overlay：
   - `<board>_<soc>_<variant>.overlay`
   - `<board>_<soc>.overlay`
   - `<board>.overlay`
3. 若上述文件均不存在，则回退查找 `app.overlay`

命令行显式传入的 `--overlay <file>` 与 `--snippet <name>` 会叠加在自动发现的
工程 overlay 之后。

## 系统安装

```bash
just PREFIX=/usr/local install
# 或打包安装到暂存目录：
just PREFIX=/usr DESTDIR=./stage install
```

安装后可执行文件位于 `$PREFIX/bin/machina`，板卡目录与 `VERSION` 校验文件位于
`$PREFIX/share/machina/`。
