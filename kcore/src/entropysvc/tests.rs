use super::*;
use lichen_abi::msg::encode;
extern crate std;
use std::vec::Vec;

const RNG: u32 = 77;

struct Fake {
    state: State,
    next: u32,
    /// Fail the read after this many successes.
    fail_after: Option<u32>,
    reads: u32,
    /// The liveness counter, and whether it moves during a batch.
    counter_moves: bool,
    batches: u32,
}

impl Fake {
    fn new() -> Self {
        Fake { state: State::Up, next: 0x0102_0304, fail_after: None, reads: 0, counter_moves: true, batches: 0 }
    }
}

impl Host for Fake {
    fn is_rng(&self, pid: u32) -> bool {
        pid == RNG
    }
    fn info(&self) -> Info {
        Info { state: self.state, chip_major: 1 }
    }
    fn sample(&mut self) -> Result<u32, ReadError> {
        if self.fail_after.is_some_and(|n| self.reads >= n) {
            return Err(ReadError);
        }
        self.reads += 1;
        self.next = self.next.wrapping_add(0x1111_1111);
        Ok(self.next)
    }
    fn code(&mut self) -> Result<u32, ReadError> {
        if self.fail_after.is_some_and(|n| self.reads >= n) {
            return Err(ReadError);
        }
        self.reads += 1;
        Ok(0xF0 + self.reads)
    }
    fn batch_ok(&mut self) -> bool {
        self.batches += 1;
        self.counter_moves
    }
}

fn call(s: &mut EntropySvc<Fake>, pid: u32, req: &Request) -> Result<Vec<u8>, isize> {
    let mut buf = [0u8; MSG_MAX];
    let n = encode(req, 1, &mut buf).expect("encodes");
    match s.call(id::ENTROPY, &ConnInfo { conn: 0, client: 0, pid, badge: 1, caps: 0 }, &mut buf, n, Moved::NONE, false)
    {
        SvcOut::Reply { len, .. } => Ok(buf[..len as usize].to_vec()),
        SvcOut::Fail(e) => Err(e),
        SvcOut::Hold => panic!("held"),
    }
}

fn words(m: &[u8]) -> Vec<u32> {
    match decode::<Reply>(m).unwrap().1.unwrap() {
        Reply::Words { data } => data.chunks(4).map(|c| u32::from_le_bytes(c.try_into().unwrap())).collect(),
        r => panic!("{r:?}"),
    }
}

fn codes(m: &[u8]) -> Vec<u32> {
    match decode::<Reply>(m).unwrap().1.unwrap() {
        Reply::Codes { data } => data.chunks(4).map(|c| u32::from_le_bytes(c.try_into().unwrap())).collect(),
        r => panic!("{r:?}"),
    }
}

#[test]
fn codes_come_from_the_code_path_in_a_codes_reply_and_a_dead_adc_refuses_them() {
    let mut s = EntropySvc::new(Fake::new());
    assert_eq!(codes(&call(&mut s, RNG, &Request::Codes { words: 3 }).unwrap()), std::vec![0xF1, 0xF2, 0xF3]);
    // the RNG_DATA words stay a separate reply kind
    assert_eq!(words(&call(&mut s, RNG, &Request::Sample { words: 1 }).unwrap()).len(), 1);
    assert_eq!(call(&mut s, 1, &Request::Codes { words: 1 }).unwrap_err(), err::EPERM);
    s.host().counter_moves = false;
    assert_eq!(call(&mut s, RNG, &Request::Codes { words: 2 }).unwrap_err(), err::EIO);
    s.host().counter_moves = true;
    s.host().fail_after = Some(s.host().reads + 1);
    assert_eq!(call(&mut s, RNG, &Request::Codes { words: 2 }).unwrap_err(), err::EIO, "a failed read is no code");
    s.host().state = State::Failed;
    assert_eq!(call(&mut s, RNG, &Request::Codes { words: 1 }).unwrap_err(), err::ENODEV);
}

#[test]
fn only_the_rng_process_may_ask_and_nothing_is_read_for_anyone_else() {
    let mut s = EntropySvc::new(Fake::new());
    for pid in [0, 1, RNG + 1] {
        assert_eq!(call(&mut s, pid, &Request::Sample { words: 4 }).unwrap_err(), err::EPERM);
        assert_eq!(call(&mut s, pid, &Request::Info).unwrap_err(), err::EPERM);
    }
    assert_eq!(s.host().reads, 0);
}

#[test]
fn a_sample_is_the_asked_number_of_raw_words_in_order() {
    let mut s = EntropySvc::new(Fake::new());
    let got = words(&call(&mut s, RNG, &Request::Sample { words: 3 }).unwrap());
    assert_eq!(got, std::vec![0x1213_1415, 0x2324_2526, 0x3435_3637]);
    let max = words(&call(&mut s, RNG, &Request::Sample { words: MAX_WORDS }).unwrap());
    assert_eq!(max.len(), MAX_WORDS as usize);
    assert_eq!(s.host().reads, 3 + MAX_WORDS as u32);
}

