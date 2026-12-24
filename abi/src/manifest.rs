//! The app manifest blob (#624 decision 8): what an app may do, written by the packager in a fixed little-endian
//! layout and parsed by the kernel at load (no TOML in the kernel). Where the blob lives in an image (an ELF section
//! or the image header) is #634's choice; this is only its bytes.
//!
//! | field        | type | meaning                                                                      |
//! |--------------|------|------------------------------------------------------------------------------|
//! | magic        | u32  | `MAGIC`, "LMAN"                                                              |
//! | format       | u16  | `FORMAT` (this layout)                                                       |
//! | abi          | u32  | the ABI version; must equal the image header's word (`check_abi`)            |
//! | caps         | u32  | `cap::*` the app asks for                                                    |
//! | services     | u32  | bit n set: the app may SVC_CONNECT service id n (`svc::id`); deny by default |
//! | heap_max     | u32  | its heap grant, at most `HEAP_GRANT_MAX` (`heap_block`)                      |
//! | shm_max      | u32  | most shared memory it may create, bytes                                      |
//! | handles      | u16  | most handles it may hold, 1..=`HANDLES_MAX`                                  |
//! | cpu_permille | u16  | its CPU budget, 1..=1000 (#708)                                              |
//! | name         | str  | 1..=`svc::proc::NAME_MAX` bytes                                              |
//! | version      | str  | the app's version label, at most `VERSION_MAX` bytes                         |
//!
//! Identity is never taken from the blob: whether an app is a system app comes from where it was loaded (the flash
//! image and its core-app allow list, the same list as #711's gate), and an app from SD gets at most `cap::SD_CEILING`
//! whatever its manifest asks for (`effective_caps`).
//!
//! Where a capability below says "the user approves at install" (#968): the badge asks, and only a press there answers,
//! for a new app (all its rights and memory) and for an update that gets a right, or more heap or graphics memory, than
//! the installed record has (only what is new). An update that gets the same or less installs without a question, also
//! from a trusted publisher (`kcore::instjob`). An app copied to the card by hand has no install and is never asked about.
use crate::svc::{self, id};
use crate::wire::{Reader, WireError, WireResult, Writer};
use crate::{err, Errno};

/// "LMAN", little endian.
pub const MAGIC: u32 = 0x4E41_4D4C;
pub const FORMAT: u16 = 1;
pub const VERSION_MAX: usize = 24;
/// The handle table holds 32 per app (#624 decision 4).
pub const HANDLES_MAX: u16 = 32;
/// The longest blob this format can produce.
pub const MAX_LEN: usize = 30 + 2 + svc::proc::NAME_MAX + 2 + VERSION_MAX;

/// Capabilities beyond connecting to a service: what the privileged ops of a service need (`op_needs`).
pub mod cap {
    /// system UPDATE (start, apply, cancel an update).
    pub const UPDATE: u32 = 1 << 0;
    /// system POWER (reboot, power off, sleep).
    pub const POWER: u32 = 1 << 1;
    /// system SETTING_SET.
    pub const SETTINGS_WRITE: u32 = 1 << 2;
    /// Transmitting on a radio (LoRa, Wi-Fi as an access point). Receiving and status need none.
    pub const RADIO_TX: u32 = 1 << 3;
    /// Raw device access (a bus or a peripheral outside a service).
    pub const RAW_DEVICE: u32 = 1 << 4;
    /// proc SPAWN, WAIT, KILL of its own children.
    pub const SPAWN: u32 = 1 << 5;
    /// Network sockets through the C6 (a later service).
    pub const NET: u32 = 1 << 6;
    /// system SETTING_GET of a secret key (`svc::system::key_class`): Wi-Fi credentials, tokens. Outside `SD_CEILING`,
    /// so only a system app from flash can hold it.
    pub const SETTINGS_READ_SECRET: u32 = 1 << 7;
    /// The shell (the launcher): gfx FOCUS, which raises and focuses another process's surface. Outside `SD_CEILING`,
    /// so only a system app from flash can hold it, and the kernel attests it per message (`IpcDesc::out_caps`).
    pub const SHELL: u32 = 1 << 8;
    /// system TIME_SET (#764): setting the global wall clock, by the settings app or a time-sync process. Reading
    /// needs nothing. Outside `SD_CEILING`.
    pub const TIME_SET: u32 = 1 << 9;
    /// net LISTEN and BIND to a chosen port (incoming traffic, #770). Outside `SD_CEILING`: an SD app cannot open a
    /// listening socket until the owner decides how to grant it.
    pub const NET_LISTEN: u32 = 1 << 10;
    /// The app's own secret store (#772, `kcore::secrets`): put, get and delete under the app's identity, nothing of any
    /// other app's. Inside `SD_CEILING`: an SD app may hold it (owner decision 2026-12-11), and what it stores is
    /// session-only until a reviewed persistence exists.
    pub const APP_SECRETS: u32 = 1 << 11;
    /// lora TX (#637): sending a MeshCore frame through the radio service. Inside `SD_CEILING`: an ordinary SD app may ask
    /// for it and the user approves at install (owner decision 2026-12-11); the safety is the C6's airtime meter and region
    /// cap (`lichen_link::airtime`), not this bit. Distinct from `RADIO_TX`, the raw radio, which stays outside the ceiling.
    /// Receiving needs nothing.
    pub const LORA: u32 = 1 << 12;
    /// fs: the whole card for browsing, viewing and deleting a user's files (#863, the Files core app). Writes still stop
    /// at the system's own trees (`/sys`, `/apps`, `/data`), so it never replaces an image or a record. Outside
    /// `SD_CEILING`: only a system app from flash can hold it.
    pub const FILES: u32 = 1 << 13;
    /// Staying useful while another app has the screen (#880): system NOTIFY_SET, a count the shell shows (the unread
    /// messages of a mesh app). Every unfocused app keeps running at the background share whether it holds this or not; this
    /// is the permission to say something to the person from there, and what the shell takes as "leave it running" when
    /// another app is launched. Inside `SD_CEILING`: an ordinary SD app may ask and the user approves at install, as for `LORA`.
    pub const BACKGROUND: u32 = 1 << 14;
    /// system LOG_READ (#863): the kernel log's history, which holds other apps' log lines and the boot record. Outside
    /// `SD_CEILING`: only a system app from flash (the Logs core app) can hold it.
    pub const LOGS: u32 = 1 << 15;
    /// lora SET_PARAMS (#936): choosing the radio preset (carrier, bandwidth, spreading factor, coding rate, power) for every app
    /// and for the next boot. Separate from `LORA` (sending a frame): an app that may transmit does not thereby retune the
    /// radio. Inside `SD_CEILING`: MeshCore asks for it and the user approves it at install, named in the consent. The C6
    /// still checks every value against its band plan.
    pub const LORA_CONFIG: u32 = 1 << 16;
    /// lora SWEEP (#954): measuring the signal level across the LoRa band, receive only. The mesh is not heard meanwhile, for
    /// every app, so it is asked for on its own; the C6 bounds how long and how often. Inside `SD_CEILING`: the user approves
    /// it at install. Reading the last measurement needs nothing. Bit 17 is #953's.
    pub const LORA_SWEEP: u32 = 1 << 18;
    /// Every app's notices, texts included (#953): gfx NOTICE_READ, NOTICE_REMOVE and NOTICE_OPEN (the Notices core app) and system
    /// ALERT_STATE (the gfx service, which keeps them). Outside `SD_CEILING`: an app never reads or removes another's.
    pub const NOTICES: u32 = 1 << 17;
    /// fs: CHECK and PROVISION, the whole card's state and preparing it, which erases it (#836, Settings' Storage page).
    /// Nothing else on the card comes with it. Outside `SD_CEILING`: an app from the card never holds it.
    pub const CARD_FORMAT: u32 = 1 << 19;
    pub const ALL: u32 = (1 << 20) - 1;
    /// The most an app loaded from SD may hold: never update, power control, settings writes, raw radio or raw devices
    /// (#624 decision 8; whether a user may raise it per app is an open owner question).
    // A later OS that widens this gives installed apps the new right without a question: the record cannot tell it (#968).
    pub const SD_CEILING: u32 = SPAWN | NET | APP_SECRETS | LORA | LORA_CONFIG | LORA_SWEEP | BACKGROUND;
}

