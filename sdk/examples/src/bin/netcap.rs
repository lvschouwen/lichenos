//! The capability bench tool (#770): an app that holds NO net capability (`caps: 0`) asks for a socket and must be refused, at
//! the connection or at the socket open, never given one. Prints `netcap: connect <result>` and `netcap: tcp <result>`, then
//! `netcap: RESULT PASS` when no socket came out of it (the kernel may refuse the launch itself, which is the stronger case and
//! prints nothing: the run reports the refusal), `RESULT FAIL` when a socket was granted.
#![no_std]
#![no_main]

use lichen_sdk::abi::svc::id;
use lichen_sdk::manifest::{services, Spec};
use lichen_sdk::net::{Family, Net};
use lichen_sdk::rt::Args;
use lichen_sdk::{entry, manifest, println, Error, Result, Sys};

const SPEC: Spec = Spec {
    name: "netcap",
    version: "0.1.0",
    caps: 0, // the point: no cap::NET
    services: services(&[id::NET]),
    heap_max: 16 * 1024,
    shm_max: 0,
    handles: 4,
    cpu_permille: 50,
};
manifest!(SPEC);

fn main(_: Args) -> Result<()> {
    let mut net = match Net::connect(Sys) {
        Ok(n) => n,
        Err(e) => {
            println!("netcap: connect refused {e:?}");
            println!("netcap: RESULT PASS");
            return Ok(());
        }
    };
    println!("netcap: connect ok");
    match net.tcp(Family::Any) {
        Ok(s) => {
            let _ = net.release(s);
            println!("netcap: tcp granted");
            println!("netcap: RESULT FAIL");
            Err(Error::INVAL)
        }
        Err(e) => {
            println!("netcap: tcp refused {e:?}");
            println!("netcap: RESULT PASS");
            Ok(())
        }
    }
}
entry!(main);
