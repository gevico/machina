//! Machina Object Model (MOM) type and class inheritance registry.
//!
//! Defines the canonical bus and device class hierarchy (`object` -> `bus` /
//! `device` -> concrete protocol parent classes -> chip specific subclasses)
//! so peripheral models inherit standard bus contracts, properties, and
//! capabilities while implementing only chip specific registers and vendor
//! extensions.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use crate::mdev::MDevice;
use crate::property::MPropertySpec;

/// Root object class name.
pub const TYPE_OBJECT: &str = "object";
/// Abstract parent class of all hardware buses.
pub const TYPE_BUS: &str = "bus";
/// Abstract parent class of all hardware devices.
pub const TYPE_DEVICE: &str = "device";

/// Canonical bus class names.
pub const TYPE_SYS_BUS: &str = "sys-bus";
pub const TYPE_PCI_BUS: &str = "pci-bus";
pub const TYPE_USB_BUS: &str = "usb-bus";
pub const TYPE_I2C_BUS: &str = "i2c-bus";
pub const TYPE_SPI_BUS: &str = "spi-bus";
pub const TYPE_SD_BUS: &str = "sd-bus";
pub const TYPE_MDIO_BUS: &str = "mdio-bus";

/// Canonical abstract parent device class names.
pub const TYPE_SYS_BUS_DEVICE: &str = "sys-bus-device";
pub const TYPE_PCI_DEVICE: &str = "pci-device";
pub const TYPE_USB_DEVICE: &str = "usb-device";
pub const TYPE_NET_DEVICE: &str = "net-device";
pub const TYPE_PHY_DEVICE: &str = "phy-device";
pub const TYPE_BT_DEVICE: &str = "bt-device";
pub const TYPE_WIFI_DEVICE: &str = "wifi-device";
pub const TYPE_DISPLAY_DEVICE: &str = "display-device";
pub const TYPE_INPUT_DEVICE: &str = "input-device";
pub const TYPE_I2C_SLAVE: &str = "i2c-slave";
pub const TYPE_SPI_SLAVE: &str = "spi-slave";
pub const TYPE_SD_CARD: &str = "sd-card";

pub type MDeviceFactory = fn(&str) -> Box<dyn MDevice>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MObjectKind {
    Object,
    Bus,
    Device,
}

#[derive(Clone)]
pub struct MTypeInfo {
    name: String,
    kind: MObjectKind,
    parent_type: Option<String>,
    is_abstract: bool,
    properties: Vec<MPropertySpec>,
    device_factory: Option<MDeviceFactory>,
}

impl MTypeInfo {
    #[must_use]
    pub fn object(name: &str) -> Self {
        Self {
            name: name.to_string(),
            kind: MObjectKind::Object,
            parent_type: None,
            is_abstract: false,
            properties: Vec::new(),
            device_factory: None,
        }
    }

    #[must_use]
    pub fn bus(name: &str) -> Self {
        Self {
            name: name.to_string(),
            kind: MObjectKind::Bus,
            parent_type: Some(TYPE_BUS.to_string()),
            is_abstract: false,
            properties: Vec::new(),
            device_factory: None,
        }
    }

    #[must_use]
    pub fn device(name: &str) -> Self {
        Self {
            name: name.to_string(),
            kind: MObjectKind::Device,
            parent_type: None,
            is_abstract: false,
            properties: Vec::new(),
            device_factory: None,
        }
    }

    #[must_use]
    pub fn with_parent(mut self, parent_type: &str) -> Self {
        self.parent_type = Some(parent_type.to_string());
        self
    }

    #[must_use]
    pub fn with_abstract(mut self, is_abstract: bool) -> Self {
        self.is_abstract = is_abstract;
        self
    }

    #[must_use]
    pub fn with_property(mut self, spec: MPropertySpec) -> Self {
        self.properties.push(spec);
        self
    }

    #[must_use]
    pub fn with_properties(mut self, specs: Vec<MPropertySpec>) -> Self {
        self.properties.extend(specs);
        self
    }

    #[must_use]
    pub fn with_device_factory(mut self, factory: MDeviceFactory) -> Self {
        self.device_factory = Some(factory);
        self
    }

    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    #[must_use]
    pub fn kind(&self) -> MObjectKind {
        self.kind
    }

    #[must_use]
    pub fn parent_type(&self) -> Option<&str> {
        self.parent_type.as_deref()
    }

    #[must_use]
    pub fn is_abstract(&self) -> bool {
        self.is_abstract
    }

