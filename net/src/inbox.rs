//! Where net-svc's loop sleeps (#986), without the system calls: the clients' endpoint and the kernel's frame service raise two
//! bits of one notification, so a frame ends the sleep as a request does.

/// How long the loop stays in the receive after a request. An app that moves data asks again at once, and then a request costs
/// one system call and not three; a frame that comes meanwhile waits this long at most.
pub const LINGER_US: usize = 1_000;

/// What a sleep on the notification ended with; both false: its time was over.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Woken {
    /// A request or a notice waits at the endpoint.
    pub clients: bool,
    /// The kernel has a frame, or the link changed.
    pub link: bool,
}

/// What a receive took from the endpoint.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Got {
    Request,
    /// A client is gone.
    Closed,
}

/// The two waits.
pub trait Port {
    /// Takes a message, waiting at most `timeout_us` for one.
    fn receive(&mut self, timeout_us: usize) -> Option<Got>;
    /// Sleeps on the notification for at most `ms`.
    fn wait(&mut self, ms: u64) -> Woken;
}

pub struct Inbox {
    /// The endpoint may hold something. It signals once until the next receive, so it is emptied before the sleep.
    maybe: bool,
    /// How long that receive may block: `LINGER_US` right after a request, else it only looks.
    linger: usize,
}

impl Inbox {
    pub const fn new() -> Inbox {
        Inbox { maybe: true, linger: 0 }
    }

    /// True: the port took a message. False: the loop looks at the network, for a frame, a change of the link, or because
    /// `sleep_ms` passed.
    pub fn next(&mut self, port: &mut impl Port, sleep_ms: u64) -> bool {
        loop {
            if self.maybe {
                if let Some(got) = port.receive(self.linger) {
                    self.linger = if got == Got::Request { LINGER_US } else { 0 };
                    return true;
                }
                (self.maybe, self.linger) = (false, 0);
            }
            let woken = port.wait(sleep_ms);
            self.maybe = woken.clients;
            // the frames first: what a client asks for may be in them
            if !woken.clients || woken.link {
                return false;
            }
        }
    }
}

impl Default for Inbox {
    fn default() -> Inbox {
        Inbox::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    /// Answers from two lists, and writes down what it was asked.
    #[derive(Default)]
    struct Script {
        got: Vec<Option<Got>>,
        woken: Vec<Woken>,
        asked: Vec<(&'static str, u64)>,
    }

    impl Port for Script {
        fn receive(&mut self, timeout_us: usize) -> Option<Got> {
            self.asked.push(("receive", timeout_us as u64));
            self.got.remove(0)
        }
        fn wait(&mut self, ms: u64) -> Woken {
            self.asked.push(("wait", ms));
            self.woken.remove(0)
        }
    }

    const CLIENTS: Woken = Woken { clients: true, link: false };
    const LINK: Woken = Woken { clients: false, link: true };
    const BOTH: Woken = Woken { clients: true, link: true };
    const OVER: Woken = Woken { clients: false, link: false };

    #[test]
    fn a_busy_client_costs_one_call_per_request() {
        let mut i = Inbox::new();
        let mut p = Script { got: [Some(Got::Request); 3].to_vec(), ..Script::default() };
        assert!((0..3).all(|_| i.next(&mut p, 700)));
        let linger = ("receive", LINGER_US as u64);
        assert_eq!(p.asked, [("receive", 0), linger, linger]);
        // it stops asking: one receive that runs out, then the sleep; after that no receive without a signal
        p = Script { got: [None].to_vec(), woken: [OVER, LINK].to_vec(), ..Script::default() };
        assert!(!i.next(&mut p, 700) && !i.next(&mut p, 300));
        assert_eq!(p.asked, [linger, ("wait", 700), ("wait", 300)]);
    }

    #[test]
    fn a_request_ends_the_sleep_and_a_frame_goes_first() {
        let mut i = Inbox::new();
        let mut p = Script { got: [None, Some(Got::Request)].to_vec(), woken: [CLIENTS].to_vec(), ..Script::default() };
        assert!(i.next(&mut p, 700), "a request is taken in the same call");
        assert_eq!(p.asked, [("receive", 0), ("wait", 700), ("receive", 0)]);

        p = Script { got: [None, Some(Got::Closed), None].to_vec(), woken: [BOTH, OVER].to_vec(), ..Script::default() };
        assert!(!i.next(&mut p, 700), "the frame first");
        assert!(i.next(&mut p, 700), "and the client is not forgotten, though the endpoint signals once");
        assert!(!i.next(&mut p, 700));
        assert_eq!(p.asked[2..], [("receive", 0), ("receive", 0), ("wait", 700)], "nobody asks again after a notice");
    }
}
