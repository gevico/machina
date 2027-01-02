//! Firmware-free QTest equivalent hardware test session (`MTestSession`).
//!
//! Assembles any devicetree directly into a live hardware machine (`SysBus` +
//! `AddressSpace` + `ClockRegistry` + `VirtualClock`) without booting any
//! guest firmware, BIOS, or operating system. Tests drive MMIO registers,
//! guest RAM DMA buffers, PCIe ECAM configuration space, and deterministic
//! virtual time directly from Rust.

use std::path::Path;
use std::sync::Arc;

use machina_core::address::GPA;
use machina_core::vtime::{VirtualClock, VirtualTimeConfig};
use machina_dt::{compile, DeviceTree, DtsInput};
use machina_hw_core::bus::SysBus;
use machina_hw_core::clock::ClockRegistry;
use machina_hw_core::dt::{DtBuild, DtInstance, NoBackends};
use machina_hw_core::pci::{
    PciAddress, PCI_BAR0, PCI_CMD_BUS_MASTER, PCI_CMD_MEMORY, PCI_COMMAND,
};
use machina_memory::address_space::AddressSpace;
use machina_memory::fault_inject::FaultInjector;
use machina_memory::region::MemoryRegion;

/// Firmware-free hardware verification session modeled after QTest.
pub struct MTestSession {
    tree: DeviceTree,
    sysbus: SysBus,
    address_space: AddressSpace,
    instances: Vec<DtInstance>,
    clocks: Arc<ClockRegistry>,
    vclock: Arc<VirtualClock>,
}

impl MTestSession {
    /// Compile inline `dts` and assemble all matched devices without requiring
    /// any guest firmware or kernel image.
    ///
    /// # Errors
    ///
    /// Returns a human readable error string when DTS compilation, driver
    /// probe, connect, or post build fails.
    pub fn from_dts(dts: &str) -> Result<Self, String> {
        let base =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-tmp");
        std::fs::create_dir_all(&base)
            .map_err(|e| format!("create test work dir: {e}"))?;
        let dir = tempfile::tempdir_in(&base)
            .map_err(|e| format!("create temp dir: {e}"))?;
        let dts_path = dir.path().join("mtest.dts");
        std::fs::write(&dts_path, dts)
            .map_err(|e| format!("write inline DTS: {e}"))?;
        let dtb = compile(&DtsInput {
            file: &dts_path,
            fragments: &[],
            include_dirs: &[],
            defines: &[],
        })
        .map_err(|e| format!("compile DTS: {e}"))?;
        let tree = DeviceTree::from_dtb(&dtb)
            .map_err(|e| format!("parse DTB: {e}"))?;
        Self::from_tree(tree)
    }

    /// Assemble an already parsed [`DeviceTree`] into a live [`MTestSession`].
    ///
    /// # Errors
    ///
    /// Returns an error string when driver registry or assembly fails.
    pub fn from_tree(tree: DeviceTree) -> Result<Self, String> {
        let registry = machina_platform::driver_registry()
            .map_err(|e| format!("driver registry: {e}"))?;
        let mut sysbus = SysBus::new("mtest-sysbus");
        let backends = NoBackends;
        let build =
            DtBuild::probe_all(&tree, &registry, &mut sysbus, &backends)
                .map_err(|e| format!("probe_all: {e}"))?;
        build
            .connect_all(&mut sysbus)
            .map_err(|e| format!("connect_all: {e}"))?;
        let mut address_space =
            AddressSpace::new(MemoryRegion::container("system", u64::MAX));
        build
            .post_build_all(&mut sysbus, &mut address_space)
            .map_err(|e| format!("post_build_all: {e}"))?;

        let clocks = Arc::clone(build.clocks());
        let instances: Vec<DtInstance> = build
            .instances()
            .iter()
            .map(|inst| DtInstance {
                node: inst.node,
                device: Arc::clone(&inst.device),
            })
            .collect();
        drop(build);

        let vclock = Arc::new(VirtualClock::new(VirtualTimeConfig::default()));
        clocks.bind_virtual_clock(Some(Arc::clone(&vclock)));

        let session = Self {
            tree,
            sysbus,
            address_space,
            instances,
            clocks,
            vclock,
        };
        session.reset_all();
        Ok(session)
    }

    /// Return the parsed [`DeviceTree`].
    #[must_use]
    pub fn tree(&self) -> &DeviceTree {
        &self.tree
    }

    /// Return the live system [`SysBus`].
    #[must_use]
    pub fn sysbus(&self) -> &SysBus {
        &self.sysbus
    }

    /// Return the live guest physical [`AddressSpace`].
    #[must_use]
    pub fn address_space(&self) -> &AddressSpace {
        &self.address_space
    }

    /// Return the probed [`DtInstance`] slice.
    #[must_use]
    pub fn instances(&self) -> &[DtInstance] {
        &self.instances
    }

    /// Return the shared [`ClockRegistry`] bound to this session's virtual
    /// clock.
    #[must_use]
    pub fn clocks(&self) -> &Arc<ClockRegistry> {
        &self.clocks
    }