/// Services through which an app gets something while holding no capability for it: LoRa frames, the sensors, the
/// network's addresses. The others give nothing beyond what every app has, or need a capability for all they do.
///
/// Audio is not here because it works for the app in front only, like the screen (#874). A sound from behind another app
/// would be something the person is to be asked about: whoever adds that decides here again.
pub const UNGATED_SERVICES: u32 = 1 << id::LORA | 1 << id::SENSOR | 1 << id::NET;

/// Those of `services` an install tells the owner about (#968): with `cap::NET` the network service is the "network"
/// right itself.
pub const fn told_services(services: u32, caps: u32) -> u32 {
    let told = if caps & cap::NET != 0 { UNGATED_SERVICES & !(1 << id::NET) } else { UNGATED_SERVICES };
    services & told
}

/// Where an image was loaded from, as the kernel knows it (never as the image claims).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    /// From the flash image and on its core-app allow list.
    System,
    /// From the SD card (or any other place).
    Sd,
}

/// The capabilities an app gets: what it asks for, cut to its origin's ceiling.
pub const fn effective_caps(asked: u32, origin: Origin) -> u32 {
    match origin {
        Origin::System => asked & cap::ALL,
        Origin::Sd => asked & cap::SD_CEILING,
    }
}

/// Whether a process loaded from `parent` may spawn an image loaded from `child` (proc SPAWN, on top of the parent's
/// `cap::SPAWN`): an SD app never starts a system image, which would run with the system ceiling. EPERM otherwise.
pub const fn may_spawn(parent: Origin, child: Origin) -> Result<(), Errno> {
    match (parent, child) {
        (Origin::Sd, Origin::System) => Err(err::EPERM),
        _ => Ok(()),
    }
}

/// The capabilities a spawned child gets: what its manifest asks for, cut to its own origin's ceiling and to what its
/// parent holds, so no process ever hands out more than it has and a whole SD-started tree stays under the SD ceiling.
pub const fn spawn_caps(parent_effective: u32, child_asked: u32, child_origin: Origin) -> u32 {
    effective_caps(child_asked, child_origin) & parent_effective
}

