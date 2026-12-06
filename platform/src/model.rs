use serde::Deserialize;

/// Root of a `board.yml` file.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct BoardFile {
    pub board: Board,
    #[serde(default)]
    pub machina: Option<Machina>,
}

/// The `board` table: identity and the SoCs the board can carry.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Board {
    pub name: String,
    #[serde(default)]
    pub full_name: String,
    pub vendor: String,
    #[serde(default)]
    pub socs: Vec<SocRef>,
}

/// A SoC selectable on a board, with its board-level variants.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct SocRef {
    pub name: String,
    #[serde(default)]
    pub variants: Vec<SocVariant>,
}

/// A named board variant of a SoC (`<board>_<variant>.dts`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct SocVariant {
    pub name: String,
}

/// Machina-specific extension table of `board.yml`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct Machina {
    /// Rule used to resolve the `-smp` selection. A board without the
    /// table keeps the first N CPUs of the tree in devicetree order.
    #[serde(default)]
    pub smp: Option<SmpRule>,
    /// Alternative names accepted for the board.
    #[serde(default)]
    pub aliases: Vec<String>,
}

/// The `machina.smp` table: which CPUs `-smp N` scales.
///
/// Without `cluster`, `-smp N` keeps the first N CPUs in devicetree order
/// across all clusters enabled. With `cluster`, it keeps the first N CPUs
/// of that `cpu-map` cluster enabled and leaves every other cluster as the
/// tree has it. `max` caps N below what the tree describes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SmpRule {
    /// Name of the `cpu-map` cluster node that `-smp` grows.
    #[serde(default)]
    pub cluster: Option<String>,
    /// Largest `-smp` value the board accepts.
    #[serde(default)]
    pub max: Option<u32>,
}

/// Root of a `soc.yml` file.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct SocFile {
    #[serde(default)]
    pub family: Vec<SocFamily>,
}

/// A SoC family grouping several series.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct SocFamily {
    pub name: String,
    #[serde(default)]
    pub series: Vec<SocSeries>,
}

/// A SoC series grouping several SoCs.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct SocSeries {
    pub name: String,
    #[serde(default)]
    pub socs: Vec<SocEntryDef>,
}

/// A SoC definition with its CPU clusters.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct SocEntryDef {
    pub name: String,
    #[serde(default)]
    pub cpuclusters: Vec<CpuCluster>,
}

/// A CPU cluster, named after the `cpu-map` cluster node in the DTS.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct CpuCluster {
    pub name: String,
}

/// Root of a `snippet.yml` file.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct SnippetFile {
    pub name: String,
    #[serde(default)]
    pub append: Option<SnippetAppend>,
}

/// The `append` table of a snippet.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct SnippetAppend {
    /// Overlay files (`*.overlay` or `*.dtbo`) applied in order.
    #[serde(default)]
    pub overlays: Vec<String>,
}
