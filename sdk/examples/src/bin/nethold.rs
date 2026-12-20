//! The socket holder (#770): opens TCP sockets, then UDP sockets, until the service refuses, prints how many it got and
//! then HOLDS them for 20 s and exits without releasing them (or the bench kills it earlier): a `netcount` before and after must agree. Needs
//! `cap::NET`.
#![no_std]
#![no_main]

use core::time::Duration;
use lichen_sdk::abi::manifest::cap;
use lichen_sdk::abi::svc::id;
use lichen_sdk::manifest::{services, Spec};
use lichen_sdk::net::{Family, Net, Socket};
use lichen_sdk::rt::Args;
use lichen_sdk::time::Clock;
use lichen_sdk::{entry, manifest, println, Result, Sys};

const SPEC: Spec = Spec {
    name: "nethold",
    version: "0.1.0",
    caps: cap::NET,
    services: services(&[id::NET]),
    heap_max: 16 * 1024,
    shm_max: 0,
    handles: 8,
    cpu_permille: 50,
};
manifest!(SPEC);

const MAX: usize = 64;
/// How long it holds the sockets before it exits WITHOUT releasing them: the kernel's cleanup of an exited app is the check.
const HOLD_S: u32 = 20;

/// Opens sockets with `open` until it fails or `MAX`; their handles stay in `held`. Returns the count and the refusal.
fn fill(net: &mut Net, udp: bool, held: &mut [Option<Socket>; MAX], at: &mut usize) -> (usize, &'static str) {
    let mut n = 0;
    while *at < MAX {
        let r = if udp { net.udp(Family::V4) } else { net.tcp(Family::V4) };
        match r {
            Ok(s) => {
                held[*at] = Some(s);
                *at += 1;
                n += 1;
            }
            Err(_) => return (n, "refused"),
        }
    }
    (n, "max")
}

fn main(_: Args) -> Result<()> {
    let mut net = Net::connect(Sys)?;
    let mut held = [None; MAX];
    let mut at = 0;
    let (tcp, t_end) = fill(&mut net, false, &mut held, &mut at);
    let (udp, u_end) = fill(&mut net, true, &mut held, &mut at);
    println!(
        "nethold: opened {tcp} tcp and {udp} udp sockets (tcp ended by {t_end}, udp by {u_end}; \"refused\" = the service's quota was reached)"
    );
    // never released: the kernel's cleanup of an exited or killed app is what the bench checks
    let _ = held;
    for _ in 0..HOLD_S {
        let _ = Clock(Sys).sleep(Duration::from_secs(1));
    }
    println!("nethold: exiting without releasing");
    Ok(())
}
entry!(main);
