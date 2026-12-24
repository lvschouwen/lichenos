//! Notices (#953): a short title and a line of text for the person, shown as a banner over whatever is in front and kept in
//! the Notices app. For an app that works behind another one (a message came in, a job ended).
//!
//! `post` needs `cap::BACKGROUND` in the manifest and the gfx service among its services. Beside it, `System::notify` keeps the
//! count on Home's strip; the count goes when the app ends, a notice stays until it is removed or the badge restarts. The
//! system adds the app's name itself, takes out control characters and cuts long text. `Error::AGAIN`: too many in a short
//! time (drop it or put several in one), or the app has only just started (try again a little later). `Error::INVAL`: an empty title, or a Lichen from before notices.
//!
//! `post_tagged` gives a notice a number of the app's own (one per conversation, say). Once the person has seen it in the app,
//! `take_back(tag)` or `take_back_all` removes it, with its banner and its share of the status LED. Only what this process posted.
//!
//! A notice comes with one short tone (#874), at the person's volume and unless they switched it off. `post_with` takes
//! `Level::QUIET` for one that can wait: the banner and the list, no tone. A Lichen from before levels refuses such a post
//! (`Error::INVAL`).
use crate::abi::msg::MSG_MAX;
use crate::abi::svc::id;
use crate::abi::svc::notice::{Item, Reply, Request, TakeOpen, ToOpen, TEXT_MAX, TEXT_WIRE, TITLE_MAX, TITLE_WIRE};
use crate::abi::svc::proc::NAME_MAX;
use crate::client::Client;
use crate::os::{Error, Os, Result, Sys};

pub use crate::abi::svc::notice::{Level, KEEP};

#[derive(Debug)]
pub struct Notices<O: Os = Sys> {
    c: Client<O>,
}

/// One kept notice, an owned copy (`read`, the Notices app).
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Notice {
    pub id: u32,
    pub age_s: u32,
    /// Nobody had read it yet.
    pub new: bool,
    app: Text<NAME_MAX>,
    title: Text<TITLE_MAX>,
    text: Text<TEXT_MAX>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Text<const N: usize>([u8; N], u8);

impl<const N: usize> Text<N> {
    fn new(s: &str) -> Self {
        let s = clip(s, N);
        let mut t = Text([0; N], s.len() as u8);
        t.0[..s.len()].copy_from_slice(s.as_bytes());
        t
    }
    fn as_str(&self) -> &str {
        core::str::from_utf8(&self.0[..usize::from(self.1)]).unwrap_or("")
    }
}

/// The start of `s` that fits `max` bytes, ended before a NUL (the wire takes none).
fn clip(s: &str, max: usize) -> &str {
    let s = s.split('\0').next().unwrap_or("");
    let mut n = s.len().min(max);
    while !s.is_char_boundary(n) {
        n -= 1;
    }
    &s[..n]
}

impl Notice {
    pub fn new(i: &Item) -> Self {
        let (app, title, text) = (Text::new(i.app), Text::new(i.title), Text::new(i.text));
        Notice { id: i.id, age_s: i.age_s, new: i.new, app, title, text }
    }
    /// The sender, as the kernel names it.
    pub fn app(&self) -> &str {
        self.app.as_str()
    }
    pub fn title(&self) -> &str {
        self.title.as_str()
    }
    pub fn text(&self) -> &str {
        self.text.as_str()
    }
}

impl core::fmt::Debug for Notice {
    /// Without the texts: they may be somebody's message.
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "Notice {{ id: {}, new: {} }}", self.id, self.new)
    }
}

impl<O: Os> Notices<O> {
    pub fn connect(os: O) -> Result<Self> {
        Ok(Notices { c: Client::connect(os, id::GFX, None)? })
    }

    /// Leaves a notice: `title` says who or where (kept to 32 bytes), `text` what (80 bytes, may be empty).
    pub fn post(&mut self, title: &str, text: &str) -> Result<()> {
        self.post_tagged(title, text, 0)
    }

    /// `post` with a number for `take_back`. 0 is no tag.
    pub fn post_tagged(&mut self, title: &str, text: &str, tag: u32) -> Result<()> {
        self.post_with(title, text, tag, Level::NORMAL)
    }

    /// `post_tagged` with a level: how much it asks for attention.
    pub fn post_with(&mut self, title: &str, text: &str, tag: u32, level: Level) -> Result<()> {
        let mut b = [0; MSG_MAX];
        let req = Request::Post { title: clip(title, TITLE_WIRE), text: clip(text, TEXT_WIRE), tag, level };
        match self.c.call_plain::<_, Reply>(&req, &mut b)? {
            Reply::Posted => Ok(()),
            _ => Err(Error::PROTO),
        }
    }

