//! Bench app for #772: keeps one Persistent and one Session secret and reports what it finds on the next launch.
//! It prints only counts and match flags, never a value.
#![no_std]
#![no_main]

use lichen_sdk::abi::manifest::cap;
use lichen_sdk::abi::svc::id;
use lichen_sdk::manifest::{services, Spec};
use lichen_sdk::rt::Args;
use lichen_sdk::secret::{Persist, Secret};
use lichen_sdk::{entry, manifest, println, Error, Sys};

const SPEC: Spec = Spec {
    name: "secrettest",
    version: "0.1.0",
    caps: cap::APP_SECRETS,
    services: services(&[id::SECRET]),
    heap_max: 16 * 1024,
    shm_max: 0,
    handles: 4,
    cpu_permille: 100,
};
manifest!(SPEC);

const P: &[u8] = b"persist-value-0001";
const S: &[u8] = b"session-value-0002";

fn probe(s: &mut Secret, key: &str, want: &[u8]) -> &'static str {
    let mut out = [0u8; 64];
    match s.get(key, &mut out) {
        Ok(n) if &out[..n] == want => "match",
        Ok(_) => "other",
        Err(Error::NOENT) => "none",
        Err(_) => "err",
    }
}

fn main(_: Args) {
    let Ok(mut s) = Secret::connect(Sys) else {
        println!("secrettest: connect failed");
        return;
    };
    let persistent = s.persistent();
    let held = s.held();
    println!("secrettest: persistent={persistent:?} held={held:?}");
    let (p, q) = (probe(&mut s, "p1", P), probe(&mut s, "s1", S));
    println!("secrettest: found p1={p} s1={q}");
    if p == "none" {
        println!("secrettest: put p1 {:?}", s.put("p1", P, Persist::Persistent).is_ok());
    }
    if q == "none" {
        println!("secrettest: put s1 {:?}", s.put("s1", S, Persist::Session).is_ok());
    }
    println!("secrettest: done");
}
entry!(main);
