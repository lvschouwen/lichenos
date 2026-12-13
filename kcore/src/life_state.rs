//! The unfocused-app policy (#880, slice 1): the states an app process is in while it runs, what moves it between them, and
//! the CPU share each state gets. Pure; the scheduler (`account::Share`), the focus owner and the gfx service are the
//! callers of later slices.
//!
//! - **Foreground**: has the keyboard focus. Its full grant.
//! - **Background**: alive but unfocused (the default on focus loss): sockets, timers and authorized events go on, no
//!   keys, a reduced CPU share (`bg_permille`). A game pauses itself on the Background event.
//! - **Suspended**: not scheduled, its timers held and its suspended time not charged. Never by the app itself, never
//!   while focused: memory pressure or thermal (the kernel) or the user through the shell (`cap::SHELL`), and only a
//!   Background app.
//! - **Terminated**: gone; nothing moves it back.
//!
//! The same-state transition is accepted and changes nothing (a repeated focus message is no error).
use lichen_abi::manifest::Origin;

/// What an SD app is held to while Background, in permille of the CPU (a default to be measured on the bench; a flash
/// core app keeps its whole grant).
pub const BG_PERMILLE: u16 = 250;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Foreground,
    Background,
    Suspended,
    Terminated,
}

/// Why a transition is asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cause {
    FocusLost,
    FocusGained,
    MemoryPressure,
    Thermal,
    /// The user, through the shell.
    User,
    /// The kernel or the shell lifts a suspension.
    Resume,
    /// The process ended (exit, fault, kill).
    Exit,
}

/// Who asks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Actor {
    /// The app itself (a call from its own process).
    App,
    /// The shell (`cap::SHELL`).
    Shell,
    /// The kernel (focus changes, memory pressure, thermal, process end).
    Kernel,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// The actor may not ask for this cause (an app suspending itself, or moving its own focus).
    NotAllowed,
    /// The state does not allow it (suspending a focused app, resuming one that is not suspended, anything after the end).
    WrongState,
}

/// The event the app is told of when the state it sees changes (the SDK's lifecycle event, slice 3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Notice {
    Foreground,
    Background,
    Suspending,
    Resumed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Step {
    pub phase: Phase,
    /// None when nothing the app sees changed.
    pub notice: Option<Notice>,
}

fn same(p: Phase) -> Result<Step, Refused> {
    Ok(Step { phase: p, notice: None })
}

fn to(p: Phase, n: Notice) -> Result<Step, Refused> {
    Ok(Step { phase: p, notice: Some(n) })
}

/// The next state for `cause` asked by `actor`.
pub fn next(phase: Phase, cause: Cause, actor: Actor) -> Result<Step, Refused> {
    use Phase::*;
    if phase == Terminated {
        // the end absorbs: a late focus or resume for a gone process is the caller's race, not a state
        return if cause == Cause::Exit { same(Terminated) } else { Err(Refused::WrongState) };
    }
    // only the kernel and the shell move focus, suspend or resume; an app only ends (its own exit is the kernel's report)
    let privileged = matches!(actor, Actor::Kernel | Actor::Shell);
    match cause {
        Cause::Exit => to_end(actor),
        Cause::FocusLost | Cause::FocusGained if !privileged => Err(Refused::NotAllowed),
        Cause::MemoryPressure | Cause::Thermal if actor != Actor::Kernel => Err(Refused::NotAllowed),
        Cause::User | Cause::Resume if actor == Actor::App => Err(Refused::NotAllowed),
        Cause::FocusLost => match phase {
            Foreground => to(Background, Notice::Background),
            _ => same(phase),
        },
        // gaining focus also lifts a suspension: the user brought the app forward
        Cause::FocusGained => match phase {
            Foreground => same(Foreground),
            Background => to(Foreground, Notice::Foreground),
            _ => to(Foreground, Notice::Resumed),
        },
        Cause::MemoryPressure | Cause::Thermal | Cause::User => match phase {
            Background => to(Suspended, Notice::Suspending),
            Suspended => same(Suspended),
            // a focused app is in use: unfocus it first
            _ => Err(Refused::WrongState),
        },
        Cause::Resume => match phase {
            Suspended => to(Background, Notice::Resumed),
            _ => Err(Refused::WrongState),
        },
    }
}

fn to_end(actor: Actor) -> Result<Step, Refused> {
    // an app cannot report its own end here: the kernel sees it exit; a shell kill goes through the kernel as well
    if actor == Actor::Kernel {
        Ok(Step { phase: Phase::Terminated, notice: None })
    } else {
        Err(Refused::NotAllowed)
    }
}

/// The CPU share, in permille, an app of `origin` with grant `grant` gets in `phase`: the whole grant in the foreground, at
/// most `BG_PERMILLE` in the background for an SD app (a flash core app keeps its grant), nothing when suspended or gone.
pub const fn permille(grant: u16, origin: Origin, phase: Phase) -> u16 {
    match (phase, origin) {
        (Phase::Foreground, _) | (Phase::Background, Origin::System) => grant,
        (Phase::Background, Origin::Sd) => {
            if grant < BG_PERMILLE {
                grant
            } else {
                BG_PERMILLE
            }
        }
        (Phase::Suspended | Phase::Terminated, _) => 0,
    }
}

/// The share of process `pid` while the keyboard focus is `focus` (#880 slice 2): Foreground with the focus, or while
/// nobody owns it (no gfx: nothing is in the background), else Background.
pub const fn permille_for(grant: u16, origin: Origin, pid: u32, focus: Option<u32>) -> u16 {
    let phase = match focus {
        Some(owner) if owner != pid => Phase::Background,
        _ => Phase::Foreground,
    };
    permille(grant, origin, phase)
}

#[cfg(test)]
mod tests;