    /// Takes away this process's notices with `tag`; fine when there are none. INVAL for 0, which is no tag, and on a Lichen
    /// from before this call. Needs `cap::BACKGROUND`, and does not count as a post.
    pub fn take_back(&mut self, tag: u32) -> Result<()> {
        if tag == 0 {
            return Err(Error::INVAL);
        }
        self.take(tag)
    }

    /// Takes away every notice this process posted, tagged or not.
    pub fn take_back_all(&mut self) -> Result<()> {
        self.take(0)
    }

    fn take(&mut self, tag: u32) -> Result<()> {
        let mut b = [0; MSG_MAX];
        match self.c.call_plain::<_, Reply>(&Request::TakeBack { tag }, &mut b)? {
            Reply::TakenBack => Ok(()),
            _ => Err(Error::PROTO),
        }
    }

    /// The newest notice older than id `before` (0: the newest), None past the last. `seen` marks it read. The Notices app
    /// only (`cap::NOTICES`; PERM for anyone else).
    pub fn read(&mut self, before: u32, seen: bool) -> Result<Option<Notice>> {
        let mut b = [0; MSG_MAX];
        match self.c.call_plain::<_, Reply>(&Request::Read { before, seen }, &mut b) {
            Ok(Reply::Item(i)) => Ok(Some(Notice::new(&i))),
            Ok(_) => Err(Error::PROTO),
            Err(Error::NOENT) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Takes notice `id` away, or all of them with 0. The Notices app only.
    pub fn remove(&mut self, id: u32) -> Result<()> {
        let mut b = [0; MSG_MAX];
        match self.c.call_plain::<_, Reply>(&Request::Remove { id }, &mut b)? {
            Reply::Removed => Ok(()),
            _ => Err(Error::PROTO),
        }
    }

    /// The person chose notice `id`: Home opens the app that posted it, once the caller has ended (within 5 s). NOENT: the
    /// notice is gone, or its sender is not known. The Notices app only.
    pub fn open(&mut self, id: u32) -> Result<()> {
        let mut b = [0; MSG_MAX];
        match self.c.call_plain::<_, Reply>(&Request::Open { id }, &mut b)? {
            Reply::Opening => Ok(()),
            _ => Err(Error::PROTO),
        }
    }
}

impl<O: Os> crate::gfx::Gfx<O> {
    /// The app the person chose in the Notices app, told once; NOENT for none. The launcher only (`cap::SHELL`), and on its
    /// own gfx connection, so it needs no second one.
    pub fn take_open<'b>(&mut self, buf: &'b mut [u8; MSG_MAX]) -> Result<&'b str> {
        self.c.call_plain::<_, ToOpen>(&TakeOpen, buf).map(|t| t.app)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abi::msg;
    use crate::client::testutil::{error, reply};
    use crate::mock::MockOs;
    use std::cell::RefCell;
    use std::format;
    use std::rc::Rc;
    use std::string::String;

    #[test]
    fn a_notice_is_posted_read_and_removed() {
        let os = MockOs::new();
        let kept = Rc::new(RefCell::new(None::<(String, String)>));
        let k = kept.clone();
        os.serve(id::GFX, move |_, bytes| {
            let (h, req) = msg::decode::<Request>(bytes).unwrap();
            let mut k = k.borrow_mut();
            match req.unwrap() {
                Request::Post { title: "", .. } => error(&h, crate::abi::err::EINVAL),
                Request::Post { title, text, .. } => {
                    *k = Some((title.into(), text.into()));
                    reply(&h, &Reply::Posted, None)
                }
                Request::Read { before: 0, seen } => match &*k {
                    Some((title, text)) => {
                        reply(&h, &Reply::Item(Item { id: 4, age_s: 2, new: !seen, app: "me", title, text }), None)
                    }
                    None => error(&h, crate::abi::err::ENOENT),
                },
                Request::Read { .. } => error(&h, crate::abi::err::ENOENT),
                Request::Remove { .. } => {
                    *k = None;
                    reply(&h, &Reply::Removed, None)
                }
                Request::TakeBack { .. } | Request::Open { .. } => unreachable!(),
            }
        });
        let mut n = Notices::connect(&os).unwrap();
        assert_eq!(n.read(0, true), Ok(None));
        n.post("Ada", "tea?").unwrap();
        let got = n.read(0, false).unwrap().unwrap();
        assert_eq!((got.id, got.age_s, got.new, got.app(), got.title(), got.text()), (4, 2, true, "me", "Ada", "tea?"));
        assert!(!format!("{got:?}").contains("tea"), "a debug print holds no text");
        assert_eq!(n.read(4, true), Ok(None));
        n.remove(4).unwrap();
        assert_eq!(n.read(0, true), Ok(None));
        assert_eq!(n.post("", "x"), Err(Error::INVAL));
        // longer than the wire takes, cut on a character; a NUL ends it
        n.post(&"\u{e9}".repeat(200), &"y".repeat(500)).unwrap();
        assert_eq!(kept.borrow().as_ref().map(|k| (k.0.len(), k.1.len())), Some((TITLE_WIRE, TEXT_WIRE)));
        n.post("a\0b", "").unwrap();
        assert_eq!(kept.borrow().as_ref().unwrap().0, "a");
    }

    #[test]
    fn a_notice_is_chosen_and_the_launcher_is_told_which_app() {
        let os = MockOs::new();
        let chosen = Rc::new(RefCell::new(false));
        let c = chosen.clone();
        os.serve(id::GFX, move |_, bytes| {
            if let Ok((h, Ok(TakeOpen))) = msg::decode::<TakeOpen>(bytes) {
                return match c.replace(false) {
                    true => reply(&h, &ToOpen { app: "meshcore" }, None),
                    false => error(&h, crate::abi::err::ENOENT),
                };
            }
            let (h, req) = msg::decode::<Request>(bytes).unwrap();
            match req.unwrap() {
                Request::Open { id: 4 } => {
                    *c.borrow_mut() = true;
                    reply(&h, &Reply::Opening, None)
                }
                _ => error(&h, crate::abi::err::ENOENT),
            }
        });
        let mut n = Notices::connect(&os).unwrap();
        let mut home = crate::gfx::Gfx::connect(&os).unwrap();
        let mut b = [0; MSG_MAX];
        assert_eq!(n.open(5), Err(Error::NOENT));
        assert_eq!(home.take_open(&mut b), Err(Error::NOENT));
        n.open(4).unwrap();
        assert_eq!(home.take_open(&mut b), Ok("meshcore"));
        assert_eq!(home.take_open(&mut b), Err(Error::NOENT));
    }

    #[test]
    fn a_post_is_normal_unless_it_says_quiet() {
        let os = MockOs::new();
        let seen = Rc::new(RefCell::new(std::vec::Vec::new()));
        let s = seen.clone();
        os.serve(id::GFX, move |_, bytes| {
            let (h, req) = msg::decode::<Request>(bytes).unwrap();
            let Ok(Request::Post { tag, level, .. }) = req else { panic!("{req:?}") };
            s.borrow_mut().push((tag, level));
            reply(&h, &Reply::Posted, None)
        });
        let mut n = Notices::connect(&os).unwrap();
        n.post("a", "").unwrap();
        n.post_tagged("b", "", 4).unwrap();
        n.post_with("c", "", 0, Level::QUIET).unwrap();
        n.post_with("d", "", 5, Level::QUIET).unwrap();
        let (normal, quiet) = (Level::NORMAL, Level::QUIET);
        assert_eq!(*seen.borrow(), [(0, normal), (4, normal), (0, quiet), (5, quiet)]);
    }

    #[test]
    fn a_tag_goes_with_a_post_and_names_what_is_taken_back() {
        let os = MockOs::new();
        let tags = Rc::new(RefCell::new(std::vec::Vec::new()));
        let t = tags.clone();
        os.serve(id::GFX, move |_, bytes| {
            let (h, req) = msg::decode::<Request>(bytes).unwrap();
            match req.unwrap() {
                Request::Post { tag, .. } => {
                    t.borrow_mut().push(tag);
                    reply(&h, &Reply::Posted, None)
                }
                Request::TakeBack { tag } => {
                    t.borrow_mut().retain(|x| tag != 0 && *x != tag);
                    reply(&h, &Reply::TakenBack, None)
                }
                _ => error(&h, crate::abi::err::EPERM),
            }
        });
        let mut n = Notices::connect(&os).unwrap();
        n.post("a", "").unwrap();
        n.post_tagged("b", "", 1).unwrap();
        n.post_tagged("c", "", 2).unwrap();
        n.take_back(1).unwrap();
        assert_eq!(*tags.borrow(), [0, 2]);
        // a variable that happens to be 0 does not empty the list
        assert_eq!(n.take_back(0), Err(Error::INVAL));
        assert_eq!(*tags.borrow(), [0, 2]);
        n.take_back_all().unwrap();
        assert!(tags.borrow().is_empty());
    }
}
