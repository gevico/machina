//! Board and SoC catalog modelled on Zephyr's hardware model v2.

mod boot;
mod build;
mod embedded;
mod error;
mod fixup;
mod machine;
mod model;
mod registry;
mod root;
mod serial;
mod validate;

pub use boot::{
    boot_protocol, enabled_cpus, run_boot, select_boot_cpu, BiosMode,
    BootOptions, BootPrivilege, BootProtocol, BootProtocolId, BootState,
    CpuBootState, CpuPower, CpuRef, ElfBoot, K230SdkBoot, RiscvFwDynamicBoot,
};
pub use build::build_devicetree;
pub use embedded::materialise_embedded;
pub use error::PlatformError;
pub use fixup::{apply, CliFixups};
pub use machine::{build_machine, dump_dts, Machine, MachineOptions};
pub use model::{
    Board, BoardFile, CpuCluster, Machina, SmpRule, SnippetAppend, SnippetFile,
    SocEntryDef, SocFamily, SocFile, SocRef, SocSeries, SocVariant,
};
pub use registry::{driver_registry, list_compatibles, CompatibleEntry};
pub use root::{
    BoardEntry, HwRoot, ResolvedTarget, SnippetEntry, SocEntry, BOARD_ROOT_ENV,
};
pub use serial::{
    parse_serial_specs, resolve_serials, SerialBackends, SerialSpec,
};
pub use validate::{validate_memory, SkippedNode, ValidationReport};
