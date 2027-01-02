#![forbid(unsafe_code)]

pub mod address;
pub mod cpu;
pub mod device_cell;
pub mod event_queue;
pub mod machine;
pub mod mobject;
pub mod monitor;
pub mod rfence;
pub mod stimulus;
pub mod time_domain;
pub mod vtime;
pub mod wfi;

pub use address::{GPA, GVA, HVA};
pub use cpu::GuestCpu;
pub use event_queue::{EventCallback, EventId, EventQueue};
pub use machine::{Machine, MachineOpts, MachineState};
pub use mobject::{MObject, MObjectError, MObjectState, MObjectTree};
pub use stimulus::{
    StimulusAction, StimulusCallback, StimulusEvent, StimulusQueue,
};
pub use time_domain::{TimeDomain, TimeDomainCoordinator};
pub use vtime::{
    QuantumScheduler, VirtualClock, VirtualTimeConfig, PS_PER_SEC,
};
pub use wfi::WfiWaker;
