# Devicetree Hardware Model & Board Catalog

Machina constructs every virtual machine directly from Devicetree sources
(`.dts` / `.dtsi` / `.overlay`), board manifests (`board.yml`), and SoC
manifests (`soc.yml`). There are no hardcoded machine assembly files.

## Catalog Layout

Both the repository `catalog/` crate and the installed system data directory
(`$PREFIX/share/machina/`) share an identical 1:1 directory layout:

```text
catalog/ (or $PREFIX/share/machina/)
├── VERSION                      # Written on install; matches `machina --catalog-version`
├── boards/<vendor>/<board>/
│   ├── board.yml                # Board metadata, SoC list, optional variants
│   └── <board>.dts              # Top-level board Devicetree
├── socs/<vendor>/<soc>/
│   ├── soc.yml                  # SoC metadata and architecture clusters
│   └── <soc>.dtsi               # Reusable SoC Devicetree include
├── include/dt-bindings/         # Shared C preprocessor headers for DTS
├── snippets/<name>/             # Reusable DTS overlay snippets
└── firmware/                    # Prebuilt boot firmware (RustSBI)
```

## Lookup Precedence

When resolving a board name, SoC include, snippet, or firmware image, `HwRoot`
searches roots in strict precedence order:

```mermaid
flowchart LR
    C["1. -B / --board-root (recursive)"] --> E["2. MACHINA_BOARD_ROOT (recursive)"]
    E --> U["3. User data dir"]
    U --> S["4. System share/machina (VERSION checked)"]
    S --> B["5. Embedded machina-catalog"]
```

- Pass `-B <path[:path...]>` / `--board-root <path[:path...]>` (repeatable;
  `PATH`-separated on host) to register one project directory or a group of
  project directories. Machina recursively searches each directory for
  `board.yml` projects, `<name>/<name>.dts` folders, and standalone `.dts`
  files, and exposes every discovered board under `-M`.
- Pass `--isolated` to skip environment, user, and system roots and run only
  with explicit `-B` / `--board-root` entries plus the embedded catalog.
- If the installed system `VERSION` file does not match `machina --catalog-version`,
  the stale system directory is ignored and Machina falls back to the embedded
  catalog.

## Project Directory Workflow

Register one or more project directories with `-B` / `--board-root` (or
`MACHINA_BOARD_ROOT`), list discovered board names with `-M ?`, and select a
board by name with `-M <board>`:

```bash
# Recursively discover boards in one or more project roots and list them
machina -B ./my-projects -M ?
machina -B ./samples:./vendor-boards -M ?

# Launch any discovered board by name
machina -B ./samples:./vendor-boards -M my-board -kernel app.elf

# Export a built-in board as a starting template
machina --export-board riscv64-ref ./my-projects/my-board

# Inspect active search roots and available boards
machina -B ./my-projects --list-roots
machina -B ./my-projects --list-boards
```

Inside a project directory, Machina automatically discovers and applies:
1. `project.overlay` (when present)
2. The most specific target overlay under `overlays/` (falling back to
   `boards/`):
   - `<board>_<soc>_<variant>.overlay`
   - `<board>_<soc>.overlay`
   - `<board>.overlay`
3. `app.overlay` (fallback when neither of the above is present)

Explicit `--overlay <file>` and `--snippet <name>` options are applied after
auto-discovered project overlays. You can also use `--overlay` to replace a
peripheral node with the configurable `machina,fault-stub` driver for fault
injection and MMIO logging without changing board files; see
[Verification, Tracing, and Multi Machine Modeling](verification-and-modeling.md)
for details.

## System Installation

```bash
just PREFIX=/usr/local install
# or staged packaging:
just PREFIX=/usr DESTDIR=./stage install
```

The install layout places the executable at `$PREFIX/bin/machina` and the
hardware catalog plus `VERSION` stamp at `$PREFIX/share/machina/`.
