//! The surface protocol (#632a): round trips, exact lengths and boundary validation.
use lichen_gfx::proto::*;
use lichen_gfx::Rect;

fn enc_req(r: Request) -> Vec<u8> {
    let mut b = [0u8; MSG_MAX];
    let n = r.encode(&mut b);
    b[..n].to_vec()
}

fn samples() -> Vec<Request> {
    let mut v = vec![];
    for x in [0u32, 1, 719, 720, u32::MAX] {
        v.push(Request::Create { w: x, h: 720 - x.min(720), format: Format::Rgb565 });
        v.push(Request::Create { w: x, h: x, format: Format::Rgb565Panel });
        v.push(Request::Destroy { id: x });
        v.push(Request::Present { id: x });
        v.push(Request::Attach { id: x, stride: x, offset: !x });
        v.push(Request::Damage { id: x, x, y: !x, w: x, h: 1 });
    }
    v
}

#[test]
fn every_request_round_trips_within_msg_max() {
    for r in samples() {
        let b = enc_req(r);
        assert!(b.len() <= MSG_MAX);
        assert_eq!(Request::decode(&b), Ok(r));
    }
}

#[test]
fn every_event_round_trips() {
    let evs = [
        Event::Created { id: 7 },
        Event::Presented { id: 7, seq: u32::MAX },
        Event::Configure { id: 1, w: 720, h: 400 },
        Event::Close { id: 9 },
        Event::Failed { code: 22 },
    ];
    for e in evs {
        let mut b = [0u8; MSG_MAX];
        let n = e.encode(&mut b);
        assert_eq!(Event::decode(&b[..n]), Ok(e));
    }
}

#[test]
fn a_message_of_any_other_length_is_refused() {
    for r in samples() {
        let b = enc_req(r);
        assert_eq!(Request::decode(&b[..b.len() - 1]), Err(Error::Length));
        let mut longer = b.clone();
        longer.push(0);
        assert_eq!(Request::decode(&longer), Err(Error::Length));
    }
    assert_eq!(Request::decode(&[]), Err(Error::Length));
    assert_eq!(Request::decode(&[0u8; MSG_MAX + 1]), Err(Error::BadOp));
    assert_eq!(Request::decode(&[200]), Err(Error::BadOp));
    // an event op is not a request, and the reverse
    assert_eq!(Request::decode(&[0x81, 0, 0, 0, 0]), Err(Error::BadOp));
    assert_eq!(Event::decode(&[2, 0, 0, 0, 0]), Err(Error::BadOp));
}

#[test]
fn bad_format_and_reserved_bytes_are_refused() {
    let mut b = enc_req(Request::Create { w: 10, h: 10, format: Format::Rgb565 });
    b[9] = 0;
    assert_eq!(Request::decode(&b), Err(Error::BadField));
    b[9] = 3;
    assert_eq!(Request::decode(&b), Err(Error::BadField));
    b[9] = 1;
    b[11] = 1;
    assert_eq!(Request::decode(&b), Err(Error::BadField));
}

#[test]
fn garbage_never_panics() {
    let mut x = 0x2545_F491_4F6C_DD1Du64;
    for _ in 0..20_000 {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        let n = (x % 40) as usize;
        let mut m: Vec<u8> = (0..n).map(|i| (x >> (i % 8 * 8)) as u8).collect();
        if n > 0 {
            m[0] = [1, 2, 3, 4, 5, 0x81, 0x83, x as u8][(x >> 60) as usize % 8];
        }
        let _ = Request::decode(&m);
        let _ = Event::decode(&m);
    }
}

#[test]
fn surface_sizes_are_within_the_screen() {
    assert!(Geometry::new(720, 720, Format::Rgb565).is_ok());
    for (w, h) in [(0, 10), (10, 0), (721, 10), (10, 721), (u32::MAX, 1)] {
        assert_eq!(Geometry::new(w, h, Format::Rgb565), Err(Error::BadGeometry));
    }
}

#[test]
fn attach_needs_stride_and_grant_to_hold_the_picture() {
    let g = Geometry::new(100, 50, Format::Rgb565).unwrap();
    assert_eq!(g.min_stride(), 200);
    assert_eq!(g.check_attach(200, 0, 200 * 50), Ok(()));
    assert_eq!(g.check_attach(200, 0, 200 * 50 - 1), Err(Error::GrantTooSmall));
    assert_eq!(g.check_attach(256, 0, 256 * 50), Ok(()));
    assert_eq!(g.check_attach(256, 0, 200 * 50), Err(Error::GrantTooSmall), "padding counts");
    assert_eq!(g.check_attach(200, 4096, 4096 + 200 * 50), Ok(()));
    assert_eq!(g.check_attach(200, 4096, 200 * 50), Err(Error::GrantTooSmall), "offset counts");
    assert_eq!(g.check_attach(198, 0, 1 << 20), Err(Error::BadStride), "below one line");
    assert_eq!(g.check_attach(201, 0, 1 << 20), Err(Error::BadStride), "odd");
    assert_eq!(g.check_attach(200, 1, 1 << 20), Err(Error::BadStride), "offset off a pixel");
    assert_eq!(g.check_attach(STRIDE_MAX + 2, 0, u64::MAX), Err(Error::BadStride));
    assert_eq!(g.check_attach(200, u32::MAX - 1, u32::MAX as u64), Err(Error::GrantTooSmall), "no wrap");
    assert_eq!(g.check_attach(0, 0, 1 << 20), Err(Error::BadStride));
}

#[test]
fn a_panel_order_surface_is_measured_by_columns() {
    // 100 wide, 50 high: 100 columns of 50 pixels
    let g = Geometry::new(100, 50, Format::Rgb565Panel).unwrap();
    assert_eq!(g.min_stride(), 100);
    assert_eq!(g.check_attach(100, 0, 100 * 100), Ok(()));
    assert_eq!(g.check_attach(100, 0, 100 * 100 - 1), Err(Error::GrantTooSmall));
    assert_eq!(g.check_attach(98, 0, 1 << 20), Err(Error::BadStride));
}

#[test]
fn full_screen_surface_fits_the_stride_cap() {
    let g = Geometry::new(720, 720, Format::Rgb565).unwrap();
    assert_eq!(g.check_attach(1440, 0, 1440 * 720), Ok(()));
}

#[test]
fn damage_must_lie_inside_the_surface() {
    let g = Geometry::new(100, 50, Format::Rgb565).unwrap();
    assert_eq!(g.check_damage(0, 0, 100, 50), Ok(Rect::new(0, 0, 100, 50)));
    assert_eq!(g.check_damage(99, 49, 1, 1), Ok(Rect::new(99, 49, 1, 1)));
    for (x, y, w, h) in [(0, 0, 101, 50), (0, 0, 100, 51), (100, 0, 1, 1), (0, 50, 1, 1), (0, 0, 0, 5), (0, 0, 5, 0)] {
        assert_eq!(g.check_damage(x, y, w, h), Err(Error::BadGeometry), "{x} {y} {w} {h}");
    }
    assert_eq!(g.check_damage(u32::MAX, 0, 2, 1), Err(Error::BadGeometry), "no wrap");
    assert_eq!(g.check_damage(1, 1, u32::MAX, 1), Err(Error::BadGeometry));
}