#[test]
fn a_source_that_is_not_up_gives_no_samples() {
    let mut s = EntropySvc::new(Fake::new());
    s.host().state = State::Down;
    assert_eq!(call(&mut s, RNG, &Request::Sample { words: 1 }).unwrap_err(), err::EAGAIN);
    s.host().state = State::Failed;
    assert_eq!(call(&mut s, RNG, &Request::Sample { words: 1 }).unwrap_err(), err::ENODEV);
    assert_eq!(s.host().reads, 0, "no register is read for a source that is not up");
    // INFO still answers: that is how the rng process learns the state
    let m = call(&mut s, RNG, &Request::Info).unwrap();
    assert!(
        matches!(decode::<Reply>(&m).unwrap().1.unwrap(), Reply::Info(i) if i.state == State::Failed && i.chip_major == 1)
    );
}

#[test]
fn a_failed_read_is_an_error_never_a_partial_answer() {
    let mut s = EntropySvc::new(Fake::new());
    s.host().fail_after = Some(2);
    assert_eq!(call(&mut s, RNG, &Request::Sample { words: 4 }).unwrap_err(), err::EIO);
}

#[test]
fn malformed_requests_and_oneway_sends_are_refused() {
    let mut s = EntropySvc::new(Fake::new());
    let mut buf = [0u8; MSG_MAX];
    let n = encode(&Request::Info, 1, &mut buf).unwrap();
    let c = ConnInfo { conn: 0, client: 0, pid: RNG, badge: 1, caps: 0 };
    assert!(matches!(s.call(id::ENTROPY, &c, &mut buf, n, Moved::NONE, true), SvcOut::Fail(e) if e == err::ENOTSUP));
    let mut junk = [0xFFu8; MSG_MAX];
    assert!(matches!(s.call(id::ENTROPY, &c, &mut junk, 9, Moved::NONE, false), SvcOut::Fail(_)));
    assert_eq!(s.host().reads, 0);
}

#[test]
fn a_source_whose_counter_does_not_move_gives_no_words() {
    let mut s = EntropySvc::new(Fake::new());
    s.host().counter_moves = false;
    // the words may look random: that is why the counter, not the words, decides
    assert_eq!(call(&mut s, RNG, &Request::Sample { words: 4 }).unwrap_err(), err::EIO);
    assert_eq!(s.host().batches, 1);
    s.host().counter_moves = true;
    assert!(call(&mut s, RNG, &Request::Sample { words: 4 }).is_ok());
}

/// The kernel's host: a code read that finds the ADC dead fails, and `batch_ok` then marks the source `Failed`.
struct DyingAdc {
    state: State,
    dead: bool,
}

impl Host for DyingAdc {
    fn is_rng(&self, pid: u32) -> bool {
        pid == RNG
    }
    fn info(&self) -> Info {
        Info { state: self.state, chip_major: 1 }
    }
    fn sample(&mut self) -> Result<u32, ReadError> {
        Ok(0xC5D5_4B59)
    }
    fn code(&mut self) -> Result<u32, ReadError> {
        if self.dead {
            Err(ReadError)
        } else {
            Ok(0xFB)
        }
    }
    fn batch_ok(&mut self) -> bool {
        if self.dead {
            self.state = State::Failed;
        }
        !self.dead
    }
}

#[test]
fn a_code_read_that_finds_the_adc_dead_fails_the_source_for_info_and_sample_too() {
    let mut s = EntropySvc::new(DyingAdc { state: State::Up, dead: false });
    let mut buf = [0u8; MSG_MAX];
    let c = ConnInfo { conn: 0, client: 0, pid: RNG, badge: 1, caps: 0 };
    let mut ask = |s: &mut EntropySvc<DyingAdc>, req: &Request| {
        let n = encode(req, 1, &mut buf).unwrap();
        match s.call(id::ENTROPY, &c, &mut buf, n, Moved::NONE, false) {
            SvcOut::Reply { .. } => Ok(()),
            SvcOut::Fail(e) => Err(e),
            SvcOut::Hold => panic!("held"),
        }
    };
    assert!(ask(&mut s, &Request::Codes { words: 2 }).is_ok());
    s.host().dead = true;
    assert_eq!(ask(&mut s, &Request::Codes { words: 2 }), Err(err::EIO));
    assert_eq!(s.host().state, State::Failed, "the failed read reached the host's judgement");
    assert_eq!(ask(&mut s, &Request::Sample { words: 1 }), Err(err::ENODEV), "no RNG_DATA from a failed source");
}
