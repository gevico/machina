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
    P["1. Project dir (-M ./dir)"] --> C["2. --board-root"]
    C --> E["3. MACHINA_BOARD_ROOT"]
    E --> U["4. User data dir"]
    U --> S["5. System share/machina (VERSION checked)"]
    S --> B["6. Embedded machina-catalog"]
```

- Pass `--isolated` to skip environment, user, and system roots and run only
  with explicit `--board-root` entries plus the embedded catalog.
- If the installed system `VERSION` file does not match `machina --catalog-version`,
  the stale system directory is ignored and Machina falls back to the embedded
  catalog.

## Project Directory Workflow

Any directory containing `board.yml` (or a standalone `.dts` file) can be run
directly without editing the repository:

```bash
# Run a project directory directly
machina -M ./my-board -kernel app.elf

# Run a single standalone DTS file directly
machina -M ./custom.dts -kernel app.elf

# Export a built-in board as a starting template
machina --export-board riscv64-ref ./my-board

# Inspect active search roots and available boards
machina --list-roots
machina --list-boards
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
auto-discovered project overlays.

## System Installation

```bash
just PREFIX=/usr/local install
# or staged packaging:
just PREFIX=/usr DESTDIR=./stage install
```

The install layout places the executable at `$PREFIX/bin/machina` and the
hardware catalog plus `VERSION` stamp at `$PREFIX/share/machina/`.
