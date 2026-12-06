//! Devicetree binding descriptions for driver matching.

/// Kind of a device tree property value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DtPropKind {
    /// 32-bit unsigned integer.
    U32,
    /// 64-bit unsigned integer.
    U64,
    /// NUL-terminated string.
    Str,
    /// List of NUL-terminated strings.
    Strs,
    /// Boolean property (presence only).
    Bool,
    /// Raw byte blob.
    Bytes,
    /// List of 32-bit unsigned integers.
    U32List,
    /// Phandle referencing another node.
    Phandle,
}

/// Description of a single device tree property.
pub struct DtPropSpec {
    /// Property name as it appears in the device tree.
    pub name: &'static str,
    /// Expected value kind.
    pub kind: DtPropKind,
    /// Whether the property must be present.
    pub required: bool,
    /// Human-readable description of the property.
    pub description: &'static str,
}

/// Static binding of a device type to a set of compatible strings.
pub struct DtBinding {
    /// Compatible strings this binding matches, most specific first.
    /// May be empty for a binding matched by `device_type` alone.
    pub compatible: &'static [&'static str],
    /// Human-readable description of the device type.
    pub description: &'static str,
    /// Properties defined by this binding.
    pub properties: &'static [DtPropSpec],
    /// Names of properties whose every cell is a phandle of a node the
    /// device depends on. Properties that mix phandles with specifier
    /// cells, such as `clocks`, cannot be listed here. An absent
    /// property adds no dependency.
    pub phandle_deps: &'static [&'static str],
    /// Bus type this device attaches to, if any.
    pub on_bus: Option<&'static str>,
    /// Bus type this device provides to children, if any.
    pub provides_bus: Option<&'static str>,
    /// Value of the `device_type` property this binding matches, for
    /// nodes that carry no `compatible` string, such as `/memory`. A
    /// compatible match always takes precedence over a `device_type`
    /// match; see [`DriverRegistry::find`].
    ///
    /// [`DriverRegistry::find`]: super::DriverRegistry::find
    pub device_type: Option<&'static str>,
}
