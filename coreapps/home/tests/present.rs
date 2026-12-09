//! Home on a panel-order surface (gfx v2): the upright drawing reaches the surface rotated, the damage is inside the
//! surface, and keys still move the selection and Enter launches.
use lichen_home::apps::AppList;
use lichen_home::platform::{Child, LaunchError, Sd, Status};
use lichen_home::present::render;
use lichen_home::{Home, Platform};
use lichen_sdk::gfx::{panel_index, PanelPixels};
use lichen_ui::Key;

const N: usize = 720;

struct Fake(Vec<&'static str>, Vec<String>);
impl Platform for Fake {
    fn list_apps(&mut self, out: &mut AppList) {
        out.clear();
        for a in &self.0 {
            out.push(a);
        }
    }
    fn status(&mut self) -> Status {
        Status { sd: Sd::Ready, battery_pct: Some(50) }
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
fn the_first_frame_draws_everything_rotated_into_the_surface() {
    let (mut stage, mut surf) = (vec![0u16; N * N], vec![0u16; N * N]);
    let mut h = home();
    let mut panel = PanelPixels::new(&mut surf, N as u16, N as u16).unwrap();
    let r = render(&mut h, &mut stage, &mut panel, None).expect("the first frame is damage");
    assert!(r.x as usize + r.w as usize <= N && r.y as usize + r.h as usize <= N);
    // every pixel of the damaged rectangle is the staged one at its panel index
    for y in (r.y as usize..(r.y + r.h) as usize).step_by(11) {
        for x in (r.x as usize..(r.x + r.w) as usize).step_by(7) {
            assert_eq!(surf[panel_index(N, N, x, y)], stage[y * N + x], "({x}, {y})");
        }
    }
    assert!(stage.iter().any(|&p| p != 0), "something was drawn");
}

#[test]
fn an_unchanged_frame_damages_nothing_and_a_key_damages_only_what_moved() {
    let (mut stage, mut surf) = (vec![0u16; N * N], vec![0u16; N * N]);
    let mut h = home();
    let mut panel = PanelPixels::new(&mut surf, N as u16, N as u16).unwrap();
    render(&mut h, &mut stage, &mut panel, None).unwrap();
    assert_eq!(render(&mut h, &mut stage, &mut panel, None), None);
    let r = render(&mut h, &mut stage, &mut panel, Some(Key::Right)).expect("the selection moved");
    assert!((r.w as usize) < N && (r.h as usize) < N, "not a full repaint: {r:?}");
}

#[test]
fn keys_move_the_selection_and_enter_opens_through_the_surface_path() {
    let (mut stage, mut surf) = (vec![0u16; N * N], vec![0u16; N * N]);
    let mut h = home();
    let mut panel = PanelPixels::new(&mut surf, N as u16, N as u16).unwrap();
    for k in [None, Some(Key::Right), Some(Key::Down), Some(Key::Enter)] {
        render(&mut h, &mut stage, &mut panel, k);
    }
    assert_eq!(h.platform().1, ["d"]);
    assert!(!h.visible(), "the child has the screen");
    assert_eq!(render(&mut h, &mut stage, &mut panel, None), None, "Home draws nothing while the child runs");
}

#[test]
fn a_surface_of_a_size_home_cannot_draw_on_is_refused_not_drawn() {
    let (mut stage, mut surf) = (vec![0u16; 16], vec![0u16; 100 * 100]);
    let mut h = home();
    let mut panel = PanelPixels::new(&mut surf, 100, 100).unwrap();
    // the staging picture is too short for the surface
    assert_eq!(render(&mut h, &mut stage, &mut panel, None), None);
}
