//! PCIe VGA (`bochs,display` / `machina,vga-pci`) and VirtIO-GPU 2D
//! (`virtio,pci-gpu`) graphics device models built on
//! [`machina_hw_core::display::DisplayControllerBase`].

#![forbid(unsafe_code)]

pub mod dt;
pub mod vga;
pub mod virtio_gpu;

pub use vga::BochsVgaPci;
pub use virtio_gpu::VirtioGpu;
