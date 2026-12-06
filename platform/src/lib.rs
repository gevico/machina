//! Board and SoC catalog modelled on Zephyr's hardware model v2.

mod error;
mod model;
mod root;

pub use error::PlatformError;
pub use model::{
    Board, BoardFile, CpuCluster, Machina, SnippetAppend, SnippetFile,
    SocEntryDef, SocFamily, SocFile, SocRef, SocSeries, SocVariant,
};
pub use root::{BoardEntry, HwRoot, ResolvedTarget, SnippetEntry, SocEntry};
