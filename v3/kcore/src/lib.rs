//! Lichen v3 kernel pure logic. Everything here is hardware-free (no MMIO, no asm), so it runs under `cargo test` on
//! the host with proptest. The kernel and the platform crates only glue it to the machine.
#![no_std]

pub mod account;
pub mod c6bench;
pub mod c6mgr;
pub mod c6rom;
pub mod check;
pub mod console;
pub mod crash;
pub mod elf;
pub mod forward;
pub mod gate;
pub mod grant;
pub mod hammer;
pub mod handles;
pub mod i2c;
pub mod image;
pub mod input;
pub mod inputipc;
pub mod inputsvc;
pub mod ipc;
pub mod ipi;
pub mod irq;
pub mod keymap;
pub mod l2;
pub mod life;
pub mod mailbox;
pub mod nor;
pub mod objects;
pub mod palloc;
pub mod perf;
pub mod pma;
pub mod pmp;
pub mod procdiag;
pub mod procman;
pub mod ring;
pub mod sched;
pub mod shm;
pub mod slots;
pub mod svcpair;
pub mod syscall;
pub mod tca8418;
pub mod timebase;
pub mod trap;
pub mod view;