/// The capability a service op needs on top of the connection (0: none).
pub const fn op_needs(service: u16, op: u16) -> u32 {
    match (service, op) {
        (id::SYSTEM, svc::system::op::POWER) => cap::POWER,
        (id::SYSTEM, svc::system::op::UPDATE) => cap::UPDATE,
        (id::SYSTEM, svc::system::op::UPDATER_INSTALL | svc::system::op::UPDATER_ABORT) => cap::UPDATE,
        (id::SYSTEM, svc::system::op::PKG_INSTALL | svc::system::op::APP_REMOVE) => cap::UPDATE,
        (id::SYSTEM, svc::system::op::SETTING_SET | svc::system::op::PUBLISHER_REVOKE) => cap::SETTINGS_WRITE,
        (id::SYSTEM, svc::system::op::TIME_SET) => cap::TIME_SET,
        // a count for the shell's strip (#880): from a background app, read by the shell (the launcher) alone
        (id::SYSTEM, svc::system::op::NOTIFY_SET) => cap::BACKGROUND,
        (id::SYSTEM, svc::system::op::NOTIFY_GET) => cap::SHELL,
        (id::SYSTEM, svc::system::op::LOG_READ) => cap::LOGS,
        // the notices (#953): posted and taken back by a background app, read, removed and opened by the Notices app
        // alone; which app to open (#956) is for the shell
        (id::SYSTEM, svc::system::op::ALERT_STATE) => cap::NOTICES,
        (id::GFX, svc::notice::op::POST | svc::notice::op::TAKE_BACK) => cap::BACKGROUND,
        (id::GFX, svc::notice::op::READ | svc::notice::op::REMOVE | svc::notice::op::OPEN) => cap::NOTICES,
        (id::GFX, svc::notice::op::TAKE_OPEN) => cap::SHELL,
        // the tone of a notice (#874): for the service that keeps them
        (id::AUDIO, svc::audio::op::NOTE) => cap::NOTICES,
        // The Wi-Fi station's configuration (#863): scan, neighbours' names, join, leave. WIFI_STATUS is numbers only.
        (
            id::SYSTEM,
            svc::system::op::WIFI_SCAN
            | svc::system::op::WIFI_AP
            | svc::system::op::WIFI_JOIN
            | svc::system::op::WIFI_LEAVE
            | svc::system::op::WIFI_SAVED
            | svc::system::op::WIFI_FORGET
            | svc::system::op::WIFI_JOIN_SAVED,
        ) => cap::SETTINGS_WRITE,
        (id::PROC, _) => cap::SPAWN,
        (id::SECRET, _) => cap::APP_SECRETS,
        (id::NET, svc::net::op::INFO | svc::net::op::ADDRS | svc::net::op::NTP_SERVERS) => 0,
        (id::NET, svc::net::op::LISTEN | svc::net::op::BIND) => cap::NET | cap::NET_LISTEN,
        (id::NET, _) => cap::NET,
        (id::SENSOR, svc::sensor::op::CALIBRATE) => cap::SETTINGS_WRITE,
        // BUDGET only says what an app that sends may send, and costs the kernel a search over the hour (#974)
        (id::LORA, svc::lora::op::TX | svc::lora::op::BUDGET) => cap::LORA,
        // choosing the preset changes what the badge transmits for every app and the next boot: its own capability
        (id::LORA, svc::lora::op::SET_PARAMS) => cap::LORA_CONFIG,
        (id::LORA, svc::lora::op::SWEEP) => cap::LORA_SWEEP,
        _ => 0,
    }
}

/// The capability a system SETTING_GET of `key` needs (0 for a public key). `op_needs` cannot see the key, so the
/// system server MUST call this for every SETTING_GET, after decoding the key, and refuse EPERM when the caller's
/// effective caps lack it. Fail closed: `key_class` calls every key outside the public namespaces secret.
pub const fn setting_get_needs(key: &str) -> u32 {
    match svc::system::key_class(key) {
        svc::system::KeyClass::Public => 0,
        svc::system::KeyClass::Secret => cap::SETTINGS_READ_SECRET,
    }
}

/// Everything a service request needs from its sender (#624 decision 5): `op_needs`, plus for a system SETTING_GET
/// `setting_get_needs` of its key (a SETTING_GET or SETTING_SET whose key the server could not decode is treated as
/// secret: fail closed). A server checks it against `IpcDesc::out_caps`, which the kernel fills, never against the message.
pub const fn request_needs(service: u16, op: u16, setting_key: Option<&str>) -> u32 {
    // A SET of a secret key needs the same cap as its GET (rev-757 L3): a writer that cannot read a secret must not
    // overwrite or delete it, and SET-if-equal would be an equality oracle.
    let key = if service == id::SYSTEM && (op == svc::system::op::SETTING_GET || op == svc::system::op::SETTING_SET) {
        match setting_key {
            Some(k) => setting_get_needs(k),
            None => cap::SETTINGS_READ_SECRET,
        }
    } else {
        0
    };
    op_needs(service, op) | key
}

/// The server's gate: Ok when the sender's kernel-attested `out_caps` hold everything `request_needs` names, EPERM
/// otherwise.
pub const fn permits(out_caps: u32, service: u16, op: u16, setting_key: Option<&str>) -> Result<(), Errno> {
    let needs = request_needs(service, op, setting_key);
    if out_caps & needs == needs {
        Ok(())
    } else {
        Err(err::EPERM)
    }
}

/// The resource quotas of a process (the manifest's four numbers).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    pub heap_max: u32,
    pub shm_max: u32,
    pub handles: u16,
    pub cpu_permille: u16,
}

impl Limits {
    /// Fieldwise minimum.
    pub const fn min(self, o: Limits) -> Limits {
        Limits {
            heap_max: if self.heap_max < o.heap_max { self.heap_max } else { o.heap_max },
            shm_max: if self.shm_max < o.shm_max { self.shm_max } else { o.shm_max },
            handles: if self.handles < o.handles { self.handles } else { o.handles },
            cpu_permille: if self.cpu_permille < o.cpu_permille { self.cpu_permille } else { o.cpu_permille },
        }
    }
}

/// The most an app loaded from SD may hold, whatever its manifest asks for. Conservative defaults, owner-adjustable.
/// heap_max is the exception (#750, #741 O5): it is the default heap, the one an image without a manifest gets
/// (`kcore::grant::Grant::builtin`) and that stays in place in its data place; a manifest may ask for more, up to
/// `HEAP_GRANT_MAX` from either origin, and gets a heap block of its own (a grant shown at install like any other).
pub const SD_LIMITS: Limits = Limits { heap_max: 1 << 20, shm_max: 1 << 20, handles: 16, cpu_permille: 500 };

