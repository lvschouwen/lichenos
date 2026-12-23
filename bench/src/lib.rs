//! lichen-bench (#661): the Lichen v3 bench and hardware-in-the-loop tool. Ports what works in v2's `tools/badge.sh`
//! and the v3 Python tools: the ssh flash host, its esptool, the serial-logger pause, `bench.lock`, the load-ram checks
//! and the log, perf and image parsers.
//!
//! Every badge-facing step goes through [`transport::Transport`], which takes a closed [`remote::Remote`] enum, never a
//! shell string; [`remote::render`] is the only place a remote command line is built, and it audits every esptool
//! argv against [`esptool::audit`]. The tests drive the same code against [`transport::fake::FakeBadge`].
//!
//! Invariants (the review points):
//! - nothing writes outside exactly one partition of the badge's own table, and 0x0-0x8FFF only with `--boot-region`
//!   (then only 0x2000..0x8FFF) ([`region`]);
//! - esptool runs only the allowlisted subcommands, never an eFuse, secure-boot or encryption command, never a whole
//!   chip erase except `deploy --erase-all` ([`esptool`]);
//! - the port is the owner's configured by-id path of the P4's CH340, never the C6's USB-JTAG ([`port`]);
//! - only app slots are written without `--force-data`, a gap only with `--gap` ([`region::Allow`]);
//! - every badge-touching run holds `~/badge-logs/bench.lock` and `v3-load-ram.lock` ([`lock`]), and on the flash
//!   host one job lock with one serial-logger pause for the whole job ([`remote::job_hold`]); every remote command
//!   has a time limit there;
//! - an EN reset is reported as `reset=hard-reset method=en`, never as a power cycle or a cold boot
//!   ([`report::RESET_EN`]).
pub mod analyze;
pub mod badgecmd;
pub mod benchlog;
pub mod bundle;
pub mod c6img;
pub mod cli;
pub mod cycles;
pub mod deploy;
pub mod diag;
pub mod error;
pub mod esptool;
pub mod image;
pub mod json;
pub mod loadram;
pub mod lock;
pub mod logparse;
pub mod minire;
pub mod minitoml;
pub mod ops;
pub mod perf;
pub mod port;
pub mod region;
pub mod remote;
pub mod report;
pub mod scenario;
pub mod scenario_run;
pub mod screenshot;
pub mod soak;
pub mod soak_judge;
pub mod transport;
pub mod trial;
