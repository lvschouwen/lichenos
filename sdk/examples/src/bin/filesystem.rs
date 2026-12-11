//! A file app: write a file to the SD card, read it back, list the directory, log the result.
#![no_std]
#![no_main]

use lichen_sdk::abi::svc::id;
use lichen_sdk::fs::{open, Fs};
use lichen_sdk::log::Logger;
use lichen_sdk::manifest::{services, Spec};
use lichen_sdk::rt::Args;
use lichen_sdk::system::{Level, System};
use lichen_sdk::{entry, log, manifest, println, Result, Sys};

const SPEC: Spec = Spec {
    name: "filesystem",
    version: "0.1.0",
    caps: 0,
    services: services(&[id::FS, id::SYSTEM]),
    heap_max: 16 * 1024,
    shm_max: 0,
    handles: 8,
    cpu_permille: 100,
};
manifest!(SPEC);

const PATH: &str = "/sd/data/lichen-hello.txt";

fn main(_: Args) -> Result<()> {
    let mut fs = Fs::connect(Sys)?;
    let mut system = System::connect(Sys)?;
    let mut logger = Logger::new(&mut system);

    fs.write_file(PATH, b"written by a Lichen app\n")?;
    let mut buf = [0u8; 64];
    let n = fs.read_file(PATH, &mut buf)?;
    log!(logger, Level::Info, "read back {} bytes", n)?;

    // an installed app sees only its own directory
    let dir = fs.open("/sd/data", open::DIR)?;
    while let Some(e) = fs.read_dir(dir)? {
        println!("{} {} bytes", e.name(), e.size);
    }
    fs.close(dir)?;
    Ok(())
}
entry!(main);
