//! Home on a panel-order surface (gfx v2, #805): Home draws straight into the caller's surface slice (no staging
//! picture of its own), the result is what the upright drawing gives rotated, the damage is inside the surface, and keys
//! still move the selection and Enter launches.
use lichen_home::apps::AppList;
use lichen_home::platform::{Child, LaunchError, Radio, Sd, Status};
use lichen_home::present::render_into;
use lichen_home::{Home, Platform};
use lichen_sdk::gfx::panel_index;
use lichen_ui::Key;
use lichen_ui::Surface;

const N: usize = 720;

struct Fake(Vec<&'static str>, Vec<String>);
impl Platform for Fake {
    fn list_apps(&mut self, out: &mut AppList) -> bool {
        out.clear();
        for a in &self.0 {
            out.push(a);
        }
        true
    }
    fn status(&mut self) -> Status {
        Status { sd: Sd::Ready, battery_pct: Some(50), clock: None, radio: Radio::default() }
    }
    fn launch(&mut self, name: &str) -> Result<u32, LaunchError> {
        self.1.push(name.into());
        Ok(7)
    }
    fn poll(&mut self, _: u32) -> Child {
        Child::Running
    }
    fn stop(&mut self, _: u32) -> Result<(), LaunchError> {
        Ok(())
    }
}

fn home() -> Home<Fake> {
    Home::new(Fake(vec!["a", "b", "c", "d"], vec![]))
}

#[test]
fn the_panel_index_of_ui_sdk_and_gfx_agree() {
    for (w, h, x, y) in [(720, 720, 0, 0), (720, 720, 719, 3), (40, 30, 7, 29), (3, 9, 2, 8)] {
        assert_eq!(lichen_ui::panel_index(w, h, x, y), panel_index(w, h, x, y));
    }
}

#[test]
fn the_first_frame_is_what_the_upright_drawing_gives_rotated_and_needs_no_staging_picture() {
    // reference: Home drawn upright into its own picture
    let mut up = vec![0u16; N * N];
    let mut reference = home();
    let out = reference.frame(&mut Surface::new(&mut up, N as u32, N as u32, N).unwrap(), None);
    assert!(out.damage.is_some());
    // the path under test gets only the surface slice, poisoned so an undrawn pixel shows
    let mut surf = vec![0xDEADu16; N * N];
    let mut h = home();
    let r = render_into(&mut h, &mut surf, N as u16, N as u16, None).expect("the first frame is damage");
    assert!(r.x as usize + r.w as usize <= N && r.y as usize + r.h as usize <= N);
    assert_eq!((r.x, r.y, r.w, r.h), (0, 0, N as u16, N as u16), "the whole first frame");
    for y in (0..N).step_by(5) {
        for x in (0..N).step_by(3) {
            assert_eq!(surf[panel_index(N, N, x, y)], up[y * N + x], "({x}, {y})");
        }
    }
    assert!(surf.iter().all(|&p| p != 0xDEAD), "every pixel of the first frame was drawn");
}

/// A platform that answers nothing: no card, no battery, no process manager (no C6, no SD, no network).
struct Dead;
impl Platform for Dead {
    fn list_apps(&mut self, out: &mut AppList) -> bool {
        out.clear();
        out.push("Status");
        false
    }
    fn status(&mut self) -> Status {
        Status { sd: Sd::Unavailable, battery_pct: None, clock: None, radio: Radio::default() }
    }
    fn launch(&mut self, _: &str) -> Result<u32, LaunchError> {
        Err(LaunchError::Other)
    }
    fn poll(&mut self, _: u32) -> Child {
        Child::Unknown
    }
    fn stop(&mut self, _: u32) -> Result<(), LaunchError> {
        Err(LaunchError::NotFound)
    }
}

#[test]
fn the_first_frame_is_complete_and_keys_work_with_nothing_answering() {
    let mut surf = vec![0xDEADu16; N * N];
    let mut h = Home::new(Dead);
    let r = render_into(&mut h, &mut surf, N as u16, N as u16, None).expect("a first frame");
    assert_eq!((r.w, r.h), (N as u16, N as u16));
    assert!(surf.iter().all(|&p| p != 0xDEAD), "complete without any answer from the system");
    render_into(&mut h, &mut surf, N as u16, N as u16, Some(Key::Right)); // keys are accepted
                                                                          // Enter on a failed launch is an error screen, not a hang or a panic
    render_into(&mut h, &mut surf, N as u16, N as u16, Some(Key::Enter));
    assert!(h.visible(), "a launch that failed leaves Home on screen");
}

#[test]
fn an_unchanged_frame_damages_nothing_and_a_key_damages_only_what_moved() {
    let mut surf = vec![0u16; N * N];
    let mut h = home();
    render_into(&mut h, &mut surf, N as u16, N as u16, None).unwrap();
    assert_eq!(render_into(&mut h, &mut surf, N as u16, N as u16, None), None);
    let r = render_into(&mut h, &mut surf, N as u16, N as u16, Some(Key::Right)).expect("the selection moved");
    assert!((r.w as usize) < N && (r.h as usize) < N, "not a full repaint: {r:?}");
}

#[test]
fn keys_move_the_selection_and_enter_opens_through_the_surface_path() {
    let mut surf = vec![0u16; N * N];
    let mut h = home();
    for k in [None, Some(Key::Right), Some(Key::Down), Some(Key::Enter)] {
        render_into(&mut h, &mut surf, N as u16, N as u16, k);
    }
    // a card app: the press is announced first, and the start follows once that frame was presented
    assert!(h.launch_waits() && h.platform().1.is_empty());
    assert!(render_into(&mut h, &mut surf, N as u16, N as u16, None).is_some(), "the announcement is drawn");
    h.finish_launch();
    assert_eq!(h.platform().1, ["d"]);
    assert!(!h.visible(), "the child has the screen");
    assert_eq!(
        render_into(&mut h, &mut surf, N as u16, N as u16, None),
        None,
        "Home draws nothing while the child runs"
    );
}

#[test]
fn a_surface_of_a_size_home_cannot_draw_on_is_refused_not_drawn() {
    let mut h = home();
    // a slice too short for the surface, and a zero side
    let mut short = vec![0u16; 16];
    assert_eq!(render_into(&mut h, &mut short, 100, 100, None), None);
    assert!(short.iter().all(|&p| p == 0), "nothing drawn");
    let mut surf = vec![0u16; 100 * 100];
    assert_eq!(render_into(&mut h, &mut surf, 0, 100, None), None);
}