    /// Return the MMIO [`FaultInjector`] attached to this session.
    #[must_use]
    pub fn fault_injector(&self) -> Arc<FaultInjector> {
        self.address_space.fault_injector()
    }

    /// Reset every probed device instance in assembly order.
    pub fn reset_all(&self) {
        for inst in &self.instances {
            inst.device.reset();
        }
    }

    // ── QTest-equivalent MMIO & RAM primitives ──────────────────────────

    #[must_use]
    pub fn readb(&self, addr: u64) -> u8 {
        self.address_space.read(GPA::new(addr), 1) as u8
    }

    #[must_use]
    pub fn readw(&self, addr: u64) -> u16 {
        self.address_space.read(GPA::new(addr), 2) as u16
    }

    #[must_use]
    pub fn readl(&self, addr: u64) -> u32 {
        self.address_space.read(GPA::new(addr), 4) as u32
    }

    #[must_use]
    pub fn readq(&self, addr: u64) -> u64 {
        self.address_space.read(GPA::new(addr), 8)
    }

    pub fn writeb(&self, addr: u64, val: u8) {
        self.address_space.write(GPA::new(addr), 1, u64::from(val));
    }

    pub fn writew(&self, addr: u64, val: u16) {
        self.address_space.write(GPA::new(addr), 2, u64::from(val));
    }

    pub fn writel(&self, addr: u64, val: u32) {
        self.address_space.write(GPA::new(addr), 4, u64::from(val));
    }

    pub fn writeq(&self, addr: u64, val: u64) {
        self.address_space.write(GPA::new(addr), 8, val);
    }

    /// Read `len` contiguous bytes from guest physical memory.
    #[must_use]
    pub fn memread(&self, addr: u64, len: usize) -> Vec<u8> {
        let mut buf = vec![0u8; len];
        let _ = self.address_space.read_bytes(GPA::new(addr), &mut buf);
        buf
    }

    /// Write `data` into guest physical memory (for DMA buffers/descriptors).
    #[must_use]
    pub fn memwrite(&self, addr: u64, data: &[u8]) -> bool {
        self.address_space.write_bytes(GPA::new(addr), data)
    }

    // ── Deterministic virtual clock stepping (QTest clock_step) ─────────

    /// Advance deterministic virtual time by `delta_ns` nanoseconds, firing
    /// all due hardware timers and scheduled device callbacks.
    pub fn clock_step_ns(&self, delta_ns: u64) -> u64 {
        let _ = self
            .vclock
            .advance_ps(u128::from(delta_ns).saturating_mul(1_000));
        self.vclock.now_ns()
    }

    /// Advance deterministic virtual time by `delta_ps` picoseconds.
    pub fn clock_step_ps(&self, delta_ps: u128) -> u128 {
        self.vclock.advance_ps(delta_ps)
    }

    /// Return current virtual time in nanoseconds.
    #[must_use]
    pub fn clock_now_ns(&self) -> u64 {
        self.vclock.now_ns()
    }

    // ── PCIe ECAM QTest helpers ─────────────────────────────────────────

    /// Read 1, 2, or 4 bytes from PCIe ECAM config space at `(bdf, reg)`.
    #[must_use]
    pub fn pci_config_read(
        &self,
        ecam_base: u64,
        bdf: PciAddress,
        reg: usize,
        size: u32,
    ) -> u64 {
        self.address_space
            .read(GPA::new(ecam_base + bdf.ecam_offset(reg)), size)
    }

    /// Write 1, 2, or 4 bytes to PCIe ECAM config space at `(bdf, reg)`.
    pub fn pci_config_write(
        &self,
        ecam_base: u64,
        bdf: PciAddress,
        reg: usize,
        size: u32,
        val: u64,
    ) {
        self.address_space.write(
            GPA::new(ecam_base + bdf.ecam_offset(reg)),
            size,
            val,
        );
    }

    /// Probe the byte size of a 32-bit BAR via standard `0xFFFF_FFFF` write.
    #[must_use]
    pub fn pci_probe_bar32(
        &self,
        ecam_base: u64,
        bdf: PciAddress,
        bar_index: usize,
    ) -> u64 {
        let reg = PCI_BAR0 + bar_index * 4;
        self.pci_config_write(ecam_base, bdf, reg, 4, 0xFFFF_FFFF);
        let mask = self.pci_config_read(ecam_base, bdf, reg, 4) as u32;
        self.pci_config_write(ecam_base, bdf, reg, 4, 0);
        let size_bits = mask & !0xFu32;
        if size_bits == 0 {
            0
        } else {
            u64::from((!size_bits).wrapping_add(1))
        }
    }

    /// Program a 32-bit BAR base address and enable `COMMAND.MSE | BME`.
    pub fn pci_map_bar32_and_enable(
        &self,
        ecam_base: u64,
        bdf: PciAddress,
        bar_index: usize,
        base_addr: u32,
    ) {
        let reg = PCI_BAR0 + bar_index * 4;
        self.pci_config_write(ecam_base, bdf, reg, 4, u64::from(base_addr));
        self.pci_config_write(
            ecam_base,
            bdf,
            PCI_COMMAND,
            2,
            u64::from(PCI_CMD_MEMORY | PCI_CMD_BUS_MASTER),
        );
    }
}
