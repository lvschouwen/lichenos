use super::*;

#[test]
fn conversion_follows_the_published_formula() {
    // 0.4386 * raw - 27.88 * offset - 20.52, in milli-degrees
    assert_eq!(millidegrees(100, 2), 23_340); // 43.86 - 20.52
    assert_eq!(millidegrees(100, 1), 23_340 + 27_880); // offset -1
    assert_eq!(millidegrees(100, 3), 23_340 - 27_880); // offset 1
    assert_eq!(millidegrees(0, 2), -20_520);
    assert_eq!(millidegrees(255, 2), 91_323);
}

#[test]
fn the_calibration_word_is_sign_and_magnitude() {
    assert_eq!(calibration_tenths(0), 0);
    assert_eq!(calibration_tenths(0x0A), 10);
    assert_eq!(calibration_tenths(0x10A), -10);
    assert_eq!(calibration_tenths(0xFF), 255);
    assert_eq!(calibration_tenths(0x1FF), -255);
    assert_eq!(calibration_tenths(0xFFFF_FE0A), 10, "only the field's nine bits count");
}

#[test]
fn ranges_are_picked_by_the_edges_of_the_table() {
    assert_eq!(range_for(25), 2);
    assert_eq!(range_for(79), 2);
    assert_eq!(range_for(80), 1);
    assert_eq!(range_for(99), 1);
    assert_eq!(range_for(100), 0);
    assert_eq!(range_for(125), 0);
    assert_eq!(range_for(-10), 3);
    assert_eq!(range_for(-29), 3);
    assert_eq!(range_for(-30), 4);
    assert_eq!(range_for(-40), 4);
}

/// Raw byte that reads `deg` degrees (within one count) in range `range`.
fn raw_for(deg: i32, range: usize) -> u8 {
    (0..=255u8).min_by_key(|r| (millidegrees(*r, range) - deg * 1000).abs()).unwrap()
}

#[test]
fn the_first_reading_always_selects_a_range_then_settles() {
    let mut s = Sensor::new(0);
    // Room temperature in the default range: the first feed still writes the range once.
    let raw = raw_for(30, 2);
    assert_eq!(s.feed(raw), Reading::Retune { reg: 15 });
    match s.feed(raw) {
        Reading::Temp(mc) => assert!((mc - 30_000).abs() < 500, "{mc}"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_hot_reading_moves_to_the_hot_range_and_reads_again() {
    let mut s = Sensor::new(0);
    s.feed(raw_for(30, 2)); // first select
                            // The die heats to about 90 C: in the default range the byte reads as ~90 (outside 80)
    let hot = raw_for(90, 2);
    assert_eq!(s.feed(hot), Reading::Retune { reg: 7 });
    assert_eq!(s.range(), 1);
    // after the retune the same die reads about 90 C in the new range (a different raw byte)
    match s.feed(raw_for(90, 1)) {
        Reading::Temp(mc) => assert!((mc - 90_000).abs() < 500, "{mc}"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_cold_reading_moves_down_and_back_up() {
    let mut s = Sensor::new(0);
    s.feed(raw_for(20, 2));
    assert_eq!(s.feed(raw_for(-20, 2)), Reading::Retune { reg: 11 });
    assert!(matches!(s.feed(raw_for(-20, 3)), Reading::Temp(_)));
    assert_eq!(s.feed(raw_for(60, 3)), Reading::Retune { reg: 15 }, "above 50 C in the cold range: back to the middle");
}

#[test]
fn calibration_shifts_the_result_by_tenths() {
    let mut a = Sensor::new(0);
    let mut b = Sensor::new(25);
    let raw = raw_for(40, 2);
    a.feed(raw);
    b.feed(raw);
    let (Reading::Temp(ta), Reading::Temp(tb)) = (a.feed(raw), b.feed(raw)) else { panic!() };
    assert_eq!(ta - tb, 2_500);
}

#[test]
fn a_reading_beyond_the_sensor_is_refused_not_retuned_forever() {
    let mut s = Sensor::new(0);
    s.feed(raw_for(20, 2));
    // each retune moves one range hotter (91 C, then 119 C); the hottest range reads 147 C: past the sensor's limit
    assert!(matches!(s.feed(255), Reading::Retune { reg: 7 }));
    assert!(matches!(s.feed(255), Reading::Retune { reg: 5 }));
    assert_eq!(s.range(), 0);
    assert_eq!(s.feed(255), Reading::OutOfRange);
    assert_eq!(s.feed(255), Reading::OutOfRange, "stable: no retune loop");
}