    #[must_use]
    pub fn properties(&self) -> &[MPropertySpec] {
        &self.properties
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MTypeError {
    DuplicateType(String),
    MissingParentType(String),
    UnknownType(String),
    TypeIsNotDevice(String),
    AbstractType(String),
    InheritanceCycle(String),
    MissingDeviceFactory(String),
    FactoryOnNonDevice(String),
    DuplicateProperty { type_name: String, property: String },
}

impl fmt::Display for MTypeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DuplicateType(name) => {
                write!(f, "type '{name}' is already registered")
            }
            Self::MissingParentType(name) => {
                write!(f, "parent type '{name}' is not registered")
            }
            Self::UnknownType(name) => {
                write!(f, "type '{name}' is not registered")
            }
            Self::TypeIsNotDevice(name) => {
                write!(f, "type '{name}' is not a device")
            }
            Self::AbstractType(name) => {
                write!(f, "abstract type '{name}' cannot be instantiated")
            }
            Self::InheritanceCycle(name) => {
                write!(f, "type '{name}' introduces an inheritance cycle")
            }
            Self::MissingDeviceFactory(name) => {
                write!(f, "device type '{name}' has no factory")
            }
            Self::FactoryOnNonDevice(name) => {
                write!(
                    f,
                    "non-device type '{name}' must not have a device factory"
                )
            }
            Self::DuplicateProperty {
                type_name,
                property,
            } => {
                write!(
                    f,
                    "type '{type_name}' has duplicate property '{property}'"
                )
            }
        }
    }
}

impl std::error::Error for MTypeError {}

#[derive(Default)]
pub struct MTypeRegistry {
    types: BTreeMap<String, MTypeInfo>,
}

impl MTypeRegistry {
    /// Construct a registry preloaded with Machina's canonical MOM root,
    /// bus, and protocol parent device classes.
    #[must_use]
    pub fn with_builtin_classes() -> Self {
        let mut reg = Self::default();
        let builtins = [
            MTypeInfo::object(TYPE_OBJECT).with_abstract(true),
            MTypeInfo {
                name: TYPE_BUS.to_string(),
                kind: MObjectKind::Bus,
                parent_type: Some(TYPE_OBJECT.to_string()),
                is_abstract: true,
                properties: Vec::new(),
                device_factory: None,
            },
            MTypeInfo::device(TYPE_DEVICE)
                .with_parent(TYPE_OBJECT)
                .with_abstract(true),
            // Concrete protocol buses.
            MTypeInfo::bus(TYPE_SYS_BUS).with_parent(TYPE_BUS),
            MTypeInfo::bus(TYPE_PCI_BUS).with_parent(TYPE_BUS),
            MTypeInfo::bus(TYPE_USB_BUS).with_parent(TYPE_BUS),
            MTypeInfo::bus(TYPE_I2C_BUS).with_parent(TYPE_BUS),
            MTypeInfo::bus(TYPE_SPI_BUS).with_parent(TYPE_BUS),
            MTypeInfo::bus(TYPE_SD_BUS).with_parent(TYPE_BUS),
            MTypeInfo::bus(TYPE_MDIO_BUS).with_parent(TYPE_BUS),
            // Abstract protocol parent device classes.
            MTypeInfo::device(TYPE_SYS_BUS_DEVICE)
                .with_parent(TYPE_DEVICE)
                .with_abstract(true),
            MTypeInfo::device(TYPE_PCI_DEVICE)
                .with_parent(TYPE_DEVICE)
                .with_abstract(true),
            MTypeInfo::device(TYPE_USB_DEVICE)
                .with_parent(TYPE_DEVICE)
                .with_abstract(true),
            MTypeInfo::device(TYPE_NET_DEVICE)
                .with_parent(TYPE_DEVICE)
                .with_abstract(true),
            MTypeInfo::device(TYPE_PHY_DEVICE)
                .with_parent(TYPE_DEVICE)
                .with_abstract(true),
            MTypeInfo::device(TYPE_BT_DEVICE)
                .with_parent(TYPE_DEVICE)
                .with_abstract(true),
            MTypeInfo::device(TYPE_WIFI_DEVICE)
                .with_parent(TYPE_DEVICE)
                .with_abstract(true),
            MTypeInfo::device(TYPE_DISPLAY_DEVICE)
                .with_parent(TYPE_DEVICE)
                .with_abstract(true),
            MTypeInfo::device(TYPE_INPUT_DEVICE)
                .with_parent(TYPE_DEVICE)
                .with_abstract(true),
            MTypeInfo::device(TYPE_I2C_SLAVE)
                .with_parent(TYPE_DEVICE)
                .with_abstract(true),
            MTypeInfo::device(TYPE_SPI_SLAVE)
                .with_parent(TYPE_DEVICE)
                .with_abstract(true),
            MTypeInfo::device(TYPE_SD_CARD)
                .with_parent(TYPE_DEVICE)
                .with_abstract(true),
        ];
        for info in builtins {
            reg.register_strict(info)
                .expect("builtin MOM class registration must succeed");
        }
        reg
    }