/// The largest heap a manifest may ask for, from either origin (#750, O5's kernel cap; #755: 8 MiB, the largest block
/// either half of the heap band can place). A manifest asking for more is refused (`WireError::TooLong`), never cut
/// down.
pub const HEAP_GRANT_MAX: u32 = 8 << 20;
/// The largest heap an app loaded from SD may hold (#755): its block must fit the SD half of the heap band. A start
/// over it is refused (the kernel's `HeapBudget`), never clamped.
pub const SD_HEAP_MAX: u32 = 8 << 20;
const _: () = assert!(SD_HEAP_MAX <= HEAP_GRANT_MAX);
/// The largest heap a system app or service may hold (#917): PSRAM ECC leaves 28 of the 32 MiB, the band keeps one
/// 8 MiB block for SD apps, and the system half is 8 MiB less a guard page. A start over it is refused (the kernel's
/// `HeapBudget`), never clamped. The largest system heap today is net's 128 KiB block.
pub const SYS_HEAP_MAX: u32 = 4 << 20;
const _: () = assert!(SYS_HEAP_MAX <= HEAP_GRANT_MAX);
/// The smallest heap block (#750): below it the kernel could not keep blocks out of the link windows' range.
pub const HEAP_BLOCK_MIN: u32 = 1 << 20;

/// The heap block a heap grant gets (#750), the size shown at install: None for a grant up to the default
/// (`SD_LIMITS.heap_max`), whose heap stays in the data place; otherwise the grant rounded up to a power of two, at
/// least `HEAP_BLOCK_MIN`, all of which the app may use (SBRK runs to the block's end). Only for a grant up to
/// `HEAP_GRANT_MAX` (a valid manifest's).
pub const fn heap_block(heap_max: u32) -> Option<u32> {
    if heap_max <= SD_LIMITS.heap_max || heap_max > HEAP_GRANT_MAX {
        return None;
    }
    let len = heap_max.next_power_of_two();
    Some(if len < HEAP_BLOCK_MIN { HEAP_BLOCK_MIN } else { len })
}

/// The smallest heap block of a system *service* (#770): below it the heap stays in the service's own (small) data place.
/// A service whose scalable memory (socket buffers, frame rings) does not fit its fixed place asks for a grant of
/// `SVC_HEAP_BLOCK_MIN` or more and gets a block of its own: a power of two, one NAPOT PMP entry, placed first-fit in the
/// system half of the heap band. Apps keep `HEAP_BLOCK_MIN`; the band and the cap are the same.
pub const SVC_HEAP_BLOCK_MIN: u32 = 64 << 10;

/// The heap block of a system service's grant (#770): None below `SVC_HEAP_BLOCK_MIN` (in place) or over
/// `HEAP_GRANT_MAX`; otherwise the grant rounded up to a power of two, at least `SVC_HEAP_BLOCK_MIN`.
pub const fn service_heap_block(heap_max: u32) -> Option<u32> {
    if heap_max < SVC_HEAP_BLOCK_MIN || heap_max > HEAP_GRANT_MAX {
        return None;
    }
    Some(heap_max.next_power_of_two())
}

/// The quotas an app gets: what it asks for, cut to its origin's ceiling (System has none beyond the manifest's
/// own validation); heap_max is the manifest's own for both (#750, O5: a grant, at most `HEAP_GRANT_MAX` by
/// validation). For heap_max and shm_max, 0 means none. Quotas MUST come only from here and `spawn_limits`, never
/// from the raw manifest fields.
pub const fn effective_limits(m: &Manifest, origin: Origin) -> Limits {
    let asked = m.limits();
    let cut = match origin {
        Origin::System => asked,
        Origin::Sd => asked.min(SD_LIMITS),
    };
    // the heap is a grant for both origins (O5), not cut to the SD default; validation keeps it within the cap
    Limits { heap_max: asked.heap_max, ..cut }
}

/// The quotas a spawned child gets: its own effective limits, cut to its parent's, so a tree started by an SD app
/// never exceeds the root or `SD_LIMITS` in any field (the quota twin of `spawn_caps`).
pub const fn spawn_limits(parent: Limits, child_asked: &Manifest, child_origin: Origin) -> Limits {
    effective_limits(child_asked, child_origin).min(parent)
}

/// Every defined service id as a `services` bit.
const SERVICES_ALL: u32 = 1 << id::SYSTEM
    | 1 << id::PROC
    | 1 << id::FS
    | 1 << id::GFX
    | 1 << id::INPUT
    | 1 << id::ECHO
    | 1 << id::DISPLAY
    | 1 << id::BLK
    | 1 << id::ENTROPY
    | 1 << id::RNG
    | 1 << id::NET
    | 1 << id::AUDIO
    | 1 << id::NETLINK
    | 1 << id::SECRET
    | 1 << id::SENSOR
    | 1 << id::LORA
    | 1 << id::SNDOUT;

/// The services an app loaded from SD may ask for: every real one; never the kernel's echo test service (#753 L3) or
/// the display service, which only the gfx system image's table entry names (#790).
pub const SD_SERVICES: u32 = SERVICES_ALL
    & !(1 << id::ECHO | 1 << id::DISPLAY | 1 << id::BLK | 1 << id::ENTROPY | 1 << id::NETLINK | 1 << id::SNDOUT);

