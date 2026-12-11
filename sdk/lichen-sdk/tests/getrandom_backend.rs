//! `getrandom_custom_backend!` (#772): the symbol getrandom 0.3's custom backend calls, over the rng service. On the host
//! there is no kernel (every call answers ENOSYS), so the point here is the shape: it builds against getrandom's `Error`,
//! zeroes the buffer it was given and reports an error rather than leave bytes that came from nowhere.
lichen_sdk::getrandom_custom_backend!();

#[test]
fn without_a_service_the_buffer_is_zeroed_and_the_call_fails() {
    let mut buf = [0xAAu8; 16];
    // SAFETY: a valid writable buffer of its own length.
    let r = unsafe { __getrandom_v03_custom(buf.as_mut_ptr(), buf.len()) };
    assert!(r.is_err());
    assert_eq!(buf, [0u8; 16]);
}