    pub fn register(&mut self, info: MTypeInfo) -> Result<(), MTypeError> {
        validate_type_info(&info)?;
        if self.types.contains_key(info.name()) {
            return Err(MTypeError::DuplicateType(info.name().to_string()));
        }
        if info.parent_type() == Some(info.name()) {
            return Err(MTypeError::InheritanceCycle(info.name().to_string()));
        }
        self.types.insert(info.name.clone(), info);
        Ok(())
    }

    pub fn register_strict(
        &mut self,
        info: MTypeInfo,
    ) -> Result<(), MTypeError> {
        if let Some(parent_type) = info.parent_type() {
            if parent_type == info.name() {
                return Err(MTypeError::InheritanceCycle(
                    info.name().to_string(),
                ));
            }
            if !self.types.contains_key(parent_type) {
                return Err(MTypeError::MissingParentType(
                    parent_type.to_string(),
                ));
            }
        }
        self.register(info)
    }

    #[must_use]
    pub fn get(&self, name: &str) -> Option<&MTypeInfo> {
        self.types.get(name)
    }

    /// Return `true` when `type_name` equals `ancestor` or inherits from it.
    #[must_use]
    pub fn is_a(&self, type_name: &str, ancestor: &str) -> bool {
        let mut cursor = Some(type_name);
        let mut visited = BTreeSet::new();
        while let Some(name) = cursor {
            if name == ancestor {
                return true;
            }
            if !visited.insert(name) {
                break;
            }
            cursor = self.types.get(name).and_then(MTypeInfo::parent_type);
        }
        false
    }

    /// Return the class chain from `type_name` up to its root ancestor.
    #[must_use]
    pub fn ancestors(&self, type_name: &str) -> Vec<&str> {
        let mut chain = Vec::new();
        let mut cursor = self.types.get(type_name).map(MTypeInfo::name);
        let mut visited = BTreeSet::new();
        while let Some(name) = cursor {
            if !visited.insert(name) {
                break;
            }
            chain.push(name);
            cursor = self.types.get(name).and_then(MTypeInfo::parent_type);
        }
        chain
    }

    /// Collect all properties declared on `type_name` and its parent classes,
    /// ordered from root ancestor down to the concrete subclass. Subclass
    /// properties with the same name override parent defaults.
    #[must_use]
    pub fn inherited_properties(&self, type_name: &str) -> Vec<MPropertySpec> {
        let mut chain = self.ancestors(type_name);
        chain.reverse();
        let mut by_name: BTreeMap<&str, MPropertySpec> = BTreeMap::new();
        let mut order: Vec<&str> = Vec::new();
        for cls in chain {
            if let Some(info) = self.types.get(cls) {
                for prop in &info.properties {
                    if !by_name.contains_key(prop.name.as_str()) {
                        order.push(prop.name.as_str());
                    }
                    by_name.insert(prop.name.as_str(), prop.clone());
                }
            }
        }
        order
            .into_iter()
            .filter_map(|name| by_name.remove(name))
            .collect()
    }

    pub fn create_device(
        &self,
        type_name: &str,
        local_id: &str,
    ) -> Result<Box<dyn MDevice>, MTypeError> {
        let info = self
            .get(type_name)
            .ok_or_else(|| MTypeError::UnknownType(type_name.to_string()))?;
        if info.kind != MObjectKind::Device {
            return Err(MTypeError::TypeIsNotDevice(type_name.to_string()));
        }
        if info.is_abstract {
            return Err(MTypeError::AbstractType(type_name.to_string()));
        }
        let factory = info.device_factory.ok_or_else(|| {
            MTypeError::MissingDeviceFactory(type_name.to_string())
        })?;
        Ok(factory(local_id))
    }
}

fn validate_type_info(info: &MTypeInfo) -> Result<(), MTypeError> {
    if info.kind != MObjectKind::Device && info.device_factory.is_some() {
        return Err(MTypeError::FactoryOnNonDevice(info.name.clone()));
    }

    let mut names = BTreeSet::new();
    for property in &info.properties {
        if !names.insert(property.name.as_str()) {
            return Err(MTypeError::DuplicateProperty {
                type_name: info.name.clone(),
                property: property.name.clone(),
            });
        }
    }

    Ok(())
}
