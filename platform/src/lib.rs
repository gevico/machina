#![forbid(unsafe_code)]

//! Board, SoC, and snippet catalog with devicetree-driven machine assembly.

pub mod acpi;
mod boot;
mod build;
mod embedded;
mod error;
mod fixup;
mod inspect;
pub mod loader;
mod machine;
mod model;
mod registry;
mod root;
mod runtime;
mod serial;
mod session;
mod validate;

pub use boot::{
    boot_protocol, enabled_cpus, run_boot, select_boot_cpu, BiosMode,
    BootOptions, BootPrivilege, BootProtocol, BootProtocolId, BootState,
    CpuBootState, CpuPower, CpuRef, ElfBoot, K230SdkBoot, LoongarchLinuxBoot,
    RiscvFwDynamicBoot,
};
pub use build::{
    build_devicetree, build_devicetree_from_dtb, build_devicetree_from_dts,
    discover_project_overlays,
};
pub use embedded::{catalog_version_stamp, materialise_embedded};
pub use error::PlatformError;
pub use fixup::{apply, CliFixups};
pub use inspect::{
    inspect_board, inspect_devicetree, inspect_dtb, inspect_dts, BoundNodeInfo,
    DtInspection, RegWindowInfo, UnboundKind, UnboundNodeInfo,
};
pub use loader::{apply_loaders, LoaderError, LoaderSpec};
pub use machine::{
    build_machine, build_machine_from_dtb, build_machine_from_dts, dump_dts,
    dump_dts_from_dtb, dump_dts_from_dts, load_elf_symbols,
    load_elf_symbols_from_options, CustomSerialSlot, GpioInjectorFn, Machine,
    MachineOptions, RuntimeBackends, UartInjectorFn,
};
pub use model::{
    Board, BoardFile, CpuCluster, Machina, SmpRule, SnippetAppend, SnippetFile,
    SocEntryDef, SocFamily, SocFile, SocRef, SocSeries, SocVariant,
};
pub use registry::{driver_registry, list_compatibles, CompatibleEntry};
pub use root::{
    BoardEntry, HwRoot, ResolvedTarget, RootOrigin, SnippetEntry, SocEntry,
    BOARD_ROOT_ENV, DATADIR_ENV,
};
pub use runtime::{
    DifftestRiscvCpu, MachineRunResult, PreparedLoongArchCpu, RunHooks,
};
pub use serial::{
    parse_serial_specs, resolve_serials, SerialBackends, SerialSpec,
};
pub use session::{MultiMachineSession, SessionStopHandle};
pub use validate::{validate_memory, SkippedNode, ValidationReport};
