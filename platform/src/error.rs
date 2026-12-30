use std::fmt;
use std::path::PathBuf;

use machina_dt::DtError;
use machina_hw_core::dt::DtError as DriverError;

/// Failure while loading the catalog or resolving a board target.
#[derive(Debug)]
pub enum PlatformError {
    /// A catalog file or directory could not be read.
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    /// The user has no cache directory to hold the embedded catalog.
    NoCacheDir,
    /// A catalog yml file failed to parse.
    Parse {
        path: PathBuf,
        source: serde_yaml_ng::Error,
    },
    /// Two catalog roots define the same name.
    DuplicateName {
        kind: &'static str,
        name: String,
        first: PathBuf,
        second: PathBuf,
    },
    /// The target string is syntactically invalid.
    InvalidTarget {
        target: String,
        reason: &'static str,
    },
    /// No board with the requested name exists.
    UnknownBoard { target: String, board: String },
    /// The board does not list the requested SoC.
    UnknownSoc {
        target: String,
        board: String,
        soc: String,
    },
    /// The SoC of the board does not list the requested variant.
    UnknownVariant {
        target: String,
        board: String,
        soc: String,
        variant: String,
    },
    /// The board declares no SoC to select by default.
    NoSoc { target: String, path: PathBuf },
    /// A devicetree operation failed while applying command-line options.
    Devicetree { node: String, source: DtError },
    /// `-smp` asked for no CPU.
    SmpZero,
    /// `-smp` asked for more CPUs than the devicetree describes.
    SmpTooLarge { requested: u32, available: usize },
    /// The devicetree has no `/cpus` node to apply `-smp` to.
    NoCpus,
    /// The `machina.smp` table of the board cannot be applied.
    InvalidSmpRule { board: String, reason: String },
    /// `-m` was given but the devicetree has no memory node.
    NoMemory { requested: u64 },
    /// `-m` differs from the size of a memory node that cannot be resized.
    MemoryNotResizable {
        node: String,
        tree_size: u64,
        requested: u64,
    },
    /// `-m` does not fit the size cells of the memory node.
    MemorySizeOverflow { node: String, requested: u64 },
    /// `-m` leaves no room in the last range of a multi-range memory node
    /// once the fixed ranges before it are kept.
    MemoryTooSmall {
        node: String,
        requested: u64,
        fixed: u64,
    },
    /// A memory range overlaps another memory range or a device window.
    MemoryOverlap {
        memory: String,
        other: String,
        start: u64,
        end: u64,
    },
    /// A `-serial` spec is not `stdio`, `null`, `file:<path>` or
    /// `pipe:<path>`.
    InvalidSerialSpec { spec: String, reason: &'static str },
    /// More `-serial` specs were given than `/aliases/serialN` entries.
    TooManySerials { specs: usize, aliases: usize },
    /// `/aliases/<alias>` names a path that has no node.
    SerialAliasDangling { alias: String, path: String },
    /// A serial backend could not be opened.
    SerialBackend { node: String, reason: String },
    /// The board has no source for the selected target.
    BoardSourceMissing { board: String, path: PathBuf },
    /// No snippet with this name exists in the catalog.
    UnknownSnippet { name: String },
    /// An overlay file does not exist.
    OverlayMissing { path: PathBuf },
    /// An overlay file has an extension that is not a known overlay kind.
    OverlayKind { path: PathBuf },
    /// Compiling a source or applying an overlay failed.
    DtCompile { path: PathBuf, source: DtError },
    /// `/chosen/machina,boot-protocol` names a protocol machina lacks.
    UnknownBootProtocol { value: String },
    /// The boot protocol is known but has no implementation yet.
    BootProtocolUnavailable { protocol: &'static str },
    /// The devicetree has no enabled CPU to boot.
    NoBootCpu,
    /// `/chosen/machina,boot-cpu` does not reference a CPU of `/cpus`.
    UnknownBootCpu { reference: String },
    /// `/chosen/machina,boot-cpu` references a disabled CPU.
    DisabledBootCpu { node: String },
    /// The boot protocol needs a kernel image and none was given.
    BootKernelMissing { protocol: &'static str },
    /// The devicetree has no memory range to load the kernel into.
    BootNoMemory,
    /// The kernel file is not an ELF-64 image the loader accepts.
    BootNotElf { file: PathBuf, reason: String },
    /// A segment of the kernel file lies outside every memory range.
    BootSegmentOutsideMemory {
        file: PathBuf,
        address: u64,
        end: u64,
    },
    /// Default firmware image could not be found in embedded data or search
    /// directories.
    BootFirmwareMissing { name: String },
    /// Loading an image, initrd or devicetree into guest memory failed.
    BootImageLoad {
        file: Option<PathBuf>,
        reason: String,
    },
    /// The boot ROM window is not mapped to RAM or ROM in the address space.
    BootRomUnmapped { address: u64, size: u64 },
    /// `/chosen/machina,boot-rom` does not reference a node with a `reg` range.
    BootRomInvalid { reference: String },
    /// Boot options conflict with the protocol requirements.
    BootInvalidOptions {
        protocol: &'static str,
        reason: String,
    },
    /// A device driver failed while the machine of a board was built.
    Driver {
        board: String,
        phase: &'static str,
        source: DriverError,
    },
    /// The driver registry cannot be built.
    Registry { source: DriverError },
    /// A `.dts`/`.dtsi`/`.overlay` source overlay was supplied with a
    /// prebuilt `.dtb` input (only `.dtbo` overlays are valid for `.dtb`).
    DtbSourceOverlay { path: PathBuf },
    /// A `-snippet` cannot be resolved or applied for the given target.
    SnippetUnsupported { name: String, reason: &'static str },
    /// `-device loader` failed.
    Loader { source: crate::loader::LoaderError },
    /// Machine runtime assembly or execution failed.
    Runtime { reason: String },
}

impl fmt::Display for PlatformError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => {
                write!(f, "cannot read {}: {source}", path.display())
            }
            Self::NoCacheDir => write!(
                f,
                "no user cache directory to hold the embedded board catalog"
            ),
            Self::Parse { path, source } => {
                write!(f, "cannot parse {}: {source}", path.display())
            }
            Self::DuplicateName {
                kind,
                name,
                first,
                second,
            } => write!(
                f,
                "{kind} '{name}' is defined in both {} and {}",
                first.display(),
                second.display()
            ),
            Self::InvalidTarget { target, reason } => {
                write!(f, "invalid board target '{target}': {reason}")
            }
            Self::UnknownBoard { target, board } => {
                write!(f, "unknown board '{board}' in target '{target}'")
            }
            Self::UnknownSoc { target, board, soc } => write!(
                f,
                "unknown soc '{soc}' for board '{board}' in target \
                 '{target}'"
            ),
            Self::UnknownVariant {
                target,
                board,
                soc,
                variant,
            } => write!(
                f,
                "unknown variant '{variant}' for soc '{soc}' of board \
                 '{board}' in target '{target}'"
            ),
            Self::NoSoc { target, path } => write!(
                f,
                "board in {} lists no soc, cannot resolve target '{target}'",
                path.display()
            ),
            Self::Devicetree { node, source } => {
                write!(f, "devicetree node {node}: {source}")
            }
            Self::SmpZero => write!(f, "-smp 0: at least one cpu is needed"),
            Self::SmpTooLarge {
                requested,
                available,
            } => write!(
                f,
                "-smp {requested}: the devicetree describes only \
                 {available} cpus"
            ),
            Self::NoCpus => {
                write!(f, "-smp: the devicetree has no /cpus node")
            }
            Self::InvalidSmpRule { board, reason } => {
                write!(f, "board '{board}': machina.smp: {reason}")
            }
            Self::NoMemory { requested } => write!(
                f,
                "-m {requested:#x}: the devicetree has no memory node"
            ),
            Self::MemoryNotResizable {
                node,
                tree_size,
                requested,
            } => write!(
                f,
                "-m {requested:#x}: memory node {node} is fixed at \
                 {tree_size:#x} (no machina,resizable)"
            ),
            Self::MemorySizeOverflow { node, requested } => write!(
                f,
                "-m {requested:#x}: size does not fit the size cells of \
                 memory node {node}"
            ),
            Self::MemoryTooSmall {
                node,
                requested,
                fixed,
            } => write!(
                f,
                "-m {requested:#x}: memory node {node} keeps {fixed:#x} \
                 bytes in its fixed ranges, so -m must exceed that"
            ),
            Self::MemoryOverlap {
                memory,
                other,
                start,
                end,
            } => write!(
                f,
                "memory {memory} overlaps {other} at {start:#x}..{end:#x}"
            ),
            Self::InvalidSerialSpec { spec, reason } => {
                write!(f, "-serial '{spec}': {reason}")
            }
            Self::TooManySerials { specs, aliases } => write!(
                f,
                "-serial given {specs} times but the devicetree has only \
                 {aliases} serial aliases"
            ),
            Self::SerialAliasDangling { alias, path } => write!(
                f,
                "/aliases/{alias} points at '{path}', which is not a node"
            ),
            Self::SerialBackend { node, reason } => {
                write!(f, "serial backend of {node}: {reason}")
            }
            Self::BoardSourceMissing { board, path } => write!(
                f,
                "board '{board}' has no devicetree source {}",
                path.display()
            ),
            Self::UnknownSnippet { name } => {
                write!(f, "unknown snippet '{name}'")
            }
            Self::OverlayMissing { path } => {
                write!(f, "overlay file {} does not exist", path.display())
            }
            Self::OverlayKind { path } => write!(
                f,
                "overlay file {} is not .dts, .dtsi, .overlay or .dtbo",
                path.display()
            ),
            Self::DtCompile { path, source } => {
                write!(f, "devicetree {}: {source}", path.display())
            }
            Self::UnknownBootProtocol { value } => write!(
                f,
                "/chosen/machina,boot-protocol: unknown boot protocol \
                 '{value}' (known: {})",
                crate::boot::BootProtocolId::known()
            ),
            Self::BootProtocolUnavailable { protocol } => {
                write!(f, "boot protocol '{protocol}' is not implemented yet")
            }
            Self::NoBootCpu => {
                write!(f, "the devicetree has no enabled cpu to boot")
            }
            Self::UnknownBootCpu { reference } => write!(
                f,
                "/chosen/machina,boot-cpu: {reference} is not a cpu node \
                 of /cpus"
            ),
            Self::DisabledBootCpu { node } => {
                write!(f, "/chosen/machina,boot-cpu: cpu {node} is disabled")
            }
            Self::BootKernelMissing { protocol } => {
                write!(f, "boot protocol '{protocol}' needs -kernel")
            }
            Self::BootNoMemory => {
                write!(f, "the devicetree has no memory to load -kernel into")
            }
            Self::BootNotElf { file, reason } => {
                write!(f, "{} is not a loadable ELF: {reason}", file.display())
            }
            Self::BootSegmentOutsideMemory { file, address, end } => write!(
                f,
                "{}: segment {address:#x}..{end:#x} is outside every \
                 memory range",
                file.display()
            ),
            Self::BootFirmwareMissing { name } => write!(
                f,
                "firmware '{name}' not found; pass -bios <path>, set \
                 $MACHINA_DATADIR, or build with embed-firmware"
            ),
            Self::BootImageLoad { file, reason } => match file {
                Some(path) => {
                    write!(f, "cannot load {}: {reason}", path.display())
                }
                None => write!(f, "cannot load boot image: {reason}"),
            },
            Self::BootRomUnmapped { address, size } => write!(
                f,
                "boot ROM window {address:#x}..{:#x} is not mapped in memory",
                address.saturating_add(*size)
            ),
            Self::BootRomInvalid { reference } => write!(
                f,
                "/chosen/machina,boot-rom: {reference} is not a valid ROM node"
            ),
            Self::BootInvalidOptions { protocol, reason } => {
                write!(f, "boot protocol '{protocol}': {reason}")
            }
            Self::Driver {
                board,
                phase,
                source,
            } => write!(f, "board '{board}': {phase}: {source}"),
            Self::Registry { source } => {
                write!(f, "device driver registry: {source}")
            }
            Self::DtbSourceOverlay { path } => write!(
                f,
                "cannot apply DTS source overlay {} to a prebuilt .dtb \
                 (only .dtbo overlays are supported)",
                path.display()
            ),
            Self::SnippetUnsupported { name, reason } => {
                write!(f, "snippet '{name}' cannot be applied: {reason}")
            }
            Self::Loader { source } => write!(f, "{source}"),
            Self::Runtime { reason } => {
                write!(f, "machine runtime: {reason}")
            }
        }
    }
}

impl std::error::Error for PlatformError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Parse { source, .. } => Some(source),
            Self::Devicetree { source, .. } => Some(source),
            Self::DtCompile { source, .. } => Some(source),
            Self::Driver { source, .. } | Self::Registry { source } => {
                Some(source)
            }
            Self::Loader { source } => Some(source),
            _ => None,
        }
    }
}
