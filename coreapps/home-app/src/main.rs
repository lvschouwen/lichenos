//! Home as an app image: the grid, the status strip, the launch request. The logic is in `lichen_home` (host-tested);
//! this is only the event loop over the SDK's gfx and input services.
#![no_std]
#![no_main]

extern crate alloc;

use lichen_home::apps::AppName;
use lichen_home::home::Focus;
use lichen_home::keys::Presses;
use lichen_home::present::render_into;
use lichen_home::{Home, SdkPlatform};
use lichen_sdk::abi::msg::MSG_MAX;
use lichen_sdk::abi::svc::id;
use lichen_sdk::events::{fired, Hub};
use lichen_sdk::gfx::{Gfx, PixelFormat};
use lichen_sdk::input::{Event, Input, KeyAction};
use lichen_sdk::manifest::{services, Spec};
use lichen_sdk::rt::Args;
use lichen_sdk::{entry, manifest, Result, Sys};
use lichen_ui::Key;

const SPEC: Spec = Spec {
    name: "Home",
    version: "0.1.0",
    // the shell: raises a launched child's surface and gives it the focus (gfx FOCUS), and launches the core apps (proc
    // SPAWN, which the kernel allows to a caller holding SHELL as well, #841)
    caps: lichen_sdk::abi::manifest::cap::SHELL | lichen_sdk::abi::manifest::cap::SPAWN,
    services: services(&[id::GFX, id::INPUT, id::FS, id::SYSTEM, id::PROC]),
    // No staging picture (#805): Home draws straight into the mapped surface, and its lists and state are on the stack
    // (the 1 MiB it needed for the upright picture is gone). Stated assumption: the core-app start hands Home its
    // surface SHM from the System reserve (#792, #787 step 2); Home keeps only these two limits inside that reserve and
    // allocates no frame buffer of its own. `shm_max` holds the one 720 x 720 x 2 surface (1,036,800 B) and room.
    heap_max: 8 * 1024, // it allocates nothing itself
    shm_max: 1152 * 1024,
    handles: 16,
    cpu_permille: 200,
};
manifest!(SPEC);

/// How often the SD card and battery are looked at again.
const REFRESH_US: u64 = 2_000_000;
/// How often the pocket lock and the screensaver are asked about (#863, #948): a cover appears, its bar moves and the
/// clock goes within a quarter second.
const LOCK_US: u64 = 250_000;
/// While a hand-over is pending (the child has no surface yet, so gfx FOCUS is refused): look again soon.
const RETRY_US: u64 = 100_000;

fn main(_: Args) -> Result<()> {
    lichen_home::present::load_theme(Sys);
    let mut hub = Hub::new(Sys)?;
    let mut gfx = Gfx::connect(Sys)?;
    let mut input = Input::connect(Sys, &mut hub)?;
    let (timer, tick) = hub.timer()?;
    let info = gfx.display_info()?;
    let mut surface = gfx.create_surface(info.width, info.height, PixelFormat::Rgb565Panel)?;
    let granted = input.focus()?;
    let clock = lichen_sdk::time::Clock(Sys);
    let mut home = Home::new(SdkPlatform::connect(Sys));
    home.started(granted);
    let mut next_refresh = clock.now()?.as_micros() + REFRESH_US;
    loop {
        draw(&mut home, &mut gfx, &mut surface, None)?;
        // an app chosen in Notices starts without a key (#956): "Starting" was just shown
        if home.launch_waits() {
            home.finish_launch();
            home.sync_focus(&mut ShellFocus { input: &mut input, gfx: &mut gfx });
        }
        let wait = if home.needs_retry() { RETRY_US } else { LOCK_US };
        timer.set(clock.now()?.as_micros() + wait, 0)?;
        let bits = hub.wait_forever()?;
        let mut keys = Presses::new();
        if input.ready(bits) {
            input.drain(|e| match e {
                Event::Key(k) if k.action == KeyAction::Down => keys.push(k.code),
                Event::FocusGained => home.on_focus(true),
                Event::FocusLost => home.on_focus(false),
                Event::Key(_) => {}
            })?;
        }
        let now = clock.now()?.as_micros();
        if fired(bits, tick) && now >= next_refresh {
            home.tick();
            next_refresh = now + REFRESH_US;
        }
        home.poll_cover();
        home.poll_child();
        home.poll_parked();
        home.poll_unseen(now);
        // before the keys: when this opens the app chosen in Notices, they were pressed there and are nobody's now
        if home.sync_focus(&mut ShellFocus { input: &mut input, gfx: &mut gfx }) {
            continue;
        }
        for key in keys.iter() {
            let asked = home.asking();
            draw(&mut home, &mut gfx, &mut surface, key)?;
            // a question ends an app: it is answered by a key pressed after it showed, not by one that came with this
            if !asked && home.asking() {
                break;
            }
            // a card app takes seconds to start: show "Starting" first, then start it
            if home.launch_waits() {
                draw(&mut home, &mut gfx, &mut surface, None)?;
                home.finish_launch();
            }
        }
        // A launch hands the keyboard to the child; an ended child hands it back.
        home.sync_focus(&mut ShellFocus { input: &mut input, gfx: &mut gfx });
    }
}

/// The hand-over seams over the real services: keys through the input service, the screen through gfx.
struct ShellFocus<'a> {
    input: &'a mut Input<Sys>,
    gfx: &'a mut Gfx,
}
impl Focus for ShellFocus<'_> {
    fn focus(&mut self) -> Result<bool> {
        self.input.focus()
    }
    fn raise(&mut self, pid: u32) -> Result<()> {
        self.gfx.focus(pid)
    }
    fn take_open(&mut self) -> Option<AppName> {
        self.gfx.take_open(&mut [0; MSG_MAX]).ok().map(AppName::new)
    }
}

fn draw(
    home: &mut Home<SdkPlatform<Sys>>,
    gfx: &mut Gfx,
    surface: &mut lichen_sdk::gfx::Surface,
    key: Option<Key>,
) -> Result<()> {
    // a key is Home's also while it waits for an app that shows nothing yet (#964)
    if !home.visible() && key.is_none() {
        return Ok(());
    }
    let (w, h) = surface.size();
    let mut map = surface.map()?;
    #[cfg(feature = "redraw-log")]
    let t0 = lichen_sdk::time::now()?;
    // straight into the mapped surface: no staging picture (#805)
    let damage = render_into(home, map.as_u16_mut()?, w, h, key);
    #[cfg(feature = "redraw-log")]
    redraw_log(damage, key.is_some(), (w, h), lichen_sdk::time::now()?.duration_since(t0));
    drop(map);
    if let Some(d) = damage {
        gfx.damage(surface, d)?;
        gfx.present(surface)?;
    }
    Ok(())
}
/// A key that repaints more than a third of the screen (a page flip): its draw time on the console, for the bench.
#[cfg(feature = "redraw-log")]
fn redraw_log(damage: Option<lichen_sdk::gfx::Rect>, keyed: bool, (w, h): (u16, u16), took: core::time::Duration) {
    let Some(d) = damage.filter(|d| keyed && u32::from(d.w) * u32::from(d.h) * 3 > u32::from(w) * u32::from(h)) else {
        return;
    };
    let mut l = lichen_home::home::Line::new();
    let _ = core::fmt::Write::write_fmt(
        &mut l,
        format_args!("home: redraw {} us ({}x{})\n", lichen_sdk::time::micros(took), d.w, d.h),
    );
    lichen_sdk::Os::write(Sys, l.as_str().as_bytes());
}
entry!(main, stack = 24 * 1024);