/// The services an app gets: what it asks for, cut to its origin's ceiling like `effective_caps` (#753 L3).
pub const fn effective_services(asked: u32, origin: Origin) -> u32 {
    match origin {
        Origin::System => asked & SERVICES_ALL,
        Origin::Sd => asked & SD_SERVICES,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Manifest<'a> {
    pub abi: u32,
    pub caps: u32,
    pub services: u32,
    pub heap_max: u32,
    pub shm_max: u32,
    pub handles: u16,
    pub cpu_permille: u16,
    pub name: &'a str,
    pub version: &'a str,
}

impl<'a> Manifest<'a> {
    /// The load-time ABI check (review L10): the manifest's `abi` must equal the image header's ABI word, and that
    /// version must be one the kernel runs (`version::accepts`). EINVAL otherwise; the image is refused.
    pub const fn check_abi(&self, header_abi: u32) -> Result<(), Errno> {
        if self.abi != header_abi || !crate::version::accepts(header_abi) {
            return Err(err::EINVAL);
        }
        Ok(())
    }
    /// Whether the manifest lets the app connect to service `service`.
    pub const fn may_connect(&self, service: u16) -> bool {
        service < 32 && self.services & 1 << service != 0
    }
    pub const fn limits(&self) -> Limits {
        Limits {
            heap_max: self.heap_max,
            shm_max: self.shm_max,
            handles: self.handles,
            cpu_permille: self.cpu_permille,
        }
    }
    /// The quota rules, apart from the heap cap (`check`).
    fn valid(&self) -> bool {
        !self.name.is_empty() && (1..=HANDLES_MAX).contains(&self.handles) && (1..=1000).contains(&self.cpu_permille)
    }
    /// A manifest's values are ones the kernel takes: BadValue for a quota out of range, TooLong for a heap grant
    /// over `HEAP_GRANT_MAX` (#750, O5: refused at install, never clamped).
    fn check(&self) -> WireResult<()> {
        if !self.valid() {
            return Err(WireError::BadValue);
        }
        if self.heap_max > HEAP_GRANT_MAX {
            return Err(WireError::TooLong);
        }
        Ok(())
    }
    pub fn encode(&self, buf: &mut [u8]) -> WireResult<usize> {
        self.check()?;
        let mut w = Writer::new(buf);
        w.u32(MAGIC)?;
        w.u16(FORMAT)?;
        w.u32(self.abi)?;
        w.flags(self.caps, cap::ALL)?;
        w.flags(self.services, SERVICES_ALL)?;
        w.u32(self.heap_max)?;
        w.u32(self.shm_max)?;
        w.u16(self.handles)?;
        w.u16(self.cpu_permille)?;
        w.str(self.name, svc::proc::NAME_MAX)?;
        w.str(self.version, VERSION_MAX)?;
        Ok(w.len())
    }
    /// Strict: a wrong magic or format, an undefined cap or service bit, a quota out of range, a bad string or a
    /// trailing byte refuses the image.
    pub fn decode(b: &'a [u8]) -> WireResult<Self> {
        Self::decode_caps(b, cap::ALL)
    }

    /// Whether `decode` refuses `b` for no other reason than a capability bit this build does not define (a package made
    /// for a newer OS: #880 added bit 14, and a kernel without it cannot admit an app that asks for it). Anything else wrong
    /// with the manifest, or nothing wrong, is false.
    pub fn refused_for_unknown_caps(b: &[u8]) -> bool {
        Manifest::decode(b).is_err() && Manifest::decode_caps(b, u32::MAX).is_ok()
    }

    fn decode_caps(b: &'a [u8], caps_allowed: u32) -> WireResult<Self> {
        let mut r = Reader::new(b);
        if r.u32()? != MAGIC || r.u16()? != FORMAT {
            return Err(WireError::Header);
        }
        let m = Manifest {
            abi: r.u32()?,
            caps: r.flags(caps_allowed)?,
            services: r.flags(SERVICES_ALL)?,
            heap_max: r.u32()?,
            shm_max: r.u32()?,
            handles: r.u16()?,
            cpu_permille: r.u16()?,
            name: r.str(svc::proc::NAME_MAX)?,
            version: r.str(VERSION_MAX)?,
        };
        r.finish()?;
        m.check()?;
        Ok(m)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    const M: Manifest = Manifest {
        abi: 1,
        caps: cap::NET | cap::UPDATE,
        services: 1 << id::FS | 1 << id::GFX | 1 << id::INPUT,
        heap_max: 1 << 20,
        shm_max: 1 << 21,
        handles: 16,
        cpu_permille: 250,
        name: "meshcore",
        version: "0.3.1",
    };

    const SD_CEILING_HAS_NO_SECRET: u32 = cap::SD_CEILING & cap::SETTINGS_READ_SECRET;

    #[test]
    fn round_trip_and_layout() {
        let mut b = [0u8; MAX_LEN];
        let n = M.encode(&mut b).unwrap();
        assert_eq!(&b[..6], b"LMAN\x01\x00");
        assert_eq!(Manifest::decode(&b[..n]), Ok(M));
        let longest = Manifest { name: "a-name-of-exactly-thirty-two-byt", version: "v-24-bytes-long-label-xx", ..M };
        assert_eq!(longest.encode(&mut b), Ok(MAX_LEN));
    }

    #[test]
    fn rejects() {
        let mut b = [0u8; MAX_LEN + 1];
        let n = M.encode(&mut b).unwrap();
        assert_eq!(Manifest::decode(&b[..n + 1]), Err(WireError::Trailing));
        for bad in [
            Manifest { name: "", ..M },
            Manifest { handles: 0, ..M },
            Manifest { handles: HANDLES_MAX + 1, ..M },
            Manifest { cpu_permille: 0, ..M },
            Manifest { cpu_permille: 1001, ..M },
            Manifest { caps: cap::ALL + 1, ..M },
            Manifest { services: 1 << 30, ..M },
            Manifest { services: 1, ..M }, // id 0 is never a service
        ] {
            assert!(bad.encode(&mut b).is_err(), "{bad:?}");
        }
        let mut m = b;
        m[0] ^= 1;
        assert_eq!(Manifest::decode(&m[..n]), Err(WireError::Header));
    }

    /// #750 L1 (owner): a heap grant over the cap is refused by validation, both ways, never clamped; the cap itself
    /// is accepted, and the block it gets is shown at install (`heap_block`).
    #[test]
    fn a_heap_grant_over_the_cap_is_refused() {
        let mut b = [0u8; MAX_LEN];
        let over = Manifest { heap_max: HEAP_GRANT_MAX + 1, ..M };
        assert_eq!(over.encode(&mut b), Err(WireError::TooLong));
        assert_eq!(Manifest { heap_max: u32::MAX, ..M }.encode(&mut b), Err(WireError::TooLong));
        let cap = Manifest { heap_max: HEAP_GRANT_MAX, ..M };
        let n = cap.encode(&mut b).unwrap();
        assert_eq!(Manifest::decode(&b[..n]), Ok(cap));
        // the same bytes with the grant one over: the decoder refuses them too
        let at = 4 + 2 + 4 + 4 + 4;
        b[at..at + 4].copy_from_slice(&(HEAP_GRANT_MAX + 1).to_le_bytes());
        assert_eq!(Manifest::decode(&b[..n]), Err(WireError::TooLong));
        // what install shows
        assert_eq!(heap_block(SD_LIMITS.heap_max), None, "the default stays in place");
        assert_eq!(heap_block((1 << 20) + 1), Some(2 << 20));
        assert_eq!(heap_block(3 << 20), Some(4 << 20));
        assert_eq!(heap_block(HEAP_GRANT_MAX), Some(HEAP_GRANT_MAX));
        assert_eq!(heap_block(HEAP_GRANT_MAX + 1), None);
        // a system service's class starts lower (#770); apps and the in-place default are untouched
        assert_eq!(service_heap_block(SVC_HEAP_BLOCK_MIN - 1), None);
        assert_eq!(service_heap_block(SVC_HEAP_BLOCK_MIN), Some(64 << 10));
        assert_eq!(service_heap_block(200 << 10), Some(256 << 10));
        assert_eq!(service_heap_block(512 << 10), Some(512 << 10));
        assert_eq!(service_heap_block(HEAP_GRANT_MAX), Some(HEAP_GRANT_MAX));
        assert_eq!(service_heap_block(HEAP_GRANT_MAX + 1), None);
    }

    #[test]
    fn sd_apps_never_get_the_echo_service() {
        let asked = SERVICES_ALL | 1 << 20;
        assert_eq!(effective_services(asked, Origin::System), SERVICES_ALL);
        let sd = effective_services(asked, Origin::Sd);
        assert_eq!(sd & 1 << id::ECHO, 0);
        assert_eq!(sd & 1 << id::DISPLAY, 0);
        assert_eq!(sd & 1 << id::BLK, 0);
        assert_eq!(
            sd,
            SERVICES_ALL
                & !(1 << id::ECHO
                    | 1 << id::DISPLAY
                    | 1 << id::BLK
                    | 1 << id::ENTROPY
                    | 1 << id::NETLINK
                    | 1 << id::SNDOUT)
        );
    }

    #[test]
    fn a_manifest_refused_only_for_a_cap_bit_this_build_lacks_is_told_apart_from_a_bad_one() {
        let mut buf = [0u8; 128];
        let n = M.encode(&mut buf).unwrap();
        assert!(Manifest::decode(&buf[..n]).is_ok() && !Manifest::refused_for_unknown_caps(&buf[..n]));
        // caps sit after magic (4), format (2) and abi (4); the bit beyond `cap::ALL` is what a newer OS defines
        let mut newer = buf;
        newer[10..14].copy_from_slice(&(cap::ALL + 1).to_le_bytes());
        assert!(Manifest::decode(&newer[..n]).is_err());
        assert!(Manifest::refused_for_unknown_caps(&newer[..n]));
        // an unknown service bit, a bad magic, a cut manifest and a trailing byte are other faults
        let mut svc = buf;
        svc[14..18].copy_from_slice(&u32::MAX.to_le_bytes());
        let mut magic = buf;
        magic[0] ^= 1;
        let mut trailing = buf;
        trailing[n] = 7;
        for bad in [&svc[..n], &magic[..n], &buf[..n - 1], &trailing[..n + 1]] {
            assert!(Manifest::decode(bad).is_err() && !Manifest::refused_for_unknown_caps(bad));
        }
        // both at once is not "only" the caps
        let mut both = svc;
        both[10..14].copy_from_slice(&(cap::ALL + 1).to_le_bytes());
        assert!(!Manifest::refused_for_unknown_caps(&both[..n]));
    }

    #[test]
    fn sd_apps_stay_under_the_ceiling() {
        let all = cap::ALL;
        assert_eq!(effective_caps(all, Origin::System), all);
        let sd = effective_caps(all, Origin::Sd);
        for denied in [
            cap::UPDATE,
            cap::POWER,
            cap::SETTINGS_WRITE,
            cap::RADIO_TX,
            cap::RAW_DEVICE,
            cap::SHELL,
            cap::TIME_SET,
            cap::FILES,
            cap::LOGS,
            cap::NOTICES,
        ] {
            assert_eq!(sd & denied, 0);
        }
        assert_eq!(effective_caps(M.caps, Origin::Sd), cap::NET);
        // #880: an SD app may hold BACKGROUND; only the shell reads what it says, and no SD app is the shell
        assert_ne!(sd & cap::BACKGROUND, 0);
        assert_eq!(op_needs(id::SYSTEM, svc::system::op::NOTIFY_SET), cap::BACKGROUND);
        assert_eq!(op_needs(id::SYSTEM, svc::system::op::NOTIFY_GET), cap::SHELL);
        assert_eq!(permits(sd, id::SYSTEM, svc::system::op::NOTIFY_GET, None), Err(err::EPERM));
        assert_eq!(permits(0, id::SYSTEM, svc::system::op::NOTIFY_SET, None), Err(err::EPERM));
        assert_eq!(permits(cap::BACKGROUND, id::SYSTEM, svc::system::op::NOTIFY_SET, None), Ok(()));
        assert_eq!(op_needs(id::SYSTEM, svc::system::op::POWER), cap::POWER);
        assert_eq!(op_needs(id::SYSTEM, svc::system::op::UPDATE), cap::UPDATE);
        assert_eq!(op_needs(id::SYSTEM, svc::system::op::SETTING_SET), cap::SETTINGS_WRITE);
        assert_eq!(op_needs(id::SYSTEM, svc::system::op::SETTING_GET), 0);
        assert_eq!(op_needs(id::SYSTEM, svc::system::op::TIME_SET), cap::TIME_SET);
        assert_eq!(op_needs(id::SYSTEM, svc::system::op::TIME_GET), 0);
        assert_eq!(op_needs(id::FS, svc::fs::op::WRITE), 0);
        assert_eq!(setting_get_needs("display.brightness"), 0);
        assert_eq!(setting_get_needs("net.wifi.psk"), cap::SETTINGS_READ_SECRET);
        assert_eq!(setting_get_needs(""), cap::SETTINGS_READ_SECRET, "unknown is secret");
        // the server's gate over out_caps (#624 decision 5)
        use svc::system::op;
        assert_eq!(permits(0, id::SYSTEM, op::SETTING_GET, Some("display.brightness")), Ok(()));
        assert_eq!(permits(0, id::SYSTEM, op::SETTING_GET, Some("net.wifi.psk")), Err(err::EPERM));
        assert_eq!(permits(0, id::SYSTEM, op::SETTING_GET, None), Err(err::EPERM), "undecoded key: secret");
        assert_eq!(permits(cap::SETTINGS_READ_SECRET, id::SYSTEM, op::SETTING_GET, Some("net.wifi.psk")), Ok(()));
        assert_eq!(permits(cap::SD_CEILING, id::SYSTEM, op::POWER, None), Err(err::EPERM));
        assert_eq!(permits(cap::POWER, id::SYSTEM, op::POWER, None), Ok(()));
        assert_eq!(permits(cap::SPAWN, id::PROC, 1, None), Ok(()));
        assert_eq!(permits(0, id::PROC, 1, None), Err(err::EPERM));
        assert_eq!(permits(0, id::FS, 1, Some("net.wifi.psk")), Ok(()), "a key only matters to SETTING_GET");
        assert_eq!(SD_CEILING_HAS_NO_SECRET, 0);
        // #863: an SD app is refused every Wi-Fi configuration op and may read the station's numbers
        let sd = effective_caps(cap::ALL, Origin::Sd);
        for o in [
            op::WIFI_SCAN,
            op::WIFI_AP,
            op::WIFI_JOIN,
            op::WIFI_LEAVE,
            op::WIFI_SAVED,
            op::WIFI_FORGET,
            op::WIFI_JOIN_SAVED,
        ] {
            assert_eq!(permits(sd, id::SYSTEM, o, None), Err(err::EPERM), "op {o}");
            assert_eq!(permits(cap::SETTINGS_WRITE, id::SYSTEM, o, None), Ok(()), "op {o}");
        }
        assert_eq!(permits(0, id::SYSTEM, op::WIFI_STATUS, None), Ok(()));
        assert!(M.may_connect(id::FS) && !M.may_connect(id::SYSTEM) && !M.may_connect(40));
    }

    /// Review H1: however an SD parent asks, no child of it (of either origin) holds UPDATE, POWER or SETTINGS_WRITE.
    #[test]
    fn sd_parent_never_hands_out_system_caps() {
        let privileged = cap::UPDATE | cap::POWER | cap::SETTINGS_WRITE;
        for parent_asked in 0..=cap::ALL {
            let parent = effective_caps(parent_asked, Origin::Sd);
            // the child side is bitwise (every cap is one bit): each single bit, none and all stand for every combination
            for child_asked in (0..cap::ALL.count_ones()).map(|b| 1u32 << b).chain([0, cap::ALL]) {
                assert_eq!(spawn_caps(parent, child_asked, Origin::Sd) & privileged, 0);
                // a system image is refused outright; even if a kernel skipped that, the parent mask still holds
                assert_eq!(may_spawn(Origin::Sd, Origin::System), Err(err::EPERM));
                assert_eq!(spawn_caps(parent, child_asked, Origin::System) & privileged, 0);
            }
        }
    }

    /// An SD app, or any descendant of one, never satisfies a secret settings read.
    #[test]
    fn sd_never_reads_secrets() {
        let secret = cap::SETTINGS_READ_SECRET;
        assert_eq!(effective_caps(cap::ALL, Origin::Sd) & secret, 0);
        assert_eq!(spawn_caps(cap::ALL, cap::ALL, Origin::Sd) & secret, 0);
        assert_eq!(spawn_caps(effective_caps(cap::ALL, Origin::Sd), cap::ALL, Origin::System) & secret, 0);
        assert_ne!(effective_caps(cap::ALL, Origin::System) & secret, 0);
    }

    #[test]
    fn limits_ceiling_and_clamp() {
        let big = Manifest { heap_max: u32::MAX, shm_max: u32::MAX, handles: 32, cpu_permille: 1000, ..M };
        let big = Manifest { heap_max: HEAP_GRANT_MAX, ..big };
        assert_eq!(effective_limits(&big, Origin::Sd), Limits { heap_max: HEAP_GRANT_MAX, ..SD_LIMITS });
        assert_eq!(effective_limits(&big, Origin::System), big.limits());
        // a heap grant above the SD default, under the cap, is the manifest's own (O5)
        let doom = Manifest { heap_max: 8 << 20, ..M };
        assert_eq!(effective_limits(&doom, Origin::Sd).heap_max, 8 << 20);
        assert_eq!(effective_limits(&M, Origin::Sd).heap_max, M.heap_max);
        assert_eq!(effective_limits(&M, Origin::Sd).handles, 16);
        let parent = Limits { heap_max: 4096, shm_max: 0, handles: 2, cpu_permille: 10 };
        assert_eq!(spawn_limits(parent, &big, Origin::System), parent);
    }

    #[test]
    fn manifest_abi_must_match_the_header() {
        assert_eq!(M.check_abi(1), Ok(()));
        assert_eq!(M.check_abi(2), Err(err::EINVAL), "manifest and header disagree");
        let future = Manifest { abi: 99, ..M };
        assert_eq!(future.check_abi(99), Err(err::EINVAL), "both say an ABI the kernel does not run");
    }

    #[test]
    fn spawn_rules() {
        assert_eq!(may_spawn(Origin::Sd, Origin::System), Err(err::EPERM));
        assert_eq!(may_spawn(Origin::Sd, Origin::Sd), Ok(()));
        assert_eq!(may_spawn(Origin::System, Origin::System), Ok(()));
        assert_eq!(may_spawn(Origin::System, Origin::Sd), Ok(()));
        // a system parent with only SPAWN cannot give a system child POWER
        assert_eq!(spawn_caps(cap::SPAWN, cap::POWER | cap::SPAWN, Origin::System), cap::SPAWN);
        // an SD child of a system parent still stops at the SD ceiling
        assert_eq!(spawn_caps(cap::ALL, cap::ALL, Origin::Sd), cap::SD_CEILING);
    }

    proptest! {
        /// Any chain of spawns from an SD app: every refused step stops the chain, and every process in it holds a
        /// subset of its parent's capabilities, so a grandchild never exceeds its SD grandparent's ceiling.
        #[test]
        fn sd_trees_never_exceed_the_root(root_asked in 0..=cap::ALL,
                                          chain in prop::collection::vec((0..=cap::ALL, any::<bool>()), 1..6)) {
            let root = effective_caps(root_asked, Origin::Sd);
            let (mut origin, mut held) = (Origin::Sd, root);
            for (asked, system_image) in chain {
                let child = if system_image { Origin::System } else { Origin::Sd };
                if may_spawn(origin, child).is_err() {
                    prop_assert_eq!(origin, Origin::Sd);
                    prop_assert_eq!(child, Origin::System);
                    break;
                }
                let got = spawn_caps(held, asked, child);
                prop_assert_eq!(got & !held, 0);
                prop_assert_eq!(got & !root, 0);
                prop_assert_eq!(got & !cap::SD_CEILING, 0);
                prop_assert_eq!(got & (cap::UPDATE | cap::POWER | cap::SETTINGS_WRITE), 0);
                (origin, held) = (child, got);
            }
        }

        /// Any chain of spawns from an SD root: no descendant exceeds the root or SD_LIMITS in any field (the heap:
        /// `HEAP_GRANT_MAX`).
        #[test]
        fn sd_trees_never_exceed_the_root_limits(
            root in (0..=HEAP_GRANT_MAX, any::<u32>(), 1..=HANDLES_MAX, 1..=1000u16),
            chain in prop::collection::vec((0..=HEAP_GRANT_MAX, any::<u32>(), 1..=HANDLES_MAX, 1..=1000u16, any::<bool>()), 1..6)) {
            let mk = |t: (u32, u32, u16, u16)| Manifest { heap_max: t.0, shm_max: t.1, handles: t.2, cpu_permille: t.3, ..M };
            let root = effective_limits(&mk(root), Origin::Sd);
            let mut held = root;
            for (h, s, n, c, sys) in chain {
                let origin = if sys { Origin::System } else { Origin::Sd };
                let got = spawn_limits(held, &mk((h, s, n, c)), origin);
                for (v, r, cap) in [
                    (got.heap_max, root.heap_max, HEAP_GRANT_MAX),
                    (got.shm_max, root.shm_max, SD_LIMITS.shm_max),
                    (got.handles as u32, root.handles as u32, SD_LIMITS.handles as u32),
                    (got.cpu_permille as u32, root.cpu_permille as u32, SD_LIMITS.cpu_permille as u32),
                ] {
                    prop_assert!(v <= r && v <= cap);
                }
                held = got;
            }
        }

        #[test]
        fn mutations_never_panic_and_are_canonical(edits in prop::collection::vec((0usize..MAX_LEN, any::<u8>()), 1..6),
                                                   len in 0usize..MAX_LEN + 2) {
            let mut b = [0u8; MAX_LEN + 2];
            M.encode(&mut b).unwrap();
            for (i, v) in edits {
                b[i] = v;
            }
            if let Ok(m) = Manifest::decode(&b[..len]) {
                let mut e = [0u8; MAX_LEN + 2];
                let n = m.encode(&mut e).unwrap();
                prop_assert_eq!(&e[..n], &b[..len]);
            }
        }
    }
}
