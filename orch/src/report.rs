//! The reports over everything: status, recover, worktrees, handover, doctor.
use crate::client::Res;

#[derive(clap::Subcommand)]
pub enum Cmd {
    /// one screen: what runs, what waits, what needs a decision
    Status,
    /// everything a fresh session needs to go on, with numbered next actions
    Recover,
    /// every worktree with its branch, owner, dirty state, unpushed work and running jobs
    Worktrees,
    /// the state as markdown, for an issue comment or the next session
    Handover,
    /// check the coordinator itself: daemon, installed version, sccache, units, leftovers
    Doctor,
}

pub fn cli(_cmd: Cmd, _json: bool) -> Res<i32> {
    Err("not built yet".into())
}
