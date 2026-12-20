//! The socket quota counter (#770): opens TCP sockets, then UDP sockets, until the service refuses, prints how many it got and
//! releases them all. The leak check compares two runs of this around a killed `nethold`: the counts must be equal. Needs
//! `cap::NET`.
#![no_std]
#![no_main]

use lichen_sdk::abi::manifest::cap;
use lichen_sdk::abi::svc::id;
use lichen_sdk::manifest::{services, Spec};
use lichen_sdk::net::{Family, Net, Socket};
use lichen_sdk::rt::Args;
use lichen_sdk::{entry, manifest, println, Result, Sys};

const SPEC: Spec = Spec {
    name: "netcount",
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
        "netcount: opened {tcp} tcp and {udp} udp sockets (tcp ended by {t_end}, udp by {u_end}; \"refused\" = the service's quota was reached)"
    );
    for s in held.iter().flatten() {
        let _ = net.release(*s);
    }
    println!("netcount: released");
    Ok(())
}
entry!(main);
