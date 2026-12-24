//! Bench stand-in for a system service (#782): the role `Service(id)` process the kernel starts from the slot's bundle.
//! It answers every call on its endpoint with the bytes it carried (the echo service's ECHO op) until the kernel ends it.
//! Never in a prod image: the prod table is empty until #630 brings the real fs and gfx.
#![no_std]
#![no_main]

use abi::kobj::IpcDesc;
use lichen_abi as abi;

/// The manifest blob, built by build.rs; it must equal the image's table entry (ADR-001 section 3).
#[used]
#[unsafe(link_section = ".lichen.manifest")]
static MANIFEST: [u8; include_bytes!(concat!(env!("OUT_DIR"), "/manifest.bin")).len()] =
    *include_bytes!(concat!(env!("OUT_DIR"), "/manifest.bin"));

fn ipc(nr: usize, a0: usize, d: &mut IpcDesc, timeout: usize) -> isize {
    let mut raw = [0u8; IpcDesc::SIZE];
    if d.encode(&mut raw).is_err() {
        return abi::err::EINVAL;
    }
    let p = raw.as_mut_ptr() as usize;
    let r = if nr == abi::sys::IPC_REPLY { abi::syscall(nr, p, 0, 0) } else { abi::syscall(nr, a0, p, timeout) };
    d.decode_out(&raw);
    r
}

// a message buffer and little else; its place is 8 KiB (tools/image_stack.py)
lichen_abi::stack!(2 * 1024);

#[unsafe(no_mangle)]
pub extern "C" fn app_main(recv_handle: usize, _a1: usize, _a2: usize, _a3: usize) -> isize {
    abi::write("echo-svc: up\n");
    let mut buf = [0u8; 64];
    loop {
        let mut d = IpcDesc { recv_ptr: buf.as_mut_ptr() as u32, recv_cap: buf.len() as u32, ..IpcDesc::default() };
        let got = ipc(abi::sys::IPC_RECV, recv_handle, &mut d, abi::calls::TIMEOUT_FOREVER as usize) == 0;
        if got && d.out_handle != 0 {
            // only the bytes are echoed: a handle that came along is closed
            abi::handle_close(d.out_handle as usize);
        }
        if !got || d.out_reply == 0 {
            // a notice (a client closed) carries no reply to give
            abi::yield_now();
            continue;
        }
        let mut r =
            IpcDesc { send_ptr: buf.as_ptr() as u32, send_len: d.out_len, reply: d.out_reply, ..IpcDesc::default() };
        let _ = ipc(abi::sys::IPC_REPLY, 0, &mut r, 0);
    }
}
